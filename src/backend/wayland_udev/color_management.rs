/// wp-color-management-v1 protocol implementation for JWM.
///
/// The protocol lets clients describe surface colorimetry (HDR transfer curves,
/// primaries, mastering metadata) and query per-output preferred image
/// descriptions. Surface descriptions are double-buffered state: protocol
/// requests stage a pending value and only the matching `wl_surface.commit`
/// latches it into the committed snapshot that feeds the compositor's
/// per-window transform plans, while output preferences use an EDID HDR profile
/// only while KMS is actively signalling that profile; the safe default is
/// sRGB.
///
/// Bound at version 1, so the v1 `ready` / `preferred_changed` events are sent
/// (the v2 `ready2` / `preferred_changed2` variants will be added when we bump).
use crate::backend::color_policy::params_match;
pub(crate) use crate::backend::color_policy::{
    ParametricParams, advanced_color_management_enabled, params_from_edid, srgb_params,
};
use crate::backend::edid::EdidHdrCapabilities;
use crate::backend::wayland::state::JwmWaylandState;
use crate::backend::wayland_udev::color_pipeline::parametric_primaries_are_valid;
use crate::sync_ext::MutexExt;
use smithay::output::Output;
use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
    wp_color_manager_v1::{
        self, Feature, Primaries, RenderIntent, TransferFunction, WpColorManagerV1,
    },
    wp_image_description_creator_icc_v1::{self, WpImageDescriptionCreatorIccV1},
    wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_reference_v1::{self, WpImageDescriptionReferenceV1},
    wp_image_description_v1::{self, Cause, WpImageDescriptionV1},
};
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const COLOR_MANAGER_VERSION: u32 = 1;

/// Absolute luminance of the compositor working space's unit white — the
/// linear value 1.0 — in cd/m².
///
/// 203 cd/m² is the BT.2408 "HDR reference white": the level SDR graphics
/// white is expected to occupy inside an HDR signal. Anchoring the normalized
/// linear-sRGB working space there (rather than at the scRGB convention of
/// 80 cd/m²) keeps SDR content unchanged — decoded SDR curves already produce
/// 1.0 at white — while giving PQ/HLG decodes a fixed absolute scale, and it
/// matches the HDR reference white in `color_policy::params_from_edid`
/// when the panel can reach that luminance. The per
/// transfer-function scale factors and tone-map policy that consume this
/// anchor live in `color_pipeline`.
pub(crate) const SDR_REFERENCE_WHITE_NITS: f32 = 203.0;

/// Snapshot of the last presented connector signal. The probed EDID can
/// change while a framebuffer for an earlier signal is still in flight.
#[derive(Debug, Default)]
struct PresentedHdrProfile(Mutex<Option<EdidHdrCapabilities>>);

fn presented_hdr_profile(output: &Output) -> Option<EdidHdrCapabilities> {
    output
        .user_data()
        .get::<PresentedHdrProfile>()
        .and_then(|state| state.0.lock_safe().clone())
}

#[cfg(feature = "backend-wayland-udev")]
pub(crate) fn publish_output_hdr_profile(
    output: &Output,
    caps: Option<&EdidHdrCapabilities>,
) -> bool {
    let state = output
        .user_data()
        .get_or_insert_threadsafe::<PresentedHdrProfile, _>(PresentedHdrProfile::default);
    let mut presented = state.0.lock_safe();
    let changed = match (presented.as_ref(), caps) {
        (Some(previous), Some(next)) => {
            !same_output_description(&params_from_edid(previous), &params_from_edid(next))
        }
        (None, None) => false,
        _ => true,
    };
    if changed {
        *presented = caps.cloned();
    }
    changed
}

#[cfg(feature = "backend-wayland-udev")]
pub(crate) fn output_hdr_metadata_active(output: &Output) -> bool {
    presented_hdr_profile(output).is_some()
}

#[derive(Debug, Clone)]
pub enum ImageDescriptionState {
    Ready {
        id: u64,
        params: ParametricParams,
        allow_info: bool,
    },
    Failed,
}

pub type ImageDescriptionData = Arc<Mutex<ImageDescriptionState>>;
pub type ParametricCreatorData = Arc<Mutex<ParametricParams>>;

/// Snapshot of a surface's currently-applied image description, exposed to
/// callers outside the protocol module (Backend trait, IPC).
#[derive(Debug, Clone)]
pub struct SurfaceDescriptionRecord {
    pub identity: u64,
    pub params: ParametricParams,
}

/// Pending/current double buffer for one surface's image description.
///
/// wp-color-management-v1 declares `set_image_description` and
/// `unset_image_description` (and thereby the surface object's `destroy`,
/// which the protocol defines as an unset) double-buffered state applied at
/// `wl_surface.commit`. Protocol requests therefore stage into `pending` and
/// only the matching commit moves the value into `current`, which is the sole
/// half the render and plan paths may read. `Some(None)` in `pending` is a
/// staged removal.
#[derive(Debug, Default)]
pub(crate) struct SurfaceDescriptionLatch {
    pending: Option<Option<SurfaceDescriptionRecord>>,
    current: Option<SurfaceDescriptionRecord>,
}

impl SurfaceDescriptionLatch {
    /// Stage a description for the next commit. The latest stage wins; a
    /// staged value never becomes visible before its commit.
    fn stage(&mut self, record: SurfaceDescriptionRecord) {
        self.pending = Some(Some(record));
    }

    /// Stage removal of any committed description.
    fn stage_removal(&mut self) {
        self.pending = Some(None);
    }

    /// Apply the surface's `wl_surface.commit`: a staged value replaces the
    /// committed one. Returns true only when the committed state actually
    /// changed — a commit with nothing staged, and re-committing the same
    /// immutable description identity, are both no-ops.
    fn commit(&mut self) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        let changed = match (&pending, &self.current) {
            (None, None) => false,
            (Some(new), Some(old)) => new.identity != old.identity,
            _ => true,
        };
        self.current = pending;
        changed
    }

    /// The committed description, if any.
    fn current(&self) -> Option<&SurfaceDescriptionRecord> {
        self.current.as_ref()
    }

    /// Nothing staged and nothing committed — the map entry can be dropped.
    fn is_idle(&self) -> bool {
        self.pending.is_none() && self.current.is_none()
    }
}

/// Bookkeeping for one surface's wp_color_management_surface_feedback_v1
/// resources, the outputs the surface currently sits on, and the
/// preferred image description we last emitted for it.
#[derive(Default)]
struct FeedbackBucket {
    /// Live feedback objects for this surface. Cleaned of dead entries lazily
    /// on the next emit; the Dispatch::destroyed hook removes them eagerly.
    resources: Vec<WpColorManagementSurfaceFeedbackV1>,
    /// Output names the surface currently has frames on. Updated by
    /// on_surface_enters_output / on_surface_leaves_output.
    outputs: HashSet<String>,
    /// (id, params) of the most recently emitted preferred description. Used
    /// to short-circuit redundant preferred_changed events when the picked
    /// output's currently signalled params haven't actually changed.
    last_preferred: Option<(u64, ParametricParams)>,
}

/// Singleton state held by JwmWaylandState.
pub struct ColorManagerState {
    id_counter: Arc<Mutex<u64>>,
    /// Monotonic invalidation clock for compositor copies of surface color
    /// plans. Image descriptions are immutable once ready, and only changes to
    /// the committed (current) half of a surface's latch advance it — staging
    /// a pending value must not invalidate anything the renderer reads.
    surface_description_generation: AtomicU64,
    /// Per-surface image-description latch keyed by wl_surface ObjectId.
    /// `set_image_description` / `unset_image_description` stage the pending
    /// half; the compositor commit hook (`CompositorHandler::commit`, invoked
    /// by smithay when the surface's transaction applies) latches it into the
    /// committed half that the snapshot methods expose to render/plan paths.
    surface_descriptions: Arc<Mutex<HashMap<ObjectId, SurfaceDescriptionLatch>>>,
    /// Per-surface feedback tracking — resources, current output set, and
    /// last-emitted preferred description. Created lazily when a client first
    /// calls get_surface_feedback.
    feedback: Arc<Mutex<HashMap<ObjectId, FeedbackBucket>>>,
    /// Live `wp_color_management_output_v1` objects, keyed by the Smithay
    /// output name they were created for. The protocol requires an
    /// `image_description_changed` event whenever the output's advertised
    /// description changes; without this registry there was nothing to send
    /// it on, and a client that had already called `get_image_description`
    /// never learned that the output had entered or left HDR.
    output_resources: Arc<Mutex<HashMap<String, Vec<OutputCmResource>>>>,
    /// The image description each output is currently advertising, by output
    /// name. `image_description_changed` carries no payload, so a client
    /// answers it with a fresh `get_image_description` round trip; sending it
    /// when nothing moved would make every output-state sync cost one per
    /// bound object. Seeded when the first object for an output binds.
    output_advertised: Arc<Mutex<HashMap<String, ParametricParams>>>,
}

/// One bound `wp_color_management_output_v1` and the `wl_output` it
/// describes. The `wl_output` is kept so the `wl_output.done` the protocol
/// requires after `image_description_changed` can be sent on the same object
/// the client bound.
struct OutputCmResource {
    resource: WpColorManagementOutputV1,
    wl_output: WlOutput,
}

impl ColorManagerState {
    pub fn new() -> Self {
        Self {
            id_counter: Arc::new(Mutex::new(1)),
            surface_description_generation: AtomicU64::new(1),
            surface_descriptions: Arc::new(Mutex::new(HashMap::new())),
            feedback: Arc::new(Mutex::new(HashMap::new())),
            output_resources: Arc::new(Mutex::new(HashMap::new())),
            output_advertised: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn next_id(&self) -> u64 {
        let mut g = self.id_counter.lock_safe();
        let id = *g;
        *g = g.wrapping_add(1);
        id
    }

    pub fn surface_description_generation(&self) -> u64 {
        self.surface_description_generation.load(Ordering::Acquire)
    }

    /// Stage a description for the surface's next commit
    /// (wp_color_management_surface_v1.set_image_description). The render path
    /// keeps reading the previously committed description until
    /// [`Self::commit_surface_description`] runs.
    pub(crate) fn stage_surface_description(
        &self,
        surface: ObjectId,
        record: SurfaceDescriptionRecord,
    ) {
        self.surface_descriptions
            .lock_safe()
            .entry(surface)
            .or_default()
            .stage(record);
    }

    /// Stage removal of the surface's committed description
    /// (wp_color_management_surface_v1.unset_image_description; the surface
    /// object's destroy request is protocol-defined as an unset). An unset on
    /// a surface with no latch entry can never change committed state, so it
    /// is dropped instead of growing the map.
    pub(crate) fn stage_surface_description_removal(&self, surface: &ObjectId) {
        if let Some(latch) = self.surface_descriptions.lock_safe().get_mut(surface) {
            latch.stage_removal();
        }
    }

    /// Latch the staged pending description at the surface's
    /// `wl_surface.commit`. Returns true when the committed description
    /// changed; only then is the invalidation clock advanced. Idle entries
    /// (nothing staged, nothing committed) are dropped so surfaces that never
    /// carry a description cannot accumulate here.
    pub(crate) fn commit_surface_description(&self, surface: &ObjectId) -> bool {
        let mut descriptions = self.surface_descriptions.lock_safe();
        let Some(latch) = descriptions.get_mut(surface) else {
            return false;
        };
        let changed = latch.commit();
        if latch.is_idle() {
            descriptions.remove(surface);
        }
        drop(descriptions);
        if changed {
            self.surface_description_generation
                .fetch_add(1, Ordering::AcqRel);
        }
        changed
    }

    /// Drop both halves of a surface's latch. Used when the wl_surface itself
    /// is destroyed: no future commit can latch a staged value, and the
    /// ObjectId must not linger past the surface's lifetime. Returns true when
    /// a committed description was removed.
    pub(crate) fn destroy_surface_description(&self, surface: &ObjectId) -> bool {
        let changed = self
            .surface_descriptions
            .lock_safe()
            .remove(surface)
            .is_some_and(|latch| latch.current().is_some());
        if changed {
            self.surface_description_generation
                .fetch_add(1, Ordering::AcqRel);
        }
        changed
    }

    /// KMS must validate the description of the actual primary surface,
    /// including commits which did not attach a new wl_buffer.
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) fn committed_surface_params(&self, surface: &ObjectId) -> Option<ParametricParams> {
        self.surface_descriptions
            .lock_safe()
            .get(surface)?
            .current()
            .map(|record| record.params.clone())
    }

    /// Snapshot the surface→committed-params map in one lock acquisition. The
    /// returned map is decoupled from the live state and safe to consult
    /// across many surfaces without re-locking per-surface (used by the
    /// render-path color-management pass). Staged-but-uncommitted descriptions
    /// are deliberately invisible here.
    #[allow(
        clippy::mutable_key_type,
        reason = "Wayland ObjectId hashes by stable protocol-object identity; its internal liveness flag is not part of Hash or Eq"
    )]
    pub fn snapshot_surface_params(&self) -> HashMap<ObjectId, ParametricParams> {
        self.surface_descriptions
            .lock_safe()
            .iter()
            .filter_map(|(k, latch)| {
                latch
                    .current()
                    .map(|record| (k.clone(), record.params.clone()))
            })
            .collect()
    }

    /// Snapshot every surface that currently has a committed image
    /// description. Used by the diagnostic IPC to report active color-managed
    /// clients.
    pub fn snapshot_surface_descriptions(&self) -> Vec<(ObjectId, SurfaceDescriptionRecord)> {
        self.surface_descriptions
            .lock_safe()
            .iter()
            .filter_map(|(k, latch)| latch.current().map(|record| (k.clone(), record.clone())))
            .collect()
    }

    /// Subscribe without changing the surface's current output description.
    /// Only the first subscription needs the sRGB bootstrap value.
    fn register_feedback(
        &self,
        surface: ObjectId,
        resource: WpColorManagementSurfaceFeedbackV1,
    ) -> u64 {
        let mut feedback = self.feedback.lock_safe();
        let bucket = feedback.entry(surface).or_default();
        let identity = bucket
            .last_preferred
            .get_or_insert_with(|| (self.next_id(), srgb_params()))
            .0;
        bucket.resources.push(resource);
        identity
    }

    /// Look up the most recently emitted preferred (id, params) for a surface,
    /// so a get_preferred / get_preferred_parametric returns the same description
    /// the client already saw via preferred_changed.
    fn current_preferred(&self, surface: &ObjectId) -> Option<(u64, ParametricParams)> {
        self.feedback
            .lock_safe()
            .get(surface)
            .and_then(|b| b.last_preferred.clone())
    }

    /// Drop everything tied to a surface — called when the wl_surface itself
    /// is destroyed (the compositor destroyed hook) and, as a disconnect-
    /// ordering safety net, from the color-management surface Dispatch's
    /// destroyed hook once the wl_surface is already dead, so a leaked
    /// WlSurface doesn't pile up here forever.
    pub fn forget_surface(&self, surface: &ObjectId) {
        self.feedback.lock_safe().remove(surface);
    }

    /// A surface gained a frame on `output`. Builds a new preferred description
    /// from the output's active signal (or sRGB fallback) and, if the params differ
    /// from what we last emitted, fires preferred_changed on every live
    /// feedback resource for this surface.
    pub fn on_surface_enters_output(&self, surface: &ObjectId, output: &Output) {
        let mut feedback = self.feedback.lock_safe();
        let Some(bucket) = feedback.get_mut(surface) else {
            return;
        };
        // Newly-entered output → add to the set; if it was already there
        // (e.g. a re-render of the same frame), nothing to do.
        if !bucket.outputs.insert(output.name()) {
            return;
        }
        let new_params = params_for_output(output);
        if let Some((_, last_params)) = &bucket.last_preferred {
            if same_output_description(last_params, &new_params) {
                return;
            }
        }
        let id = self.next_id();
        bucket.last_preferred = Some((id, new_params));
        bucket.resources.retain(|r| r.is_alive());
        for r in &bucket.resources {
            r.preferred_changed(id as u32);
        }
    }

    /// The output's own advertised image description changed — KMS asserted
    /// or withdrew HDR signalling, or a hotplug replaced its EDID.
    ///
    /// [`Self::on_surface_enters_output`] cannot carry this: it returns early
    /// when the output is already in the surface's bucket, and the render
    /// loop only calls it for surfaces *newly* appearing on an output. So a
    /// player mapped before the enable kept its sRGB `preferred`, and
    /// `get_preferred` kept answering sRGB while
    /// `wp_color_management_output_v1.get_image_description` answered PQ. The
    /// protocol requires both halves on a change, so every bucket that
    /// contains this output is re-evaluated and every live output object is
    /// told.
    pub fn on_output_description_changed(&self, output: &Output) {
        let name = output.name();
        let new_params = params_for_output(output);
        {
            // Idempotent: the reconciliation calls this on every assert and
            // every withdrawal, and the output-state sync calls it whenever
            // EDID caps are re-attached, which is most of the time a no-op.
            let mut advertised = self.output_advertised.lock_safe();
            if !output_description_change_is_visible(advertised.get(&name), &new_params) {
                return;
            }
            advertised.insert(name.clone(), new_params.clone());
        }
        {
            let mut feedback = self.feedback.lock_safe();
            for bucket in feedback.values_mut() {
                if !bucket.outputs.contains(&name) {
                    continue;
                }
                if let Some((_, last_params)) = &bucket.last_preferred
                    && same_output_description(last_params, &new_params)
                {
                    continue;
                }
                let id = self.next_id();
                bucket.last_preferred = Some((id, new_params.clone()));
                bucket.resources.retain(|r| r.is_alive());
                for r in &bucket.resources {
                    r.preferred_changed(id as u32);
                }
            }
        }
        self.notify_output_image_description_changed(&name);
    }

    /// Emit `image_description_changed` on every live output object for
    /// `output_name`, each followed by the `wl_output.done` the protocol
    /// requires (once per `wl_output`, however many colour objects a client
    /// bound against it).
    fn notify_output_image_description_changed(&self, output_name: &str) {
        let mut registry = self.output_resources.lock_safe();
        let Some(entries) = registry.get_mut(output_name) else {
            return;
        };
        entries.retain(|entry| entry.resource.is_alive());
        if entries.is_empty() {
            registry.remove(output_name);
            return;
        }
        #[allow(
            clippy::mutable_key_type,
            reason = "Wayland ObjectId hashes by stable protocol-object identity; its internal liveness flag is not part of Hash or Eq"
        )]
        let mut done_sent: HashSet<ObjectId> = HashSet::new();
        for entry in entries.iter() {
            entry.resource.image_description_changed();
            // `wl_output.done` arrived in version 2; a version-1 binding has
            // no such event and sending it would be a protocol violation.
            if entry.wl_output.is_alive()
                && entry.wl_output.version() >= 2
                && done_sent.insert(entry.wl_output.id())
            {
                entry.wl_output.done();
            }
        }
    }

    /// Track a freshly bound `wp_color_management_output_v1`.
    fn register_output_resource(
        &self,
        output_name: String,
        advertised: ParametricParams,
        resource: WpColorManagementOutputV1,
        wl_output: WlOutput,
    ) {
        // Seed what this output is advertising *now*, so the first real
        // change is detected as a change rather than compared against
        // nothing.
        self.output_advertised
            .lock_safe()
            .entry(output_name.clone())
            .or_insert(advertised);
        self.output_resources
            .lock_safe()
            .entry(output_name)
            .or_default()
            .push(OutputCmResource {
                resource,
                wl_output,
            });
    }

    /// Drop one destroyed output object, and the map entry with it once the
    /// last object for that output is gone — so a client that binds and
    /// destroys in a loop cannot grow this map.
    fn forget_output_resource(&self, output_name: &str, resource: &WpColorManagementOutputV1) {
        let mut registry = self.output_resources.lock_safe();
        let Some(entries) = registry.get_mut(output_name) else {
            return;
        };
        entries.retain(|entry| entry.resource.is_alive() && entry.resource.id() != resource.id());
        if entries.is_empty() {
            registry.remove(output_name);
        }
    }

    /// A surface lost a frame on `output`. If the lost output was driving the
    /// current preferred and there are other outputs left, picks one of them
    /// and emits preferred_changed; if none remain, leaves last_preferred
    /// untouched (the surface is offscreen, the cached description stays valid
    /// for a subsequent get_preferred call).
    pub fn on_surface_leaves_output(&self, surface: &ObjectId, output: &Output) {
        let mut feedback = self.feedback.lock_safe();
        let Some(bucket) = feedback.get_mut(surface) else {
            return;
        };
        let removed = bucket.outputs.remove(&output.name());
        if !removed {
            return;
        }
        // The render loop processes membership differences. A surviving
        // output does not enter again, so select its current description now.
        let next = {
            let advertised = self.output_advertised.lock_safe();
            let remaining = bucket
                .outputs
                .iter()
                .filter_map(|name| advertised.get(name).map(|params| (name, params)));
            if let Some((_, last)) = &bucket.last_preferred
                && remaining
                    .clone()
                    .any(|(_, params)| same_output_description(last, params))
            {
                return;
            }
            remaining
                .min_by_key(|(name, _)| *name)
                .map(|(_, params)| params.clone())
        };
        if let Some(params) = next {
            let id = self.next_id();
            bucket.last_preferred = Some((id, params));
            bucket.resources.retain(Resource::is_alive);
            for resource in &bucket.resources {
                resource.preferred_changed(id as u32);
            }
        }
    }
}

/// Where an output's parsed EDID HDR block lives.
///
/// Stored behind a lock and *replaced*, not inserted-if-missing. Lookup is by
/// output name and an `Output` object is reused across a hotplug on the same
/// connector, so a write-once slot would keep describing the panel that used
/// to be there. That was survivable while the caps only sized the advertised
/// image description; they now mint the CTA-861.3 blob the sink is told
/// about, and telling a new panel the old panel's peak luminance and
/// primaries is exactly the class of error the HDR queue exists to prevent.
// Only the DRM/KMS backend reads an EDID; the nested backend has no
// connector to read one from. This slot is distinct from the presented
// profile, so reprobes alone never change a client-visible description.
#[cfg(feature = "backend-wayland-udev")]
pub(crate) fn store_edid_hdr_capabilities(output: &Output, caps: Option<EdidHdrCapabilities>) {
    let slot = output
        .user_data()
        .get_or_insert_threadsafe::<std::sync::Mutex<Option<EdidHdrCapabilities>>, _>(|| {
            std::sync::Mutex::new(None)
        });
    *slot.lock_safe() = caps;
}

/// Read back what [`store_edid_hdr_capabilities`] stored. `None` when the
/// output has no EDID HDR block — either because the panel advertises none,
/// or because a hotplug replaced a panel that did with one that does not.
#[cfg(feature = "backend-wayland-udev")]
#[must_use]
pub(crate) fn output_edid_hdr_capabilities(output: &Output) -> Option<EdidHdrCapabilities> {
    output
        .user_data()
        .get::<std::sync::Mutex<Option<EdidHdrCapabilities>>>()
        .and_then(|slot| slot.lock_safe().clone())
}

// Mastering metadata can change even while the rendering transform stays
// the same. An output description exposes these fields over the wire.
fn same_output_description(a: &ParametricParams, b: &ParametricParams) -> bool {
    params_match(a, b) && a.min_lum == b.min_lum && a.max_fall == b.max_fall
}

/// Whether an output's advertised image description actually moved, and is
/// therefore worth an `image_description_changed` / `preferred_changed` pair.
///
/// `image_description_changed` carries no payload: a client answers it with a
/// fresh `get_image_description` round trip. Emitting it whenever something
/// merely *might* have changed — every EDID re-attach, every withdrawal of a
/// signal that was already down — would put that round trip on every output
/// sync. `None` means nothing is known about what this output was
/// advertising, which is treated as a change so the first observation is
/// never swallowed.
#[must_use]
pub(crate) fn output_description_change_is_visible(
    previously_advertised: Option<&ParametricParams>,
    now: &ParametricParams,
) -> bool {
    !previously_advertised.is_some_and(|previous| same_output_description(previous, now))
}

fn params_for_output_policy(
    advanced_enabled: bool,
    hdr_metadata_active: bool,
    edid: Option<&EdidHdrCapabilities>,
) -> ParametricParams {
    if advanced_enabled && hdr_metadata_active {
        edid.map(params_from_edid).unwrap_or_else(srgb_params)
    } else {
        srgb_params()
    }
}

fn params_for_presented_output_policy(
    advanced: bool,
    active: bool,
    edid: Option<&EdidHdrCapabilities>,
) -> ParametricParams {
    // A policy disable changes the next frame target. The current output
    // description remains HDR until its matching SDR withdrawal presents.
    params_for_output_policy(advanced || active, active, edid)
}

pub(crate) fn params_for_output(output: &Output) -> ParametricParams {
    let presented = presented_hdr_profile(output);
    params_for_presented_output_policy(
        advanced_color_management_enabled(),
        presented.is_some(),
        presented.as_ref(),
    )
}

/// Private render target for a queued color transition. Protocol descriptions
/// continue to use `params_for_output` until its matching frame is presented.
#[cfg(feature = "backend-wayland-udev")]
pub(crate) fn params_for_output_target(profile: Option<&EdidHdrCapabilities>) -> ParametricParams {
    params_for_output_policy(
        advanced_color_management_enabled(),
        profile.is_some(),
        profile,
    )
}

impl Default for ColorManagerState {
    fn default() -> Self {
        Self::new()
    }
}

pub fn init_color_management(dh: &DisplayHandle) -> ColorManagerState {
    dh.create_global::<JwmWaylandState, WpColorManagerV1, _>(COLOR_MANAGER_VERSION, ());
    log::info!(
        "[udev/wayland] wp-color-management-v1 global registered (version {})",
        COLOR_MANAGER_VERSION
    );
    ColorManagerState::new()
}

// --- Helpers ---

fn emit_manager_caps(resource: &WpColorManagerV1) {
    // Mandatory: perceptual.
    resource.supported_intent(RenderIntent::Perceptual);
    resource.supported_feature(Feature::Parametric);
    resource.supported_tf_named(TransferFunction::Srgb);
    resource.supported_tf_named(TransferFunction::Gamma22);
    resource.supported_primaries_named(Primaries::Srgb);
    if advanced_color_management_enabled() {
        // ICC/HDR paths are still experimental. Keep them opt-in so Chromium
        // clients do not enter unvalidated color-management code by default.
        resource.supported_feature(Feature::IccV2V4);
        resource.supported_feature(Feature::SetPrimaries);
        resource.supported_feature(Feature::SetLuminances);
        resource.supported_feature(Feature::SetMasteringDisplayPrimaries);
        resource.supported_tf_named(TransferFunction::Bt1886);
        resource.supported_tf_named(TransferFunction::St2084Pq);
        resource.supported_tf_named(TransferFunction::Hlg);
        resource.supported_tf_named(TransferFunction::ExtLinear);
        resource.supported_primaries_named(Primaries::Bt2020);
    }
    resource.done();
}

/// Build the per-output image description params. EDID HDR caps stashed on the
/// Smithay output are selected only while KMS confirms that HDR metadata is
/// actively signalled; otherwise clients receive the exact-sRGB safe default.
fn params_for_wl_output(wl_output: &WlOutput) -> ParametricParams {
    match Output::from_resource(wl_output) {
        Some(output) => params_for_output(&output),
        None => srgb_params(),
    }
}

fn make_ready_description(
    state: &mut JwmWaylandState,
    params: ParametricParams,
    allow_info: bool,
) -> (u64, ImageDescriptionData) {
    let id = state
        .color_manager
        .as_ref()
        .map(|c| c.next_id())
        .unwrap_or(1);
    let data: ImageDescriptionData = Arc::new(Mutex::new(ImageDescriptionState::Ready {
        id,
        params,
        allow_info,
    }));
    (id, data)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParametricCreateValidationError {
    Incomplete,
    InvalidPrimaries,
}

impl ParametricCreateValidationError {
    fn message(self) -> &'static str {
        match self {
            Self::Incomplete => "incomplete parametric set",
            Self::InvalidPrimaries => "invalid or degenerate explicit primaries",
        }
    }
}

/// Pure admission check shared by the protocol `Create` path and unit tests.
/// Matrix validation remains owned by `color_pipeline`, so protocol admission
/// cannot drift from the values the renderer and KMS paths consider safe.
fn validate_parametric_create(
    params: &ParametricParams,
) -> Result<(), ParametricCreateValidationError> {
    if !params.is_complete() {
        return Err(ParametricCreateValidationError::Incomplete);
    }
    if !parametric_primaries_are_valid(params) {
        return Err(ParametricCreateValidationError::InvalidPrimaries);
    }
    Ok(())
}

// === GlobalDispatch for the manager ===

impl GlobalDispatch<WpColorManagerV1, ()> for JwmWaylandState {
    fn bind(
        state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WpColorManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        state.record_protocol_bind("wp_color_manager_v1");
        let resource = data_init.init(resource, ());
        emit_manager_caps(&resource);
    }
}

// === Dispatch for the manager ===

impl Dispatch<WpColorManagerV1, ()> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WpColorManagerV1,
        request: wp_color_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_color_manager_v1::Request::Destroy => {}
            wp_color_manager_v1::Request::GetOutput { id, output } => {
                let output_name = Output::from_resource(&output).map(|o| o.name());
                let resource = data_init.init(
                    id,
                    OutputCmData {
                        wl_output: output.clone(),
                        output_name: output_name.clone(),
                    },
                );
                // Registered so a later HDR assert/withdraw can send
                // `image_description_changed`; an object bound against an
                // output smithay no longer knows is inert and stays untracked.
                if let (Some(name), Some(cm)) = (output_name, state.color_manager.as_ref()) {
                    let advertised = params_for_wl_output(&output);
                    cm.register_output_resource(name, advertised, resource, output);
                }
            }
            wp_color_manager_v1::Request::GetSurface { id, surface } => {
                data_init.init(id, SurfaceCmData { surface });
            }
            wp_color_manager_v1::Request::GetSurfaceFeedback { id, surface } => {
                let resource = data_init.init(
                    id,
                    SurfaceFeedbackData {
                        surface: surface.clone(),
                    },
                );
                if let Some(cm) = state.color_manager.as_ref() {
                    let identity = cm.register_feedback(surface.id(), resource.clone());
                    resource.preferred_changed(identity as u32);
                }
            }
            wp_color_manager_v1::Request::CreateIccCreator { obj } => {
                // ICC profiles are now parsed into ParametricParams in
                // wayland_udev::icc; advertise the feature so well-behaved
                // clients use this path instead of synthesising parametrics.
                let data: IccCreatorData = Arc::new(Mutex::new(IccCreatorInner::default()));
                data_init.init(obj, data);
            }
            wp_color_manager_v1::Request::CreateParametricCreator { obj } => {
                let data: ParametricCreatorData = Arc::new(Mutex::new(ParametricParams::default()));
                data_init.init(obj, data);
            }
            wp_color_manager_v1::Request::CreateWindowsScrgb { image_description } => {
                // Even an unsupported request must initialize its new_id:
                // leaving it uninitialized panics inside wayland-backend.
                // DataInit::post_error is for GlobalDispatch, so initialize
                // an inert child and post the protocol error on this manager.
                let failed: ImageDescriptionData =
                    Arc::new(Mutex::new(ImageDescriptionState::Failed));
                data_init.init(image_description, failed);
                resource.post_error(
                    wp_color_manager_v1::Error::UnsupportedFeature,
                    "Windows scRGB image descriptions are not supported",
                );
            }
            _ => {}
        }
    }
}

// === wp_color_management_output_v1 ===

pub struct OutputCmData {
    pub wl_output: WlOutput,
    /// The Smithay output name this object was created for, resolved once at
    /// bind time. The `wl_output` may already be dead in the destroyed hook,
    /// so the key has to be captured while it still resolves.
    pub output_name: Option<String>,
}
unsafe impl Send for OutputCmData {}
unsafe impl Sync for OutputCmData {}

impl Dispatch<WpColorManagementOutputV1, OutputCmData> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &WpColorManagementOutputV1,
        request: wp_color_management_output_v1::Request,
        data: &OutputCmData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_color_management_output_v1::Request::Destroy => {}
            wp_color_management_output_v1::Request::GetImageDescription { image_description } => {
                // Derive params from EDID HDR caps stashed on the smithay Output;
                // falls back to sRGB if the output advertises no HDR static metadata.
                let params = params_for_wl_output(&data.wl_output);
                let (id, st) = make_ready_description(state, params, true);
                let desc = data_init.init(image_description, st);
                desc.ready(id as u32);
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &WpColorManagementOutputV1,
        data: &OutputCmData,
    ) {
        if let (Some(name), Some(cm)) = (data.output_name.as_deref(), state.color_manager.as_ref())
        {
            cm.forget_output_resource(name, resource);
        }
    }
}

// === wp_color_management_surface_v1 ===

pub struct SurfaceCmData {
    surface: WlSurface,
}
unsafe impl Send for SurfaceCmData {}
unsafe impl Sync for SurfaceCmData {}

impl Dispatch<WpColorManagementSurfaceV1, SurfaceCmData> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WpColorManagementSurfaceV1,
        request: wp_color_management_surface_v1::Request,
        data: &SurfaceCmData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // An object whose wl_surface is already gone is inert per protocol:
        // its requests change nothing. Acting on them re-created the latch
        // entry `CompositorHandler::destroyed` had just purged, keyed by a
        // dead id that no commit can ever drain — it then lived, and was
        // walked by every `snapshot_surface_params`, until the client got
        // round to destroying the inert object.
        if !data.surface.is_alive() {
            return;
        }
        match request {
            wp_color_management_surface_v1::Request::Destroy => {
                // Protocol: destroy "does the same as unset_image_description",
                // which is double-buffered — stage the removal and let the
                // next wl_surface.commit apply it. The surface Dispatch's
                // destroyed hook below handles wl_surface teardown.
                if let Some(cm) = state.color_manager.as_ref() {
                    cm.stage_surface_description_removal(&data.surface.id());
                }
            }
            wp_color_management_surface_v1::Request::SetImageDescription {
                image_description,
                render_intent,
            } => {
                if u32::from(render_intent) != RenderIntent::Perceptual as u32 {
                    resource.post_error(
                        wp_color_management_surface_v1::Error::RenderIntent,
                        "unsupported color rendering intent",
                    );
                    return;
                }
                // Pull the ready snapshot (id + params) out of the protocol
                // object so the render path doesn't need to chase the
                // wp_image_description_v1 resource later. The description is
                // double-buffered: stage it pending, and only the matching
                // wl_surface.commit (see CompositorHandler::commit) latches it
                // into the committed snapshot the render path reads — staging
                // alone changes nothing visible, so no redraw is needed yet.
                let snapshot = image_description
                    .data::<ImageDescriptionData>()
                    .and_then(|d| match &*d.lock_safe() {
                        ImageDescriptionState::Ready { id, params, .. } => {
                            Some(SurfaceDescriptionRecord {
                                identity: *id,
                                params: params.clone(),
                            })
                        }
                        ImageDescriptionState::Failed => None,
                    });
                let Some(record) = snapshot else {
                    // Ignoring an invalid replacement could leave the old
                    // HDR description attached to unrelated surface pixels.
                    resource.post_error(
                        wp_color_management_surface_v1::Error::ImageDescription,
                        "surface image description is not ready",
                    );
                    return;
                };
                if let Some(cm) = state.color_manager.as_ref() {
                    cm.stage_surface_description(data.surface.id(), record);
                }
            }
            wp_color_management_surface_v1::Request::UnsetImageDescription => {
                // Double-buffered like set: the committed description stays in
                // force until the matching wl_surface.commit latches the removal.
                if let Some(cm) = state.color_manager.as_ref() {
                    cm.stage_surface_description_removal(&data.surface.id());
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &WpColorManagementSurfaceV1,
        data: &SurfaceCmData,
    ) {
        // This hook fires both for the destroy request above — wl_surface
        // still alive, and the staged removal it left behind must survive
        // until the next commit — and for wl_surface teardown, where both
        // latch halves and the feedback bookkeeping must go. CompositorHandler
        // ::destroyed performs the same purge when the wl_surface dies, so
        // this branch is the disconnect-ordering safety net.
        if data.surface.is_alive() {
            return;
        }
        if let Some(cm) = state.color_manager.as_ref() {
            let changed = cm.destroy_surface_description(&data.surface.id());
            cm.forget_surface(&data.surface.id());
            if changed {
                state.needs_redraw = true;
            }
        }
    }
}

// === wp_color_management_surface_feedback_v1 ===

pub struct SurfaceFeedbackData {
    pub surface: WlSurface,
}
unsafe impl Send for SurfaceFeedbackData {}
unsafe impl Sync for SurfaceFeedbackData {}

impl Dispatch<WpColorManagementSurfaceFeedbackV1, SurfaceFeedbackData> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &WpColorManagementSurfaceFeedbackV1,
        request: wp_color_management_surface_feedback_v1::Request,
        data: &SurfaceFeedbackData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_color_management_surface_feedback_v1::Request::Destroy => {}
            wp_color_management_surface_feedback_v1::Request::GetPreferred {
                image_description,
            }
            | wp_color_management_surface_feedback_v1::Request::GetPreferredParametric {
                image_description,
            } => {
                // Pull the cached preferred (last emitted via preferred_changed)
                // so this description matches the one the client was told to expect.
                let cached = state
                    .color_manager
                    .as_ref()
                    .and_then(|cm| cm.current_preferred(&data.surface.id()));
                let (id, params) = match cached {
                    Some((id, params)) => (id, params),
                    None => {
                        // No render-loop observation yet — fall back to sRGB
                        // with a fresh id (still consistent with the v1 spec).
                        let id = state
                            .color_manager
                            .as_ref()
                            .map(|c| c.next_id())
                            .unwrap_or(1);
                        (id, srgb_params())
                    }
                };
                let st: ImageDescriptionData = Arc::new(Mutex::new(ImageDescriptionState::Ready {
                    id,
                    params,
                    allow_info: true,
                }));
                let desc = data_init.init(image_description, st);
                desc.ready(id as u32);
            }
            _ => {}
        }
    }
    fn destroyed(
        state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &WpColorManagementSurfaceFeedbackV1,
        data: &SurfaceFeedbackData,
    ) {
        if let Some(cm) = state.color_manager.as_ref() {
            let mut feedback = cm.feedback.lock_safe();
            if let Some(bucket) = feedback.get_mut(&data.surface.id()) {
                bucket.resources.retain(|r| r != resource && r.is_alive());
                if bucket.resources.is_empty() {
                    feedback.remove(&data.surface.id());
                }
            }
        }
    }
}

// === wp_image_description_creator_icc_v1 ===

#[derive(Default)]
pub struct IccCreatorInner {
    /// `set_icc_file` was called once already — second call is a protocol error.
    pub set: bool,
    /// Raw ICC bytes pulled from (fd, offset, length). Empty if read failed or
    /// no profile was set; that case falls through to a `failed(unsupported)`
    /// event at `create` time.
    pub bytes: Vec<u8>,
}

pub type IccCreatorData = Arc<Mutex<IccCreatorInner>>;

impl Dispatch<WpImageDescriptionCreatorIccV1, IccCreatorData> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &WpImageDescriptionCreatorIccV1,
        request: wp_image_description_creator_icc_v1::Request,
        data: &IccCreatorData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use crate::backend::wayland_udev::icc;
        use wp_image_description_creator_icc_v1::Error as IccErr;
        match request {
            wp_image_description_creator_icc_v1::Request::Create { image_description } => {
                let bytes = std::mem::take(&mut data.lock_safe().bytes);
                let result = if bytes.is_empty() {
                    None
                } else {
                    icc::parse_icc(&bytes).ok()
                };
                let st: ImageDescriptionData = match result {
                    Some(parsed) => {
                        let params = parsed.into_params();
                        // All creators share the manager allocator. Separate u64
                        // ranges collide when v1's ready event narrows to u32.
                        make_ready_description(state, params, true).1
                    }
                    None => Arc::new(Mutex::new(ImageDescriptionState::Failed)),
                };
                let snapshot = st.lock_safe().clone();
                let desc = data_init.init(image_description, st);
                match snapshot {
                    ImageDescriptionState::Ready { id, .. } => desc.ready(id as u32),
                    ImageDescriptionState::Failed => desc.failed(
                        Cause::Unsupported,
                        "ICC profile unparseable or unsupported shape".into(),
                    ),
                }
            }
            wp_image_description_creator_icc_v1::Request::SetIccFile {
                icc_profile,
                offset,
                length,
            } => {
                {
                    let mut g = data.lock_safe();
                    if g.set {
                        resource.post_error(IccErr::AlreadySet, "set_icc_file called twice");
                        return;
                    }
                    g.set = true;
                }
                if length == 0 || length > icc::ICC_MAX_BYTES {
                    resource.post_error(IccErr::BadSize, "ICC length 0 or > 32 MiB");
                    return;
                }
                match read_icc_fd_range(&icc_profile, offset, length) {
                    Ok(buf) => {
                        data.lock_safe().bytes = buf;
                    }
                    Err(IccReadError::Seek) => {
                        resource.post_error(IccErr::BadFd, "ICC fd not seekable/readable");
                    }
                    Err(IccReadError::OutOfFile) => {
                        resource.post_error(IccErr::OutOfFile, "offset+length exceeds fd size");
                    }
                    Err(IccReadError::Io) => {
                        // I/O failure independent of the client — leave bytes
                        // empty; create() will deliver failed(operating_system)
                        // via the per-state-Failed path. For now we collapse
                        // into Unsupported because we don't store the cause.
                    }
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
enum IccReadError {
    Seek,
    OutOfFile,
    Io,
}

/// Read `length` bytes from `fd` starting at `offset` using positional reads,
/// without disturbing the fd's seek cursor and without taking ownership.
fn read_icc_fd_range(
    fd: &std::os::fd::OwnedFd,
    offset: u32,
    length: u32,
) -> Result<Vec<u8>, IccReadError> {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    // Confirm the fd is seekable — required by protocol. fstat alone doesn't
    // prove seekability for sockets/pipes, so a lseek to the current position
    // is the clearest check.
    let pos = unsafe { libc::lseek(raw, 0, libc::SEEK_CUR) };
    if pos < 0 {
        return Err(IccReadError::Seek);
    }
    let mut buf = vec![0u8; length as usize];
    let mut got: usize = 0;
    while got < buf.len() {
        let want = buf.len() - got;
        let off = offset as i64 + got as i64;
        let n = unsafe { libc::pread(raw, buf[got..].as_mut_ptr().cast(), want, off) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            return Err(match err.raw_os_error() {
                Some(libc::EBADF) | Some(libc::ESPIPE) => IccReadError::Seek,
                _ => IccReadError::Io,
            });
        }
        if n == 0 {
            return Err(IccReadError::OutOfFile);
        }
        got += n as usize;
    }
    Ok(buf)
}

// === wp_image_description_creator_params_v1 ===

impl Dispatch<WpImageDescriptionCreatorParamsV1, ParametricCreatorData> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &WpImageDescriptionCreatorParamsV1,
        request: wp_image_description_creator_params_v1::Request,
        data: &ParametricCreatorData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_image_description_creator_params_v1::Request::Create { image_description } => {
                let params = data.lock_safe().clone();
                if let Err(error) = validate_parametric_create(&params) {
                    // Per spec we should raise the incomplete_set protocol error;
                    // for slice 1 we conservatively fail the resulting description
                    // so the client gets a clean signal without killing the connection.
                    // Invalid explicit primaries are likewise kept out of Ready
                    // descriptions before they can reach rendering or KMS.
                    let st: ImageDescriptionData =
                        Arc::new(Mutex::new(ImageDescriptionState::Failed));
                    let desc = data_init.init(image_description, st);
                    desc.failed(Cause::Unsupported, error.message().into());
                    return;
                }
                let (id, st) = make_ready_description(state, params, false);
                let desc = data_init.init(image_description, st);
                desc.ready(id as u32);
            }
            wp_image_description_creator_params_v1::Request::SetTfNamed { tf } => {
                data.lock_safe().tf_named = Some(tf.into());
            }
            wp_image_description_creator_params_v1::Request::SetTfPower { eexp } => {
                data.lock_safe().tf_power = Some(eexp);
            }
            wp_image_description_creator_params_v1::Request::SetPrimariesNamed { primaries } => {
                data.lock_safe().primaries_named = Some(primaries.into());
            }
            wp_image_description_creator_params_v1::Request::SetPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                data.lock_safe().primaries = Some([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y]);
            }
            wp_image_description_creator_params_v1::Request::SetLuminances {
                min_lum,
                max_lum,
                reference_lum,
            } => {
                let mut g = data.lock_safe();
                g.min_lum = Some(min_lum);
                g.max_lum = Some(max_lum);
                g.reference_lum = Some(reference_lum);
            }
            wp_image_description_creator_params_v1::Request::SetMasteringDisplayPrimaries {
                r_x,
                r_y,
                g_x,
                g_y,
                b_x,
                b_y,
                w_x,
                w_y,
            } => {
                data.lock_safe().mastering_primaries =
                    Some([r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y]);
            }
            wp_image_description_creator_params_v1::Request::SetMasteringLuminance {
                min_lum,
                max_lum,
            } => {
                let mut g = data.lock_safe();
                g.mastering_min_lum = Some(min_lum);
                g.mastering_max_lum = Some(max_lum);
            }
            wp_image_description_creator_params_v1::Request::SetMaxCll { max_cll } => {
                data.lock_safe().max_cll = Some(max_cll);
            }
            wp_image_description_creator_params_v1::Request::SetMaxFall { max_fall } => {
                data.lock_safe().max_fall = Some(max_fall);
            }
            _ => {}
        }
    }
}

// === wp_image_description_v1 ===

impl Dispatch<WpImageDescriptionV1, ImageDescriptionData> for JwmWaylandState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        data: &ImageDescriptionData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_image_description_v1::Request::Destroy => {}
            wp_image_description_v1::Request::GetInformation { information } => {
                let snapshot = data.lock_safe().clone();
                let info = data_init.init(information, ());
                if let ImageDescriptionState::Ready {
                    params, allow_info, ..
                } = snapshot
                {
                    if allow_info {
                        emit_image_description_info(&info, &params);
                    }
                }
                info.done();
            }
            _ => {}
        }
    }
}

fn emit_image_description_info(info: &WpImageDescriptionInfoV1, params: &ParametricParams) {
    if let Some(p) = params.primaries {
        info.primaries(p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
    }
    if let Some(pn) = params.primaries_named {
        if let Ok(v) = Primaries::try_from(pn) {
            info.primaries_named(v);
        }
    }
    if let Some(tfp) = params.tf_power {
        info.tf_power(tfp);
    }
    if let Some(tfn) = params.tf_named {
        if let Ok(v) = TransferFunction::try_from(tfn) {
            info.tf_named(v);
        }
    }
    if let (Some(mn), Some(mx), Some(rw)) = (params.min_lum, params.max_lum, params.reference_lum) {
        info.luminances(mn, mx, rw);
    }
    if let Some(p) = params.mastering_primaries {
        info.target_primaries(p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
    }
    if let (Some(mn), Some(mx)) = (params.mastering_min_lum, params.mastering_max_lum) {
        info.target_luminance(mn, mx);
    }
    if let Some(c) = params.max_cll {
        info.target_max_cll(c);
    }
    if let Some(f) = params.max_fall {
        info.target_max_fall(f);
    }
}

// === wp_image_description_info_v1 (event-only; required for Dispatch) ===

impl Dispatch<WpImageDescriptionInfoV1, ()> for JwmWaylandState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WpImageDescriptionInfoV1,
        _request: wp_image_description_info_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // Info objects have no client-initiated requests.
    }
}

// === wp_image_description_reference_v1 ===

impl Dispatch<WpImageDescriptionReferenceV1, ()> for JwmWaylandState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WpImageDescriptionReferenceV1,
        _request: wp_image_description_reference_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // Only `destroy` is defined; the destructor request requires no action.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::color_policy;

    #[test]
    fn unsupported_scrgb_request_disconnects_only_its_client() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;

        let mut server = Server::new();
        server.state.color_manager = Some(init_color_management(&server.display.handle()));
        let mut client = server.connect();
        let manager = client.bind("wp_color_manager_v1", 1);
        let description = client.new_id();
        // wp_color_manager_v1.create_windows_scrgb exists since v1, even
        // though our supported_feature events deliberately do not enable it.
        client.request(manager, 6, &[description]);
        server.roundtrip();
        let events = client.events();
        let error = events
            .iter()
            .find(|event| event.sender == 1 && event.opcode == 0)
            .expect("unsupported feature must produce a wl_display protocol error");
        assert_eq!(error.args[0], manager);
        assert_eq!(
            error.args[1],
            wp_color_manager_v1::Error::UnsupportedFeature as u32
        );

        // A malformed client must not take the compositor or other clients down.
        let mut unaffected = server.connect();
        let other_manager = unaffected.bind("wp_color_manager_v1", 1);
        server.roundtrip();
        assert!(
            unaffected
                .events()
                .iter()
                .any(|event| event.sender == other_manager)
        );
    }

    fn complete_explicit_params(primaries: [i32; 8]) -> ParametricParams {
        ParametricParams {
            tf_named: Some(color_policy::TF_SRGB),
            primaries: Some(primaries),
            ..Default::default()
        }
    }

    fn record(identity: u64) -> SurfaceDescriptionRecord {
        SurfaceDescriptionRecord {
            identity,
            params: color_policy::srgb_params(),
        }
    }

    #[test]
    fn latch_commit_applies_staged_description() {
        let mut latch = SurfaceDescriptionLatch::default();
        assert!(latch.current().is_none());
        latch.stage(record(7));
        assert!(
            latch.current().is_none(),
            "staged state must not leak into the committed half before commit"
        );
        assert!(latch.commit());
        assert_eq!(latch.current().map(|c| c.identity), Some(7));
        // A commit with nothing staged changes nothing.
        assert!(!latch.commit());
        assert_eq!(latch.current().map(|c| c.identity), Some(7));
    }

    #[test]
    fn latch_latest_stage_wins_before_commit() {
        let mut latch = SurfaceDescriptionLatch::default();
        latch.stage(record(1));
        latch.stage(record(2));
        assert!(latch.commit());
        assert_eq!(latch.current().map(|c| c.identity), Some(2));
    }

    #[test]
    fn latch_staged_unset_removes_on_commit() {
        let mut latch = SurfaceDescriptionLatch::default();
        latch.stage(record(3));
        assert!(latch.commit());
        latch.stage_removal();
        assert_eq!(
            latch.current().map(|c| c.identity),
            Some(3),
            "unset is double-buffered: the committed description survives until commit"
        );
        assert!(latch.commit());
        assert!(latch.current().is_none());
        assert!(latch.is_idle());
    }

    #[test]
    fn latch_set_then_unset_before_commit_never_becomes_visible() {
        let mut latch = SurfaceDescriptionLatch::default();
        latch.stage(record(4));
        latch.stage_removal();
        assert!(
            !latch.commit(),
            "nothing was committed before; removing nothing is no change"
        );
        assert!(latch.current().is_none());
        assert!(latch.is_idle());
    }

    #[test]
    fn latch_recommit_same_identity_is_no_change() {
        let mut latch = SurfaceDescriptionLatch::default();
        latch.stage(record(9));
        assert!(latch.commit());
        latch.stage(record(9));
        assert!(
            !latch.commit(),
            "re-committing the same immutable description identity must not count as a change"
        );
        // unset then re-set the same identity before commit: still no change.
        latch.stage_removal();
        latch.stage(record(9));
        assert!(!latch.commit());
        assert_eq!(latch.current().map(|c| c.identity), Some(9));
    }

    #[test]
    fn latch_unset_without_current_is_noop() {
        let mut latch = SurfaceDescriptionLatch::default();
        latch.stage_removal();
        assert!(!latch.commit());
        assert!(latch.current().is_none());
        assert!(latch.is_idle());
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn primary_plane_reads_only_the_committed_image_description() {
        let cm = ColorManagerState::new();
        let surface = ObjectId::null();
        cm.stage_surface_description(surface.clone(), record(1));
        assert!(cm.committed_surface_params(&surface).is_none());
        cm.commit_surface_description(&surface);
        let first = color_policy::srgb_params();
        let mut next = record(2);
        next.params.tf_named = Some(color_policy::TF_ST2084_PQ);
        cm.stage_surface_description(surface.clone(), next.clone());
        assert_eq!(cm.committed_surface_params(&surface), Some(first));
        cm.commit_surface_description(&surface);
        cm.stage_surface_description_removal(&surface);
        assert_eq!(cm.committed_surface_params(&surface), Some(next.params));
        cm.commit_surface_description(&surface);
        assert!(cm.committed_surface_params(&surface).is_none());
    }

    #[test]
    fn color_manager_latches_only_at_commit_and_bumps_generation() {
        let cm = ColorManagerState::new();
        let surface = ObjectId::null();
        let gen0 = cm.surface_description_generation();

        cm.stage_surface_description(surface.clone(), record(11));
        assert!(
            cm.snapshot_surface_params().is_empty(),
            "the render-visible snapshot must ignore pending state"
        );
        assert!(
            cm.snapshot_surface_descriptions().is_empty(),
            "the IPC-visible snapshot must ignore pending state"
        );
        assert_eq!(
            cm.surface_description_generation(),
            gen0,
            "staging must not invalidate compositor copies"
        );

        assert!(cm.commit_surface_description(&surface));
        assert_eq!(cm.snapshot_surface_params().len(), 1);
        assert_eq!(cm.snapshot_surface_descriptions().len(), 1);
        assert!(cm.surface_description_generation() > gen0);

        // Commit with nothing staged: no change, no invalidation.
        let gen1 = cm.surface_description_generation();
        assert!(!cm.commit_surface_description(&surface));
        assert_eq!(cm.surface_description_generation(), gen1);

        // Staged removal stays invisible until its commit.
        cm.stage_surface_description_removal(&surface);
        assert_eq!(cm.snapshot_surface_params().len(), 1);
        assert!(cm.commit_surface_description(&surface));
        assert!(cm.snapshot_surface_params().is_empty());
        assert!(cm.snapshot_surface_descriptions().is_empty());
    }

    #[test]
    fn an_output_only_announces_a_description_that_actually_moved() {
        use super::output_description_change_is_visible as visible;
        use crate::backend::color_policy::params_from_edid;
        use crate::backend::edid::EdidHdrCapabilities;

        let srgb = srgb_params();
        let pq = params_from_edid(&EdidHdrCapabilities {
            max_luminance_nits: 800.0,
            min_luminance_nits: 0.126,
            max_frame_average_nits: 400.0,
            supports_bt2020: true,
            supports_pq: true,
            supports_hlg: false,
        });

        // Nothing known yet: announce, so the first observation of a change
        // is never swallowed by an empty map.
        assert!(visible(None, &srgb));
        // The reconciliation calls this on every assert and every withdrawal,
        // and the output sync calls it on every EDID re-attach.
        // `image_description_changed` carries no payload, so each one costs
        // the client a `get_image_description` round trip; announcing an
        // unchanged description would put that on every output sync.
        assert!(!visible(Some(&srgb), &srgb));
        assert!(!visible(Some(&pq), &pq));
        // The two transitions that matter: an HDR assert and its withdrawal.
        assert!(visible(Some(&srgb), &pq));
        assert!(visible(Some(&pq), &srgb));
    }

    #[test]
    fn color_manager_destroy_purges_pending_and_current() {
        let cm = ColorManagerState::new();
        let surface = ObjectId::null();
        cm.stage_surface_description(surface.clone(), record(12));
        assert!(cm.commit_surface_description(&surface));
        let gen_before = cm.surface_description_generation();

        // A staged-but-uncommitted update must vanish together with the
        // committed description when the wl_surface dies.
        cm.stage_surface_description(surface.clone(), record(13));
        assert!(cm.destroy_surface_description(&surface));
        assert!(cm.snapshot_surface_params().is_empty());
        assert!(
            cm.surface_description_generation() > gen_before,
            "removing a committed description must invalidate compositor copies"
        );

        // Destroying an idle surface reports no change and leaves no entry.
        assert!(!cm.destroy_surface_description(&surface));
        assert!(!cm.surface_descriptions.lock_safe().contains_key(&surface));
    }

    #[test]
    fn color_manager_idle_latch_entries_are_dropped_at_commit() {
        let cm = ColorManagerState::new();
        let surface = ObjectId::null();
        // set → unset → commit removes the whole entry instead of leaking it.
        cm.stage_surface_description(surface.clone(), record(14));
        cm.stage_surface_description_removal(&surface);
        assert!(!cm.commit_surface_description(&surface));
        assert!(!cm.surface_descriptions.lock_safe().contains_key(&surface));
        // A bare unset on a surface with no description grows no entry.
        cm.stage_surface_description_removal(&surface);
        assert!(!cm.surface_descriptions.lock_safe().contains_key(&surface));
        assert!(!cm.commit_surface_description(&surface));
    }

    /// The pure policy module encodes wp_color_manager_v1 enum values as
    /// numeric constants so backend-neutral code needs no protocol bindings.
    /// This pins them to the generated protocol enums.
    #[test]
    fn policy_constants_match_the_protocol_enums() {
        assert_eq!(color_policy::TF_BT1886, TransferFunction::Bt1886 as u32);
        assert_eq!(color_policy::TF_GAMMA22, TransferFunction::Gamma22 as u32);
        assert_eq!(color_policy::TF_SRGB, TransferFunction::Srgb as u32);
        assert_eq!(
            color_policy::TF_ST2084_PQ,
            TransferFunction::St2084Pq as u32
        );
        assert_eq!(color_policy::TF_HLG, TransferFunction::Hlg as u32);
        assert_eq!(color_policy::PRIMARIES_NAMED_SRGB, Primaries::Srgb as u32);
        assert_eq!(
            color_policy::PRIMARIES_NAMED_BT2020,
            Primaries::Bt2020 as u32
        );
    }

    #[test]
    fn parametric_create_validation_accepts_named_and_valid_explicit_primaries() {
        let named = ParametricParams {
            tf_named: Some(color_policy::TF_SRGB),
            primaries_named: Some(color_policy::PRIMARIES_NAMED_SRGB),
            ..Default::default()
        };
        assert_eq!(validate_parametric_create(&named), Ok(()));

        // BT.2020 red has x + y == 1. It is a valid primary even though the
        // corresponding boundary would be invalid for a white point.
        let bt2020 = complete_explicit_params(color_policy::PRIMARIES_BT2020);
        assert_eq!(validate_parametric_create(&bt2020), Ok(()));
    }

    #[test]
    fn parametric_create_validation_rejects_invalid_or_degenerate_explicit_primaries() {
        let mut negative_y = complete_explicit_params([
            640_000, -1, 300_000, 600_000, 150_000, 60_000, 312_700, 329_000,
        ]);
        // Explicit data remains authoritative even if a valid named fallback
        // was also supplied by the client.
        negative_y.primaries_named = Some(color_policy::PRIMARIES_NAMED_SRGB);

        let white_on_boundary = complete_explicit_params([
            640_000, 330_000, 300_000, 600_000, 150_000, 60_000, 400_000, 600_000,
        ]);
        let collinear = complete_explicit_params([
            640_000, 330_000, 395_000, 195_000, 150_000, 60_000, 395_000, 195_000,
        ]);

        for params in [negative_y, white_on_boundary, collinear] {
            assert_eq!(
                validate_parametric_create(&params),
                Err(ParametricCreateValidationError::InvalidPrimaries)
            );
        }
    }

    #[test]
    fn parametric_create_validation_preserves_incomplete_failure() {
        let incomplete = ParametricParams {
            primaries_named: Some(color_policy::PRIMARIES_NAMED_SRGB),
            ..Default::default()
        };
        assert_eq!(
            validate_parametric_create(&incomplete),
            Err(ParametricCreateValidationError::Incomplete)
        );
    }

    #[test]
    fn output_params_policy_never_leaks_edid_hdr_past_the_advanced_gate() {
        let hdr = EdidHdrCapabilities {
            max_luminance_nits: 1000.0,
            min_luminance_nits: 0.05,
            max_frame_average_nits: 400.0,
            supports_bt2020: true,
            supports_pq: true,
            supports_hlg: false,
        };

        let gated = params_for_output_policy(false, true, Some(&hdr));
        assert_eq!(gated.tf_named, Some(color_policy::TF_SRGB));
        assert_eq!(
            gated.primaries_named,
            Some(color_policy::PRIMARIES_NAMED_SRGB)
        );

        let inactive = params_for_output_policy(true, false, Some(&hdr));
        assert_eq!(inactive.tf_named, Some(color_policy::TF_SRGB));
        assert_eq!(
            inactive.primaries_named,
            Some(color_policy::PRIMARIES_NAMED_SRGB)
        );

        let advanced = params_for_output_policy(true, true, Some(&hdr));
        assert_eq!(advanced.tf_named, Some(color_policy::TF_ST2084_PQ));
        assert_eq!(
            advanced.primaries_named,
            Some(color_policy::PRIMARIES_NAMED_BT2020)
        );
    }
    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn edid_reprobes_cannot_relabel_queued_frames_or_another_output() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::test_output;

        let left = test_output("DP-1");
        let right = test_output("DP-2");
        let queued = EdidHdrCapabilities {
            max_luminance_nits: 1000.0,
            min_luminance_nits: 0.005,
            max_frame_average_nits: 400.0,
            supports_bt2020: true,
            supports_pq: true,
            supports_hlg: true,
        };
        let mut next = queued.clone();
        next.supports_pq = false;
        next.max_luminance_nits = 700.0;
        store_edid_hdr_capabilities(&left, Some(next.clone()));
        assert_eq!(
            params_for_output(&left).tf_named,
            Some(color_policy::TF_SRGB)
        );
        assert!(publish_output_hdr_profile(&right, Some(&next)));
        assert!(publish_output_hdr_profile(&left, Some(&queued)));
        assert_eq!(
            params_for_output(&left).tf_named,
            Some(color_policy::TF_ST2084_PQ)
        );
        assert_eq!(params_for_output(&left).max_lum, Some(1000));
        assert_eq!(
            params_for_output(&right).tf_named,
            Some(color_policy::TF_HLG)
        );
        assert_eq!(params_for_output(&right).max_lum, Some(700));

        store_edid_hdr_capabilities(&left, None);
        assert_eq!(params_for_output(&left).max_lum, Some(1000));
        assert!(publish_output_hdr_profile(&left, Some(&next)));
        assert_eq!(params_for_output(&left).max_lum, Some(700));
        assert!(!publish_output_hdr_profile(&left, Some(&next)));
        assert!(publish_output_hdr_profile(&left, None));
        assert_eq!(
            params_for_output(&left).tf_named,
            Some(color_policy::TF_SRGB)
        );
        assert_eq!(params_for_output(&right).max_lum, Some(700));
    }

    #[cfg(feature = "backend-wayland-udev")]
    #[test]
    fn mastering_only_updates_refresh_feedback_exactly_once() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::test_output;

        let cm = ColorManagerState::new();
        let output = test_output("DP-1");
        let surface = ObjectId::null();
        cm.feedback
            .lock_safe()
            .insert(surface.clone(), FeedbackBucket::default());
        let mut caps = EdidHdrCapabilities {
            max_luminance_nits: 1000.0,
            min_luminance_nits: 0.005,
            max_frame_average_nits: 400.0,
            supports_bt2020: true,
            supports_pq: true,
            supports_hlg: false,
        };
        assert!(publish_output_hdr_profile(&output, Some(&caps)));
        cm.on_surface_enters_output(&surface, &output);
        cm.on_output_description_changed(&output);
        let initial = cm.current_preferred(&surface).unwrap().0;

        caps.max_frame_average_nits = 300.0;
        assert!(publish_output_hdr_profile(&output, Some(&caps)));
        cm.on_output_description_changed(&output);
        let (changed, params) = cm.current_preferred(&surface).unwrap();
        assert_ne!(initial, changed);
        assert_eq!(params.max_fall, Some(300));
        cm.on_output_description_changed(&output);
        assert_eq!(cm.current_preferred(&surface).unwrap().0, changed);

        caps.min_luminance_nits = 0.01;
        assert!(publish_output_hdr_profile(&output, Some(&caps)));
        cm.on_output_description_changed(&output);
        let (updated, params) = cm.current_preferred(&surface).unwrap();
        assert_ne!(updated, changed);
        assert_eq!(params.min_lum, Some(100));
    }

    #[test]
    fn losing_an_hdr_output_restores_the_remaining_sdr_preference_immediately() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::test_output;
        let cm = ColorManagerState::new();
        let left = test_output("SDR");
        let right = test_output("HDR");
        let surface = ObjectId::null();
        cm.on_output_description_changed(&left);
        cm.on_output_description_changed(&right);
        let mut hdr = srgb_params();
        hdr.tf_named = Some(color_policy::TF_ST2084_PQ);
        let previous = cm.next_id();
        cm.feedback.lock_safe().insert(
            surface.clone(),
            FeedbackBucket {
                outputs: HashSet::from([left.name(), right.name()]),
                last_preferred: Some((previous, hdr)),
                ..Default::default()
            },
        );
        cm.on_surface_leaves_output(&surface, &right);
        let (identity, restored) = cm.current_preferred(&surface).unwrap();
        assert_ne!(identity, previous);
        assert!(params_match(&restored, &srgb_params()));
        cm.on_surface_leaves_output(&surface, &right);
        cm.on_surface_leaves_output(&surface, &left);
        assert_eq!(cm.current_preferred(&surface).unwrap().0, identity);
    }

    #[test]
    fn additional_feedback_preserves_current_preferred_description() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        server.state.color_manager = Some(init_color_management(&server.display.handle()));
        let mut client = server.connect();
        let compositor = client.bind("wl_compositor", 6);
        let manager = client.bind("wp_color_manager_v1", 1);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let first = client.new_id();
        client.request(manager, 3, &[first, surface]);
        server.roundtrip();
        client.events();
        let (identity, expected) = {
            let cm = server.state.color_manager.as_ref().unwrap();
            let identity = cm.next_id();
            let mut params = srgb_params();
            params.tf_named = Some(color_policy::TF_ST2084_PQ);
            // Model the output metadata update without requiring an HDR device.
            let mut feedback = cm.feedback.lock_safe();
            let bucket = feedback.values_mut().next().unwrap();
            bucket.outputs.insert("synthetic-HDR".into());
            bucket.last_preferred = Some((identity, params.clone()));
            for resource in &bucket.resources {
                resource.preferred_changed(identity as u32);
            }
            (identity, params)
        };
        server.roundtrip();
        assert!(client.events().iter().any(|event| event.sender == first
            && event.opcode == 0
            && event.args == [identity as u32]));
        let second = client.new_id();
        client.request(manager, 3, &[second, surface]);
        server.roundtrip();
        let events = client.events();
        let cm = server.state.color_manager.as_ref().unwrap();
        let feedback = cm.feedback.lock_safe();
        let bucket = feedback.values().next().unwrap();
        let (actual_id, actual_params) = bucket.last_preferred.as_ref().unwrap();
        assert_eq!(
            *actual_id, identity,
            "subscribing must not replace output state"
        );
        assert!(params_match(actual_params, &expected));
        assert!(bucket.outputs.contains("synthetic-HDR"));
        assert_eq!(bucket.resources.len(), 2);
        assert!(events.iter().any(|event| event.sender == second
            && event.opcode == 0
            && event.args == [identity as u32]));
        assert!(!events.iter().any(|event| event.sender == first));
    }

    #[test]
    fn destroyed_feedback_is_not_retained_on_a_live_surface() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        server.state.color_manager = Some(init_color_management(&server.display.handle()));
        let mut client = server.connect();
        let compositor = client.bind("wl_compositor", 6);
        let manager = client.bind("wp_color_manager_v1", 1);
        let surface = client.new_id();
        client.request(compositor, 0, &[surface]);
        let kept = client.new_id();
        client.request(manager, 3, &[kept, surface]);
        server.roundtrip();
        client.events();
        for _ in 0..32 {
            let feedback = client.new_id();
            client.request(manager, 3, &[feedback, surface]);
            client.request(feedback, 0, &[]);
            server.roundtrip();
            client.events();
            let cm = server.state.color_manager.as_ref().unwrap();
            assert_eq!(
                cm.feedback
                    .lock_safe()
                    .values()
                    .map(|b| b.resources.len())
                    .sum::<usize>(),
                1,
                "only the one live feedback subscription may remain"
            );
        }
        client.request(kept, 0, &[]);
        server.roundtrip();
        assert!(
            server
                .state
                .color_manager
                .as_ref()
                .unwrap()
                .feedback
                .lock_safe()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod presented_output_policy_tests {
    use super::*;
    use crate::backend::color_policy;
    #[test]
    fn public_output_description_waits_for_confirmed_enable_and_disable() {
        let hdr = EdidHdrCapabilities {
            max_luminance_nits: 1000.0,
            min_luminance_nits: 0.05,
            max_frame_average_nits: 400.0,
            supports_bt2020: true,
            supports_pq: true,
            supports_hlg: false,
        };
        // Enable requested but no accepted HDR framebuffer yet.
        assert_eq!(
            params_for_presented_output_policy(true, false, Some(&hdr)).tf_named,
            Some(color_policy::TF_SRGB)
        );
        assert_eq!(
            params_for_presented_output_policy(true, true, Some(&hdr)).tf_named,
            Some(color_policy::TF_ST2084_PQ)
        );
        // Disabling policy does not reinterpret the currently scanned frame.
        assert_eq!(
            params_for_presented_output_policy(false, true, Some(&hdr)).tf_named,
            Some(color_policy::TF_ST2084_PQ)
        );
        // Its matching withdrawal frame (or nested output with no KMS active
        // observation) remains conservative SDR under the disabled gate.
        assert_eq!(
            params_for_presented_output_policy(false, false, Some(&hdr)).tf_named,
            Some(color_policy::TF_SRGB)
        );
    }
}
