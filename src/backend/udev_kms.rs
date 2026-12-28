use super::fbo_presentation::OutputRoute;
use crate::backend::wayland_udev::output_management::{
    desktop_pixel_size, wl_transform_to_smithay,
};
use crate::backend::wayland_udev::remote_desktop::cursor as desktop_cursor;
use crate::backend::wayland_udev::{capture_popup_snapshot, xwayland_feedback::XWaylandFeedback};

#[path = "kms_cards.rs"]
mod kms_cards;
use kms_cards::{Card, Cards};
#[path = "kms_fence.rs"]
mod kms_fence;
#[path = "kms_flip.rs"]
mod kms_flip;
#[path = "kms_layout.rs"]
mod kms_layout;
#[path = "kms_pacing.rs"]
mod kms_pacing;
pub(super) use kms_pacing::{AnimationClock, Pacing};
#[path = "kms_scanout.rs"]
mod kms_scanout;
use kms_scanout::{PrimeSync, ScanoutAllocator, ScanoutExporter};
#[path = "kms_vrr.rs"]
mod kms_vrr;
use kms_vrr::{VrrApplyRecord, VrrCapability, VrrProbe};
#[path = "presentation_batch.rs"]
mod presentation_batch;
use kms_flip::FlipTracker;
use presentation_batch::{Completion, PresentationBatch, Submission};

#[path = "udev_screenshot_route.rs"]
mod screenshot_route;

use crate::sync_ext::MutexExt;
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use smithay::backend::allocator::Format as DmabufFormat;
use smithay::backend::allocator::Fourcc;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::drm::compositor::{FrameFlags, PrimaryPlaneElement};
use smithay::backend::drm::exporter::gbm::NodeFilter;
use smithay::backend::drm::output::{DrmOutput, DrmOutputManager, DrmOutputRenderElements};
use smithay::backend::drm::{DrmDevice, DrmDeviceFd, DrmEvent, DrmEventMetadata, DrmNode, FrameSubmission};
use smithay::backend::egl::context::ContextPriority;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::element::{
    AsRenderElements, Element, Id, Kind, RenderElement, RenderElementPresentationState,
    RenderElementStates, UnderlyingStorage,
};
use smithay::backend::renderer::gles::GlesRenderbuffer;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::utils::{
    CommitCounter, DamageSet, OpaqueRegions, RendererSurfaceStateUserData, import_surface_tree,
};
use smithay::backend::renderer::{Bind, ExportMem, Offscreen, Renderer};
use smithay::backend::session::Session;
use smithay::backend::session::libseat::LibSeatSession;
use smithay::desktop::layer_map_for_output;
use smithay::desktop::space::SurfaceTree;
use smithay::desktop::utils::send_frames_surface_tree_with_limit;
use smithay::output::{Mode as WlMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::channel::Sender;
use smithay::reexports::calloop::{LoopHandle, RegistrationToken};
use smithay::reexports::drm::control::{Device as ControlDevice, ModeTypeFlags, connector, crtc};
use smithay::reexports::rustix::fs::OFlags;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind as PresentationKind;
use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason as ImageCaptureFailureReason;
use smithay::reexports::wayland_server;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Buffer as BufferCoord, Clock, Monotonic, Size};
use smithay::utils::{DeviceFd, Physical, Point, Rectangle, Scale, Transform};
use smithay::utils::user_data::UserDataMap;
use smithay::wayland::compositor::{
    TraversalAction, get_children, with_states, with_surface_tree_downward,
};
use smithay::wayland::dmabuf::get_dmabuf;
use smithay::wayland::presentation::{PresentationFeedbackCachedState, PresentationFeedbackCallback, Refresh};
use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;
use smithay::wayland::shell::xdg::SurfaceCachedState;

use crate::backend::api::CompositorRect;
use crate::backend::common_define::{StdCursorKind, WindowId};
use crate::backend::edid::EdidHdrCapabilities;
use crate::backend::error::{BackendErrorContext, ErrorBoundary};

use crate::backend::wayland::cursor::{CursorBitmaps, FrameCursor};
use crate::backend::wayland::shape::{Mask, Shaped};

smithay::backend::renderer::element::render_elements! {
    pub(crate) KmsRenderElement<=GlesRenderer>;
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    PhysicalSurface=PhysicalRenderElement<WaylandSurfaceRenderElement<GlesRenderer>>,
    Shaped=Shaped<WaylandSurfaceRenderElement<GlesRenderer>>,
    Solid=SolidColorRenderElement,
    Memory=MemoryRenderBufferRenderElement<GlesRenderer>,
    PhysicalMemory=PhysicalRenderElement<MemoryRenderBufferRenderElement<GlesRenderer>>,
    Texture=PhysicalRenderElement<TextureRenderElement<GlesTexture>>,
}

impl KmsRenderElement {
    /// Use one representation for desktop draws, offscreen window textures
    /// and both single-window capture paths. Unmasked trees keep Smithay's
    /// regular element identity and hardware-plane eligibility.
    pub(super) fn window_tree(
        renderer: &mut GlesRenderer,
        root: &WlSurface,
        mask: Option<&Mask>,
        origin: Point<i32, Physical>,
        scale: Scale<f64>,
        kind: Kind,
        physical: bool,
    ) -> Vec<Self> {
        if mask.is_none() && !physical {
            return render_elements_from_surface_tree(renderer, root, origin, scale, 1.0, kind);
        }
        let elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
            render_elements_from_surface_tree(renderer, root, origin, scale, 1.0, kind);
        elements
            .into_iter()
            .map(|element| match mask {
                Some(mask) => Self::Shaped(Shaped::new(element, mask, root, origin, scale)),
                None => Self::PhysicalSurface(PhysicalRenderElement(element)),
            })
            .collect()
    }
}

/// The WM has already positioned and sized this element in scanout pixels.
/// Keep its physical footprint when Smithay tracks client elements at a
/// different logical scale on the same output.
pub(crate) struct PhysicalRenderElement<E>(E);

impl<E: Element> Element for PhysicalRenderElement<E> {
    fn id(&self) -> &Id {
        self.0.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.0.current_commit()
    }

    fn location(&self, _scale: Scale<f64>) -> Point<i32, Physical> {
        self.0.location(Scale::from(1.0))
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        self.0.src()
    }

    fn transform(&self) -> Transform {
        self.0.transform()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.0.geometry(Scale::from(1.0))
    }

    fn damage_since(
        &self,
        _scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.0.damage_since(Scale::from(1.0), commit)
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.0.opaque_regions(Scale::from(1.0))
    }

    fn alpha(&self) -> f32 {
        self.0.alpha()
    }

    fn kind(&self) -> Kind {
        self.0.kind()
    }

    fn is_framebuffer_effect(&self) -> bool {
        self.0.is_framebuffer_effect()
    }
}

impl<R: Renderer, E: RenderElement<R>> RenderElement<R> for PhysicalRenderElement<E> {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        self.0.draw(frame, src, dst, damage, opaque_regions, cache)
    }

    fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        self.0.underlying_storage(renderer)
    }

    fn capture_framebuffer(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), R::Error> {
        self.0.capture_framebuffer(frame, src, dst, cache)
    }
}

pub(super) type KmsHandle = Rc<RefCell<KmsState>>;

/// `[wayland-udev/renderer] operation` context for frame-production and
/// capture log lines. These errors never cross an API boundary (the render
/// loop degrades and retries instead of propagating), so the roadmap's
/// backend-tagged context appears in the log record itself.
fn renderer_ctx(operation: &'static str) -> BackendErrorContext {
    BackendErrorContext::new("wayland-udev", ErrorBoundary::Renderer, operation)
}

/// `[wayland-udev/device] operation` context for DRM/KMS device operations.
fn device_ctx(operation: &'static str) -> BackendErrorContext {
    BackendErrorContext::new("wayland-udev", ErrorBoundary::Device, operation)
}

const fn compositor_output_texture_identity_matches(
    texture: u32,
    generation: u64,
    candidate_texture: u32,
    candidate_generation: u64,
) -> bool {
    texture == candidate_texture && generation == candidate_generation
}

/// Smithay treats a static texture with a new element id as fully damaged.
/// Cursor motion and undamaged callbacks can reuse the last desktop id.
/// A regular redraw can change pixels even if GL reuses the allocation.
#[derive(Default)]
struct DesktopDamage {
    last: Option<(u32, u64, Id)>,
    had_cursor: bool,
}

#[derive(Default)]
struct RemoteSlice {
    key: Option<u64>,
    revision: u64,
}

impl RemoteSlice {
    fn observe(&mut self, key: Option<u64>) {
        if key != self.key {
            self.revision = self.revision.wrapping_add(1);
        }
        self.key = key;
    }
}

impl DesktopDamage {
    fn invalidate(&mut self) {
        self.last = None;
    }

    /// Crossing a seam dirties both the new host and the one which must
    /// erase its old image. Other heads can skip assembly altogether.
    fn cursor_damage(&self, visible: bool) -> bool {
        self.last.is_none() || self.had_cursor || visible
    }

    fn matches(&self, texture: u32, generation: u64) -> bool {
        self.last.as_ref().is_some_and(|(name, epoch, _)| {
            compositor_output_texture_identity_matches(texture, generation, *name, *epoch)
        })
    }

    fn for_frame(
        &mut self,
        texture: u32,
        generation: u64,
        reuse_unchanged: bool,
        cursor_visible: bool,
    ) -> (Id, bool) {
        self.had_cursor = cursor_visible;
        if reuse_unchanged
            && self.matches(texture, generation)
            && let Some((_, _, id)) = &self.last
        {
            return (id.clone(), true);
        }
        let id = Id::new();
        self.last = Some((texture, generation, id.clone()));
        (id, false)
    }
}

struct PrimeWait {
    producer: kms_fence::Producer,
    packet: FramePacket,
    lock: (bool, u64, bool),
    vrr: VrrApplyRecord,
    rect: ((i32, i32), (i32, i32)),
}

type FeedbackRect = (i32, i32, u32, u32);

/// Everything sampled while assembling one output. Only a successful
/// queue can acknowledge these recipients or start the page-flip clock.
struct FramePacket {
    data: QueuedFrameData,
    properties: Vec<smithay::backend::drm::FrameProperty>,
    request: Result<(), PresentationBlocker>,
    hinted_surface: Option<Id>,
    output_rect: Rectangle<i32, smithay::utils::Logical>,
    ime_regions: Vec<crate::backend::wayland::ime::ImePointerRegion>,
    x11_frames: Vec<crate::backend::x11_frame_sync::Frame>,
    primary_repaint: bool,
    direct_feedback_count: usize,
    compositor_feedback_debug: Option<(usize, FeedbackRect, FeedbackRect, usize)>,
}

struct KmsOutputState {
    card: u64,
    cross_device: bool,
    identity: crate::backend::api::OutputIdentity,
    crtc: crtc::Handle,
    connector: connector::Handle,
    mode_size: (i32, i32),
    origin: (i32, i32),
    /// Set when a failed `use_mode` could not restore the previously active
    /// DRM mode. wl_output still advertises the old mode in that case, so the
    /// transaction rollback must not mistake the userspace cache for proof
    /// that hardware was restored.
    drm_mode_uncertain: bool,

    output: Output,
    /// Held only for its `Drop`: withdrawing this output's `wl_output`
    /// global together with the output state that advertises it.
    _wl_output_global: OutputGlobal<crate::backend::wayland::state::JwmWaylandState>,
    drm_output: DrmOutput<ScanoutAllocator, ScanoutExporter, QueuedFrameData, DrmDeviceFd>,

    frame_pending: bool,
    // Smithay retains next_frame. This has no KMS event or flip timestamp yet.
    prime_wait: Option<Box<PrimeWait>>,
    redraw: kms_pacing::Redraw,
    /// Smithay keeps a damage history per CRTC, including when a slower
    /// output defers a desktop draw or replays only the cursor.
    desktop_damage: DesktopDamage,
    // Independent of Smithay's scanout history. Multiple desktop draws
    // may pass before a slow output gets its next turn to present.
    remote_slice: RemoteSlice,
    /// Keep a skipped output's decision without allocating a row per frame.
    scanout: Option<(bool, &'static str)>,
    confirmed_scanout: kms_flip::Scanout,
    /// Smithay also advances current_frame when retiring a canceled flip.
    /// Only a synchronous commit or this head's matching event is evidence.
    storage_confirmed: bool,
    scanout_sync: Option<&'static str>,
    decision: kms_flip::Decision,
    frame_pending_boundary: Option<FrameQueueBoundary>,
    presentation_output_generation: u64,
    presentation_submission: Option<Submission>,
    flips: FlipTracker,
    presentation_uncertain: bool,
    /// A watchdog/DPMS cancellation can race a late page-flip event. The first
    /// subsequent event re-establishes ordering but is not trusted as a color
    /// delivery observation.
    color_delivery_observation_uncertain: bool,
    /// Keep forcing a damaged replacement buffer until a post-cancellation or
    /// post-reactivation frame reaches a trustworthy vblank. This prevents a
    /// static, no-damage desktop from leaving diagnostics unknown forever.
    color_delivery_retry_required: bool,
    /// Color-domain plan paired with the queued framebuffer plus the most
    /// recent plan confirmed by a page-flip/vblank.
    color_delivery: OutputColorDeliveryTracker,
    /// When `frame_pending` was last set. If a queued page flip never produces a
    /// vblank (driver hiccup, dropped flip), `frame_pending` would otherwise stay
    /// true forever and the output stops rendering. The watchdog in `render` uses
    /// this to force-clear a stale pending flag after several refresh intervals.
    frame_pending_since: Option<std::time::Instant>,
    /// `session_lock_epoch` of the queued frame when it was rendered while
    /// the session was locked: the black shield covers everything but the
    /// lock surface and the cursor. Its page flip is what lets the pending
    /// ext-session-lock request be confirmed.
    frame_pending_lock_epoch: Option<u64>,

    send_frame_callbacks: bool,
    frame_callback_roots: Vec<WlSurface>,
    frame_callback_cutoff: FrameCallbackCutoff,
    frame_callback_throttle: Option<std::time::Duration>,
    frame_callback_visible: HashSet<wayland_server::Weak<WlSurface>>,

    surfaces_on_output: HashSet<wayland_server::Weak<WlSurface>>,

    last_vblank: Option<std::time::Duration>,
    last_vblank_received_at: Option<std::time::Instant>,
    refresh_interval: std::time::Duration,

    /// Cached `output.name()` — smithay's accessor allocates a fresh `String`
    /// per call, and the per-frame color-pipeline refresh would otherwise pay
    /// that allocation for every output every frame to compare against
    /// `soft_disabled_outputs`.
    output_name: String,

    /// Per-CRTC color pipeline state. Caps are probed once at output init.
    /// `installed_gamma_lut` is the desired `Some((blob_id, tf))` for the
    /// next framebuffer. It is planner state, not a public active claim.
    /// `applied_color_generation` advances only on matching presentation.
    color_pipeline_caps: Option<crate::backend::api::KmsColorPipelineCaps>,
    installed_gamma_lut: Option<(
        u64,
        crate::backend::wayland_udev::color_pipeline::TransferKind,
    )>,
    /// Tracked CTM blob id. The installed payload is always
    /// `rgb_to_rgb_matrix(SRGB_D65, output_primaries)` (or identity when the
    /// monitor is sRGB-primaries). EDID is attached after KMS construction, so
    /// `refresh_output_color_targets` replaces this target and drops any stale
    /// blob whenever the advertised output description changes.
    installed_ctm: Option<u64>,
    /// Raw property handles of the scanout color chain (CRTC
    /// DEGAMMA_LUT/CTM/GAMMA_LUT, connector Colorspace incl. its BT2020_RGB
    /// enum value and HDR_OUTPUT_METADATA), probed once at output init. The
    /// controlled atomic commit path programs these handles directly instead
    /// of re-scanning every object's property list per transition.
    color_property_handles: ScanoutColorPropertyHandles,
    /// Format of the DRM swapchain the composited framebuffer is allocated
    /// from. HDR chain validation requires the scanned-out framebuffer to be
    /// 10-bit or deeper.
    swapchain_fourcc: Fourcc,
    /// Formats accepted by the primary plane (raw fourccs), probed once at
    /// output init for the HDR scanout chain validation.
    primary_plane_formats: Vec<u32>,
    /// Per-output target transfer function, refreshed after EDID attachment.
    output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind,
    /// Per-output sRGB→output-primaries 3x3 matrix, cached from the current
    /// output description. Installed by `apply_scanout_color_goals` together
    /// with the output OETF LUT in one atomic request when hardware owns
    /// delivery; otherwise the same matrix is consumed by that output's
    /// software region pass.
    output_ctm: [f32; 9],
    /// A live zwlr-gamma-control client owns the legacy CRTC ramp. While set,
    /// compositor OETF offload stays disabled and software output delivery
    /// feeds encoded pixels through the user ramp instead of competing for the
    /// same GAMMA_LUT state.
    legacy_gamma_override: bool,
    /// The non-identity ramp the gamma-control client last asked for. Kept so
    /// a `KmsState` rebuild can put it back on the fresh CRTC (the rebuild
    /// resets GAMMA_LUT, and the client has no reason to send it again), and
    /// so a takeover whose CRTC-stage teardown failed can still land it.
    client_gamma: Option<ClientGammaRamp>,
    /// `client_gamma` has not reached the CRTC yet: the takeover's CTM+LUT
    /// teardown failed. The override keeps the next frame's decision planning
    /// CLEAR for this output, and the ramp is written once that clear lands.
    client_gamma_pending: bool,
    /// `true` while DPMS is off; the LUT install path skips this output.
    dpms_off: bool,
    supports_dpms: bool,
    /// Desired HDR metadata blob for the next frame. Replaced handles remain
    /// owned in retired_color_blobs until the current generation presents.
    /// The public `output_hdr_metadata_active` and advertised image
    /// description continue to describe only a confirmed framebuffer.
    installed_hdr_metadata_blob: Option<(u64, HdrOutputProfile)>,
    // The installed_* handles above are desired state. Each framebuffer owns
    // an immutable property snapshot; only a matching vblank publishes it.
    desired_color_generation: u64,
    applied_color_generation: u64,
    retired_color_blobs: Vec<u64>,

    /// The driver rejected the last connector signalling assert. The
    /// hardware is unchanged and the frame is correct, so this blocks
    /// nothing; it is reported as a permanent refusal so the request is
    /// dropped instead of retried every other frame, and cleared by the next
    /// explicit enable — the one way to ask for a retry.
    ///
    /// Only a commit the driver actually answered arms it (see
    /// [`hdr_commit_failure_response`]): a commit that never reached a
    /// verdict — `EACCES` because DRM master is elsewhere around a VT
    /// switch, `EBUSY`, a device on its way out — says nothing about the
    /// request, and latching one dropped the user's HDR on the next frame
    /// with no way back but an explicit re-enable.
    hdr_connector_commit_rejected: bool,
    scanout_color_commit_rejected: bool,
    /// Recheck on connector discovery, including retained heads on VT return.
    /// Smithay probes the device and allocates, so never do it per frame.
    vrr_capability: VrrCapability,
    /// Cached for readback only after a real, matching page flip.
    vrr_property: Option<smithay::reexports::drm::control::property::Handle>,
    vrr: VrrApplyRecord,
    /// The per-connector `set_vrr` policy. None follows fullscreen content.
    vrr_override: Option<bool>,
    /// The user asked for HDR signalling on this output and has not asked for
    /// it back.
    ///
    /// This is intent, not state: `output_hdr_metadata_active` is a
    /// post-commit fact, so without a latch the first toast that demotes the
    /// frame would drop HDR permanently. Every frame reconciles the two —
    /// assert while the evidence allows it, withdraw the moment it does not,
    /// re-assert when it comes back — which is what makes a conditional
    /// enable a control loop rather than a one-shot.
    hdr_requested: bool,
    /// The last completed delivery decision put this output on the software
    /// per-output region route, and whether the CRTC pair was active. Read by
    /// the next frame's HDR reconciliation, which runs before this frame's
    /// route is known.
    last_software_region_planned: bool,
    /// Sole scene root whose declared PQ content bound was used by this
    /// output's software region. Recheck its live attachment at submission.
    pq_primary: Option<WindowId>,
    last_hardware_pair_active: bool,
    /// The first SDR frame on a newly available software route must wake
    /// the compositor once, even if no client produces further damage.
    recheck_hdr_after_flip: bool,
}

fn classify_vrr_probe(
    result: Option<smithay::backend::drm::VrrSupport>,
    atomic: bool,
    has_property: bool,
) -> VrrProbe {
    use smithay::backend::drm::VrrSupport;
    match result {
        Some(VrrSupport::Supported) if atomic && has_property => VrrProbe::Switchable,
        Some(VrrSupport::NotSupported) if atomic => VrrProbe::FixedRate,
        _ => VrrProbe::Unknown,
    }
}

impl KmsOutputState {
    /// Extent of this head in the upright, physical desktop. Keep mode_size
    /// in the connector's native orientation for DRM and buffer validation.
    fn desktop_size(&self) -> (i32, i32) {
        desktop_pixel_size(self.mode_size, self.output.current_transform())
    }

    fn defer_output_retry(&mut self, lock_epoch: Option<u64>, storage_refused: bool) {
        // An import, draw, fence or local queue failure says nothing about
        // sibling CRTCs. Invalidate only the affected head's buffer history.
        self.drm_output.reset_buffers();
        self.desktop_damage.invalidate();
        if self
            .redraw
            .retry
            .failed(std::time::Instant::now(), lock_epoch, storage_refused)
            && self.cross_device
            && !self.drm_mode_uncertain
            && !self.frame_pending
            && !self.dpms_off
        {
            match self.drm_output.try_fallback_swapchain() {
                Ok(true) => {
                    self.storage_confirmed = false;
                    log::warn!(
                        "[kms] {}: repeated PRIME commit refusal, retrying with a scanout-local copy",
                        self.output_name
                    );
                }
                Ok(false) => {}
                Err(error) => log::warn!(
                    "[kms] {}: no usable fallback after repeated commit refusal: {error:?}",
                    self.output_name
                ),
            }
        }
    }

    /// The existing swapchain remains usable if both probes fail. Retrying
    /// from the preferred exporter lets one recovered output leave CPU copy
    /// without disturbing the other CRTCs or changing their color depth.
    fn reprobe_secondary_storage(&mut self) {
        if !self.cross_device
            || self.dpms_off
            || self.drm_mode_uncertain
            || self.frame_pending
            || self.prime_wait.is_some()
        {
            return;
        }
        match self.drm_output.retest_swapchain() {
            Ok(()) => {
                self.storage_confirmed = false;
                self.desktop_damage.invalidate();
            }
            Err(error) => log::warn!(
                "[kms] {}: could not re-test secondary storage, retaining previous configuration: {error:?}",
                self.output_name
            ),
        }
    }

    fn committed_storage(&self) -> Option<kms_scanout::Storage> {
        if !self.storage_confirmed
            || self.dpms_off
            || self.drm_mode_uncertain
            || self.presentation_uncertain
        {
            return None;
        }
        self.drm_output
            .with_compositor(|c| c.current_swapchain_framebuffer().map(|fb| fb.storage()))
    }

    /// Changing Adaptive Sync in the panel's OSD can leave its identity,
    /// modes, connector and CRTC unchanged. A fresh connector probe must
    /// update policy without inventing a new observed VRR_ENABLED value.
    fn reprobe_vrr(&mut self, device: &DrmDevice) -> bool {
        let (support, cached) = self
            .drm_output
            .with_compositor(|c| (c.vrr_supported(self.connector).ok(), c.vrr_enabled()));
        if self.vrr_property.is_none()
            && support == Some(smithay::backend::drm::VrrSupport::Supported)
        {
            // Retry an incomplete initial property scan on the owning card.
            self.vrr_property = device.get_properties(self.crtc).ok().and_then(|props| {
                props.into_iter().find_map(|(id, _)| {
                    device
                        .get_property(id)
                        .ok()
                        .and_then(|info| (info.name().to_bytes() == b"VRR_ENABLED").then_some(id))
                })
            });
        }
        let probe = classify_vrr_probe(support, device.is_atomic(), self.vrr_property.is_some());
        if !self.vrr_capability.reprobe(probe, cached) {
            return false;
        }
        self.vrr.new_mode();
        crate::backend::wayland_udev::output_management::update_fixed_rate_probe(
            &self.output,
            self.vrr_capability.fixed_rate(),
        );
        true
    }

    /// A full request can fail even after a successful isolated test.
    /// Report whether the refusal warrants a VRR rollback. Even if staging
    /// the rollback fails, this refusal alone cannot implicate PRIME or HDR.
    fn rollback_rejected_vrr(&mut self, definitive: bool) -> bool {
        let Some(previous) = self.vrr.queue_rejected(definitive) else {
            // A failed rollback test leaves the same refused bit in the
            // next queue. It still cannot establish a storage/color fault.
            return definitive && self.vrr.pending_rollback().is_some();
        };
        self.stage_vrr_rollback(previous);
        true
    }

    fn stage_vrr_rollback(&mut self, previous: bool) {
        let result = self.drm_output.with_compositor(|c| c.use_vrr(previous));
        self.vrr.rollback_staged(previous, result.is_ok());
        match result {
            Ok(()) => {
                log::warn!(
                    "[kms] rejected VRR change on {}, restored {previous}",
                    self.output_name
                );
            }
            Err(error) => {
                log::warn!(
                    "[kms] VRR rollback failed on {}: {error:?}",
                    self.output_name
                );
            }
        }
    }

    fn vrr_committed(&mut self, reprogrammed: bool) {
        if self.vrr_property.is_some() {
            self.vrr.committed(reprogrammed, || {
                self.drm_output.with_compositor(|c| c.vrr_enabled())
            });
        }
    }

    fn staged_hdr_caps(&self) -> Option<&EdidHdrCapabilities> {
        self.installed_hdr_metadata_blob
            .as_ref()
            .map(|(_, profile)| &profile.caps)
    }

    /// Use this CRTC's tested framebuffer for both the policy and the final
    /// check before staging a blob. Its opaque format can differ from the
    /// allocator's format, and another CRTC can use a different import path.
    fn hdr_chain_gap(&self) -> Option<HdrScanoutChainGap> {
        let storage = self.hdr_storage_proof();
        hdr_scanout_chain_gap(
            hdr_storage(self.cross_device, self.swapchain_fourcc, storage) == HdrStorage::Verified,
            storage.map_or(self.swapchain_fourcc, |fb| fb.format.code),
            &self.primary_plane_formats,
            &self.color_property_handles,
        )
    }

    /// An SDR client cannot establish HDR support. Once HDR has actually
    /// presented, a confirmed XR30 client can maintain the existing signal
    /// while the swapchain is off the primary plane.
    fn hdr_storage_proof(&self) -> Option<kms_scanout::Storage> {
        self.committed_storage().or_else(|| {
            if !self.cross_device
                || !self.storage_confirmed
                || self.dpms_off
                || self.drm_mode_uncertain
                || self.presentation_uncertain
                || self.confirmed_scanout.window().is_none()
                || self.installed_hdr_metadata_blob.is_none()
                || !self
                    .color_delivery
                    .last_success
                    .as_ref()
                    .is_some_and(|last| {
                        let p = &last.presentation;
                        p.route == "direct_scanout"
                            && p.hdr_metadata_active
                            && p.target_transfer_function == "st2084_pq"
                            && p.target_primaries == "bt2020"
                    })
            {
                return None;
            }
            self.drm_output.with_compositor(|c| {
                c.current_client_framebuffer()
                    .map(|fb| fb.storage())
                    .filter(|fb| fb.format.code == Fourcc::Xrgb2101010)
            })
        })
    }

    /// Only a previously accepted request can wait for a first SDR flip.
    fn awaiting_hdr_storage(&self) -> bool {
        self.hdr_requested
            && self.cross_device
            && hdr_storage(true, self.swapchain_fourcc, self.hdr_storage_proof())
                == HdrStorage::AwaitingFrame
    }

    fn stable_color(&self) -> bool {
        !self.drm_mode_uncertain
            && !self.presentation_uncertain
            && !self.color_delivery_observation_uncertain
            && !self.color_delivery_retry_required
            && !self.last_hardware_pair_active
            && self.desired_color_generation == self.applied_color_generation
            && self.frame_pending_lock_epoch.is_none()
    }

    /// Scheduling shortcuts must not cross a mode, color or lock boundary.
    fn stable_sdr(&self) -> bool {
        self.stable_color()
            && !self.vrr.needs_frame()
            && !self.hdr_requested
            && self.installed_hdr_metadata_blob.is_none()
    }

    fn matching_pq_source(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        win: WindowId,
    ) -> Option<(crate::backend::color_policy::ParametricParams, f32)> {
        use crate::backend::wayland_udev::color_management::{
            params_for_output, params_for_output_target,
        };

        if !self.cross_device
            || !self.hdr_requested
            || !self.stable_color()
            || self.recheck_hdr_after_flip
            || self.hdr_connector_commit_rejected
            || self.scanout_color_commit_rejected
            || self.installed_gamma_lut.is_some()
            || self.installed_ctm.is_some()
            || self.legacy_gamma_override
            || self.client_gamma_pending
            || !self.last_software_region_planned
            || !state.toplevels.contains_key(&win)
            || state.window_is_fullscreen.get(&win) != Some(&true)
            || !self.staged_hdr_caps()?.supports_bt2020
            || self.hdr_chain_gap().is_some()
        {
            return None;
        }
        let surface = state.surface_for_window(win)?;
        let source = state
            .color_manager
            .as_ref()?
            .committed_surface_params(&surface.id())?;
        let target = params_for_output_target(self.staged_hdr_caps());
        if target != params_for_output(&self.output)
            || output_color_target(&target) != (self.output_tf, self.output_ctm)
        {
            return None;
        }
        let peak = kms_scanout::matching_pq_peak(&source, &target)?;
        Some((source, peak))
    }

    fn vrr_ready_for_primary(&self, configured: bool) -> bool {
        if self.vrr.requires_sync_submission() {
            return false;
        }
        if self.vrr_property.is_none() {
            return self.vrr_capability.fixed_rate();
        }
        let expected = self.vrr_override.unwrap_or(configured);
        self.vrr
            .confirmed_override(Some(expected), self.vrr_capability.supported(), true)
            .is_some()
    }

    /// Re-derive the frame-callback throttle and the refresh interval after
    /// the CRTC switched to `mode`.
    fn adopt_mode_timing(&mut self, mode: WlMode) {
        self.discard_prime_wait();
        // use_mode changed the pending DRM mode. The old wl_output mode
        // remains published until configure_output changes it below.
        let recheck_direct = self.cross_device
            && !self.dpms_off
            && !self.frame_pending
            && self.stable_sdr()
            && refresh_only_change(self.output.current_mode(), mode);
        self.drm_mode_uncertain = false;
        let (throttle, refresh_interval) = refresh_timing_for_mode(mode);
        self.frame_callback_throttle = throttle;
        self.refresh_interval = refresh_interval;
        if let Some(boundary) = &mut self.frame_pending_boundary {
            boundary.refresh = Refresh::Unknown;
        }
        // use_mode can leave the old framebuffer and a flip for the
        // previous mode alive. Neither proves import at the new size.
        self.storage_confirmed = false;
        self.color_delivery_observation_uncertain |= self.frame_pending;
        self.flips.modeset();
        self.vrr.new_mode();
        self.redraw.deferred = false;
        self.redraw.retry = Default::default();
        self.desktop_damage.invalidate();
        self.scanout = None;
        self.confirmed_scanout.modeset(recheck_direct);
        self.decision = Default::default();
    }

    fn cancel_pending_frame(&mut self, watchdog: bool) {
        self.flips.cancel(watchdog);
        // Take and drop the exact callbacks from the canceled frame.
        // Hold both plane buffers until a replacement or reset. Either
        // client may still be scanned out when its flip event was lost.
        let timed_out_window = self
            .drm_output
            .with_compositor(|c| c.cancel_for_reset())
            .filter(|frame| {
                watchdog
                    && self.cross_device
                    && self.stable_sdr()
                    && frame.presentation.as_ref().is_some_and(|batch| {
                        Some(batch.submission()) == self.presentation_submission
                            && batch.submission().output_generation
                                == self.presentation_output_generation
                    })
            })
            .and_then(|frame| frame.scanout_window);
        self.color_delivery_observation_uncertain = true;
        self.presentation_uncertain = true;
        self.confirmed_scanout
            .invalidate_for_recovery(timed_out_window);
        self.invalidate_unobserved_frame();
    }

    /// Some drivers deliver the last pre-enable vblank during a modeset.
    /// A completed blocking atomic ioctl already supplies the ordering
    /// barrier. Discard its feedback and repaint the current scene without
    /// a second, black reset commit. No timestamp or lock is acknowledged.
    fn retire_blocking_frame(&mut self, lock_epoch: Option<u64>) -> bool {
        let Some(submission) = self.presentation_submission else {
            return false;
        };
        if !self.frame_pending
            || self.frame_pending_boundary.is_none()
            || self.dpms_off
            || self.drm_mode_uncertain
            || self.presentation_uncertain
            || self.color_delivery_observation_uncertain
            || submission.output_generation != self.presentation_output_generation
            || self.frame_pending_lock_epoch != lock_epoch
        {
            return false;
        }

        let output = &self.drm_output;
        if !self.flips.retire_blocking(submission, || {
            output
                .with_compositor(|compositor| {
                    compositor.retire_blocking_frame(|frame| {
                        frame
                            .presentation
                            .as_ref()
                            .is_some_and(|batch| batch.submission() == submission)
                    })
                })
                .is_some()
        }) {
            return false;
        }
        self.confirmed_scanout.retire_blocking();
        self.invalidate_unobserved_frame();
        // Static and direct-primary scenes also need a real replacement.
        self.drm_output.prepare_color_transition();
        true
    }

    fn invalidate_unobserved_frame(&mut self) {
        self.redraw.deferred = false;
        self.desktop_damage.invalidate();
        self.scanout = None;
        self.decision = Default::default();
        self.storage_confirmed = false;
        self.frame_pending = false;
        self.frame_pending_since = None;
        self.frame_pending_boundary = None;
        self.presentation_submission = None;
        self.clear_frame_callbacks();
        self.frame_pending_lock_epoch = None;
        self.color_delivery_retry_required = true;
        self.color_delivery.invalidate();
    }

    fn discard_prime_wait(&mut self) {
        if self.prime_wait.take().is_some() {
            self.drm_output
                .with_compositor(|c| c.discard_prepared_frame());
            self.drm_output.reset_buffers();
            self.desktop_damage.invalidate();
            self.clear_frame_callbacks();
        }
    }

    fn clear_frame_callbacks(&mut self) {
        self.send_frame_callbacks = false;
        self.frame_callback_roots.clear();
        self.frame_callback_visible.clear();
        self.frame_callback_cutoff.last.clear();
    }

    /// Rendering or a producer wait can outlast our ownership of the seat.
    /// Leave the current and pending buffers to normal VT retirement.
    fn discard_if_revoked(&mut self, session: &LibSeatSession) -> bool {
        if !session.poll_pause_pending() {
            return false;
        }
        self.drm_output
            .with_compositor(|c| c.discard_prepared_frame());
        log::debug!(
            "[kms] {}: discarded prepared frame before pending seat pause",
            self.output_name
        );
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct OutputConfigurationState {
    mode: (i32, i32, i32),
    position: (i32, i32),
    scale: f64,
    wl_transform: i32,
    dpms_on: bool,
}

#[derive(Clone, Debug)]
struct OutputConfigurationSnapshotEntry {
    name: String,
    state: OutputConfigurationState,
}

/// Pre-mutation state for one wlr-output-management transaction. Keeping the
/// snapshot inside KMS ensures the DRM mode/refresh and the internal DPMS
/// tracker are captured from the same owner which will perform rollback.
#[derive(Clone, Debug)]
pub(super) struct OutputConfigurationSnapshot {
    entries: Vec<OutputConfigurationSnapshotEntry>,
}

/// Produce a reverse, de-duplicated rollback plan. A repeated output is
/// restored once at its last mutation point; every touched output must have
/// been captured before the transaction started.
fn plan_output_configuration_rollback(
    snapshot_names: &[String],
    touched_outputs: &[String],
) -> Result<Vec<usize>, String> {
    let mut seen = HashSet::new();
    let mut plan = Vec::new();
    for name in touched_outputs.iter().rev() {
        if !seen.insert(name.as_str()) {
            continue;
        }
        let index = snapshot_names
            .iter()
            .position(|snapshot_name| snapshot_name == name)
            .ok_or_else(|| format!("touched output '{name}' is missing from the snapshot"))?;
        plan.push(index);
    }
    Ok(plan)
}

fn rollback_mode_requires_restore(
    current: Option<(i32, i32, i32)>,
    expected: (i32, i32, i32),
    drm_mode_uncertain: bool,
) -> bool {
    drm_mode_uncertain || current != Some(expected)
}

/// One output's configuration as a `KmsState` holds it, with what identifies
/// the monitor behind the connector as far as KMS can tell.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AppliedOutputConfiguration {
    state: OutputConfigurationState,
    /// The mode the connector prefers; a rebuild brings the output up at it.
    preferred_mode: Option<(i32, i32, i32)>,
    /// The panel size in millimetres the connector reports.
    physical_size_mm: (i32, i32),
}

/// The part of an output's pre-rebuild configuration that a rebuilt output
/// gets back. `None` fields are left as the fresh output came up.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct OutputConfigurationReplay {
    mode: Option<(i32, i32, i32)>,
    position: Option<(i32, i32)>,
    wl_transform: Option<i32>,
    scale: Option<f64>,
}

/// Plan what each rebuilt output gets back of the configuration it had
/// before a `KmsState` rebuild. A full rebuild (VT switch back or change
/// of DRM device) always starts from the preferred mode, scale 1, no
/// transform and the auto layout, which silently undid everything applied
/// through wlr-output-management.
///
/// Nothing carries over to a different monitor on the same connector (another
/// preferred mode or panel size): the configuration was chosen for the old
/// one. Scale and transform only change what clients are told, so they carry
/// over whenever the monitor survives. A mode carries over only at the size
/// the fresh output came up at (a refresh change): a different size would
/// move the framebuffer envelope the fresh layout was computed for.
/// Positions carry over only when every monitor survived at the size it had,
/// which is exactly when the previous layout is still valid; otherwise the
/// fresh auto layout stands.
fn plan_output_configuration_replay<'a>(
    previous: &[(&str, AppliedOutputConfiguration)],
    fresh: &[(&'a str, AppliedOutputConfiguration)],
) -> Vec<(&'a str, OutputConfigurationReplay)> {
    let surviving = |name: &str, now: &AppliedOutputConfiguration| {
        previous
            .iter()
            .find(|(previous_name, _)| *previous_name == name)
            .map(|(_, before)| *before)
            .filter(|before| {
                before.preferred_mode == now.preferred_mode
                    && before.physical_size_mm == now.physical_size_mm
            })
            .map(|before| before.state)
    };
    let same_size = |a: (i32, i32, i32), b: (i32, i32, i32)| a.0 == b.0 && a.1 == b.1;
    let layout_survives = previous.len() == fresh.len()
        && fresh.iter().all(|(name, now)| {
            surviving(name, now).is_some_and(|before| same_size(before.mode, now.state.mode))
        });
    fresh
        .iter()
        .filter_map(|(name, now)| {
            let before = surviving(name, now)?;
            let now = now.state;
            let replay = OutputConfigurationReplay {
                mode: (before.mode != now.mode && same_size(before.mode, now.mode))
                    .then_some(before.mode),
                position: (layout_survives && before.position != now.position)
                    .then_some(before.position),
                wl_transform: (before.wl_transform != now.wl_transform)
                    .then_some(before.wl_transform),
                scale: (before.scale != now.scale).then_some(before.scale),
            };
            (replay != OutputConfigurationReplay::default()).then_some((*name, replay))
        })
        .collect()
}

fn refresh_only_change(previous: Option<WlMode>, mode: WlMode) -> bool {
    previous.is_some_and(|old| {
        old.size == mode.size && old.refresh > 0 && mode.refresh > 0 && old.refresh != mode.refresh
    })
}

/// Frame-callback throttle and presentation refresh interval for one mode.
///
/// Smithay's `Mode::refresh` is in mHz (60000 == 60 Hz). A mode without a
/// refresh rate throttles nothing and paces at the 16 ms fallback. Output
/// init and every successful modeset derive both values here, so a runtime
/// refresh change cannot leave wp_presentation feedback, occluded-surface
/// frame callbacks and the frame watchdog on the rate the output started at.
fn refresh_timing_for_mode(mode: WlMode) -> (Option<std::time::Duration>, std::time::Duration) {
    let throttle = (mode.refresh > 0).then(|| {
        std::time::Duration::from_nanos(
            1_000_000_000u64.saturating_mul(1000) / (mode.refresh as u64),
        )
    });
    (
        throttle,
        throttle.unwrap_or(std::time::Duration::from_millis(16)),
    )
}

/// How long a withdrawn `wl_output` global stays bindable before it is
/// destroyed. A client can have a `wl_registry.bind` for it in flight when
/// the `global_remove` reaches it: binding a destroyed global is a protocol
/// error that disconnects the client, while a disabled one still binds.
const OUTPUT_GLOBAL_REMOVAL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The `wl_output` global of one KMS output, withdrawn with the output.
///
/// Every `KmsState` rebuild (each VT switch back, each connector hotplug)
/// creates fresh `Output`s and globals. The globals used to be created and
/// forgotten, so the replaced outputs stayed advertised for good: each
/// rebuild added another same-named `wl_output` per connector, clients bound
/// the stale ones, and captures, gamma and layer surfaces aimed at them were
/// never serviced. Dropping the owner now sends `global_remove` at once and
/// destroys the global after `removal_grace`.
struct OutputGlobal<D: 'static> {
    display: smithay::reexports::wayland_server::DisplayHandle,
    id: smithay::reexports::wayland_server::backend::GlobalId,
    event_loop: LoopHandle<'static, D>,
    removal_grace: std::time::Duration,
}

impl<D: 'static> Drop for OutputGlobal<D> {
    fn drop(&mut self) {
        use smithay::reexports::calloop::timer::{TimeoutAction, Timer};

        self.display.disable_global::<D>(self.id.clone());
        let display = self.display.clone();
        let id = self.id.clone();
        let scheduled = self.event_loop.insert_source(
            Timer::from_duration(self.removal_grace),
            move |_, _, _| {
                display.remove_global::<D>(id.clone());
                TimeoutAction::Drop
            },
        );
        if let Err(error) = scheduled {
            // Already withdrawn from every registry; only the server-side
            // bookkeeping outlives the output now.
            log::warn!(
                "{}: {error}",
                device_ctx("schedule removal of a withdrawn wl_output global")
            );
        }
    }
}

/// A non-identity zwlr-gamma-control ramp, sized for the CRTC it was set on.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ClientGammaRamp {
    gamma_size: u32,
    ramp: Vec<u16>,
}

/// A pending client ramp can be written only once neither CRTC color stage
/// is installed: the legacy ramp and the compositor's OETF LUT are the same
/// hardware GAMMA_LUT, and a CTM without its paired OETF must never scan out.
const fn client_gamma_ready_to_write(
    pending: bool,
    gamma_lut_installed: bool,
    ctm_installed: bool,
) -> bool {
    pending && !gamma_lut_installed && !ctm_installed
}

/// What happens to a capture queued for one output this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueuedCaptureDisposition {
    /// The output presents this frame; its render pass answers the capture.
    Fulfill,
    /// The output exists but is dark (DPMS off or soft-disabled). No frame is
    /// rendered for it until it wakes, so the capture fails now, retryably,
    /// the way wlroots fails a copy of a disabled output.
    FailDark,
    /// No output of this KMS state is the target: a rebuild replaced it or it
    /// was unplugged. Nothing will ever render it again.
    FailGone,
}

/// Classify a queued capture by its target against the live outputs, each
/// paired with whether it presents this frame. Captures used to be answered
/// only inside the per-output render pass, which skips dark outputs and never
/// visits a replaced one, so such a capture hung its client forever.
fn queued_capture_disposition<'a>(
    target: &Output,
    live_outputs: impl IntoIterator<Item = (&'a Output, bool)>,
) -> QueuedCaptureDisposition {
    match live_outputs
        .into_iter()
        .find(|(output, _)| *output == target)
    {
        Some((_, true)) => QueuedCaptureDisposition::Fulfill,
        Some((_, false)) => QueuedCaptureDisposition::FailDark,
        None => QueuedCaptureDisposition::FailGone,
    }
}

/// Validate the entire destination before writing any captured pixel.
#[derive(Debug)]
struct ToplevelShmLayout {
    offset: usize,
    stride: usize,
    row_bytes: usize,
    height: usize,
    opaque: bool,
}

fn toplevel_shm_layout(
    size: (i32, i32),
    data: &smithay::wayland::shm::BufferData,
    pool_len: usize,
) -> Option<ToplevelShmLayout> {
    use smithay::reexports::wayland_server::protocol::wl_shm::Format;
    let (width, height) = size;
    if width <= 0
        || height <= 0
        || width > 16384
        || height > 16384
        || i64::from(width) * i64::from(height) > 64 * 1024 * 1024
        || data.width != width
        || data.height != height
        || !matches!(data.format, Format::Argb8888 | Format::Xrgb8888)
    {
        return None;
    }
    let offset = usize::try_from(data.offset).ok()?;
    let stride = usize::try_from(data.stride).ok()?;
    let height = usize::try_from(height).ok()?;
    let row_bytes = usize::try_from(width).ok()?.checked_mul(4)?;
    if stride < row_bytes {
        return None;
    }
    let end = offset
        .checked_add((height - 1).checked_mul(stride)?)?
        .checked_add(row_bytes)?;
    if end > pool_len {
        return None;
    }
    Some(ToplevelShmLayout {
        offset,
        stride,
        row_bytes,
        height,
        opaque: data.format == Format::Xrgb8888,
    })
}

/// Write RGBA readback to a client's BGRA or opaque BGRX buffer. Keep the
/// mapping as a raw pointer: the client may also access its shared memory.
///
/// # Safety
/// `dst` must be writable for the range checked by `toplevel_shm_layout`
/// and disjoint from the tightly packed readback in `pixels`.
unsafe fn write_toplevel_pixels(dst: *mut u8, layout: &ToplevelShmLayout, pixels: &[u8]) {
    debug_assert_eq!(pixels.len(), layout.height * layout.row_bytes);
    let alpha = if layout.opaque {
        0xff00_0000_ff00_0000_ff00_0000_ff00_0000_u128
    } else {
        0
    };
    for (row, src) in pixels.chunks_exact(layout.row_bytes).enumerate() {
        // SAFETY: the checked layout covers each complete row. Byte arrays
        // have alignment 1, even for an odd offset or a padded stride.
        let mut out = unsafe { dst.add(layout.offset + row * layout.stride) };
        let (blocks, tail) = src.as_chunks::<16>();
        for block in blocks {
            // Exchange R and B in four independent pixels, preserving G
            // and the premultiplied alpha of ARGB windows.
            let rgba = u128::from_le_bytes(*block);
            let swap = (rgba ^ (rgba >> 16)) & 0x0000_00ff_0000_00ff_0000_00ff_0000_00ff;
            let bgra = (rgba ^ swap ^ (swap << 16)) | alpha;
            // SAFETY: this block fits fully within the checked row.
            unsafe {
                out.cast::<[u8; 16]>().write(bgra.to_le_bytes());
                out = out.add(16);
            }
        }
        for &[r, g, b, a] in tail.as_chunks::<4>().0 {
            // SAFETY: the tail consists of complete four-byte pixels.
            unsafe {
                out.cast::<[u8; 4]>()
                    .write([b, g, r, if layout.opaque { 255 } else { a }]);
                out = out.add(4);
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct OutputColorRegionCandidate {
    participating: bool,
    origin: (i32, i32),
    mode_size: (i32, i32),
    scale: f64,
    transform: Transform,
    output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind,
    working_to_output_row_major: [f32; 9],
    /// Aggregated source peak (working-space units) of the surfaces visible
    /// on this output this frame; 1.0 when everything shown is SDR.
    source_peak_working: f32,
    /// Frozen with the connector blob for this frame, independent of the
    /// latest EDID and of the previous frame currently visible to clients.
    staged_hdr_peak_nits: Option<f32>,
}

fn physical_rects_overlap(a: [i32; 4], b: [i32; 4]) -> bool {
    let ax1 = i64::from(a[0]) + i64::from(a[2]);
    let ay1 = i64::from(a[1]) + i64::from(a[3]);
    let bx1 = i64::from(b[0]) + i64::from(b[2]);
    let by1 = i64::from(b[1]) + i64::from(b[3]);
    i64::from(a[0]) < bx1 && i64::from(b[0]) < ax1 && i64::from(a[1]) < by1 && i64::from(b[1]) < ay1
}

/// Whether one output's placement can be covered by a software delivery
/// region. The single global framebuffer has no per-output scale or
/// transform stage, so anything but an unscaled, unrotated, non-negative
/// placement leaves the texture in an ambiguous colour domain — and rejects
/// the whole plan, not just this output. The HDR gate reads the same
/// predicate so a layout the planner can never cover is reported as such,
/// instead of as a region that merely happens to be missing this frame.
fn software_region_topology_supported(
    origin: (i32, i32),
    mode_size: (i32, i32),
    scale: f64,
    transform: Transform,
) -> bool {
    let (x, y) = origin;
    let (width, height) = mode_size;
    x >= 0
        && y >= 0
        && width > 0
        && height > 0
        && scale == 1.0
        && transform == Transform::Normal
        && x.checked_add(width).is_some()
        && y.checked_add(height).is_some()
}

/// Build the software delivery partitions supported by the current single
/// global framebuffer. Any unsupported topology rejects the entire plan:
/// partially applying output transforms would leave the texture in mixed or
/// ambiguous color domains.
fn plan_software_color_regions(
    candidates: &[OutputColorRegionCandidate],
) -> Option<Vec<crate::backend::wayland_udev::color_pipeline::OutputColorRegion>> {
    use crate::backend::wayland_udev::color_pipeline::OutputColorRegion;

    let mut regions: Vec<OutputColorRegion> = Vec::new();
    for candidate in candidates
        .iter()
        .filter(|candidate| candidate.participating)
    {
        if !software_region_topology_supported(
            candidate.origin,
            candidate.mode_size,
            candidate.scale,
            candidate.transform,
        ) {
            return None;
        }
        let (x, y) = candidate.origin;
        let (width, height) = candidate.mode_size;

        let region = OutputColorRegion {
            rect: [x, y, width, height],
            output_tf: candidate.output_tf,
            working_to_output_row_major: candidate.working_to_output_row_major,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::for_panel(
                candidate.source_peak_working,
                candidate.output_tf,
                candidate.staged_hdr_peak_nits,
            ),
        };
        for previous in &regions {
            let same_profile = previous.output_tf == region.output_tf
                && previous.working_to_output_row_major == region.working_to_output_row_major
                && previous.tone_map == region.tone_map;
            if !same_profile && physical_rects_overlap(previous.rect, region.rect) {
                return None;
            }
        }
        regions.push(region);
    }
    Some(regions)
}

fn output_color_target(
    params: &crate::backend::wayland_udev::color_management::ParametricParams,
) -> (
    crate::backend::wayland_udev::color_pipeline::TransferKind,
    [f32; 9],
) {
    use crate::backend::wayland_udev::color_pipeline::{
        ColorSpacePrimaries, TransferKind, rgb_to_rgb_matrix,
    };

    let output_tf = TransferKind::from_params(params);
    let output_primaries = ColorSpacePrimaries::from_params(params);
    let working_to_output = rgb_to_rgb_matrix(&ColorSpacePrimaries::SRGB_D65, &output_primaries);
    (output_tf, working_to_output)
}

fn gamma_ramp_is_identity(gamma_size: u32, ramp: &[u16]) -> bool {
    let size = gamma_size as usize;
    if size == 0 || ramp.len() != size.saturating_mul(3) {
        return false;
    }
    let denominator = (size.max(2) - 1) as u64;
    ramp.chunks_exact(size).all(|channel| {
        channel.iter().enumerate().all(|(index, &value)| {
            value == ((index as u64 * u64::from(u16::MAX)) / denominator) as u16
        })
    })
}

/// Blob-valued CRTC properties whose contents change the color domain of the
/// framebuffer reaching scanout. The tracker must never assume these are in
/// their neutral state merely because a new `KmsState` has no blob handles of
/// its own: DRM state can outlive the userspace FD which originally installed
/// it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CrtcColorProperty {
    DegammaLut,
    Ctm,
    GammaLut,
}

fn crtc_color_property(name: &str) -> Option<CrtcColorProperty> {
    match name {
        "DEGAMMA_LUT" => Some(CrtcColorProperty::DegammaLut),
        "CTM" => Some(CrtcColorProperty::Ctm),
        "GAMMA_LUT" => Some(CrtcColorProperty::GammaLut),
        _ => None,
    }
}

fn connector_color_property_neutral_value(name: &str) -> Option<u64> {
    match name {
        "HDR_OUTPUT_METADATA" | "Colorspace" => Some(0),
        _ => None,
    }
}

// ============================================================
// Controlled atomic color delivery (HDR P1-6)
// ============================================================
//
// Every CRTC color stage (DEGAMMA/CTM/GAMMA) and both connector signalling
// properties (Colorspace/HDR_OUTPUT_METADATA) are programmed through ONE
// `AtomicModeReq` per delivery-group transition, always probed with TEST_ONLY
// before the real commit. This replaces the earlier per-property commit
// sequence, whose intermediate states (e.g. LUT bound while the paired CTM
// was not yet installed) could reach scanout for frames in between.
//
// The target framebuffer and all its CRTC/connector color properties are
// committed together by the maintained Smithay `queue_frame_with_properties`
// extension. Staging allocates blobs but never mutates current scanout. Every
// transition forces a full repaint; one immutable per-frame snapshot reaches
// the same TEST_ONLY and real atomic request as FB_ID. Public HDR descriptions
// and delivery observations are promoted only by the matching accepted vblank.

/// One raw property assignment inside a controlled atomic color request.
/// `object`/`property` are raw DRM ids so assembly and tests never need a
/// live device; the executor converts them back into typed handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AtomicColorAssignment {
    object: u32,
    property: u32,
    value: u64,
}

/// Property handles of one output's scanout color chain, probed once at KMS
/// construction. The controlled atomic commit programs these handles directly
/// instead of re-scanning every object's property list per transition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ScanoutColorPropertyHandles {
    degamma_lut: Option<u32>,
    ctm: Option<u32>,
    gamma_lut: Option<u32>,
    colorspace: Option<u32>,
    /// Raw enum value of the connector Colorspace "BT2020_RGB" entry, required
    /// to signal BT.2020 primaries alongside HDR metadata.
    colorspace_bt2020_rgb: Option<u64>,
    hdr_output_metadata: Option<u32>,
}

/// Complete desired color-chain state for one output in one atomic request.
/// `None` leaves the stage out of the request entirely; `Some(0)` clears it
/// (neutral stage / Default colorspace / SDR signalling); `Some(v)` installs
/// a blob id or enum value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ScanoutColorTarget {
    degamma_lut: Option<u64>,
    ctm: Option<u64>,
    gamma_lut: Option<u64>,
    colorspace: Option<u64>,
    hdr_output_metadata: Option<u64>,
}

/// Per-output input to the atomic request builder.
#[derive(Clone, Copy, Debug)]
struct AtomicColorOutputPlan {
    crtc: u32,
    connector: u32,
    handles: ScanoutColorPropertyHandles,
    target: ScanoutColorTarget,
}

fn push_color_assignment(
    assignments: &mut Vec<AtomicColorAssignment>,
    object: u32,
    handle: Option<u32>,
    value: Option<u64>,
    name: &'static str,
) -> Result<(), String> {
    let Some(value) = value else {
        // The stage is not part of this request at all.
        return Ok(());
    };
    match handle {
        Some(property) => {
            assignments.push(AtomicColorAssignment {
                object,
                property,
                value,
            });
            Ok(())
        }
        // Installing a stage the hardware never advertised is a hard error:
        // the alternative is presenting pixels converted for a stage that
        // does not exist. Clearing an absent property is a no-op because an
        // unexposed stage is already in its neutral state.
        None if value != 0 => Err(format!(
            "cannot install {name}: property not present on the DRM object"
        )),
        None => Ok(()),
    }
}

/// Assemble one controlled atomic request covering every planned output's
/// CRTC color stages and connector signalling. The kernel applies the whole
/// request or none of it; the stable per-output order (CRTC DEGAMMA_LUT → CTM
/// → GAMMA_LUT, then connector Colorspace → HDR_OUTPUT_METADATA) only exists
/// for deterministic logs and tests.
fn build_atomic_color_request(
    plans: &[AtomicColorOutputPlan],
) -> Result<Vec<AtomicColorAssignment>, String> {
    let mut assignments = Vec::new();
    for plan in plans {
        push_color_assignment(
            &mut assignments,
            plan.crtc,
            plan.handles.degamma_lut,
            plan.target.degamma_lut,
            "DEGAMMA_LUT",
        )?;
        push_color_assignment(
            &mut assignments,
            plan.crtc,
            plan.handles.ctm,
            plan.target.ctm,
            "CTM",
        )?;
        push_color_assignment(
            &mut assignments,
            plan.crtc,
            plan.handles.gamma_lut,
            plan.target.gamma_lut,
            "GAMMA_LUT",
        )?;
        push_color_assignment(
            &mut assignments,
            plan.connector,
            plan.handles.colorspace,
            plan.target.colorspace,
            "Colorspace",
        )?;
        push_color_assignment(
            &mut assignments,
            plan.connector,
            plan.handles.hdr_output_metadata,
            plan.target.hdr_output_metadata,
            "HDR_OUTPUT_METADATA",
        )?;
    }
    Ok(assignments)
}

/// Whether a failed KMS colour commit is the driver's verdict on the request,
/// or a symptom of not owning the device at that instant.
///
/// The distinction is load bearing wherever a failure is *remembered*: a
/// verdict will be repeated for the same values, while a commit that never
/// reached one says nothing about the request and has to be asked again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ColorCommitVerdict {
    /// The driver evaluated the request and refused it.
    DriverRefused,
    /// The request never reached a verdict: DRM master belongs to someone
    /// else, the device is going away, or the kernel asked for it again.
    DeviceUnavailable,
}

/// Classify a commit failure by the kernel's errno.
///
/// Every DRM_MASTER ioctl answers `EACCES` while master belongs to another
/// client, and that window is wider than it looks: jwm learns a VT switch
/// happened only when `SessionEvent::PauseSession` is dispatched, which is
/// after the kernel revoked the device, and a session that started under
/// another compositor is not master at all until it becomes one — the case
/// `render_if_needed` already recovers from with `activate(false)`.
/// `ENODEV`/`ENXIO` mean the device is being pulled out from under us and a
/// hotplug rebuild follows; `EBUSY`/`EAGAIN`/`EINTR` are the kernel asking
/// for the same request again. Everything else is a verdict — `EINVAL` above
/// all, which is how a driver rejects values it cannot program — including
/// our own errors, which carry no errno and describe things (a property this
/// connector does not have, a legacy-only device) that waiting never changes.
pub(super) fn color_commit_verdict_from_errno(errno: Option<i32>) -> ColorCommitVerdict {
    match errno {
        Some(
            libc::EACCES
            | libc::EPERM
            | libc::ENODEV
            | libc::ENXIO
            | libc::EBUSY
            | libc::EAGAIN
            | libc::EINTR,
        ) => ColorCommitVerdict::DeviceUnavailable,
        _ => ColorCommitVerdict::DriverRefused,
    }
}

/// A busy CRTC or rejected plane/property combination can be retried without
/// reacquiring DRM master. Keep unknown errors and device or seat loss on the
/// session-wide recovery path. This is independent of whether to latch a
/// driver refusal for a property change.
fn queue_retry_is_local(errno: Option<i32>) -> bool {
    matches!(
        errno,
        Some(
            libc::EBUSY
                | libc::EAGAIN
                | libc::EINTR
                | libc::EINVAL
                | libc::ERANGE
                | libc::ENOSPC
                | libc::EOPNOTSUPP
        )
    )
}

/// A failed KMS colour commit: the message the logs carry, and whether the
/// driver actually answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ColorCommitError {
    message: String,
    verdict: ColorCommitVerdict,
}

impl ColorCommitError {
    fn new(message: String, verdict: ColorCommitVerdict) -> Self {
        Self { message, verdict }
    }

    /// A failure with no errno behind it. Every one of them is structural —
    /// a missing property handle, a device without atomic modesetting, an
    /// incomplete scanout chain — so they count as verdicts.
    fn refused(message: impl Into<String>) -> Self {
        Self::new(message.into(), ColorCommitVerdict::DriverRefused)
    }

    /// A failure the kernel reported, classified by its errno.
    fn from_io(context: impl std::fmt::Display, error: &std::io::Error) -> Self {
        Self::new(
            format!("{context}: {error:?}"),
            color_commit_verdict_from_errno(error.raw_os_error()),
        )
    }

    pub(super) const fn verdict(&self) -> ColorCommitVerdict {
        self.verdict
    }

    /// The message alone, for the callers that only log it and propagate a
    /// string.
    fn into_message(self) -> String {
        self.message
    }
}

impl std::fmt::Display for ColorCommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

const MAX_OWNED_COLOR_BLOBS: usize = 64;
fn color_blob_budget_allows(retired: usize, current: usize, newly_allocated: usize) -> bool {
    retired
        .saturating_add(current)
        .saturating_add(newly_allocated)
        <= MAX_OWNED_COLOR_BLOBS
}

/// Validate staging without changing current scanout. The complete request is
/// tested by Smithay only after its matching framebuffer has been prepared.
fn stage_atomic_color_request(
    dev: &DrmDevice,
    assignments: &[AtomicColorAssignment],
) -> Result<(), ColorCommitError> {
    if !assignments.is_empty() && !dev.is_atomic() {
        return Err(ColorCommitError::refused(
            "frame-associated color properties require atomic KMS",
        ));
    }
    Ok(())
}

/// Desired CRTC color-stage contents for one output. `None` clears the stage;
/// `Some` installs a fresh blob with the given payload. Both stages always
/// move together: a CTM is linear-light math and must never scan out without
/// the paired hardware OETF, which the single atomic commit now makes
/// structural instead of sequential.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OutputScanoutColorGoal {
    gamma_lut: Option<crate::backend::wayland_udev::color_pipeline::TransferKind>,
    ctm: Option<[f32; 9]>,
}

impl OutputScanoutColorGoal {
    const CLEAR: Self = Self {
        gamma_lut: None,
        ctm: None,
    };
}

/// True when the tracked installed state already satisfies the goal, so the
/// output can be left out of the atomic request entirely. The CTM compares
/// by presence only: `refresh_output_color_targets` tears the blob down
/// before caching a new matrix, so a live CTM blob always matches the cached
/// `output_ctm`.
fn scanout_color_goal_matches(
    installed_gamma_lut: Option<(
        u64,
        crate::backend::wayland_udev::color_pipeline::TransferKind,
    )>,
    installed_ctm: Option<u64>,
    goal: &OutputScanoutColorGoal,
) -> bool {
    let lut_ok = match (installed_gamma_lut, goal.gamma_lut) {
        (Some((_, installed_tf)), Some(goal_tf)) => installed_tf == goal_tf,
        (None, None) => true,
        _ => false,
    };
    lut_ok && installed_ctm.is_some() == goal.ctm.is_some()
}

/// Per-channel bit depth of a scanout framebuffer format, when known.
/// Unknown formats return `None` and fail HDR validation closed.
fn scanout_format_channel_bits(fourcc: Fourcc) -> Option<u32> {
    match fourcc {
        Fourcc::Argb8888 | Fourcc::Xrgb8888 | Fourcc::Abgr8888 | Fourcc::Xbgr8888 => Some(8),
        Fourcc::Argb2101010 | Fourcc::Xrgb2101010 | Fourcc::Abgr2101010 | Fourcc::Xbgr2101010 => {
            Some(10)
        }
        Fourcc::Argb16161616f
        | Fourcc::Xrgb16161616f
        | Fourcc::Abgr16161616f
        | Fourcc::Xbgr16161616f => Some(16),
        _ => None,
    }
}

/// Why HDR scanout signalling must stay fail-closed. Each gap is a distinct,
/// diagnosable reason; the first gap in a stable precedence order is reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HdrScanoutChainGap {
    /// The secondary card has neither a verified 10-bit PRIME import
    /// nor a completed full-precision copy of the rendered image.
    CrossDevice,
    /// The framebuffer queued for scanout is not a 10-bit (or higher) format.
    FramebufferBitDepth,
    /// The primary plane cannot scan out the framebuffer's format.
    PlaneFormatUnsupported,
    /// The CRTC lacks the GAMMA_LUT/CTM stages the hardware output transform
    /// (gamut conversion + OETF) needs.
    CrtcColorStagesMissing,
    /// The connector cannot signal BT.2020 primaries through Colorspace.
    ConnectorColorspaceMissing,
    /// The connector lacks the HDR_OUTPUT_METADATA property.
    ConnectorHdrMetadataMissing,
}

impl HdrScanoutChainGap {
    /// Stable snake_case name for IPC, reported through
    /// [`HdrEnableRefusal::wire_name`].
    pub(super) const fn wire_name(self) -> &'static str {
        match self {
            Self::CrossDevice => "scanout_chain_cross_device",
            Self::FramebufferBitDepth => "scanout_chain_framebuffer_bit_depth",
            Self::PlaneFormatUnsupported => "scanout_chain_plane_format_unsupported",
            Self::CrtcColorStagesMissing => "scanout_chain_crtc_color_stages_missing",
            Self::ConnectorColorspaceMissing => "scanout_chain_connector_colorspace_missing",
            Self::ConnectorHdrMetadataMissing => "scanout_chain_connector_hdr_metadata_missing",
        }
    }
}

/// Clearing planes on wake removes the framebuffer that proved storage.
/// Until a replacement presents, keep an existing intent but refuse both
/// new assertions and new commands. A known 8-bit path can never qualify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HdrStorage {
    Verified,
    AwaitingFrame,
    Unsupported,
}

fn hdr_storage(
    cross_device: bool,
    allocated: Fourcc,
    storage: Option<kms_scanout::Storage>,
) -> HdrStorage {
    if !cross_device || storage.is_some_and(|fb| fb.verified_10bit(allocated)) {
        HdrStorage::Verified
    } else if storage.is_none() && matches!(allocated, Fourcc::Argb2101010 | Fourcc::Xrgb2101010) {
        HdrStorage::AwaitingFrame
    } else {
        HdrStorage::Unsupported
    }
}

/// Validate the complete 10-bit format/plane/connector chain for HDR scanout.
/// `storage_verified` requires local scanout or a verified 10-bit transfer
/// to this output. Card-wide PRIME support is insufficient.
/// Any gap keeps this output in SDR and prevents an active HDR claim.
fn hdr_scanout_chain_gap(
    storage_verified: bool,
    framebuffer_fourcc: Fourcc,
    primary_plane_formats: &[u32],
    handles: &ScanoutColorPropertyHandles,
) -> Option<HdrScanoutChainGap> {
    if !storage_verified {
        return Some(HdrScanoutChainGap::CrossDevice);
    }
    let deep_enough =
        scanout_format_channel_bits(framebuffer_fourcc).is_some_and(|bits| bits >= 10);
    if !deep_enough {
        return Some(HdrScanoutChainGap::FramebufferBitDepth);
    }
    if !primary_plane_formats.contains(&(framebuffer_fourcc as u32)) {
        return Some(HdrScanoutChainGap::PlaneFormatUnsupported);
    }
    if handles.gamma_lut.is_none() || handles.ctm.is_none() {
        return Some(HdrScanoutChainGap::CrtcColorStagesMissing);
    }
    if handles.colorspace.is_none() || handles.colorspace_bt2020_rgb.is_none() {
        return Some(HdrScanoutChainGap::ConnectorColorspaceMissing);
    }
    if handles.hdr_output_metadata.is_none() {
        return Some(HdrScanoutChainGap::ConnectorHdrMetadataMissing);
    }
    None
}

/// Why HDR signalling may not be asserted on one output this frame.
///
/// Mirrors [`HdrScanoutChainGap`]: each variant is a distinct, diagnosable
/// reason, and the first in a stable precedence order is reported. `None`
/// from [`hdr_enable_refusal`] means the assertion is legal — for this frame.
/// It is re-evaluated every frame, because every one of these can change
/// without a modeset, and signalling PQ/BT.2020 over a frame the compositor
/// encoded as sRGB is a whole-screen colorimetric error rather than a subtle
/// one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HdrEnableRefusal {
    /// DPMS off, or soft-disabled by wlr-output-management.
    OutputNotParticipating,
    /// The 10-bit format/plane/connector chain is incomplete.
    ScanoutChain(HdrScanoutChainGap),
    /// The sink's EDID advertises no HDR static metadata, so there is nothing
    /// to build a CTA-861.3 blob from that would describe this panel.
    EdidLacksHdrProfile,
    /// The driver rejected the connector signalling commit the last time it
    /// was asserted. The hardware is unchanged, so this holds no frame; it
    /// drops the request instead of retrying every other frame, and the
    /// next explicit enable is the retry. Only a driver's own answer gets
    /// here — [`hdr_commit_failure_response`] keeps a commit that never
    /// reached one out of the latch.
    ConnectorCommitRejected,
    /// The advanced (ICC/HDR) color-management surface is not enabled, so
    /// clients are told the output is exact sRGB. Signalling HDR while
    /// advertising sRGB is the same lie in the other direction.
    AdvancedColorManagementDisabled,
    /// No FP16 common-linear target: the frame is composed in encoded sRGB.
    SceneLinearTargetInactive,
    /// `kms_color_pipeline_offload` / the scene-linear render path is off.
    ColorPipelineOffloadDisabled,
    /// A participating output is scaled, rotated, or placed at a negative
    /// origin, so the software region planner rejects the whole layout and
    /// no output can take the software route HDR needs. Configuration, not
    /// content: waiting does not fix it, and latching a request that can
    /// never be honoured would steer the delivery group off the CRTC pair
    /// for nothing.
    SoftwareRegionTopologyUnsupported,
    /// Something in the frame tail — a toast, a session lock, an unimportable
    /// cursor tree — is assembled outside the common-linear pass, so the
    /// frame falls back to exact sRGB.
    LinearTailUnsafe,
    /// A zwlr-gamma-control client owns this CRTC's ramp.
    LegacyGammaOverrideActive,
    /// KMS color state is unresolved and presentation is being held.
    DeliveryBlocked,
    /// The CRTC pair route writes working-linear into an RGB10_A2/RGBA8
    /// output FBO, clipping everything above reference white before the
    /// GAMMA_LUT ever sees it, and `installed_gamma_lut` is keyed by
    /// `TransferKind` alone so no peak-dependent tone-map can be baked. HDR
    /// content is exactly the content that lives above reference white, so
    /// this route would silently destroy the point of enabling it. Lifting
    /// this needs an FP16 scanout FBO and a wider LUT key.
    HardwareLutRouteClipsHdrHeadroom,
    /// No software delivery region covers this output, so nothing applies the
    /// output transfer function to it.
    NoSoftwareDeliveryRegion,
    /// This output's physical rectangle overlaps another participating
    /// output — a mirrored or cloned layout.
    ///
    /// Asserting HDR here gives this output a transfer function its twin does
    /// not have, and `plan_software_color_regions` rejects a plan whose
    /// overlapping regions carry different profiles. The assertion would undo
    /// itself the next frame and re-assert the frame after, forever —
    /// mode-switching the display in and out of HDR, and signalling PQ over
    /// an sRGB fallback frame each time round. A stable refusal is the only
    /// correct answer; stability is what a fail-closed gate is for.
    OverlappingOutputProfileConflict,
}

impl HdrEnableRefusal {
    /// Stable snake_case name for IPC.
    pub(super) const fn wire_name(self) -> &'static str {
        match self {
            Self::OutputNotParticipating => "output_not_participating",
            Self::ScanoutChain(gap) => gap.wire_name(),
            Self::EdidLacksHdrProfile => "edid_lacks_hdr_profile",
            Self::ConnectorCommitRejected => "connector_commit_rejected",
            Self::AdvancedColorManagementDisabled => "advanced_color_management_disabled",
            Self::SceneLinearTargetInactive => "scene_linear_target_inactive",
            Self::ColorPipelineOffloadDisabled => "color_pipeline_offload_disabled",
            Self::SoftwareRegionTopologyUnsupported => "software_region_topology_unsupported",
            Self::LinearTailUnsafe => "linear_tail_unsafe",
            Self::LegacyGammaOverrideActive => "legacy_gamma_override_active",
            Self::DeliveryBlocked => "color_delivery_blocked",
            Self::HardwareLutRouteClipsHdrHeadroom => "hardware_lut_route_clips_hdr_headroom",
            Self::NoSoftwareDeliveryRegion => "no_software_delivery_region",
            Self::OverlappingOutputProfileConflict => "overlapping_output_profile_conflict",
        }
    }

    /// Human-readable command error. Status JSON continues using the wire name.
    pub(super) fn enable_command_message(self) -> String {
        let reason = self.wire_name();
        if self == Self::SoftwareRegionTopologyUnsupported {
            format!(
                "HDR signalling is unavailable on this output: {reason}. \
                 HDR needs scale 1.0, normal transform and non-negative positions on every participating output, including SDR outputs. \
                 After correcting the layout, request HDR again."
            )
        } else {
            format!("HDR signalling is unavailable on this output: {reason}")
        }
    }
}

/// Per-output, per-frame evidence for the HDR signalling decision. Plain data
/// so the whole policy is unit-testable without a DRM device or a GL context;
/// every field names its one producer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HdrEnableEvidence {
    /// `hdr_scanout_chain_gap(..)` for this output.
    pub chain_gap: Option<HdrScanoutChainGap>,
    /// `EdidHdrCapabilities` present on the Smithay output and advertising a
    /// PQ or HLG EOTF.
    pub edid_supports_hdr: bool,
    /// `KmsOutputState::hdr_connector_commit_rejected`: the driver refused
    /// the last assert — its own answer, not a commit that never reached one
    /// — and no explicit enable has asked for a retry since.
    pub connector_commit_rejected: bool,
    /// `color_policy::advanced_color_management_enabled()`.
    pub advanced_color_management: bool,
    /// `software_region_topology_supported(..)` holds for every
    /// participating output, so the region planner can cover the layout.
    pub region_topology_supported: bool,
    /// `WaylandCompositor::scene_linear_color_path_active()`.
    pub scene_linear_active: bool,
    /// The frame-global linear-tail verdict (compositor tail table plus the
    /// external-element plan). Frame-global on purpose: a cursor on one
    /// output demotes the frame, and HDR must not outlive that.
    pub linear_tail_safe: bool,
    /// `kms_color_pipeline_offload && scene_linear_render_path_requested(..)`.
    pub offload_gate_on: bool,
    /// A zwlr-gamma-control ramp is installed on this CRTC.
    pub legacy_gamma_override: bool,
    /// `!dpms_off && !soft_disabled`.
    pub participating: bool,
    /// The last completed delivery decision put this output on the software
    /// per-output region route.
    pub software_region_planned: bool,
    /// The last completed delivery decision had the CRTC CTM+LUT pair active.
    pub hardware_pair_active: bool,
    /// KMS color state is unresolved and presentation is held.
    pub delivery_blocked: bool,
    /// This output's physical rectangle overlaps another participating one.
    pub overlaps_participating_output: bool,
}

/// What one output's HDR signalling should do this frame.
///
/// A conditional enable is a control loop, not a one-shot: request, evidence,
/// assert or withdraw, re-assert. Keeping the comparison pure is what makes
/// the loop's whole matrix — a toast appearing and clearing, a lock, a
/// gamma-control takeover, a chain gap coming back — testable without a
/// display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HdrSignallingAction {
    /// Already where it should be.
    Hold,
    Assert,
    Withdraw,
}

/// Reconcile the desired profile with the staged connector properties.
/// A different HDR profile requires a new assert even while the previous
/// one is signalled. A dark output can drop its public claim while keeping
/// the staged connector blob, so the blob alone requires withdrawal if
/// HDR is disabled before the output wakes.
pub(super) const fn hdr_signalling_action(
    requested: bool,
    refused: bool,
    claim_active: bool,
    connector_signalling: bool,
) -> HdrSignallingAction {
    let want = requested && !refused;
    if want {
        if claim_active && connector_signalling {
            HdrSignallingAction::Hold
        } else {
            HdrSignallingAction::Assert
        }
    } else if claim_active || connector_signalling {
        HdrSignallingAction::Withdraw
    } else {
        HdrSignallingAction::Hold
    }
}

/// Compare the effective CTA payload, including transfer function and
/// mastering data. A matching staged frame is sufficient even if its vblank
/// has not arrived yet. Repeating it would exhaust the blob budget.
fn hdr_profile_action(
    staged: Option<&HdrOutputProfile>,
    desired: Option<&HdrOutputProfile>,
) -> HdrSignallingAction {
    let matches = staged.zip(desired).is_some_and(|(a, b)| a.blob == b.blob);
    hdr_signalling_action(desired.is_some(), false, matches, staged.is_some())
}

/// The previous route is evidence for reconciliation, but this frame's
/// software partition depends on all the panels and their current content.
/// A route can disappear even when this panel's geometry has not changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HdrRouteAction {
    Keep,
    RecheckAfterSdr,
    HoldUntilWithdrawal,
}

fn hdr_route_action(
    requested: bool,
    staged: bool,
    previously_covered: bool,
    covered: bool,
) -> HdrRouteAction {
    if staged && !covered {
        HdrRouteAction::HoldUntilWithdrawal
    } else if requested && !staged && !previously_covered && covered {
        HdrRouteAction::RecheckAfterSdr
    } else {
        HdrRouteAction::Keep
    }
}

/// Whether a withdrawal is made with a connector commit, or by dropping the
/// presentation claim alone.
///
/// A dark output — DPMS off, or soft-disabled by wlr-output-management — is
/// withdrawn without a commit: the properties belong to a display that is
/// off, whether the commit is even accepted is driver-dependent, and a
/// failure would set `delivery_blocked` for the whole delivery group, so
/// switching one monitor off could hold presentation on every other one.
/// Every presenting output commits, because leaving the sink told BT.2020
/// over sRGB pixels is the error this whole queue exists to prevent. Keyed
/// on participation itself rather than on which refusal happened to be
/// reported, so the refusal precedence can change without changing this.
pub(super) const fn hdr_withdrawal_reaches_connector(participating: bool) -> bool {
    participating
}

/// What a failed connector-signalling commit does with the request.
///
/// Split out of the frame loop so the whole matrix — an assert or a
/// withdrawal, a driver's verdict or a device that was not ours to program —
/// is decided in one pure place instead of inside a `match` arm no test can
/// reach without a DRM device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HdrCommitFailureResponse {
    /// A rejected assert: record the refusal, so the request is dropped
    /// rather than retried. `hdr_connector_commit_rejected` is a *permanent*
    /// refusal — only an explicit enable or a rebuilt KMS state clears it —
    /// so only an answer the driver actually gave may arm it.
    LatchRefusal,
    /// An assert that never reached a verdict: DRM master was elsewhere (a
    /// VT switch in flight, a session that started under another
    /// compositor), the device is going away, or the kernel was busy. The
    /// connector is unchanged and the frame is correct, so nothing is held
    /// and nothing is latched; the request stands and the next frame that
    /// owns the device asks again. That is not the retry-every-other-frame
    /// loop the latch replaced — that one *held presentation*, so every
    /// second frame was dropped for a commit that changed nothing.
    RetryTheAssert,
    /// A failed withdrawal, whatever the driver's answer was: the sink may
    /// still be told HDR over pixels that are about to be sRGB, so
    /// presentation is held until the signal can be taken back.
    HoldPresentation,
}

/// `asserting` is the direction of the commit that failed (`true` for an
/// assert, `false` for a withdrawal); `verdict` is what the failure was.
pub(super) const fn hdr_commit_failure_response(
    asserting: bool,
    verdict: ColorCommitVerdict,
) -> HdrCommitFailureResponse {
    if !asserting {
        return HdrCommitFailureResponse::HoldPresentation;
    }
    match verdict {
        ColorCommitVerdict::DriverRefused => HdrCommitFailureResponse::LatchRefusal,
        ColorCommitVerdict::DeviceUnavailable => HdrCommitFailureResponse::RetryTheAssert,
    }
}

/// Whether a refusal describes something the user cannot change by waiting.
///
/// A momentary refusal — a toast on screen, a colour retry in flight — must
/// not fail an enable request: the latch is exactly what carries the intent
/// across it. A permanent one (no HDR panel, an incomplete scanout chain, a
/// switch that is off) is worth answering with, because latching an intent
/// that will never be honored is a silent no.
pub(super) const fn hdr_enable_refusal_is_permanent(refusal: HdrEnableRefusal) -> bool {
    matches!(
        refusal,
        HdrEnableRefusal::ScanoutChain(_)
            | HdrEnableRefusal::EdidLacksHdrProfile
            | HdrEnableRefusal::ConnectorCommitRejected
            | HdrEnableRefusal::AdvancedColorManagementDisabled
            | HdrEnableRefusal::ColorPipelineOffloadDisabled
            | HdrEnableRefusal::SoftwareRegionTopologyUnsupported
    )
}

/// Fail-closed policy for asserting HDR signalling on one output.
///
/// Hardware capability is tested before configuration, configuration before
/// participation, and participation before frame content, so a permanently
/// incapable output reports the same reason whether it is dark or lit and
/// regardless of what is on screen. This is an *additional* gate:
/// `set_hdr_metadata_for_output` re-runs the scanout chain validation itself,
/// precisely so a wrong answer here cannot produce a bad commit.
pub(super) const fn hdr_enable_refusal(e: &HdrEnableEvidence) -> Option<HdrEnableRefusal> {
    if let Some(gap) = e.chain_gap {
        return Some(HdrEnableRefusal::ScanoutChain(gap));
    }
    if !e.edid_supports_hdr {
        return Some(HdrEnableRefusal::EdidLacksHdrProfile);
    }
    if e.connector_commit_rejected {
        return Some(HdrEnableRefusal::ConnectorCommitRejected);
    }
    if !e.advanced_color_management {
        return Some(HdrEnableRefusal::AdvancedColorManagementDisabled);
    }
    // Configuration before frame content, as the doc above says. These two
    // were the other way round, and it mattered: with the render path or
    // scene-linear compositing switched off, `scene_linear_active` is false
    // *because* `offload_gate_on` is, so the momentary refusal masked the
    // permanent one and `set_hdr_metadata` answered Ok to a request that
    // configuration can never honour.
    if !e.offload_gate_on {
        return Some(HdrEnableRefusal::ColorPipelineOffloadDisabled);
    }
    if !e.region_topology_supported {
        return Some(HdrEnableRefusal::SoftwareRegionTopologyUnsupported);
    }
    // Participation after the permanent reasons: `output_not_participating`
    // is momentary, so testing it first let a dark SDR panel latch a request
    // it can never honour and count as "enable available".
    if !e.participating {
        return Some(HdrEnableRefusal::OutputNotParticipating);
    }
    if !e.scene_linear_active {
        return Some(HdrEnableRefusal::SceneLinearTargetInactive);
    }
    if !e.linear_tail_safe {
        return Some(HdrEnableRefusal::LinearTailUnsafe);
    }
    if e.legacy_gamma_override {
        return Some(HdrEnableRefusal::LegacyGammaOverrideActive);
    }
    if e.delivery_blocked {
        return Some(HdrEnableRefusal::DeliveryBlocked);
    }
    // Before the route refusals: they are downstream consequences of the same
    // overlap, and reporting one of those would hide the actual reason.
    if e.overlaps_participating_output {
        return Some(HdrEnableRefusal::OverlappingOutputProfileConflict);
    }
    if e.hardware_pair_active {
        return Some(HdrEnableRefusal::HardwareLutRouteClipsHdrHeadroom);
    }
    if !e.software_region_planned {
        return Some(HdrEnableRefusal::NoSoftwareDeliveryRegion);
    }
    None
}

/// Create a GAMMA_LUT blob for `tf` with `size` entries. The baked curve is
/// the delivery scanout ramp: the OETF re-anchored so framebuffer-linear 1.0
/// is the 203 cd/m² reference white (`build_gamma_lut_scanout`). drm 0.14's
/// `create_property_blob<T: Sized>` uses `size_of::<T>()` and can't accept a
/// variable-length slice; Smithay solves this in PlaneDamageClips by calling
/// `drm_ffi::mode::create_property_blob` directly on a `&mut [u8]` view of the
/// array, and the same approach is used here.
fn create_gamma_lut_blob(
    dev: &DrmDevice,
    tf: crate::backend::wayland_udev::color_pipeline::TransferKind,
    size: usize,
) -> Result<u64, String> {
    if size < 2 {
        return Err(format!("GAMMA_LUT_SIZE={size} is below the minimum of 2"));
    }
    use std::os::unix::io::AsFd;
    let mut lut = crate::backend::wayland_udev::color_pipeline::build_gamma_lut_scanout(tf, size);
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            lut.as_mut_ptr() as *mut u8,
            std::mem::size_of::<crate::backend::wayland_udev::color_pipeline::DrmColorLut>()
                * lut.len(),
        )
    };
    let blob = drm_ffi::mode::create_property_blob(dev.as_fd(), bytes)
        .map_err(|e| format!("create_property_blob(GAMMA_LUT) failed: {e:?}"))?;
    Ok(u64::from(blob.blob_id))
}

/// Create a CTM blob from a row-major 3×3 sRGB→output-primaries matrix.
fn create_ctm_blob(dev: &DrmDevice, matrix: [f32; 9]) -> Result<u64, String> {
    use std::os::unix::io::AsFd;
    let mut ctm = crate::backend::wayland_udev::color_pipeline::build_ctm(matrix);
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            &mut ctm as *mut _ as *mut u8,
            std::mem::size_of::<crate::backend::wayland_udev::color_pipeline::DrmColorCtm>(),
        )
    };
    let blob = drm_ffi::mode::create_property_blob(dev.as_fd(), bytes)
        .map_err(|e| format!("create_property_blob(CTM) failed: {e:?}"))?;
    Ok(u64::from(blob.blob_id))
}

/// Delivery-stage ownership chosen by `refresh_color_pipeline_offload`.
///
/// Surface transforms do not depend on these flags: a scene-linear frame is
/// always composed in common linear sRGB. The hardware flags only report that
/// every participating CRTC owns the final gamut conversion and OETF;
/// otherwise `software_regions` describes that remaining output work.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ColorPipelineDecision {
    pub hw_encode_active: bool,
    pub hw_ctm_active: bool,
    /// A tracked CRTC property could not be cleared or replaced. Presenting a
    /// newly encoded frame while the hardware domain is uncertain would be
    /// worse than retaining the last known-good scanout, so the backend keeps
    /// retrying and suppresses KMS submission until ownership is coherent.
    pub delivery_blocked: bool,
    /// `Some` contains a complete, non-conflicting software delivery plan.
    /// `None` requests the renderer's conservative global-sRGB fallback.
    /// Successful all-CRTC hardware delivery also sets this to `None` because
    /// no shader-side output conversion remains.
    pub software_regions:
        Option<Vec<crate::backend::wayland_udev::color_pipeline::OutputColorRegion>>,
}

/// Per-frame inventory of elements Smithay assembles outside the compositor's
/// common linear-sRGB texture. Keeping the classes explicit makes fallback
/// diagnostics actionable and gives later internalization work one checklist
/// to update instead of another aggregate boolean.
///
/// The recognized wire names live in `api::LINEAR_TAIL_BLOCKER_NAMES`; every
/// variant's `wire_name` must appear in that table (a unit test enforces it).
/// The compositor-owned frame-tail overlays are not listed here: they are
/// typed by `TailOverlayClass` (compositor `tail_domain` module) and merged
/// into the reported inventory by `record_color_delivery_attempt`.
///
/// `CaptureReadback` is retained for name-table compatibility with recorded
/// payloads but is no longer emitted: capture derives from the compositor's
/// explicitly encoded capture view and never constrains the route.
/// `CompositorEncodedTail` is now emitted only when the common-linear target
/// itself is unavailable; visible encoded-only overlays are reported under
/// their own per-class names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinearTailBlocker {
    CompositorEncodedTail,
    CaptureReadback,
    SessionLockSurface,
    DragIcon,
    Cursor,
    TopLayerSurface,
    OverlayLayerSurface,
}

impl LinearTailBlocker {
    /// Stable report order. `CompositorEncodedTail` is owned by the
    /// compositor and prepended by the caller; the plan never sets it.
    const ALL: [Self; 7] = [
        Self::CompositorEncodedTail,
        Self::CaptureReadback,
        Self::SessionLockSurface,
        Self::DragIcon,
        Self::Cursor,
        Self::TopLayerSurface,
        Self::OverlayLayerSurface,
    ];

    const fn wire_name(self) -> &'static str {
        match self {
            Self::CompositorEncodedTail => "compositor_encoded_tail",
            Self::CaptureReadback => "capture_readback",
            Self::SessionLockSurface => "session_lock_surface",
            Self::DragIcon => "drag_icon",
            Self::Cursor => "cursor",
            Self::TopLayerSurface => "top_layer_surface",
            Self::OverlayLayerSurface => "overlay_layer_surface",
        }
    }
}

/// The element classes KMS/Smithay assemble outside the compositor's common
/// linear-sRGB texture. Each class owns exactly one `LinearTailBlocker`, so
/// the assembly gate, the route blocker list, and the IPC diagnostics all
/// read a single enumeration instead of maintaining parallel vocabularies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExternalElementClass {
    /// Pointer cursor, whether drawn from the loaded theme bitmap or from the
    /// procedural software fallback; both sources are equally external.
    Cursor,
    /// Drag-and-drop icon surface tree following the pointer.
    DragIcon,
    /// Session-lock surface tree bound to one output.
    SessionLock,
    /// wlr-layer-shell Top layer surface trees overlapping an output.
    LayerTop,
    /// wlr-layer-shell Overlay layer trees overlapping an output.
    LayerOverlay,
}

impl ExternalElementClass {
    const ALL: [Self; 5] = [
        Self::Cursor,
        Self::DragIcon,
        Self::SessionLock,
        Self::LayerTop,
        Self::LayerOverlay,
    ];

    const fn blocker(self) -> LinearTailBlocker {
        match self {
            Self::Cursor => LinearTailBlocker::Cursor,
            Self::DragIcon => LinearTailBlocker::DragIcon,
            Self::SessionLock => LinearTailBlocker::SessionLockSurface,
            Self::LayerTop => LinearTailBlocker::TopLayerSurface,
            Self::LayerOverlay => LinearTailBlocker::OverlayLayerSurface,
        }
    }

    const fn wire_name(self) -> &'static str {
        self.blocker().wire_name()
    }

    pub(super) const fn index(self) -> usize {
        self as usize
    }

    /// Classes the common-linear adapter can stage into the compositor target.
    /// SessionLock stays external on purpose: a locked session is rare, its
    /// exact-sRGB fallback is visually inconsequential, and the KMS-side
    /// shield + lock-surface assembly remains the single audited occlusion
    /// boundary (lock pixels must provably cover the client scene).
    const fn supports_internalization(self) -> bool {
        !matches!(self, Self::SessionLock)
    }
}

/// What one external element class does on one output for one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExternalElementDisposition {
    /// No pixel of this class reaches the output: nothing is assembled and no
    /// blocker is contributed. This extends the DPMS-off/soft-disabled
    /// precedent to absent sources, uncommitted trees, and off-output
    /// geometry.
    Hidden,
    /// Visible and importable, but KMS assembles it outside the common
    /// linear-sRGB texture because the class was not staged into the
    /// compositor this frame (or cannot be staged at all). It stays a
    /// fail-closed blocker while externally assembled.
    ExternalAssembly,
    /// Visible and staged into the compositor's common linear-sRGB target this
    /// frame: the compositor draws the class through the shared sRGB ingress
    /// before the per-output matrix + OETF, so KMS must not assemble it again
    /// and the class no longer forces the exact-sRGB fallback. The verdict is
    /// only ever applied from a successful staging pass
    /// (`apply_internalized`); it is never a classification outcome.
    Internalized,
    /// Visible, but some content failed the import precheck, so the
    /// common-linear adapter must never internalize this class. It assembles
    /// externally and blocks exactly like `ExternalAssembly`; the split exists
    /// so diagnostics and the adapter precheck share one vocabulary.
    ImportBlocked,
}

impl ExternalElementDisposition {
    /// Whether the KMS element assembly draws the class this frame.
    const fn assembles_externally(self) -> bool {
        matches!(self, Self::ExternalAssembly | Self::ImportBlocked)
    }

    /// Whether the class reaches scanout on this output through either
    /// assembly path — used for surface enter/frame-callback bookkeeping,
    /// which internalized trees still need.
    const fn produces_pixels(self) -> bool {
        !matches!(self, Self::Hidden)
    }

    /// Whether the class forces the exact-sRGB fallback. Internalized classes
    /// go through the common-linear pipeline and therefore do not block it.
    const fn contributes_blocker(self) -> bool {
        matches!(self, Self::ExternalAssembly | Self::ImportBlocked)
    }
}

/// Pure per-class, per-output decision. Invisible elements (absent source or
/// uncommitted tree) never block; every visible element blocks while assembly
/// is external; an import-precheck failure is recorded as `ImportBlocked` so
/// the adapter can never internalize the class silently. `Internalized` is
/// assigned only by `ExternalElementColorPlan::apply_internalized` after a
/// successful staging pass, never here.
fn classify_external_element(
    present: bool,
    drawable: bool,
    importable: bool,
) -> ExternalElementDisposition {
    if !present || !drawable {
        ExternalElementDisposition::Hidden
    } else if importable {
        ExternalElementDisposition::ExternalAssembly
    } else {
        ExternalElementDisposition::ImportBlocked
    }
}

/// Half-open rectangle/output intersection in the global layout space,
/// shared by the color plan and the KMS element assembly so both make the
/// same visibility call. The strict comparisons mirror smithay's
/// `Rectangle::overlaps`; i64 math keeps extreme coordinates from
/// overflowing or saturating differently.
fn rect_overlaps_output(
    rect_loc: (i32, i32),
    rect_size: (i32, i32),
    origin: (i32, i32),
    mode_size: (i32, i32),
) -> bool {
    let (rx, ry) = (i64::from(rect_loc.0), i64::from(rect_loc.1));
    let (rw, rh) = (i64::from(rect_size.0), i64::from(rect_size.1));
    let (ox, oy) = (i64::from(origin.0), i64::from(origin.1));
    let (ow, oh) = (i64::from(mode_size.0), i64::from(mode_size.1));
    rx < ox + ow && ox < rx + rw && ry < oy + oh && oy < ry + rh
}

/// Per-class observation on one output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExternalElementClassPlan {
    disposition: ExternalElementDisposition,
    /// Stable snake_case token stating the visibility/importability basis.
    basis: &'static str,
}

impl ExternalElementClassPlan {
    const HIDDEN: Self = Self {
        disposition: ExternalElementDisposition::Hidden,
        basis: "not_observed",
    };
}

/// One output's slice of the frame's external element plan.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OutputExternalElementPlan {
    output_name: String,
    /// Mirrors the frame loop's participation rule: not DPMS-off and not
    /// soft-disabled. Non-participating outputs assemble nothing and
    /// contribute no blocker.
    participating: bool,
    /// Resolved pointer position when the cursor class assembles on this
    /// output; `None` when the pointer is elsewhere or not representable.
    cursor_position: Option<(i32, i32)>,
    classes: [ExternalElementClassPlan; ExternalElementClass::ALL.len()],
}

impl OutputExternalElementPlan {
    fn new(output_name: String, participating: bool) -> Self {
        let classes = if participating {
            [ExternalElementClassPlan::HIDDEN; ExternalElementClass::ALL.len()]
        } else {
            [ExternalElementClassPlan {
                disposition: ExternalElementDisposition::Hidden,
                basis: "output_not_participating",
            }; ExternalElementClass::ALL.len()]
        };
        Self {
            output_name,
            participating,
            cursor_position: None,
            classes,
        }
    }

    fn observe(
        &mut self,
        class: ExternalElementClass,
        disposition: ExternalElementDisposition,
        basis: &'static str,
    ) {
        self.classes[class.index()] = ExternalElementClassPlan { disposition, basis };
    }

    fn class(&self, class: ExternalElementClass) -> ExternalElementClassPlan {
        self.classes[class.index()]
    }

    /// Whether the KMS element assembly draws this class on this output.
    fn assembles(&self, class: ExternalElementClass) -> bool {
        self.participating && self.class(class).disposition.assembles_externally()
    }

    /// Whether this class produces pixels on this output through either
    /// assembly path. Internalized trees still need output enter/leave and
    /// frame-callback bookkeeping even though KMS no longer draws them.
    fn shows(&self, class: ExternalElementClass) -> bool {
        self.participating && self.class(class).disposition.produces_pixels()
    }

    /// Whether this output contributes the class blocker to the frame.
    fn contributes(&self, class: ExternalElementClass) -> bool {
        self.participating && self.class(class).disposition.contributes_blocker()
    }
}

/// Per-frame plan for the elements KMS/Smithay assembles outside the
/// compositor's common linear-sRGB texture. One derivation feeds three
/// consumers: the KMS element assembly (`render_if_needed`), the color
/// delivery route (`blockers`), and the IPC diagnostics (`class_statuses`).
///
/// Capture/readback is intentionally not part of this plan: screenshots,
/// screencopy and recording read the compositor's explicitly encoded capture
/// view (render.rs section 18c), so their presence never constrains the
/// physical route. `KmsState::capture_readback_pending` still reports pending
/// capture work so the compositor knows when to derive that view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ExternalElementColorPlan {
    cursor: FrameCursor,
    /// The frame's resolved pointer position, shared by cursor placement and
    /// drag-icon placement. `None` fails closed: affected classes report a
    /// blocker but cannot be placed, so nothing is drawn for them.
    cursor_position: Option<(i32, i32)>,
    /// Aligned with `KmsState.outputs` by index.
    outputs: Vec<OutputExternalElementPlan>,
}

impl ExternalElementColorPlan {
    fn output(&self, output_idx: usize) -> Option<&OutputExternalElementPlan> {
        self.outputs.get(output_idx)
    }

    /// Whether the class forces the exact-sRGB fallback on any output. A
    /// visible class no longer blocks once every visible slice of it has been
    /// internalized into the common-linear target.
    fn class_contributes_blocker(&self, class: ExternalElementClass) -> bool {
        self.outputs.iter().any(|output| output.contributes(class))
    }

    /// Whether any output shows the class through either assembly path.
    fn class_produces_pixels(&self, class: ExternalElementClass) -> bool {
        self.outputs.iter().any(|output| output.shows(class))
    }

    pub(super) fn is_safe(&self) -> bool {
        !ExternalElementClass::ALL
            .into_iter()
            .any(|class| self.class_contributes_blocker(class))
    }

    /// Whether internalizing every migratable visible class would leave the
    /// frame linear-tail safe: no visible non-migratable class (session lock)
    /// and no import-blocked tree. Staging costs real GL work, so the frame
    /// loop asks this pure question before paying it.
    pub(super) fn internalization_could_make_safe(&self) -> bool {
        ExternalElementClass::ALL.into_iter().all(|class| {
            if !self.class_produces_pixels(class) {
                return true;
            }
            if !class.supports_internalization() {
                return false;
            }
            self.outputs.iter().all(|output| {
                !output.participating
                    || output.class(class).disposition != ExternalElementDisposition::ImportBlocked
            })
        })
    }

    /// Flip every `ExternalAssembly` output of the flagged classes to
    /// `Internalized`. The verdict comes from the staging pass that actually
    /// imported the class content and handed it to the compositor; `Hidden`
    /// and `ImportBlocked` entries are never rewritten, so a class whose
    /// staging failed (bit left clear) keeps its blocker and pulls the frame
    /// back to the exact-sRGB path.
    fn apply_internalized(&mut self, classes: &[bool; ExternalElementClass::ALL.len()]) {
        for class in ExternalElementClass::ALL {
            if !classes[class.index()] {
                continue;
            }
            for output in &mut self.outputs {
                if output.class(class).disposition == ExternalElementDisposition::ExternalAssembly {
                    let basis = output.class(class).basis;
                    output.observe(class, ExternalElementDisposition::Internalized, basis);
                }
            }
        }
    }

    /// Frame-level blocker list in stable `LinearTailBlocker::ALL` order. Only
    /// the KMS-assembled element classes appear here; the compositor-owned
    /// frame tail is merged in by `record_color_delivery_attempt`, and capture
    /// no longer blocks (it reads the independent encoded capture view).
    pub(super) fn blockers(&self) -> Vec<LinearTailBlocker> {
        LinearTailBlocker::ALL
            .into_iter()
            .filter(|blocker| match blocker {
                // The compositor reports its own encoded tail separately.
                LinearTailBlocker::CompositorEncodedTail => false,
                // Legacy name, retained for recorded payloads: capture derives
                // from the independent encoded view and never blocks.
                LinearTailBlocker::CaptureReadback => false,
                class_blocker => ExternalElementClass::ALL.into_iter().any(|class| {
                    class.blocker() == *class_blocker && self.class_contributes_blocker(class)
                }),
            })
            .collect()
    }

    /// Per-class diagnostic view for the render-decision IPC.
    pub(super) fn class_statuses(&self) -> Vec<crate::backend::api::ExternalElementClassStatus> {
        ExternalElementClass::ALL
            .into_iter()
            .map(|class| {
                let shown_outputs: Vec<&OutputExternalElementPlan> = self
                    .outputs
                    .iter()
                    .filter(|output| output.shows(class))
                    .collect();
                let visible = !shown_outputs.is_empty();
                let importable = visible
                    && shown_outputs.iter().all(|output| {
                        output.class(class).disposition != ExternalElementDisposition::ImportBlocked
                    });
                // Staging is all-or-nothing per class per frame, so a visible
                // class is either fully internalized or fully external.
                let internalized = visible
                    && shown_outputs.iter().all(|output| {
                        output.class(class).disposition == ExternalElementDisposition::Internalized
                    });
                let blocked = self.class_contributes_blocker(class);
                let basis = shown_outputs
                    .first()
                    .map(|output| output.class(class).basis)
                    .or_else(|| {
                        self.outputs
                            .iter()
                            .find(|output| output.participating)
                            .map(|output| output.class(class).basis)
                    })
                    .unwrap_or("no_participating_output");
                crate::backend::api::ExternalElementClassStatus {
                    class: class.wire_name().to_owned(),
                    visible,
                    importable,
                    assembly: if !visible {
                        "none"
                    } else if internalized {
                        "common_linear"
                    } else {
                        "kms_external"
                    }
                    .to_owned(),
                    blocker: blocked.then(|| class.wire_name().to_owned()),
                    outputs: shown_outputs
                        .iter()
                        .map(|output| output.output_name.clone())
                        .collect(),
                    basis: basis.to_owned(),
                }
            })
            .collect()
    }
}

/// Whether a class is worth staging into the common-linear target this frame:
/// at least one participating output assembles it externally, and no output
/// reports it import-blocked (an import-blocked tree anywhere keeps the whole
/// class external, matching the precheck's hard-blocker contract).
fn class_is_staging_candidate(
    plan: &ExternalElementColorPlan,
    class: ExternalElementClass,
) -> bool {
    let mut any_assembly = false;
    for output in &plan.outputs {
        if !output.participating {
            continue;
        }
        match output.class(class).disposition {
            ExternalElementDisposition::ExternalAssembly => any_assembly = true,
            ExternalElementDisposition::ImportBlocked => return false,
            _ => {}
        }
    }
    any_assembly
}

/// Commit or discard a staging outcome. The internalized dispositions are
/// applied only when the resulting plan is linear-tail safe; otherwise the
/// untouched plan keeps every blocker, the frame takes the exact-sRGB
/// fallback, and KMS assembles every class as before (fail-closed: no element
/// is dropped and no frame mixes color domains).
pub(super) fn commit_staged_internalization(
    plan: &ExternalElementColorPlan,
    staged_classes: &[bool; ExternalElementClass::ALL.len()],
) -> (ExternalElementColorPlan, bool) {
    let mut trial = plan.clone();
    trial.apply_internalized(staged_classes);
    if trial.is_safe() {
        (trial, true)
    } else {
        (plan.clone(), false)
    }
}

/// Which external element classes the compositor's current output texture
/// already carries, written after every successful composited frame. The KMS
/// assembly consults it so an internalized class is never drawn twice; the
/// texture identity check pins the verdict to exactly the framebuffer it
/// describes, so a recreated/resized compositor silently reverts to external
/// assembly until its first staged frame lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct InternalizedExternalFrame {
    texture_id: u32,
    generation: u64,
    classes: [bool; ExternalElementClass::ALL.len()],
}

impl InternalizedExternalFrame {
    pub(super) fn new(
        texture_id: u32,
        generation: u64,
        classes: [bool; ExternalElementClass::ALL.len()],
    ) -> Self {
        Self {
            texture_id,
            generation,
            classes,
        }
    }

    /// Apply this verdict to a freshly derived plan when — and only when —
    /// the compositor texture about to be wrapped is the one the verdict
    /// describes.
    fn apply_to_plan(&self, plan: &mut ExternalElementColorPlan, texture_id: u32, generation: u64) {
        if compositor_output_texture_identity_matches(
            texture_id,
            generation,
            self.texture_id,
            self.generation,
        ) {
            plan.apply_internalized(&self.classes);
        }
    }
}

/// Per-surface wp-color-management descriptions, snapshotted once per staging
/// pass so a mid-frame commit cannot make the frame disagree with itself.
type SurfaceColorDescriptions = std::collections::HashMap<
    wayland_server::backend::ObjectId,
    crate::backend::color_policy::ParametricParams,
>;

/// Result of `KmsState::stage_external_elements_for_linear`: the compositor
/// draw list (back-to-front) plus the per-class verdict of which classes were
/// fully staged. A class bit is set only when every visible instance of the
/// class was imported and composited successfully.
pub(super) struct StagedExternalElements {
    pub draws: Vec<super::super::compositor::ExternalElementVisual>,
    pub classes: [bool; ExternalElementClass::ALL.len()],
}

/// Committed-content summary of one external surface tree. `drawable` counts
/// surfaces whose committed buffer produces render content; `unimportable`
/// counts drawable surfaces whose buffer fails the import precheck.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SurfaceTreeContent {
    drawable: u32,
    unimportable: u32,
}

impl SurfaceTreeContent {
    fn has_drawable(&self) -> bool {
        self.drawable > 0
    }

    fn all_importable(&self) -> bool {
        self.unimportable == 0
    }
}

/// Whether a committed buffer can become a GL texture in this renderer. Shm,
/// single-pixel, and EGL-reader buffers import through the renderer's
/// standard paths; dmabuf buffers import when their format is in the EGL
/// texture-format set; unmanaged buffers fail closed. This is a plan-time
/// precheck — the assembly's actual GL import remains the final word.
fn buffer_import_supported(buffer: &WlBuffer, dmabuf_texture_formats: &FormatSet) -> bool {
    use smithay::backend::allocator::Buffer as _;
    use smithay::backend::renderer::{BufferType, buffer_type};
    match buffer_type(buffer) {
        // `buffer_type` only reports managed buffers, so any other variant is
        // backed by a smithay import path.
        Some(BufferType::Shm) | Some(BufferType::SinglePixel) => true,
        Some(BufferType::Dma) => {
            get_dmabuf(buffer).is_ok_and(|dmabuf| dmabuf_texture_formats.contains(&dmabuf.format()))
        }
        Some(_) => true,
        None => false,
    }
}

/// Walk one external surface tree the same way the element assembly does,
/// counting drawable and import-failing surfaces for the color plan.
fn summarize_external_surface_tree(
    surface: &WlSurface,
    dmabuf_texture_formats: &FormatSet,
) -> SurfaceTreeContent {
    let mut content = SurfaceTreeContent::default();
    with_surface_tree_downward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_child_surface, child_states, _| {
            let data = child_states.data_map.get::<RendererSurfaceStateUserData>();
            let Some(data) = data else {
                return;
            };
            let data = data.lock_safe();
            if data.view().is_none() {
                return;
            }
            content.drawable += 1;
            // A view without a buffer should be impossible; fail closed.
            let importable = data
                .buffer()
                .is_some_and(|buffer| buffer_import_supported(buffer, dmabuf_texture_formats));
            if !importable {
                content.unimportable += 1;
            }
        },
        |_, _, _| true,
    );
    content
}

fn rounded_pointer_location(x: f64, y: f64) -> Option<(i32, i32)> {
    if !x.is_finite()
        || !y.is_finite()
        || x.round() < f64::from(i32::MIN)
        || x.round() > f64::from(i32::MAX)
        || y.round() < f64::from(i32::MIN)
        || y.round() > f64::from(i32::MAX)
    {
        return None;
    }
    Some((x.round() as i32, y.round() as i32))
}

fn point_in_output(point: (i32, i32), origin: (i32, i32), mode_size: (i32, i32)) -> bool {
    let (width, height) = mode_size;
    if width <= 0 || height <= 0 {
        return false;
    }
    let (x, y) = (i64::from(point.0), i64::from(point.1));
    let (ox, oy) = (i64::from(origin.0), i64::from(origin.1));
    x >= ox && y >= oy && x < ox + i64::from(width) && y < oy + i64::from(height)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PreparedColorDelivery {
    route: &'static str,
    working_space: &'static str,
    targets_output_profile: bool,
    fallback_reason: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ColorDeliveryPlan {
    policy_sequence: u64,
    route: String,
    working_space: String,
    target_transfer_function: String,
    target_primaries: String,
    hdr_metadata_active: bool,
    colorspace_signal: String,
    fallback_reason: Option<String>,
}

/// Keep the effective panel profile and the bytes used to create its DRM
/// property together. Reprobes and config changes can race queued frames.
#[derive(Debug)]
pub(super) struct HdrOutputProfile {
    caps: EdidHdrCapabilities,
    blob: [u8; 32],
}

impl HdrOutputProfile {
    fn from_edid(mut caps: EdidHdrCapabilities, configured_peak: f32) -> Option<Self> {
        if !caps.supports_pq && !caps.supports_hlg {
            return None;
        }
        // Freeze the same whole-nit fallback and wire precision for the
        // compositor's render target, the connector and Wayland clients.
        let peak = if caps.max_luminance_nits > 0.0 && caps.max_luminance_nits.is_finite() {
            caps.max_luminance_nits
        } else {
            configured_peak
        };
        // ST 2084 cannot carry a brighter mastering peak. Keep a raw
        // capability probe separate from this effective frame profile.
        let peak = if caps.supports_pq {
            peak.min(crate::backend::wayland_udev::color_pipeline::PQ_MAX_LUMINANCE_NITS)
        } else {
            peak
        };
        let peak = peak.round() as u16;
        caps.max_luminance_nits = f32::from(peak);
        caps.min_luminance_nits =
            f32::from((caps.min_luminance_nits * 10_000.0).round() as u16) / 10_000.0;
        caps.max_frame_average_nits =
            f32::from((caps.max_frame_average_nits.round() as u16).min(peak));
        let blob = crate::backend::hdr_metadata::build_from_edid(&caps, peak);
        Some(Self { caps, blob })
    }
}

#[derive(Clone, Debug)]
struct FrameColorTransaction {
    generation: u64,
    hdr: Option<EdidHdrCapabilities>,
}

impl FrameColorTransaction {
    fn is_reliable_observation(&self, uncertain: bool, timestamp_available: bool) -> bool {
        // The accepted queued framebuffer describes current scanout even if a
        // newer desired generation was staged while this frame was pending.
        !uncertain && timestamp_available
    }

    fn fulfills_desired(&self, desired: u64) -> bool {
        self.generation == desired
    }
}

#[derive(Debug)]
struct QueuedFrameData {
    /// Actual client plane assignment for this specific framebuffer.
    scanout_window: Option<u64>,
    scanout_fallback: Option<&'static str>,
    scanout_sync: Option<PrimeSync>,
    presentation: Option<PresentationBatch<PresentationFeedbackCallback>>,
    presentation_generation: Option<u64>,
    color_transaction: Option<FrameColorTransaction>,
    companion: Option<crate::backend::compositor_common::companion_scene::FrameEvidence>,
    color_delivery: Option<ColorDeliveryPlan>,
}

#[derive(Clone, Copy, Debug)]
struct FrameQueueBoundary {
    monotonic: std::time::Duration,
    realtime: std::time::SystemTime,
    /// Only the accepted submission can establish the client's period.
    refresh: Refresh,
    watchdog_repolled: bool,
}

impl FrameQueueBoundary {
    fn now() -> Self {
        Self {
            monotonic: Clock::<Monotonic>::new().now().into(),
            realtime: std::time::SystemTime::now(),
            refresh: Refresh::Unknown,
            watchdog_repolled: false,
        }
    }

    /// Leave events for Smithay. Readability may belong to another CRTC,
    /// so a submission gets at most one extra dispatch before recovery.
    fn repoll_readable(&mut self, device: &impl std::os::fd::AsFd) -> bool {
        use nix::poll::{PollFd, PollFlags, poll};

        if self.watchdog_repolled {
            return false;
        }
        let mut fds = [PollFd::new(device.as_fd(), PollFlags::POLLIN)];
        self.watchdog_repolled =
            matches!(poll(&mut fds, 0u8), Ok(1)) && fds[0].revents() == Some(PollFlags::POLLIN);
        self.watchdog_repolled
    }
}

/// The 16 ms retry fallback is never a measured mode. An asynchronous
/// replacement need not coincide with vblank even on a fixed-rate panel.
fn presentation_refresh(
    period: Option<std::time::Duration>,
    outcome: FrameSubmission,
    fixed: bool,
) -> Refresh {
    if fixed
        && matches!(
            outcome,
            FrameSubmission::Synchronous | FrameSubmission::AsyncFallback(_)
        )
        && let Some(period) = period
        && (1..=u128::from(u32::MAX)).contains(&period.as_nanos())
    {
        Refresh::Fixed(period)
    } else {
        Refresh::Unknown
    }
}

fn monotonic_ns() -> u64 {
    let time: std::time::Duration = Clock::<Monotonic>::new().now().into();
    time.as_nanos().min(u128::from(u64::MAX)) as u64
}

fn vblank_is_not_older_than_queue(
    metadata: Option<&DrmEventMetadata>,
    boundary: FrameQueueBoundary,
) -> bool {
    metadata.is_some_and(|metadata| match metadata.time {
        smithay::backend::drm::DrmEventTime::Monotonic(time) => time >= boundary.monotonic,
        smithay::backend::drm::DrmEventTime::Realtime(time) => time >= boundary.realtime,
    })
}

fn frame_watchdog_timeout(refresh_interval: std::time::Duration) -> std::time::Duration {
    (refresh_interval * 5).max(std::time::Duration::from_millis(100))
}

fn frame_watchdog_remaining(
    refresh_interval: std::time::Duration,
    pending_for: std::time::Duration,
) -> std::time::Duration {
    frame_watchdog_timeout(refresh_interval).saturating_sub(pending_for)
}

/// Evidence from one accepted framebuffer. Lock confirmation also works
/// on DRM realtime clocks. A companion ticket needs a monotonic serial.
struct SubmittedFrameObservation {
    lock_epoch: Option<u64>,
    companion: Option<(
        crate::backend::compositor_common::companion_scene::FrameEvidence,
        u64,
    )>,
    color_delivery: Option<ColorDeliveryPlan>,
}

fn submitted_frame_observation(
    submitted: Option<QueuedFrameData>,
    hardware_frame_matched: bool,
    lock_epoch: Option<u64>,
    monotonic_time: Option<std::time::Duration>,
) -> Option<SubmittedFrameObservation> {
    let frame = submitted.filter(|_| hardware_frame_matched)?;
    Some(SubmittedFrameObservation {
        lock_epoch,
        companion: frame
            .companion
            .zip(monotonic_time)
            .map(|(ticket, time)| (ticket, time.as_nanos().min(u64::MAX as u128) as u64)),
        color_delivery: frame.color_delivery,
    })
}

#[derive(Clone, Debug)]
struct LastColorDelivery {
    presentation: crate::backend::api::ColorDeliveryPresentationStatus,
    received_at: std::time::Instant,
}

#[derive(Clone, Debug, Default)]
struct OutputColorDeliveryTracker {
    last_success: Option<LastColorDelivery>,
}

impl OutputColorDeliveryTracker {
    fn invalidate(&mut self) {
        self.last_success = None;
    }

    /// Promote user data returned by Smithay for the frame acknowledged at the
    /// backend's presentation-completion boundary.
    fn present(
        &mut self,
        plan: Option<ColorDeliveryPlan>,
        generation: &mut u64,
        presented_at: Option<std::time::Duration>,
        received_at: std::time::Instant,
    ) -> bool {
        let Some(plan) = plan else {
            return false;
        };
        *generation = generation.saturating_add(1);
        self.last_success = Some(LastColorDelivery {
            presentation: crate::backend::api::ColorDeliveryPresentationStatus {
                generation: *generation,
                policy_sequence: plan.policy_sequence,
                route: plan.route,
                working_space: plan.working_space,
                target_transfer_function: plan.target_transfer_function,
                target_primaries: plan.target_primaries,
                hdr_metadata_active: plan.hdr_metadata_active,
                colorspace_signal: plan.colorspace_signal,
                fallback_reason: plan.fallback_reason,
                presented_at_monotonic_ms: presented_at
                    .map(|time| time.as_millis().min(u128::from(u64::MAX)) as u64),
                presented_ago_ms: Some(0),
            },
            received_at,
        });
        true
    }

    fn last_success_status(
        &self,
        now: std::time::Instant,
    ) -> Option<crate::backend::api::ColorDeliveryPresentationStatus> {
        self.last_success.as_ref().map(|last| {
            let mut presentation = last.presentation.clone();
            presentation.presented_ago_ms = Some(
                now.duration_since(last.received_at)
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            );
            presentation
        })
    }
}

fn prepared_color_delivery(
    decision: &ColorPipelineDecision,
    linear_tail_safe: bool,
    scene_linear_active: bool,
) -> PreparedColorDelivery {
    if decision.delivery_blocked {
        return PreparedColorDelivery {
            route: "hold_last_success",
            working_space: "unknown",
            targets_output_profile: false,
            fallback_reason: Some("kms_color_state_unresolved"),
        };
    }
    if !scene_linear_active {
        return PreparedColorDelivery {
            route: "legacy_encoded_srgb",
            working_space: "legacy_encoded_srgb",
            targets_output_profile: false,
            fallback_reason: Some("scene_linear_target_inactive"),
        };
    }
    if !linear_tail_safe {
        return PreparedColorDelivery {
            route: "global_srgb_fallback",
            working_space: "encoded_srgb",
            targets_output_profile: false,
            fallback_reason: Some("linear_tail_unsafe"),
        };
    }
    if decision.hw_encode_active && decision.hw_ctm_active {
        return PreparedColorDelivery {
            route: "kms_ctm_gamma_lut",
            working_space: "normalized_linear_srgb",
            targets_output_profile: true,
            fallback_reason: None,
        };
    }
    if decision.software_regions.is_some() {
        return PreparedColorDelivery {
            route: "software_per_output_regions",
            working_space: "normalized_linear_srgb",
            targets_output_profile: true,
            fallback_reason: None,
        };
    }
    PreparedColorDelivery {
        route: "global_srgb_fallback",
        working_space: "encoded_srgb",
        targets_output_profile: false,
        fallback_reason: Some("unsupported_output_topology"),
    }
}

fn legacy_color_delivery_attempt_needed(current: Option<&PreparedColorDelivery>) -> bool {
    !current.is_some_and(|prepared| prepared.route == "legacy_encoded_srgb")
}

fn transfer_kind_name(
    transfer: crate::backend::wayland_udev::color_pipeline::TransferKind,
) -> String {
    use crate::backend::wayland_udev::color_pipeline::TransferKind;
    match transfer {
        TransferKind::Linear => "linear".into(),
        TransferKind::Power { gamma_x10000 } => format!("power_{gamma_x10000}"),
        TransferKind::Bt1886 => "bt1886".into(),
        TransferKind::Gamma22 => "gamma22".into(),
        TransferKind::St2084Pq => "st2084_pq".into(),
        TransferKind::Hlg => "hlg".into(),
        TransferKind::Srgb => "srgb".into(),
    }
}

fn output_primaries_name_for_target(profile: Option<&EdidHdrCapabilities>) -> String {
    let params = crate::backend::wayland_udev::color_management::params_for_output_target(profile);
    match params.primaries_named {
        Some(1) => "srgb".into(),
        Some(6) => "bt2020".into(),
        Some(value) => format!("named_{value}"),
        None if params.primaries.is_some() => "custom".into(),
        None => "srgb".into(),
    }
}

const fn client_direct_scanout_presented(
    direct_scanout_eligible: bool,
    primary_plane_is_element: bool,
) -> bool {
    // A policy candidate is not an observation. Smithay may still fall back to
    // a swapchain composition when KMS rejects the client buffer.
    direct_scanout_eligible && primary_plane_is_element
}

const fn direct_scanout_allowed_for_color_retry(
    policy_eligible: bool,
    color_delivery_retry_required: bool,
) -> bool {
    // Force one swapchain-backed frame after an uncertain observation. A
    // static direct-scanout element may otherwise produce no new commit even
    // when the swapchain damage history is reset.
    policy_eligible && !color_delivery_retry_required
}

/// Why a frame is not presented the way a tearing client asked for it.
/// First blocker wins, in the order [`presentation_plan`] tests them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PresentationBlocker {
    /// The output is off, soft-disabled, or the session is not active.
    OutputNotPresenting,
    /// `behavior.wayland_enable_tearing_control` is off, so no client can
    /// have asked in the first place.
    TearingControlDisabled,
    /// Nobody asked. Not a fault — the common case.
    NoClientAskedToTear,
    /// The frame needs composition: a cursor, an overlay or layer surface, an
    /// effect, the system UI, a recording, or simply more than one window.
    /// Exactly the direct-scanout policy's own verdict.
    CompositedFrameRequired,
    /// A colour-delivery observation retry needs one guaranteed swapchain
    /// commit; a tearing flip must not defeat it.
    ColorDeliveryRetryPending,
    /// A CRTC property transition needs a synchronous atomic request.
    VrrChangePending,
    /// The surface has pending state, so Smithay's next submission takes the
    /// modesetting `commit` branch rather than `page_flip`. Async flips apply
    /// only to the latter.
    ModesetCommitPending,
    /// The kernel driver does not advertise `DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP`.
    DriverCannotFlipAsync,
    /// Legacy DRM has no atomic async submission path.
    SubmissionCannotRequestAsyncFlip,
    AsyncFlipDisabled,
    NoMatchingPrimary,
    PlaneStateChanged,
    AsyncFlipRejected,
    AsyncCompletionTimeout,
    FrameNotSubmitted,
    SubmissionDeferred,
}

impl PresentationBlocker {
    /// Stable snake_case name for IPC.
    pub(super) const fn wire_name(self) -> &'static str {
        match self {
            Self::OutputNotPresenting => "output_not_presenting",
            Self::TearingControlDisabled => "tearing_control_disabled",
            Self::NoClientAskedToTear => "no_client_asked_to_tear",
            Self::CompositedFrameRequired => "composited_frame_required",
            Self::ColorDeliveryRetryPending => "color_delivery_retry_pending",
            Self::VrrChangePending => "vrr_change_pending",
            Self::ModesetCommitPending => "modeset_commit_pending",
            Self::DriverCannotFlipAsync => "driver_cannot_flip_async",
            Self::SubmissionCannotRequestAsyncFlip => "submission_cannot_request_async_flip",
            Self::AsyncFlipDisabled => "async_flip_disabled",
            Self::NoMatchingPrimary => "no_matching_primary",
            Self::PlaneStateChanged => "plane_state_changed",
            Self::AsyncFlipRejected => "async_flip_rejected",
            Self::AsyncCompletionTimeout => "async_completion_timeout",
            Self::FrameNotSubmitted => "frame_not_submitted",
            Self::SubmissionDeferred => "submission_deferred",
        }
    }
}

/// Everything the per-output presentation decision reads, as plain data, so
/// the whole policy is unit tested without a DRM device. Every field has one
/// producer, named in its comment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PresentationEvidence {
    /// `behavior.vrr_enabled`.
    pub vrr_configured: bool,
    /// `DrmCompositor::vrr_supported(connector) == VrrSupport::Supported`.
    /// `RequiresModeset` deliberately does not count: Smithay's `use_vrr`
    /// falls back to a modesetting test commit there and leaves the surface
    /// with pending state, turning the next frame into a full commit.
    pub vrr_supported_without_modeset: bool,
    /// `behavior.wayland_enable_tearing_control` (the protocol global).
    pub tearing_control_enabled: bool,
    /// The window that owns this output has a committed `Async` hint.
    pub client_asked_to_tear: bool,
    /// `DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP`, probed once per device.
    pub driver_supports_async_flip: bool,
    /// A mapped fullscreen window covers this output — a containment test,
    /// not the direct-scanout verdict.
    ///
    /// VRR follows the *content*, and a cursor is not content: reading the
    /// scanout verdict here meant a cursor appearing over a fullscreen game
    /// turned adaptive sync off and its auto-hide turned it back on, at the
    /// cost of a mode-size dumb buffer and a test commit each way. That
    /// verdict is also global in its window test, so a second, idle head
    /// would inherit "one fullscreen window exists" and get VRR while
    /// showing a static screen.
    pub fullscreen_client_covers_output: bool,
    /// A lock replaces the visible scene even if the game remains mapped.
    pub lock_covers_output: bool,
    /// The direct-scanout policy's verdict for this output: no cursor, no
    /// overlay or layer surface, no effect, no system UI, no recording.
    /// Tearing needs it — an async flip is a primary-plane-only, no-modeset
    /// commit — where VRR does not.
    pub composited_frame_required: bool,
    /// A colour-delivery observation retry is in flight for this output.
    pub color_delivery_retry_required: bool,
    /// `DrmSurface::commit_pending()` — the next submission is a modesetting
    /// commit, not a page flip.
    pub commit_pending: bool,
    /// The output is on, not soft-disabled, and the session is active.
    pub output_presenting: bool,
    /// Separate user opt-in from advertising the hint protocol.
    pub allow_async_flip: bool,
    /// The submission path can request a local atomic primary replacement.
    pub submission_supports_async_flip: bool,
    /// A runtime override from `set_vrr`. Auto follows the content policy.
    pub vrr_override: Option<bool>,
}

/// What the presentation policy decided for one output this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PresentationPlan {
    /// What `VRR_ENABLED` should be for this output. Applied through
    /// Smithay's own `use_vrr` so it survives the next page flip — writing
    /// the property directly does not, because Smithay re-asserts its cached
    /// value in every atomic request it builds.
    pub vrr: bool,
    /// No blocker permits attempting an async flip after plane assignment.
    /// The queue result alone determines whether one was actually issued.
    pub blocker: Option<PresentationBlocker>,
}

/// Decide how one output presents this frame.
///
/// VRR and tearing are separate mechanisms reading overlapping evidence, and
/// the difference matters. VRR follows the *content*: a fullscreen client
/// covering a live output gets an adaptive refresh rate, a static desktop
/// does not (it makes some panels flicker), and a cursor moving over the game
/// changes nothing — flipping adaptive sync with cursor visibility is both a
/// user-visible refresh renegotiation and a mode-size buffer allocation each
/// way. Tearing additionally needs the frame to be uncomposited, because an
/// async flip is a primary-plane-only, no-modeset commit; it is refused for a
/// list of reasons the caller reports one at a time.
pub(super) const fn presentation_plan(e: &PresentationEvidence) -> PresentationPlan {
    // Hardware capability and the output being alive bound VRR in every case;
    // an explicit request overrides only the content half.
    let vrr_possible = e.vrr_supported_without_modeset && e.output_presenting;
    let vrr = match e.vrr_override {
        Some(forced) => vrr_possible && forced,
        None => {
            vrr_possible
                && e.vrr_configured
                && e.fullscreen_client_covers_output
                && !e.lock_covers_output
        }
    };

    // Hardware and configuration take precedence over content blockers.
    let blocker = if !e.output_presenting {
        Some(PresentationBlocker::OutputNotPresenting)
    } else if !e.tearing_control_enabled {
        Some(PresentationBlocker::TearingControlDisabled)
    } else if !e.submission_supports_async_flip {
        Some(PresentationBlocker::SubmissionCannotRequestAsyncFlip)
    } else if !e.driver_supports_async_flip {
        Some(PresentationBlocker::DriverCannotFlipAsync)
    } else if !e.allow_async_flip {
        Some(PresentationBlocker::AsyncFlipDisabled)
    } else if !e.client_asked_to_tear {
        Some(PresentationBlocker::NoClientAskedToTear)
    } else if !e.fullscreen_client_covers_output
        || e.lock_covers_output
        || e.composited_frame_required
    {
        Some(PresentationBlocker::CompositedFrameRequired)
    } else if e.color_delivery_retry_required {
        Some(PresentationBlocker::ColorDeliveryRetryPending)
    } else if e.commit_pending {
        Some(PresentationBlocker::ModesetCommitPending)
    } else {
        None
    };

    PresentationPlan { vrr, blocker }
}

/// The render card's async capability says nothing about the receiving
/// driver, even when its primary plane accepts a client buffer directly.
const fn async_submission_available(atomic: bool, cross_device: bool) -> bool {
    atomic && !cross_device
}

fn primary_format_compatible(client: Fourcc, swapchain: Fourcc) -> bool {
    let depth = scanout_format_channel_bits(client);
    matches!(depth, Some(8 | 10)) && depth == scanout_format_channel_bits(swapchain)
}

/// The whole root must be declared opaque. For AR30 this is only the
/// client-side check. The secondary exporter also requires an XR30 FB.
fn pq_primary_source_format(code: Fourcc) -> bool {
    matches!(code, Fourcc::Xrgb2101010 | Fourcc::Argb2101010)
}

fn frame_flags_for_color_delivery(
    color_delivery_retry_required: bool,
    manual_surface_path: bool,
    approved_primary: Option<Fourcc>,
    swapchain: Fourcc,
) -> FrameFlags {
    // Retries need a guaranteed swapchain commit even for an unchanged
    // fullscreen client buffer. Raw surfaces must never bypass the policy.
    if color_delivery_retry_required {
        FrameFlags::empty()
    } else if let Some(client) = approved_primary {
        // An opaque XRGB client may replace an ARGB swapchain (or vice
        // versa). Permit the kernel to test non-identical formats and
        // modifiers only at the same, known RGB precision.
        if primary_format_compatible(client, swapchain) {
            // ANY relaxes the format check but does not, by itself, pass
            // Smithay's initial ALLOW_SCANOUT mask.
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
        } else {
            FrameFlags::empty()
        }
    } else if manual_surface_path {
        FrameFlags::empty()
    } else {
        // A compositor frame may still use the cursor plane. Never let a
        // client layer bypass the fullscreen policy via an overlay.
        FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
    }
}

/// A rendered element proves import into this renderer succeeded. As in
/// Smithay's single-renderer example, supply a missing import hint only
/// after import. A conflicting hint remains untouched. The GBM exporter
/// and the kernel still have to accept the actual framebuffer.
fn imported_primary_format(
    renderer: &mut GlesRenderer,
    elements: &[KmsRenderElement],
    surface: &WlSurface,
    node: Option<DrmNode>,
) -> Option<(Fourcc, PrimeSync)> {
    use smithay::backend::allocator::Buffer as _;
    let node = node?;
    let id = Id::from_wayland_resource(surface);
    let element = elements.iter().find(|element| element.id() == &id)?;
    let UnderlyingStorage::Wayland(buffer) = element.underlying_storage(renderer)? else {
        return None;
    };
    let dmabuf = get_dmabuf(buffer).ok()?;
    if dmabuf.node().is_none() {
        dmabuf.set_node(node);
    }
    let sync = if buffer.acquire_point().is_some() {
        PrimeSync::ClientAcquire
    } else {
        PrimeSync::ClientImplicit
    };
    (dmabuf.node() == Some(node)).then(|| (dmabuf.format().code, sync))
}

/// Whether a `use_vrr` that reported success got there through Smithay's
/// modeset fallback: its non-modeset TEST_ONLY failed, the ALLOW_MODESET
/// test passed, and only `pending` was updated — so the surface now has
/// pending state and the next submission is a full modesetting commit.
/// `commit_pending` flipping from clear to set across the call is the only
/// evidence of that available to the caller.
pub(super) const fn vrr_toggle_needed_a_modeset(
    commit_pending_before: bool,
    commit_pending_after: bool,
) -> bool {
    !commit_pending_before && commit_pending_after
}

/// What `get_wayland_status` `outputs[].vrr.supported` reports. The CRTC
/// exposing `VRR_ENABLED` is necessary but not sufficient — every amdgpu/i915
/// CRTC has it whatever panel is attached — so the report reads the same
/// probe the `Backend::set_vrr_enabled` gate reads, and cannot invite a
/// command it would then refuse.
pub(super) const fn reported_vrr_supported(
    crtc_has_vrr_property: bool,
    vrr_supported_without_modeset: bool,
) -> bool {
    crtc_has_vrr_property && vrr_supported_without_modeset
}

/// VRR needs containment, whereas a single overlapping pixel from another
/// window (including its border) can rule out a compositor bypass. Both use
/// the same global physical coordinates as the output texture slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputCoverage {
    Disjoint,
    Intersects,
    Covers,
    Unknown,
}

fn output_coverage(
    window: crate::backend::api::Geometry,
    origin: (i32, i32),
    mode: (i32, i32),
) -> OutputCoverage {
    if window.w == 0 || window.h == 0 || mode.0 <= 0 || mode.1 <= 0 {
        return OutputCoverage::Unknown;
    }
    let (x, y) = (i64::from(window.x), i64::from(window.y));
    let (right, bottom) = (x + i64::from(window.w), y + i64::from(window.h));
    let border = i64::from(window.border);
    let (ox, oy) = (i64::from(origin.0), i64::from(origin.1));
    let (end_x, end_y) = (ox + i64::from(mode.0), oy + i64::from(mode.1));
    if x <= ox && y <= oy && right >= end_x && bottom >= end_y {
        OutputCoverage::Covers
    } else if x - border < end_x
        && ox < right + border
        && y - border < end_y
        && oy < bottom + border
    {
        OutputCoverage::Intersects
    } else {
        OutputCoverage::Disjoint
    }
}

/// Destination in the native WM's physical pixel domain. A committed
/// viewport is authoritative even while xdg configure/ack is in flight.
fn committed_root_rect(
    geometry: &crate::backend::api::Geometry,
    states: &smithay::wayland::compositor::SurfaceData,
) -> Option<(i32, i32, u32, u32)> {
    let data = states.data_map.get::<RendererSurfaceStateUserData>()?;
    let view = data.lock_safe().view()?;
    let mut shell = states.cached_state.get::<SurfaceCachedState>();
    let offset = shell
        .current()
        .geometry
        .map(|rect| rect.loc)
        .unwrap_or_default();
    Some((
        geometry
            .x
            .checked_sub(offset.x)?
            .checked_add(view.offset.x)?,
        geometry
            .y
            .checked_sub(offset.y)?
            .checked_add(view.offset.y)?,
        u32::try_from(view.dst.w).ok()?,
        u32::try_from(view.dst.h).ok()?,
    ))
}

fn scanout_rect_matches(
    layout: crate::backend::api::Geometry,
    committed: Option<(i32, i32, u32, u32)>,
    origin: (i32, i32),
    mode: (i32, i32),
) -> bool {
    mode.0 > 0
        && mode.1 > 0
        && (layout.x, layout.y) == origin
        && (layout.w, layout.h) == (mode.0 as u32, mode.1 as u32)
        && committed == Some((layout.x, layout.y, layout.w, layout.h))
}

/// Only one opaque committed root in the verified output coordinate
/// domain may replace the composited scene. In particular a fullscreen
/// configure is not evidence that a client has resized its buffer yet.
fn committed_primary_blocker(
    state: &crate::backend::wayland::state::JwmWaylandState,
    win: WindowId,
    output: &KmsOutputState,
    node: Option<DrmNode>,
    matching_pq: bool,
) -> Option<&'static str> {
    use smithay::backend::allocator::Buffer as _;
    const GEOMETRY: Option<&str> = Some("committed opaque surface does not match output");
    if output.cross_device
        && ((!matching_pq && !output.stable_sdr()) || output.redraw.retry.retrying())
    {
        return Some("secondary scanout needs stable color and a healthy queue");
    }
    let Some(node) = node else {
        return Some("scanout device is unknown");
    };
    let Some(geometry) = state.window_geometry.get(&win) else {
        return GEOMETRY;
    };
    if output.output.current_transform() != Transform::Normal
        || (!state.toplevels.contains_key(&win)
            && output.output.current_scale().fractional_scale() != 1.0)
    {
        return GEOMETRY;
    }
    let Some(surface) = state.surface_for_window(win) else {
        return GEOMETRY;
    };
    if !surface.is_alive() || !get_children(&surface).is_empty() {
        return GEOMETRY;
    }
    with_states(&surface, |states| {
        if !scanout_rect_matches(
            *geometry,
            committed_root_rect(geometry, states),
            output.origin,
            output.mode_size,
        ) {
            return GEOMETRY;
        }
        let size = Size::<i32, smithay::utils::Logical>::from(output.mode_size);
        let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else {
            return GEOMETRY;
        };
        let data = data.lock_safe();
        if !data.opaque_regions().is_some_and(|regions| {
            regions
                .iter()
                .any(|rect| *rect == Rectangle::from_size(size))
        }) {
            return GEOMETRY;
        }
        // Stay on the effects compositor for shared memory, incompatible
        // color depth and foreign buffers, before selecting the raw path.
        let Some((buffer, dmabuf)) = data
            .buffer()
            .and_then(|buffer| get_dmabuf(buffer).ok().map(|image| (buffer, image)))
        else {
            return Some("fullscreen surface has no DMA-BUF");
        };
        if matching_pq
            && (!pq_primary_source_format(dmabuf.format().code)
                || data.buffer_transform() != Transform::Normal
                || data.buffer_scale() != 1
                || data
                    .view()
                    .is_none_or(|view| view.src != Rectangle::from_size(size.to_f64())))
        {
            return Some("HDR scanout requires an opaque, unscaled XR30 or AR30 root");
        }
        if output.cross_device
            && let Some(reason) = kms_scanout::client_blocker(buffer, dmabuf, output.mode_size)
        {
            return Some(reason);
        }
        if dmabuf.node().is_some_and(|source| source != node) {
            return Some("fullscreen DMA-BUF belongs to another device");
        }
        if !primary_format_compatible(dmabuf.format().code, output.swapchain_fourcc) {
            return Some("fullscreen DMA-BUF color precision does not match output");
        }
        None
    })
}

/// The top-most window in `stack` that `covers` says covers the output.
///
/// The stack is stored bottom-to-top (`raise_window` re-pushes at the end
/// and the hit test walks it in reverse), so the search runs top-down: with
/// two overlapping fullscreen windows the visible one owns the output, and
/// its tearing hint is the one that counts.
fn covering_window_in(
    stack_bottom_to_top: &[crate::backend::common_define::WindowId],
    covers: impl Fn(crate::backend::common_define::WindowId) -> bool,
) -> Option<crate::backend::common_define::WindowId> {
    stack_bottom_to_top
        .iter()
        .rev()
        .copied()
        .find(|win| covers(*win))
}

/// Policy stacking is an independent guard against a late map or restack.
/// Only an opaque candidate verified against the actual composited scene can
/// occlude a lower window. The manual path has no such scene evidence.
fn scanout_stack_obstructed(
    stack: &[WindowId],
    candidate: WindowId,
    scene_verified: bool,
    coverage: impl Fn(WindowId) -> Option<OutputCoverage>,
) -> bool {
    let mut below = false;
    for &window in stack.iter().rev() {
        if window == candidate {
            if below {
                return true; // Ambiguous stacking.
            }
            below = true;
            continue;
        }
        match coverage(window) {
            None | Some(OutputCoverage::Disjoint) => {}
            Some(OutputCoverage::Unknown) => return true,
            Some(OutputCoverage::Covers | OutputCoverage::Intersects) => {
                if !scene_verified || !below {
                    return true;
                }
            }
        }
    }
    !below
}

/// The HDR gate's `linear_tail_safe`, built as the frame loop builds it.
///
/// The loop stages the migratable external classes (cursor, drag icon,
/// top/overlay layer trees) into the common-linear target before deciding,
/// and reads the *committed* plan. A raw plan has the cursor as
/// `ExternalAssembly` on any ordinary desktop, so reading it directly made
/// the report say `linear_tail_unsafe` on every output while the loop was
/// asserting HDR. Staging is attempted exactly when the compositor tail is
/// safe, the scene-linear target is up, and internalizing every migratable
/// class would make the plan safe; this mirrors that, on the assumption the
/// staging pass succeeds.
///
/// That assumption is this gate's one blind spot, and it is narrower than it
/// used to claim. A class that cannot be *imported* is refused before the
/// fact — `importable` is a per-frame precheck of the buffer types, so the
/// next frame's plan is already unsafe and this answers `false` — but a
/// class that fails while being *staged* (`stage_cursor` finding no bitmap,
/// a `from_buffer` or composite error) leaves the raw plan looking migratable
/// for as long as the failure lasts. The frame loop reads the *committed*
/// plan and withdraws; this keeps answering `true`, so the report names a
/// different reason than the loop acted on. Closing that needs the caller to
/// hand this the loop's last *observed* verdict — the `linear_tail_safe`
/// `record_color_delivery_attempt` already stores in
/// `last_color_delivery_policy` — instead of the predicted one.
pub(super) const fn hdr_gate_linear_tail_safe(
    compositor_tail_safe: bool,
    scene_linear_active: bool,
    plan_safe: bool,
    internalization_could_make_plan_safe: bool,
) -> bool {
    compositor_tail_safe
        && (plan_safe || (scene_linear_active && internalization_could_make_plan_safe))
}

/// Per-output intent a user latched through IPC, carried across a
/// `KmsState` rebuild. A VT switch back and every connector hotplug build a
/// fresh `KmsState`; without this an HDR request or a VRR override was
/// silently gone afterwards, with the connector reset to SDR by the old
/// state's teardown and no log line saying so.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct OutputLatchedIntent {
    pub name: String,
    pub hdr_requested: bool,
    pub vrr_override: Option<bool>,
    /// Mode, position, scale and transform as applied before the rebuild
    /// (wlr-output-management changes included). `None` when the old state
    /// could not describe the output consistently.
    configuration: Option<AppliedOutputConfiguration>,
    /// The gamma-control client's ramp. The rebuild resets GAMMA_LUT on the
    /// fresh CRTC, and a client with a steady ramp (a night-light at its
    /// target temperature) never sends it again.
    client_gamma: Option<ClientGammaRamp>,
}

impl OutputLatchedIntent {
    const fn is_default(&self) -> bool {
        !self.hdr_requested && self.vrr_override.is_none() && self.client_gamma.is_none()
    }
}

/// Pair the old outputs' intents with the new outputs by name. Returns the
/// `(new index, intent)` pairs to apply and the names of outputs that are
/// gone but carried a non-default intent, so the drop can be logged instead
/// of silent.
pub(super) fn carry_latched_intents<'a>(
    intents: &'a [OutputLatchedIntent],
    new_names: &[&str],
) -> (Vec<(usize, &'a OutputLatchedIntent)>, Vec<&'a str>) {
    let mut carried = Vec::new();
    let mut dropped = Vec::new();
    for intent in intents {
        match new_names.iter().position(|name| *name == intent.name) {
            Some(index) => carried.push((index, intent)),
            None if !intent.is_default() => dropped.push(intent.name.as_str()),
            None => {}
        }
    }
    (carried, dropped)
}

type KmsOutputManager =
    DrmOutputManager<ScanoutAllocator, ScanoutExporter, QueuedFrameData, DrmDeviceFd>;

struct PendingOutputInit {
    card: u64,
    cross_device: bool,
    identity: crate::backend::api::OutputIdentity,
    crtc: crtc::Handle,
    mode: smithay::reexports::drm::control::Mode,
    returning_mode: Option<smithay::reexports::drm::control::Mode>,
    connector: connector::Handle,
    output: Output,
    mode_size: (i32, i32),
    origin: (i32, i32),
    frame_callback_throttle: Option<std::time::Duration>,
    refresh_interval: std::time::Duration,
}

/// A pending buffer replacement for the only output that was already
/// scanning this root. An output generation cannot be reused after hotplug.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PrimaryRepaint {
    window: WindowId,
    output_generation: u64,
}

pub(super) struct KmsState {
    seat_session: LibSeatSession,
    session_started_ns: u64,
    session_suspended: bool,
    retry_drm_at: Option<std::time::Instant>,
    scanout_node: Option<DrmNode>,
    pub(super) drm_device_fd: DrmDeviceFd,

    flush_tx: Sender<()>,
    flush_pending: Arc<AtomicBool>,

    cards: Cards,
    gbm: GbmDevice<DrmDeviceFd>,
    renderer: GlesRenderer,

    pub(super) needs_render: bool,
    /// The client primary has advanced beyond the last desktop texture.
    /// No capture or composition may sample that texture until it is redrawn.
    desktop_stale: bool,
    compositor_texture_cache: Option<(u32, u32, u32, u32, u64, GlesTexture)>,
    fbo_presentation: Option<super::fbo_presentation::Proof>,
    direct_presentation_waiting: Vec<DirectPresentationWait>,
    /// Same wrapper cache for the compositor's dedicated capture-view texture,
    /// used only while an offscreen capture render runs.
    capture_texture_cache: Option<(u32, u32, u32, u32, u64, GlesTexture)>,
    // Strong refs to every compositor output-FBO texture generation we've wrapped.
    // Older generations were explicitly deleted by the compositor's resize path,
    // so their wrappers must remain alive until context teardown to avoid a delayed
    // delete of a recycled GL name. Runtime compositor disable retires only the
    // precisely matching current generation, whose texture ownership is then
    // released by Smithay exactly once.
    compositor_texture_keepalive: Vec<(u64, GlesTexture)>,
    background_id: Id,

    cursor_bitmaps: CursorBitmaps,
    cursor_fallback_body_ids: Vec<Id>,
    cursor_fallback_shadow_ids: Vec<Id>,

    screenshot_requests: crate::backend::compositor_common::screenshot::ScreenshotQueue,
    routed_screenshots: screenshot_route::RoutedQueue<
        crate::backend::compositor_common::screenshot::ScreenshotRequest,
        Output,
    >,

    /// Shared queue for pending screencopy frames (from wlr-screencopy-unstable-v1).
    screencopy_pending: Option<crate::backend::wayland_udev::screencopy::PendingScreencopyQueue>,

    /// Shared queue for pending ext-image-copy-capture-v1 frames.
    image_capture_pending:
        Option<crate::backend::wayland_udev::image_copy_capture::PendingImageCaptureQueue>,

    /// Shared capture counters updated by protocol dispatch and render-drain.
    capture_counters:
        Option<std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>>,

    outputs: Vec<KmsOutputState>,
    layouts: kms_layout::Layouts,

    /// Reused offscreen renderbuffer for screencopy / image-copy-capture readback,
    /// keyed by (width, height). Continuous capture (OBS/wf-recorder) calls the
    /// fulfill paths every frame; without this each frame allocated a fresh
    /// full-screen GPU renderbuffer. Both fulfill paths share it within a frame
    /// since they run sequentially on the same output size.
    screencopy_offscreen: Option<(i32, i32, GlesRenderbuffer)>,

    /// Reused offscreen renderbuffer for ext-image-copy-capture *toplevel* (single
    /// window) capture, keyed by (width, height). Kept separate from
    /// `screencopy_offscreen` because a window's size differs from the output's,
    /// so sharing one cache would thrash reallocation between output and toplevel
    /// captures every frame.
    image_capture_toplevel_offscreen: Option<(i32, i32, GlesRenderbuffer)>,

    /// Latest vblank presentation timestamp (monotonic) for frame pacing feedback.
    last_presentation_time: Option<std::time::Instant>,

    /// `DRM_CAP_ATOMIC_ASYNC_PAGE_FLIP`, probed once at init. A driver that
    /// does not advertise it rejects an async atomic commit outright, and the
    /// render loop treats a rejected queue as a device fault — so this is a
    /// precondition, not a preference.
    driver_supports_async_flip: bool,

    /// Mirrors the most recent `ColorPipelineDecision::delivery_blocked` so
    /// `render_if_needed` cannot submit an incompatible framebuffer after a
    /// failed LUT/CTM teardown.
    color_pipeline_delivery_blocked: bool,
    prepared_color_delivery: Option<PreparedColorDelivery>,
    color_delivery_policy_sequence: u64,
    color_delivery_generation: u64,
    last_color_delivery_policy: Option<crate::backend::api::ColorDeliveryPolicyDecisionStatus>,
    /// External element classes baked into the compositor texture the KMS
    /// assembly is about to wrap; written after every successful composited
    /// frame, `None` when that frame internalized nothing.
    internalized_external_frame: Option<InternalizedExternalFrame>,
    /// Set only after the constructor's final all-CRTC neutral-color commit.
    /// A failed/incomplete reinit must not run the Drop reset: the previous
    /// `KmsState` still owns and tracks those live properties.
    owns_scanout_color_state: bool,
    /// `(output name, session_lock_epoch)` of locked frames that reached the
    /// screen since the last [`KmsState::take_presented_locked_frames`].
    presented_locked_frames: Vec<(String, u64)>,
}

// A tiny software cursor (pointer arrow) expressed as a list of rectangles.
// Coordinates are relative to the cursor hotspot (tip at 0,0).
const CURSOR_RECTS: &[(i32, i32, i32, i32)] = &[
    // Triangle head (11 scanlines)
    (0, 0, 1, 1),
    (0, 1, 2, 1),
    (0, 2, 3, 1),
    (0, 3, 4, 1),
    (0, 4, 5, 1),
    (0, 5, 6, 1),
    (0, 6, 7, 1),
    (0, 7, 8, 1),
    (0, 8, 9, 1),
    (0, 9, 10, 1),
    (0, 10, 11, 1),
    // Stem
    (3, 11, 3, 7),
    // Base
    (2, 18, 5, 2),
];

/// Tags keeping the content keys of the three staged element sources apart.
const CONTENT_KEY_SURFACE_TREE: u8 = 0;
const CONTENT_KEY_CURSOR_BITMAP: u8 = 1;
const CONTENT_KEY_PROCEDURAL_CURSOR: u8 = 2;

/// Content key (`ExternalElementVisual::content_key`) of a staged surface
/// tree: equal keys mean the composite draws identical pixels. It hashes
/// what Smithay's own damage tracker compares between frames for every
/// render element: the element id, its commit counter, and its geometry,
/// source crop, transform and alpha, plus the offscreen size and the scale
/// the tree is composited at. A commit, a subsurface move, a viewport change
/// or an output scale change therefore changes the key. The staged texture
/// name cannot serve: every staging allocates a new one.
fn surface_tree_content_key(elements: &[KmsRenderElement], size: (i32, i32), scale: f64) -> u64 {
    scene_content_key(elements, size, scale, None)
}

fn scene_content_key(
    elements: &[KmsRenderElement],
    size: (i32, i32),
    scale: f64,
    desktop_slice: Option<(usize, u64, u64)>,
) -> u64 {
    use smithay::backend::renderer::element::Element as _;
    use smithay::backend::renderer::utils::CommitCounter;
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    CONTENT_KEY_SURFACE_TREE.hash(&mut hasher);
    size.hash(&mut hasher);
    scale.to_bits().hash(&mut hasher);
    // The geometry the composite draws: `composite_elements_to_texture` runs
    // its damage tracker at the scale the tree was built for.
    let scale = Scale::from(scale);
    for (index, element) in elements.iter().enumerate() {
        if let Some((slot, generation, revision)) = desktop_slice
            && index == slot
        {
            // KMS gives the global compositor element a new ID on every
            // redraw, even when the draw was confined to a different head.
            (generation, revision).hash(&mut hasher);
        } else {
            element.id().hash(&mut hasher);
            // `CommitCounter` exposes its count only as a distance from zero.
            element
                .current_commit()
                .distance(Some(CommitCounter::default()))
                .hash(&mut hasher);
        }
        let geometry = element.geometry(scale);
        (
            geometry.loc.x,
            geometry.loc.y,
            geometry.size.w,
            geometry.size.h,
        )
            .hash(&mut hasher);
        let src = element.src();
        for value in [src.loc.x, src.loc.y, src.size.w, src.size.h] {
            value.to_bits().hash(&mut hasher);
        }
        element.transform().hash(&mut hasher);
        element.alpha().to_bits().hash(&mut hasher);
    }
    hasher.finish()
}

/// Content key of a theme cursor bitmap. The cache holds one image per
/// (kind, scale) until a theme or size reload clears it, which bumps
/// `cache_generation`, and theme cursors are not animated, so these three
/// values name the pixels.
fn cursor_bitmap_content_key(kind: StdCursorKind, scale: u32, cache_generation: u64) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    CONTENT_KEY_CURSOR_BITMAP.hash(&mut hasher);
    kind.hash(&mut hasher);
    scale.hash(&mut hasher);
    cache_generation.hash(&mut hasher);
    hasher.finish()
}

/// Content key of the procedural fallback arrow. Its rects and colors are
/// constants, so every staging draws the same pixels. The key cannot come
/// from its render elements: the staging mints fresh element ids each time.
fn procedural_cursor_content_key() -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    CONTENT_KEY_PROCEDURAL_CURSOR.hash(&mut hasher);
    CURSOR_RECTS.hash(&mut hasher);
    hasher.finish()
}

#[allow(dead_code)]
#[derive(Debug)]
pub(super) enum KmsInitError {
    DeviceOpen(smithay::backend::session::libseat::Error),
    DrmInit(smithay::backend::drm::DrmError),
    GbmInit(std::io::Error),
    EglInit(smithay::backend::egl::Error),
    GlesInit(smithay::backend::renderer::gles::GlesError),
    NoConnector,
    NoCrtc,
    InitializeOutput(String),
}

impl std::fmt::Display for KmsInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KmsInitError::DeviceOpen(e) => write!(f, "libseat open failed: {e}"),
            KmsInitError::DrmInit(e) => write!(f, "drm init failed: {e}"),
            KmsInitError::GbmInit(e) => write!(f, "gbm init failed: {e}"),
            KmsInitError::EglInit(e) => write!(f, "egl init failed: {e}"),
            KmsInitError::GlesInit(e) => write!(f, "gles init failed: {e}"),
            KmsInitError::NoConnector => write!(f, "no connected drm connector found"),
            KmsInitError::NoCrtc => write!(f, "could not pick CRTC for connector"),
            KmsInitError::InitializeOutput(e) => write!(f, "initialize_output failed: {e}"),
        }
    }
}

impl std::error::Error for KmsInitError {}

/// Merge the compositor's typed frame-tail status with the KMS
/// external-element plan into the reported blocker inventory. When the
/// common-linear target is unavailable the aggregate `compositor_encoded_tail`
/// name stands in for the whole tail; otherwise every visible encoded-only
/// overlay class reports under its own name in `TailOverlayClass::ALL` draw
/// order. The KMS-assembled classes follow in `LinearTailBlocker::ALL` order.
fn linear_tail_blocker_names(
    compositor_tail: &super::super::compositor::tail_domain::LinearTailStatus,
    external_element_plan: &ExternalElementColorPlan,
) -> Vec<String> {
    let mut names: Vec<String> = if compositor_tail.linear_target_ready {
        compositor_tail
            .overlay_blockers
            .iter()
            .filter_map(|class| class.blocker_wire_name())
            .map(str::to_owned)
            .collect()
    } else {
        vec![
            LinearTailBlocker::CompositorEncodedTail
                .wire_name()
                .to_owned(),
        ]
    };
    names.extend(
        external_element_plan
            .blockers()
            .into_iter()
            .map(|blocker| blocker.wire_name().to_owned()),
    );
    names
}

// Identities never reuse a CRTC or output name after hotplug/reconstruction.
fn next_presentation_identity() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    // compare_exchange is available at the Rust 1.89 MSRV; try_update is not.
    let mut current = NEXT.load(Ordering::Relaxed);
    loop {
        let next = current
            .checked_add(1)
            .expect("presentation identity exhausted");
        match NEXT.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return current,
            Err(observed) => current = observed,
        }
    }
}

fn presentation_rect(rect: (i32, i32, u32, u32)) -> Option<Rectangle<i32, Physical>> {
    let (x, y, w, h) = rect;
    let (w, h) = (i32::try_from(w).ok()?, i32::try_from(h).ok()?);
    x.checked_add(w)?;
    y.checked_add(h)?;
    (w > 0 && h > 0).then(|| Rectangle::new((x, y).into(), (w, h).into()))
}

// Every participating output uses the same physical-pixel desktop domain.
// A scaled peer can sample beyond its nominal bounds from the same FBO.
fn unique_presentation_output(
    source: (i32, i32, u32, u32),
    outputs: impl IntoIterator<Item = Option<OutputRoute>>,
) -> Option<OutputRoute> {
    let source_rect = presentation_rect(source)?;
    let mut selected = None;
    for output in outputs {
        let output = output?;
        if source_rect.overlaps(presentation_rect(output.desktop_rect)?) {
            if selected.is_some() || output.local_rect(source).is_none() {
                return None;
            }
            selected = Some(output);
        }
    }
    selected
}

fn crosses_presentation_outputs(
    source: (i32, i32, u32, u32),
    outputs: impl IntoIterator<Item = Option<OutputRoute>>,
) -> bool {
    let Some(source) = presentation_rect(source) else {
        return false;
    };
    let mut first = None;
    let mut crossing = false;
    let mut can_fit = false;
    for output in outputs {
        let Some(rect) = output.and_then(|output| presentation_rect(output.desktop_rect)) else {
            return false;
        };
        if !source.overlaps(rect) {
            continue;
        }
        can_fit |= source.size.w <= rect.size.w && source.size.h <= rect.size.h;
        if let Some(first) = first {
            if crossing || rect.overlaps(first) {
                return false;
            }
            crossing = true;
        } else {
            first = Some(rect);
        }
    }
    crossing && can_fit
}

fn scanout_preserves_visible_area(
    target: (i32, i32, u32, u32),
    occluders: impl IntoIterator<Item = Rectangle<i32, Physical>>,
) -> bool {
    let (tx, ty, tw, th) = target;
    let (Ok(tw), Ok(th)) = (i32::try_from(tw), i32::try_from(th)) else {
        return false;
    };
    if tx < 0
        || ty < 0
        || tw == 0
        || th == 0
        || tx.checked_add(tw).is_none()
        || ty.checked_add(th).is_none()
    {
        return false;
    }

    let target = Rectangle::<i32, Physical>::new((tx, ty).into(), (tw, th).into());
    let mut covered = Vec::new();
    for occluder in occluders {
        if occluder.size.w <= 0
            || occluder.size.h <= 0
            || occluder.loc.x.checked_add(occluder.size.w).is_none()
            || occluder.loc.y.checked_add(occluder.size.h).is_none()
        {
            return false;
        }
        if let Some(intersection) = target.intersection(occluder) {
            covered.push(intersection);
        }
    }
    if covered.is_empty() {
        return true;
    }

    // Treat every occluder's bounds as opaque. Coverage changes only at a
    // rectangle's top or bottom, so test the union of horizontal
    // intervals once per row band without splitting rectangles.
    let mut rows = Vec::with_capacity(2 * covered.len() + 2);
    rows.extend([ty, ty + th]);
    for rect in &covered {
        rows.extend([rect.loc.y, rect.loc.y + rect.size.h]);
    }
    rows.sort_unstable();
    rows.dedup();
    covered.sort_unstable_by_key(|rect| rect.loc.x);
    rows.windows(2).any(|band| {
        let y = band[0];
        let mut covered_to = tx;
        for rect in &covered {
            if y < rect.loc.y || y >= rect.loc.y + rect.size.h {
                continue;
            }
            if rect.loc.x > covered_to {
                return true;
            }
            covered_to = covered_to.max(rect.loc.x + rect.size.w);
        }
        covered_to < tx + tw
    })
}

fn presentation_proof_frame_flags(mut flags: FrameFlags, has_proof: bool) -> FrameFlags {
    if has_proof {
        // Smithay's cursor-copy fast path may leave hardware plane padding
        // uninitialized. Only software primary composition has the exact
        // element bounds proven here; do not widen this into a vendor fix.
        flags.remove(
            FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT | FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT,
        );
    }
    flags
}

fn fbo_cursor_composition_is_safe(
    elements: &[KmsRenderElement],
    cursor_prefix_len: usize,
    compositor_index: Option<usize>,
    target: (i32, i32, u32, u32),
    scale: Scale<f64>,
) -> bool {
    if compositor_index != Some(cursor_prefix_len)
        || cursor_prefix_len.checked_add(1) != Some(elements.len())
    {
        return false;
    }
    // Only the actual cursor assembly prefix is trusted, not an arbitrary
    // external element that happens to advertise Kind::Cursor. Later code only
    // appends elements; the screenshot texture swap touches the FBO index alone.
    let cursors = &elements[..cursor_prefix_len];
    cursors.iter().all(|element| {
        matches!(
            element,
            KmsRenderElement::PhysicalMemory(_) | KmsRenderElement::Solid(_)
        ) && element.kind() == Kind::Cursor
    }) && scanout_preserves_visible_area(
        target,
        cursors.iter().map(|element| element.geometry(scale)),
    )
}

struct DirectPresentationRoot {
    surface: WlSurface,
    output_generation: u64,
    local_rect: (i32, i32, u32, u32),
}

const DIRECT_PRESENTATION_RETRY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

struct DirectPresentationWait {
    window: WindowId,
    surface: WlSurface,
    commit: u64,
    generation: u64,
    expires: std::time::Instant,
    callbacks: Vec<PresentationFeedbackCallback>,
}

impl DirectPresentationWait {
    fn live(&self, state: &crate::backend::wayland::state::JwmWaylandState) -> bool {
        !state.session_locked
            && state.presentation_generation == Some(self.generation)
            && self.surface.is_alive()
            && state.mapped_windows.contains(&self.window)
            && state.surface_for_window(self.window).as_ref() == Some(&self.surface)
            && state.surface_commit_epoch(self.window) == Some(self.commit)
    }
}

impl Drop for DirectPresentationWait {
    fn drop(&mut self) {
        for callback in self.callbacks.drain(..) {
            callback.discarded();
        }
    }
}

impl DirectPresentationRoot {
    fn has_visible_opaque_area(&self, elements: &[KmsRenderElement], scale: Scale<f64>) -> bool {
        let id = Id::from_wayland_resource(&self.surface);
        let Some(index) = elements.iter().position(|element| element.id() == &id) else {
            log::debug!(target: "jwm::kms::presentation",
                "direct_feedback_rejected=surface_element_missing surface={:?} output_visible_rect={:?}",
                self.surface.id(), self.local_rect);
            return false;
        };
        let Some(rect) = presentation_rect(self.local_rect) else {
            return false;
        };
        let element = &elements[index];
        if !matches!(
            element,
            KmsRenderElement::Surface(_) | KmsRenderElement::PhysicalSurface(_)
        ) {
            return false;
        }
        let geometry = element.geometry(scale);
        let opaque = geometry == rect
            && element.alpha() == 1.0
            && element
                .opaque_regions(scale)
                .contains(&Rectangle::from_size(rect.size));
        let visible = opaque
            && scanout_preserves_visible_area(
                self.local_rect,
                elements[..index].iter().map(|front| front.geometry(scale)),
            );
        if !visible {
            log::debug!(target: "jwm::kms::presentation",
                "direct_feedback_rejected=unproven_surface_element surface={:?} geometry={geometry:?} output_visible_rect={:?} opaque={opaque} preceding_elements={index}",
                self.surface.id(), self.local_rect);
        }
        visible
    }
}

// Every callback in a direct frame must belong to the same visible root.
// Element selection alone does not establish zero-copy presentation.
fn exclusive_zero_copy(states: &RenderElementStates, root: &Id) -> bool {
    states.states.get(root).is_some_and(|state| {
        state.visible_area > 0
            && state.presentation_state == RenderElementPresentationState::ZeroCopy
    }) && states.states.iter().all(|(id, state)| {
        id == root
            || state.visible_area == 0
            || state.presentation_state == RenderElementPresentationState::Skipped
    })
}

fn primary_fallback_reason(
    imported: bool,
    presentation: Option<RenderElementPresentationState>,
) -> &'static str {
    use smithay::backend::renderer::element::RenderingReason;
    if !imported {
        return "primary_buffer_unavailable";
    }
    match presentation {
        Some(RenderElementPresentationState::Rendering { reason }) => match reason {
            Some(RenderingReason::FormatUnsupported) => "primary_format_unsupported",
            Some(RenderingReason::ScanoutFailed) => "primary_scanout_failed",
            None => "primary_composited",
        },
        Some(RenderElementPresentationState::ZeroCopy) => "exclusive_primary_unconfirmed",
        Some(RenderElementPresentationState::Skipped) | None => "primary_not_visible",
    }
}

fn presentation_element_visible(
    render_states: &RenderElementStates,
    element: impl Into<Id>,
) -> bool {
    render_states
        .element_render_state(element)
        .is_some_and(|r| {
            r.visible_area > 0 && r.presentation_state != RenderElementPresentationState::Skipped
        })
}

fn take_rendered_presentation_callbacks(
    roots: &[WlSurface],
    render_states: &RenderElementStates,
    mut include_root: impl FnMut(&WlSurface) -> Option<bool>,
) -> Vec<PresentationFeedbackCallback> {
    let mut sampled = Vec::new();
    for root in roots {
        let Some(proven_route) = include_root(root) else {
            continue;
        };
        with_surface_tree_downward(
            root,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |surface, states, _| {
                let visible = proven_route && presentation_element_visible(render_states, surface);
                let mut cached = states.cached_state.get::<PresentationFeedbackCachedState>();
                for callback in cached.current().callbacks.drain(..) {
                    if visible {
                        sampled.push(callback);
                    } else {
                        callback.discarded();
                    }
                }
            },
            |_, _, _| true,
        );
    }
    sampled
}

/// A surface may span outputs with independent flip timelines. Leave callbacks
/// in its committed state so any eligible head can complete them, but remember
/// the last request seen by each submission. A count alone would let a late
/// flip consume a newer commit after another head already drained the old one.
#[derive(Default)]
struct FrameCallbackCutoff {
    last: std::collections::HashMap<
        wayland_server::backend::ObjectId,
        wayland_server::backend::ObjectId,
    >,
}

impl FrameCallbackCutoff {
    fn capture(&mut self, roots: &[WlSurface]) {
        use smithay::wayland::compositor::SurfaceAttributes;

        self.last.clear();
        for root in roots {
            with_surface_tree_downward(
                root,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |surface, states, _| {
                    let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                    if let Some(callback) = attrs.current().frame_callbacks.last() {
                        self.last.insert(surface.id(), callback.id());
                    }
                },
                |_, _, _| true,
            );
        }
    }

    /// Only the exact sampled request retires its timer. A producer wait or
    /// another head's flip can span a newer undamaged commit on this surface.
    fn retire_idle(&self, idle: &mut crate::backend::wayland::state::IdleFrameCallbacks) {
        if idle.pending.is_empty() {
            return;
        }
        for (surface, last) in &self.last {
            if idle
                .pending
                .get(surface)
                .is_some_and(|r| r.last.id() == *last)
            {
                idle.pending.remove(surface);
            }
        }
    }

    /// An empty assembly is not a real flip. Work for another client on
    /// this output must not pull a newer callback ahead of its own period.
    fn capture_empty(
        &mut self,
        roots: &[WlSurface],
        idle: &mut crate::backend::wayland::state::IdleFrameCallbacks,
        now: std::time::Instant,
        period: std::time::Duration,
    ) {
        self.capture(roots);
        if !idle.pending.is_empty() {
            self.last.retain(|surface, _| {
                idle.pending
                    .get(surface)
                    .is_none_or(|r| kms_pacing::callback_delay(r.since, now, period).is_zero())
            });
            self.retire_idle(idle);
        }
    }

    fn send(
        &self,
        root: &WlSurface,
        output: &Output,
        now: std::time::Duration,
        throttle: Option<std::time::Duration>,
        visible: impl Fn(&WlSurface) -> bool,
    ) {
        if !root.is_alive() || self.last.is_empty() {
            return;
        }
        send_frames_surface_tree_with_limit(
            root,
            output,
            now,
            throttle,
            |surface, _| visible(surface).then(|| output.clone()),
            |surface, callbacks| {
                // Full ObjectId includes the client and object generation, so
                // recycling the protocol number cannot resurrect this cutoff.
                let Some(last) = self.last.get(&surface.id()) else {
                    return 0;
                };
                callbacks
                    .iter()
                    .rposition(|callback| callback.id() == *last)
                    .map_or(0, |index| index + 1)
            },
        );
    }
}

impl KmsState {
    fn presenting_pixel_domains<'a>(
        &'a self,
        state: &'a crate::backend::wayland::state::JwmWaylandState,
    ) -> impl Iterator<Item = Option<OutputRoute>> + 'a {
        self.outputs
            .iter()
            .filter(|out| Self::output_participates(out, state))
            .map(|out| {
                let (x, y) = out.origin;
                // Smithay applies this transform to the entire upright
                // desktop slice at scanout. Routing and occlusion checks
                // use that same pre-transform space, including quarter turns.
                let transform = out.output.current_transform();
                let (w, h) = desktop_pixel_size(out.mode_size, transform);
                let scale = out.output.current_scale().fractional_scale();
                if out.drm_mode_uncertain
                    || x < 0
                    || y < 0
                    || w <= 0
                    || h <= 0
                    || !scale.is_finite()
                    || scale <= 0.0
                {
                    return None;
                }
                Some(OutputRoute {
                    generation: out.presentation_output_generation,
                    transform,
                    desktop_rect: (x, y, w as u32, h as u32),
                })
            })
    }

    pub(super) fn fbo_presentation_output(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        source_rect: (i32, i32, u32, u32),
        fbo_size: (u32, u32),
    ) -> Option<OutputRoute> {
        let output = unique_presentation_output(source_rect, self.presenting_pixel_domains(state))?;
        let (x, y, w, h) = output.desktop_rect;
        screenshot_route::output_fits_source((x, y), (w as i32, h as i32), fbo_size)
            .then_some(output)
    }

    fn direct_presentation_roots(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        allow_crossing_retry: bool,
    ) -> Vec<DirectPresentationRoot> {
        let mut waiting = std::mem::take(&mut self.direct_presentation_waiting);
        let Some(generation) = state.presentation_generation else {
            return Vec::new();
        };
        if self.outputs.len() == 1 || state.session_locked {
            return Vec::new();
        }
        let now = std::time::Instant::now();
        waiting
            .retain(|pending| allow_crossing_retry && pending.expires > now && pending.live(state));
        let roots = state
            .window_stack
            .iter()
            .filter(|win| state.mapped_windows.contains(win))
            .filter_map(|win| {
                let surface = state.toplevels.get(win)?.wl_surface();
                let geometry = state.window_geometry.get(win)?;
                let already_waiting = waiting.iter().any(|pending| &pending.surface == surface);
                let (source, has_feedback) = with_states(surface, |states| {
                    let mut feedback = states.cached_state.get::<PresentationFeedbackCachedState>();
                    let has_feedback = !feedback.current().callbacks.is_empty();
                    if !has_feedback && !already_waiting {
                        return None;
                    }
                    Some((committed_root_rect(geometry, states)?, has_feedback))
                })?;
                if !surface.is_alive() || !get_children(surface).is_empty() {
                    log::debug!(target: "jwm::kms::presentation",
                        "direct_feedback_rejected=unproven_surface_tree window={win:?} target={source:?}");
                    return None;
                }
                let layout = (geometry.x, geometry.y, geometry.w, geometry.h);
                let output = unique_presentation_output(source, self.presenting_pixel_domains(state))
                    .filter(|output| output.local_rect(layout).is_some());
                let Some(output) = output else {
                    if allow_crossing_retry
                        && has_feedback
                        && !already_waiting
                        && let Some(commit) = state.surface_commit_epoch(*win)
                        && commit > 0
                        && commit < u64::MAX
                        && crosses_presentation_outputs(source, self.presenting_pixel_domains(state))
                    {
                        let callbacks = with_states(surface, |states| {
                            let mut feedback = states.cached_state.get::<PresentationFeedbackCachedState>();
                            std::mem::take(&mut feedback.current().callbacks)
                        });
                        log::debug!(target: "jwm::kms::presentation",
                            "direct_feedback_deferred=output_crossing window={win:?} commit={commit} target={source:?} layout={layout:?}");
                        waiting.push(DirectPresentationWait {
                            window: *win,
                            surface: surface.clone(),
                            generation,
                            commit,
                            expires: now + DIRECT_PRESENTATION_RETRY_TIMEOUT,
                            callbacks,
                        });
                    } else if !already_waiting {
                        log::debug!(target: "jwm::kms::presentation",
                            "direct_feedback_rejected=unproven_output_domain window={win:?} target={source:?} layout={layout:?}");
                    }
                    return None;
                };
                Some(DirectPresentationRoot {
                    surface: surface.clone(),
                    output_generation: output.generation,
                    local_rect: output.local_rect(source)?,
                })
            })
            .collect();
        self.direct_presentation_waiting = waiting;
        roots
    }
    pub(super) fn set_fbo_presentation(&mut self, proof: Option<super::fbo_presentation::Proof>) {
        self.fbo_presentation = proof;
    }
    fn deliver_frame_callbacks(
        out: &mut KmsOutputState,
        flush_tx: &Sender<()>,
        flush_pending: &AtomicBool,
    ) {
        if !out.send_frame_callbacks {
            return;
        }

        let now = crate::backend::wayland::state::frame_callback_time();

        let throttle = out.frame_callback_throttle;
        // Shared reborrows, not clones: the loop only reads these, and the
        // writes below come after it. Cloning the visible set here was a
        // hash-table allocation plus a refcount bump per visible surface
        // node, per output, per vblank, in a function that is otherwise
        // allocation-free.
        let output = &out.output;
        #[allow(
            clippy::mutable_key_type,
            reason = "Wayland Weak hashes by stable protocol-object identity; its internal liveness flag is not part of Hash or Eq"
        )]
        let visible = &out.frame_callback_visible;
        for root in &out.frame_callback_roots {
            if !root.is_alive() {
                continue;
            }
            let mut root_tree_visible = visible.contains(&root.downgrade());
            if !root_tree_visible {
                with_surface_tree_downward(
                    root,
                    (),
                    |_, _, _| TraversalAction::DoChildren(()),
                    |surface, _states, _| {
                        if visible.contains(&surface.downgrade()) {
                            root_tree_visible = true;
                        }
                    },
                    |_, _, _| true,
                );
            }

            // Presentation feedback is owned by the exact submitted batch,
            // never by the surface's potentially newer current commit here.

            // wp-fifo/wp-commit-timing are intentionally advertised in
            // unmanaged mode; that mode installs no Smithay barriers to
            // signal here. Frame callbacks remain tied to the real vblank.
            out.frame_callback_cutoff
                .send(root, output, now, throttle, |surface| {
                    (surface == root && root_tree_visible) || visible.contains(&surface.downgrade())
                });
        }

        out.clear_frame_callbacks();

        // Frame callbacks are Wayland events; flush them promptly.
        if !flush_pending.swap(true, Ordering::SeqCst) {
            let _ = flush_tx.send(());
        }
    }

    pub(super) fn reload_cursor_config(&mut self) {
        if self.cursor_bitmaps.reload() {
            self.request_render();
        }
    }

    fn frame_color_properties(
        &mut self,
        output_idx: usize,
    ) -> Result<Vec<smithay::backend::drm::FrameProperty>, String> {
        let out = &self.outputs[output_idx];
        if out.desired_color_generation == out.applied_color_generation {
            return Ok(Vec::new());
        }
        let hdr = out.installed_hdr_metadata_blob.is_some();
        let assignments = build_atomic_color_request(&[AtomicColorOutputPlan {
            crtc: u32::from(out.crtc),
            connector: u32::from(out.connector),
            handles: out.color_property_handles,
            target: ScanoutColorTarget {
                degamma_lut: Some(0),
                ctm: Some(out.installed_ctm.unwrap_or(0)),
                gamma_lut: if out.legacy_gamma_override && !out.client_gamma_pending {
                    None
                } else {
                    Some(out.installed_gamma_lut.map(|(id, _)| id).unwrap_or(0))
                },
                colorspace: Some(if hdr {
                    out.color_property_handles
                        .colorspace_bt2020_rgb
                        .ok_or("missing BT2020_RGB")?
                } else {
                    0
                }),
                hdr_output_metadata: Some(
                    out.installed_hdr_metadata_blob
                        .as_ref()
                        .map_or(0, |(id, _)| *id),
                ),
            },
        }])?;
        if !self.cards.device(out.card).is_atomic() {
            if hdr || out.installed_ctm.is_some() || out.installed_gamma_lut.is_some() {
                return Err("color properties need atomic KMS".into());
            }
            return Ok(Vec::new());
        }
        assignments
            .into_iter()
            .map(|a| {
                Ok(smithay::backend::drm::FrameProperty {
                    object: smithay::reexports::drm::control::RawResourceHandle::new(a.object)
                        .ok_or("zero DRM object")?,
                    property: smithay::reexports::drm::control::from_u32(a.property)
                        .ok_or("zero DRM property")?,
                    value: a.value,
                })
            })
            .collect()
    }

    pub(super) fn request_render(&mut self) {
        self.needs_render = true;
    }

    fn stable_desktop(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        compositor: &super::super::compositor::WaylandCompositor,
    ) -> bool {
        !self.needs_render
            && !state.session_locked
            && state.dnd_icon.is_none()
            && !compositor.needs_render()
            && !self.color_pipeline_delivery_blocked
            && self.internalized_external_frame.is_none()
            && !crate::config::CONFIG
                .load()
                .behavior()
                .color_management_render_path
            && !compositor.scene_linear_color_path_active()
            && !compositor.recording_requires_composition()
            && !compositor.has_system_ui()
            && !self.capture_readback_pending()
            && !self.outputs.is_empty()
            && self
                .outputs
                .iter()
                .all(|head| Self::output_participates(head, state) && head.stable_sdr())
    }

    /// Only a stable, already-composited SDR desktop can keep its pixels
    /// during pointer motion. Other scene damage still takes precedence.
    pub(super) fn can_move_external_cursor(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        compositor: &super::super::compositor::WaylandCompositor,
    ) -> bool {
        !self.desktop_stale
            && self.stable_desktop(state, compositor)
            && self.outputs.iter().all(|head| {
                head.desktop_damage.matches(
                    compositor.output_texture_id(),
                    compositor.output_texture_generation(),
                )
            })
    }

    pub(super) fn primary_repaint(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        compositor: &super::super::compositor::WaylandCompositor,
        window: WindowId,
        pacing: Pacing,
    ) -> Option<PrimaryRepaint> {
        if state.needs_redraw
            || !self.stable_desktop(state, compositor)
            || self.fbo_presentation.is_some()
            || !self.direct_presentation_waiting.is_empty()
            || !state.toplevels.contains_key(&window)
            || !state.mapped_windows.contains(&window)
            || state.window_is_fullscreen.get(&window) != Some(&true)
            || !state.popups.is_empty()
            || state.presentation_generation.is_none()
        {
            return None;
        }
        let geometry = state.window_geometry.get(&window)?;
        let mut target = None;
        for head in &self.outputs {
            let coverage = output_coverage(*geometry, head.origin, head.desktop_size());
            if head.prime_wait.is_some()
                || !pacing.permits_primary_repaint(
                    &head.redraw,
                    head.frame_pending,
                    coverage == OutputCoverage::Disjoint,
                )
            {
                return None;
            }
            match coverage {
                OutputCoverage::Disjoint => continue,
                OutputCoverage::Covers
                    if target.is_none()
                        && head.confirmed_scanout.window() == Some(window.raw())
                        && committed_primary_blocker(
                            state,
                            window,
                            head,
                            self.scanout_node,
                            false,
                        )
                        .is_none() =>
                {
                    target = Some(PrimaryRepaint {
                        window,
                        output_generation: head.presentation_output_generation,
                    });
                }
                _ => return None,
            }
        }
        target
    }

    pub(super) fn desktop_rendered(
        &mut self,
        comp: &super::super::compositor::WaylandCompositor,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) {
        self.desktop_stale = false;
        let watching = self.outputs.len() > 1 && state.remote_desktop.watching_multiple_outputs();
        for out in &mut self.outputs {
            let key = if watching {
                let (x, y) = out.origin;
                let (w, h) = out.desktop_size();
                let rect = CompositorRect::new(x as f32, y as f32, w as f32, h as f32);
                comp.remote_slice_key(rect, |id| {
                    let win = WindowId::from_raw(id);
                    let surface = state.surface_for_window(win)?;
                    // Dropping a subsurface can change a composite without
                    // another root commit. Use ordinary KMS identity until
                    // the root alone has a known generation again.
                    if !surface.is_alive() || !get_children(&surface).is_empty() {
                        return None;
                    }
                    state.surface_commit_epoch(win)
                })
            } else {
                None
            };
            out.remote_slice.observe(key);
        }
    }

    pub(super) fn needs_desktop_repair(&self, callbacks_due: bool) -> bool {
        // A rejected queue may have withdrawn a color path, or the scene
        // changed while this head was waiting. Re-evaluate on its deadline.
        (self.desktop_stale
            && (self.needs_render || callbacks_due || self.capture_readback_pending()))
            || (self.needs_render && self.outputs.iter().any(|out| out.redraw.retry.retrying()))
    }

    fn request_color_delivery_after_desired_change(&mut self, output_idx: usize) {
        let Some(out) = self.outputs.get_mut(output_idx) else {
            return;
        };
        if !out.dpms_off {
            out.color_delivery_retry_required = true;
            self.needs_render = true;
        }
    }

    fn invalidate_color_delivery_after_hardware_change(&mut self, output_idx: usize) {
        let Some(out) = self.outputs.get_mut(output_idx) else {
            return;
        };
        out.discard_prime_wait();
        out.color_delivery.invalidate();
        if !out.dpms_off {
            if out.frame_pending {
                out.color_delivery_observation_uncertain = true;
                out.presentation_uncertain = true;
            }
            out.color_delivery_retry_required = true;
            self.needs_render = true;
        }
    }

    pub(super) fn any_frame_pending(&self) -> bool {
        self.outputs.iter().any(|o| !o.dpms_off && o.frame_pending)
    }

    /// Recompute from current enter/leave membership, including after
    /// hotplug, a mode switch or a late flip. Walk only surfaces requesting
    /// an idle callback, never the full scene on every input event.
    fn callback_targets<'a>(
        &'a self,
        state: &'a crate::backend::wayland::state::JwmWaylandState,
        now: std::time::Instant,
    ) -> impl Iterator<Item = (usize, std::time::Duration)> + 'a {
        state
            .idle_frame_callbacks
            .pending
            .values()
            .filter_map(move |request| {
                let ready = self.outputs.iter().enumerate().filter_map(|(index, out)| {
                    (!out.frame_pending
                        && out.prime_wait.is_none()
                        && !out.redraw.retry.waiting()
                        && !out.presentation_uncertain
                        && Self::output_participates(out, state)
                        && out.surfaces_on_output.contains(&request.surface)
                        && state.idle_callback_allowed(
                            &request.surface,
                            &out.output_name,
                            Rectangle::new(out.origin.into(), out.desktop_size().into()),
                        ))
                    .then_some((index, out.refresh_interval))
                });
                let target = kms_pacing::callback_target(request.since, now, ready)?;
                // A bare commit can still see a callback owned by an in-flight
                // flip. If it finished first, never rearm a zero-delay wakeup.
                (!target.1.is_zero() || request.last.is_alive()).then_some(target)
            })
    }

    pub(super) fn callback_wakeup(
        &self,
        can_present: bool,
        state: &crate::backend::wayland::state::JwmWaylandState,
        now: std::time::Instant,
    ) -> Option<std::time::Duration> {
        // Pending real work has its own pacing and retry deadlines, even
        // if an assembly failed before it could sample the callbacks.
        if !can_present || self.color_pipeline_delivery_blocked || self.needs_render {
            return None;
        }
        self.callback_targets(state, now)
            .map(|(_, delay)| delay)
            .min()
    }

    /// Re-evaluate after queuing as well as before updating. A queued
    /// frame wakes us by DRM event or watchdog, never a polling deadline.
    pub(super) fn pacing(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        recording: bool,
    ) -> Pacing {
        if self.session_suspended || self.retry_drm_at.is_some() {
            return Pacing {
                can_update: false,
                ..Default::default()
            };
        }
        let config = crate::config::CONFIG.load();
        let behavior = config.behavior();
        let allow_mixed = self.outputs.len() > 1
            && behavior.wayland_mixed_refresh
            && !state.session_locked
            && !recording
            && !behavior.color_management_render_path
            && !self.color_pipeline_delivery_blocked
            && !self.capture_readback_pending()
            && !self
                .outputs
                .iter()
                .any(|out| out.frame_pending && !Self::output_participates(out, state));
        if !allow_mixed && self.any_frame_pending() {
            return Pacing {
                can_update: false,
                ..Default::default()
            };
        }
        let heads = self
            .outputs
            .iter()
            .filter(|out| Self::output_participates(out, state))
            .map(|out| kms_pacing::Head {
                period: out.refresh_interval,
                pending: out.frame_pending,
                deferred: out.redraw.deferred,
                stable: out.stable_sdr(),
                adaptive: out.vrr_capability.adaptive_for_pacing(&out.vrr),
                retry_waiting: out.redraw.retry.waiting() || out.prime_wait.is_some(),
            });
        let mut pacing = kms_pacing::pacing(heads, allow_mixed);
        // Never replay a previous scene after a new client commit, damage
        // or a pending global redraw. The next master tick will subsume it.
        pacing.can_resume &= !state.needs_redraw && !self.needs_render;
        pacing
    }

    /// Locked frames that reached the screen since the last call, as
    /// `(output name, session_lock_epoch)`.
    pub(super) fn take_presented_locked_frames(&mut self) -> Vec<(String, u64)> {
        std::mem::take(&mut self.presented_locked_frames)
    }

    /// Whether `output_name` is a KMS output that is powered and can take
    /// frames. A DPMS-off output shows nothing and presents nothing.
    pub(super) fn eva_visible_output_rects(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> Vec<[f32; 4]> {
        self.outputs
            .iter()
            .filter_map(|output| {
                let (width, height) = output.desktop_size();
                let rect = [
                    output.origin.0 as f32,
                    output.origin.1 as f32,
                    width as f32,
                    height as f32,
                ];
                crate::backend::compositor_common::eva_overlay::eva_output_presentable(
                    !state.soft_disabled_outputs.contains(&output.output_name),
                    !output.dpms_off && !output.drm_mode_uncertain,
                    rect,
                )
                .then_some(rect)
            })
            .collect()
    }
    pub(super) fn output_is_lit(&self, output_name: &str) -> bool {
        self.outputs
            .iter()
            .any(|output| output.output_name == output_name && !output.dpms_off)
    }

    /// Wake the outer loop for an output retry, an overdue flip
    /// or a presentation callback waiting for a window to fit on one output.
    /// These deadlines remain active without new animation or client work.
    pub(super) fn next_frame_watchdog_wakeup(&self) -> Option<std::time::Duration> {
        let now = std::time::Instant::now();
        self.outputs
            .iter()
            .filter(|out| !out.dpms_off && out.frame_pending)
            .map(|out| {
                out.frame_pending_since
                    .map_or(std::time::Duration::ZERO, |since| {
                        let pending_for = now.checked_duration_since(since).unwrap_or_default();
                        frame_watchdog_remaining(out.refresh_interval, pending_for)
                    })
            })
            .chain(
                self.direct_presentation_waiting
                    .iter()
                    .map(|pending| pending.expires.saturating_duration_since(now)),
            )
            .chain(
                self.retry_drm_at
                    .map(|at| at.saturating_duration_since(now)),
            )
            .chain(
                self.outputs
                    .iter()
                    .filter_map(|out| out.redraw.retry.next_wakeup(now)),
            )
            .chain(self.outputs.iter().filter_map(|out| {
                out.prime_wait
                    .as_ref()
                    .map(|wait| wait.producer.wakeup(now))
            }))
            .min()
    }

    /// Retire page flips that exceeded their refresh-derived deadline before
    /// the scheduler decides whether KMS can accept another frame. This cannot
    /// live in `render_if_needed`: the outer loop deliberately suppresses that
    /// call while any frame is pending.
    pub(super) fn recover_stale_frames(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> usize {
        let now = std::time::Instant::now();
        let mut recovered = 0;
        let pending = self.direct_presentation_waiting.len();
        self.direct_presentation_waiting
            .retain(|wait| wait.expires > now && wait.live(state));

        let lock_epoch = state.session_locked.then_some(state.session_lock_epoch);
        for out in &mut self.outputs {
            if out.redraw.retry.take_ready(now, lock_epoch) && Self::output_participates(out, state)
            {
                // Retry a failed VRR restore at most once per local backoff.
                // Still try the actual frame if the test fails again.
                if !self.session_suspended
                    && self.retry_drm_at.is_none()
                    && !out.drm_mode_uncertain
                    && !out.frame_pending
                    && let Some(previous) = out.vrr.pending_rollback()
                {
                    out.stage_vrr_rollback(previous);
                }
                self.needs_render = true;
            }
            if out.dpms_off || !out.frame_pending {
                continue;
            }
            let timeout = frame_watchdog_timeout(out.refresh_interval);
            let stale = out.frame_pending_since.is_none_or(|since| {
                now.checked_duration_since(since).unwrap_or_default() >= timeout
            });
            if !stale {
                continue;
            }

            // A flip may have arrived during another callback. Keep the
            // expired deadline so calloop polls again without sleeping.
            if !self.session_suspended
                && let Some(boundary) = out.frame_pending_boundary.as_mut()
                && let Some(card) = self.cards.by_id.get(&out.card)
                && card.token.is_some()
                && boundary.repoll_readable(card.manager.device())
            {
                out.flips.watchdog_repoll();
                continue;
            }

            if !self.session_suspended
                && Self::output_participates(out, state)
                && out.retire_blocking_frame(lock_epoch)
            {
                self.desktop_stale = true;
                recovered += 1;
                continue;
            }

            log::warn!(
                "{}: output {} missed its {:?} page-flip deadline; force-clearing to recover",
                renderer_ctx("await page-flip vblank"),
                out.output.name(),
                timeout,
            );
            out.cancel_pending_frame(true);
            recovered += 1;
        }

        if recovered > 0 {
            self.needs_render = true;
        }
        if (recovered > 0 || self.direct_presentation_waiting.len() != pending)
            && !self.flush_pending.swap(true, Ordering::SeqCst)
        {
            let _ = self.flush_tx.send(());
        }
        recovered
    }

    pub(super) fn presentation_output_ready(&self, route: OutputRoute) -> bool {
        self.outputs.iter().any(|out| {
            out.presentation_output_generation == route.generation
                && !out.presentation_uncertain
                && !out.frame_pending
                && out.prime_wait.is_none()
                && !out.redraw.retry.waiting()
        })
    }

    pub(super) fn presentation_scene_is_dark(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        source_rect: (i32, i32, u32, u32),
    ) -> bool {
        let source = presentation_rect(source_rect);
        let mut presenting = false;
        let mut overlaps_dark = false;
        for out in &self.outputs {
            let participating = Self::output_participates(out, state);
            presenting |= participating;
            let (x, y) = out.origin;
            let (w, h) = out.desktop_size();
            let overlaps = w > 0
                && h > 0
                && presentation_rect((x, y, w as u32, h as u32))
                    .is_some_and(|output| source.is_some_and(|source| source.overlaps(output)));
            if overlaps {
                if participating {
                    return false;
                }
                overlaps_dark = true;
            }
        }
        !presenting || overlaps_dark
    }

    /// Put a synchronous, callback-free frame between a canceled page flip
    /// and the next submission that can own client feedback. The successful
    /// non-event commit finishes before any subsequent queue boundary, so a
    /// late event from the canceled flip cannot acknowledge a fresh frame.
    pub(super) fn recover_presentation_outputs(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> bool {
        if self.session_suspended
            || self.retry_drm_at.is_some()
            || self.color_pipeline_delivery_blocked
        {
            return false;
        }
        let mut recovered = false;
        for out in &mut self.outputs {
            if out.frame_pending
                || out.prime_wait.is_some()
                || !out.presentation_uncertain
                || out.drm_mode_uncertain
                || !Self::output_participates(out, state)
            {
                continue;
            }
            self.needs_render = true;
            out.drm_output.prepare_color_transition();
            let result = (|| -> Result<bool, String> {
                let frame = out
                    .drm_output
                    .render_frame::<_, KmsRenderElement>(
                        &mut self.renderer,
                        &[],
                        smithay::backend::renderer::Color32F::BLACK,
                        FrameFlags::empty(),
                    )
                    .map_err(|error| format!("render recovery frame: {error:?}"))?;
                if frame.is_empty {
                    return Err("empty recovery frame".into());
                }
                if frame.needs_sync()
                    && let PrimaryPlaneElement::Swapchain(primary) = frame.primary_element
                {
                    primary
                        .sync
                        .wait()
                        .map_err(|error| format!("wait for recovery frame: {error:?}"))?;
                }
                if out.discard_if_revoked(&self.seat_session) {
                    return Ok(false);
                }
                out.drm_output
                    .commit_frame()
                    .map(|()| true)
                    .map_err(|error| format!("commit recovery frame: {error:?}"))
            })();
            match result {
                Ok(false) => break,
                Ok(true) => {
                    out.presentation_uncertain = false;
                    // The barrier has no event. Recheck the CRTC on the
                    // replacement scene's first matching flip.
                    out.vrr_committed(true);
                    out.storage_confirmed = true;
                    out.scanout_sync = None;
                    out.color_delivery_observation_uncertain = false;
                    // The black frame establishes ordering; the normal
                    // software scene and color state still need a new flip.
                    out.color_delivery_retry_required = true;
                    recovered = true;
                    log::debug!(target: "jwm::kms::presentation",
                        "output={} recovery_barrier_completed", out.output_name);
                }
                Err(error) => log::debug!(target: "jwm::kms::presentation",
                    "output={} recovery_barrier_pending error={error}", out.output_name),
            }
        }
        recovered
    }

    /// Set the shared pending screencopy queue (called once after initialization).
    pub(super) fn set_screencopy_pending(
        &mut self,
        queue: crate::backend::wayland_udev::screencopy::PendingScreencopyQueue,
    ) {
        self.screencopy_pending = Some(queue);
    }

    /// Set the shared pending ext-image-copy-capture queue.
    pub(super) fn set_image_capture_pending(
        &mut self,
        queue: crate::backend::wayland_udev::image_copy_capture::PendingImageCaptureQueue,
    ) {
        self.image_capture_pending = Some(queue);
    }

    /// Record which external element classes the frame just rendered into the
    /// compositor texture. Called after every successful composited frame;
    /// `None` (or an all-clear set) when nothing was internalized, so the KMS
    /// assembly returns to drawing every visible class on the next frame.
    pub(super) fn set_internalized_external_frame(
        &mut self,
        frame: Option<InternalizedExternalFrame>,
    ) {
        self.internalized_external_frame = frame;
    }

    pub(super) fn set_capture_counters(
        &mut self,
        counters: std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
    ) {
        self.capture_counters = Some(counters);
    }

    fn note_screencopy_fulfilled(
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
    ) {
        if let Some(counters) = counters {
            let mut counters = counters.lock_safe();
            counters.note_screencopy_fulfilled();
        }
    }

    fn note_screencopy_render_failed(
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
    ) {
        if let Some(counters) = counters {
            let mut counters = counters.lock_safe();
            counters.note_screencopy_render_failed("screencopy render-drain failure");
        }
    }

    /// Count a queued screencopy frame that fails with `disposition`, the
    /// wlr-screencopy counterpart of `note_image_capture_frame_failed`. An
    /// output that is gone (unplugged or replaced by a rebuild) ended the
    /// stream; nothing failed to render, so counting it as a render failure
    /// showed every unplugged display as a render fault in the IPC capture
    /// diagnostics. A dark output stays a render failure, as it does for
    /// image-copy.
    fn note_screencopy_frame_failed(
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
        disposition: QueuedCaptureDisposition,
    ) {
        if disposition != QueuedCaptureDisposition::FailGone {
            Self::note_screencopy_render_failed(counters);
        } else if let Some(counters) = counters {
            let mut counters = counters.lock_safe();
            counters.note_screencopy_failed("screencopy capture source gone");
        }
    }

    fn note_image_capture_fulfilled(
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
    ) {
        if let Some(counters) = counters {
            let mut counters = counters.lock_safe();
            counters.note_image_copy_fulfilled();
        }
    }

    fn note_image_capture_render_failed(
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
    ) {
        if let Some(counters) = counters {
            let mut counters = counters.lock_safe();
            counters.note_image_copy_render_failed("image-copy render-drain failure");
        }
    }

    /// Count a queued image-copy frame that fails with `reason`. `stopped`
    /// means its source (a closed window, an unplugged or replaced output) is
    /// gone and the stream is over. That is an ordinary failure, as the
    /// dispatch path counts a capture on a gone source; counted as a render
    /// failure, every captured window that closed showed up as a render fault
    /// in the IPC capture diagnostics. Any other reason is a frame the
    /// renderer could not fill.
    fn note_image_capture_frame_failed(
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
        reason: ImageCaptureFailureReason,
    ) {
        if reason != ImageCaptureFailureReason::Stopped {
            Self::note_image_capture_render_failed(counters);
        } else if let Some(counters) = counters {
            let mut counters = counters.lock_safe();
            counters.note_image_copy_failed("image-copy capture source gone");
        }
    }

    /// Get the size of the primary (first) output
    #[allow(dead_code)]
    pub(super) fn primary_output_size(&self) -> (u32, u32) {
        self.outputs
            .first()
            .map(KmsOutputState::desktop_size)
            .map(|(w, h)| (w as u32, h as u32))
            .unwrap_or((1920, 1080))
    }

    /// Get the total bounding box size covering all outputs.
    pub(super) fn total_screen_size(&self) -> (u32, u32) {
        let bounded_extent = |origin: i32, size: i32| {
            (i64::from(origin) + i64::from(size)).clamp(0, i64::from(i32::MAX)) as u32
        };
        self.outputs
            .iter()
            .map(|o| {
                let (w, h) = o.desktop_size();
                (bounded_extent(o.origin.0, w), bounded_extent(o.origin.1, h))
            })
            .reduce(|(w, h), (x, y)| (w.max(x), h.max(y)))
            .map(|(w, h)| (w.max(1), h.max(1)))
            .unwrap_or((1920, 1080))
    }

    /// Run a closure with access to the raw GL context
    pub(super) fn with_renderer<F, R>(
        &mut self,
        f: F,
    ) -> Result<R, smithay::backend::renderer::gles::GlesError>
    where
        F: FnOnce(&smithay::backend::renderer::gles::ffi::Gles2) -> R,
    {
        self.renderer.with_context(f)
    }

    /// Run a closure with access to the GlesRenderer (for surface texture imports, etc.)
    pub(super) fn with_gles_renderer<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce(&mut GlesRenderer) -> R,
    {
        f(&mut self.renderer)
    }

    /// Whether Smithay currently owns the compositor output texture through a
    /// `GlesTexture::from_raw` wrapper. The generation is part of the identity:
    /// drivers may recycle the numeric texture name after a compositor resize.
    pub(super) fn compositor_output_texture_is_renderer_owned(
        &self,
        texture: u32,
        generation: u64,
    ) -> bool {
        self.compositor_texture_cache.as_ref().is_some_and(
            |(cached_texture, _, _, _, cached_generation, _)| {
                compositor_output_texture_identity_matches(
                    texture,
                    generation,
                    *cached_texture,
                    *cached_generation,
                )
            },
        ) && self
            .compositor_texture_keepalive
            .iter()
            .any(|(kept_generation, kept_texture)| {
                compositor_output_texture_identity_matches(
                    texture,
                    generation,
                    kept_texture.tex_id(),
                    *kept_generation,
                )
            })
    }

    /// Drop only the current compositor-output wrapper after the compositor
    /// has released every raw object which references it. Older resize-era
    /// wrappers deliberately stay pinned: their raw names were already deleted
    /// and may since have been recycled for unrelated textures.
    pub(super) fn retire_compositor_output_texture(
        &mut self,
        texture: u32,
        generation: u64,
    ) -> bool {
        let cache_matches = self.compositor_texture_cache.as_ref().is_some_and(
            |(cached_texture, _, _, _, cached_generation, _)| {
                compositor_output_texture_identity_matches(
                    texture,
                    generation,
                    *cached_texture,
                    *cached_generation,
                )
            },
        );
        if cache_matches {
            self.compositor_texture_cache.take();
        }

        let before = self.compositor_texture_keepalive.len();
        self.compositor_texture_keepalive
            .retain(|(kept_generation, kept_texture)| {
                !compositor_output_texture_identity_matches(
                    texture,
                    generation,
                    kept_texture.tex_id(),
                    *kept_generation,
                )
            });
        let retired = cache_matches || self.compositor_texture_keepalive.len() != before;
        if retired && let Err(error) = self.renderer.cleanup_texture_cache() {
            // Dropping the wrapper already queued the exact texture name. A
            // later renderer operation or EGL-context teardown will finish it;
            // importantly, no stale raw alias remains in the compositor.
            log::warn!(
                "{}: deferred compositor output texture cleanup after wrapper retirement: {error}",
                renderer_ctx("runtime compositor disable")
            );
        }
        retired
    }

    pub(super) fn request_screenshot(
        &mut self,
        path: crate::backend::compositor_common::screenshot::ScreenshotDestination,
    ) -> Result<(), crate::backend::compositor_common::screenshot::ScreenshotBusy> {
        self.screenshot_requests.request_full(path)?;
        self.needs_render = true;
        Ok(())
    }

    pub(super) fn request_screenshot_region(
        &mut self,
        path: crate::backend::compositor_common::screenshot::ScreenshotDestination,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    ) -> Result<(), crate::backend::compositor_common::screenshot::ScreenshotBusy> {
        // Extend only the validated normal/1 nonprimary case. Legacy primary
        // and unsupported-layout semantics are deliberately unchanged.
        if let Some(topology) = self.screenshot_topology()
            && let Some(route) = screenshot_route::select_nonprimary(&topology, (x, y, w, h))
        {
            // Reuse the process-wide queued/readback/worker admission budget.
            let mut admission =
                crate::backend::compositor_common::screenshot::ScreenshotQueue::default();
            admission.request_region(path, x, y, w, h)?;
            let request = admission
                .take_all()
                .pop_front()
                .expect("just admitted screenshot");
            self.routed_screenshots
                .push(request, topology, route, std::time::Instant::now());
        } else {
            self.screenshot_requests.request_region(path, x, y, w, h)?;
        }
        self.needs_render = true;
        Ok(())
    }

    fn screenshot_topology(&self) -> Option<Vec<screenshot_route::OutputSnapshot<Output>>> {
        if self.outputs.len() > screenshot_route::MAX_ROUTE_OUTPUTS {
            return None;
        }
        Some(
            self.outputs
                .iter()
                .map(|output| {
                    let transform = output.output.current_transform();
                    let (width, height) = desktop_pixel_size(output.mode_size, transform);
                    screenshot_route::OutputSnapshot {
                        identity: output.output.clone(),
                        x: output.origin.0,
                        y: output.origin.1,
                        width,
                        height,
                        unscaled_normal: !output.drm_mode_uncertain
                            && output.output.current_scale().fractional_scale() == 1.0
                            && transform == Transform::Normal,
                    }
                })
                .collect(),
        )
    }

    pub(super) fn cancel_routed_screenshots(&mut self) {
        self.routed_screenshots.clear();
    }

    pub(super) fn next_routed_screenshot_wakeup(&self) -> Option<std::time::Duration> {
        self.routed_screenshots
            .next_wakeup(std::time::Instant::now())
    }

    /// CPU-only maintenance, called even when presentation/session gates close.
    pub(super) fn poll_routed_screenshots(&mut self, disabled: &HashSet<String>) {
        use crate::backend::compositor_common::screenshot::ScreenshotRequest;
        if !self.routed_screenshots.has_pending() {
            return;
        }
        let topology = self.screenshot_topology();
        let outputs = &self.outputs;
        let retired = self.routed_screenshots.retire_unservable(
            topology.as_deref(),
            |index| {
                outputs.get(index).is_some_and(|output| {
                    !output.dpms_off && !disabled.contains(&output.output_name)
                })
            },
            |request| match request {
                ScreenshotRequest::Full { path, .. } | ScreenshotRequest::Region { path, .. } => {
                    path.is_cancelled()
                }
            },
            std::time::Instant::now(),
        );
        for (request, reason) in retired {
            let path = match &request {
                ScreenshotRequest::Full { path, .. } | ScreenshotRequest::Region { path, .. } => {
                    path
                }
            };
            log::warn!(
                "[kms] routed screenshot {} dropped: {reason}",
                path.display()
            );
            // Dropping the owned request releases its permit and disconnects
            // memory receivers. Never reinterpret it in the legacy queue.
        }
    }

    /// Take the latest presentation time (returns None if not updated since last take).
    pub(super) fn take_presentation_time(&mut self) -> Option<std::time::Instant> {
        self.last_presentation_time.take()
    }

    /// Check if 10-bit rendering formats are available.
    pub(super) fn supports_10bit(&self) -> bool {
        self.dmabuf_render_formats()
            .iter()
            .any(|f| f.code == Fourcc::Argb2101010 || f.code == Fourcc::Xrgb2101010)
    }

    /// Query VRR capabilities for a given output (by index into self.outputs).
    pub(super) fn query_vrr_for_output(
        &self,
        output_idx: usize,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> Option<crate::backend::api::VrrCapabilities> {
        let output = self.outputs.get(output_idx)?;
        let crtc_has_vrr_property = output.vrr_property.is_some();
        let vrr_supported_without_modeset = output.vrr_capability.supported();
        let supported =
            reported_vrr_supported(crtc_has_vrr_property, vrr_supported_without_modeset);
        let observed = self.observed_vrr(output, state);
        let cfg = crate::config::CONFIG.load();
        let b = cfg.behavior();
        Some(crate::backend::api::VrrCapabilities {
            // The same probe the `Backend::set_vrr_enabled` gate reads; the CRTC
            // property alone is present on every amdgpu/i915 CRTC.
            supported,
            current_enabled: observed.unwrap_or(false),
            control: Some(output.vrr.control_status(
                output.vrr_override,
                supported,
                observed.is_some(),
            )),
            min_refresh_hz: b.vrr_min_fps,
            max_refresh_hz: b.vrr_max_fps,
        })
    }

    /// Return the cached per-CRTC color pipeline capabilities for a given
    /// output. Caps are probed once at output init (see `KmsState::new`) and
    /// stored on `KmsOutputState.color_pipeline_caps`; this is a pure read.
    pub(super) fn query_color_pipeline_caps_for_output(
        &self,
        output_idx: usize,
    ) -> Option<crate::backend::api::KmsColorPipelineCaps> {
        self.outputs.get(output_idx)?.color_pipeline_caps.clone()
    }

    /// Whether any capture consumer (IPC screenshot, wlr-screencopy,
    /// ext-image-copy-capture) waits on this frame. The frame loop passes this
    /// to the compositor so it derives the explicitly encoded capture view;
    /// per the frame-tail domain table, pending capture never enters the
    /// color-delivery route decision.
    pub(super) fn capture_readback_pending(&self) -> bool {
        self.screenshot_requests.has_pending()
            || self.routed_screenshots.has_pending()
            || self
                .screencopy_pending
                .as_ref()
                .is_some_and(|queue| !queue.lock_safe().is_empty())
            || self
                .image_capture_pending
                .as_ref()
                .is_some_and(|queue| !queue.lock_safe().is_empty())
    }

    /// Build the per-frame plan for the elements Smithay assembles outside
    /// the compositor's common linear-sRGB texture: cursor (theme bitmap or
    /// software fallback), drag icon, session-lock surface, and top/overlay
    /// layer surface trees, each with their subsurface trees. The same plan
    /// gates the KMS element assembly in `render_if_needed`, feeds the
    /// delivery-route blocker list, and fills the IPC diagnostics, so check
    /// and draw cannot drift apart. Classes the staging pass internalized
    /// carry the `Internalized` disposition (applied afterwards via
    /// `apply_internalized`): they leave the KMS assembly and stop blocking
    /// the linear route; every other visible class still requires the global
    /// encoded-sRGB fallback.
    pub(super) fn external_element_color_plan(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        cursor_override: Option<StdCursorKind>,
    ) -> ExternalElementColorPlan {
        let dmabuf_texture_formats = self.renderer.egl_context().dmabuf_texture_formats();
        let cursor_position =
            rounded_pointer_location(state.pointer_location.x, state.pointer_location.y);
        let mut plan = ExternalElementColorPlan {
            cursor: state.frame_cursor(cursor_override),
            cursor_position,
            outputs: Vec::with_capacity(self.outputs.len()),
        };
        for output in &self.outputs {
            let participating =
                !output.dpms_off && !state.soft_disabled_outputs.contains(&output.output_name);
            let mut output_plan =
                OutputExternalElementPlan::new(output.output_name.clone(), participating);
            if participating {
                self.observe_output_external_elements(
                    state,
                    output,
                    &plan.cursor,
                    cursor_position,
                    dmabuf_texture_formats,
                    &mut output_plan,
                );
            }
            plan.outputs.push(output_plan);
        }
        plan
    }

    /// Observe every external element class on one participating output. The
    /// judgment is per class per output: absent sources, uncommitted trees,
    /// and off-output geometry all stay `Hidden` and never force the
    /// exact-sRGB fallback.
    fn observe_output_external_elements(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        output: &KmsOutputState,
        cursor: &FrameCursor,
        cursor_position: Option<(i32, i32)>,
        dmabuf_texture_formats: &FormatSet,
        output_plan: &mut OutputExternalElementPlan,
    ) {
        // A hidden pointer still has a host output: a drag icon may need
        // its position and scale even when no cursor pixels should be drawn.
        output_plan.cursor_position = cursor_position
            .filter(|&point| point_in_output(point, output.origin, output.desktop_size()));
        let (disposition, basis) = match (cursor, cursor_position, output_plan.cursor_position) {
            (FrameCursor::Hidden, _, _) => {
                (ExternalElementDisposition::Hidden, "client_cursor_hidden")
            }
            (_, None, _) => (
                ExternalElementDisposition::ExternalAssembly,
                "pointer_position_unknown",
            ),
            (_, _, None) => (ExternalElementDisposition::Hidden, "pointer_off_output"),
            (FrameCursor::Named(_), _, Some(_)) => (
                classify_external_element(true, true, true),
                "pointer_on_output",
            ),
            (FrameCursor::Surface(client), _, Some(_)) => {
                let content =
                    summarize_external_surface_tree(&client.surface, dmabuf_texture_formats);
                if content.has_drawable() {
                    (
                        classify_external_element(true, true, content.all_importable()),
                        "client_cursor_surface",
                    )
                } else {
                    (
                        ExternalElementDisposition::Hidden,
                        "client_cursor_uncommitted",
                    )
                }
            }
        };
        output_plan.observe(ExternalElementClass::Cursor, disposition, basis);

        match state.dnd_icon.as_ref() {
            None => output_plan.observe(
                ExternalElementClass::DragIcon,
                ExternalElementDisposition::Hidden,
                "no_drag_icon",
            ),
            Some(icon) => {
                let content =
                    summarize_external_surface_tree(&icon.surface, dmabuf_texture_formats);
                if !content.has_drawable() {
                    // An icon without a committed buffer produces no render
                    // elements anywhere, so it must not force the fallback.
                    output_plan.observe(
                        ExternalElementClass::DragIcon,
                        ExternalElementDisposition::Hidden,
                        "drag_icon_tree_uncommitted",
                    );
                } else if cursor_position.is_none() {
                    output_plan.observe(
                        ExternalElementClass::DragIcon,
                        ExternalElementDisposition::ExternalAssembly,
                        "pointer_position_unknown",
                    );
                } else {
                    // The icon follows the pointer and can straddle an output
                    // boundary, and the assembly places it on every
                    // participating output (clipped at scanout). Conservatively
                    // mark every participating output as hosting it.
                    output_plan.observe(
                        ExternalElementClass::DragIcon,
                        classify_external_element(true, true, content.all_importable()),
                        "drag_icon_follows_pointer",
                    );
                }
            }
        }

        if !state.session_locked {
            output_plan.observe(
                ExternalElementClass::SessionLock,
                ExternalElementDisposition::Hidden,
                "session_unlocked",
            );
        } else {
            match state.lock_surfaces.get(&output.output_name) {
                // Without a lock surface only the domain-invariant black
                // shield reaches scanout on this output.
                None => output_plan.observe(
                    ExternalElementClass::SessionLock,
                    ExternalElementDisposition::Hidden,
                    "no_lock_surface_on_output",
                ),
                Some(lock_surface) => {
                    let content = summarize_external_surface_tree(
                        lock_surface.wl_surface(),
                        dmabuf_texture_formats,
                    );
                    if content.has_drawable() {
                        output_plan.observe(
                            ExternalElementClass::SessionLock,
                            classify_external_element(true, true, content.all_importable()),
                            "lock_surface_committed",
                        );
                    } else {
                        output_plan.observe(
                            ExternalElementClass::SessionLock,
                            ExternalElementDisposition::Hidden,
                            "lock_surface_uncommitted",
                        );
                    }
                }
            }
        }

        let map = layer_map_for_output(&output.output);
        for (layer, class) in [
            (WlrLayer::Top, ExternalElementClass::LayerTop),
            (WlrLayer::Overlay, ExternalElementClass::LayerOverlay),
        ] {
            let mut any_drawable = false;
            let mut any_unimportable = false;
            let mut basis = "no_layer_mapped";
            for layer_surface in map.layers_on(layer) {
                let Some(geometry) = map.layer_geometry(layer_surface) else {
                    continue;
                };
                let overlaps = rect_overlaps_output(
                    (
                        output.origin.0 + geometry.loc.x,
                        output.origin.1 + geometry.loc.y,
                    ),
                    (geometry.size.w, geometry.size.h),
                    output.origin,
                    output.desktop_size(),
                );
                if !overlaps {
                    basis = "layer_outside_output";
                    continue;
                }
                let content = summarize_external_surface_tree(
                    layer_surface.wl_surface(),
                    dmabuf_texture_formats,
                );
                if !content.has_drawable() {
                    basis = "layer_tree_uncommitted";
                    continue;
                }
                any_drawable = true;
                if !content.all_importable() {
                    any_unimportable = true;
                }
            }
            if any_drawable {
                basis = "layer_overlaps_output";
            }
            output_plan.observe(
                class,
                classify_external_element(any_drawable, any_drawable, !any_unimportable),
                basis,
            );
        }
    }

    /// Composite one set of KMS render elements into a single offscreen
    /// texture through the same Smithay GL paths the scanout assembly uses,
    /// preserving premultiplied-alpha, encoded-sRGB content 1:1. `None` means
    /// the import/draw failed and the owning class must stay external this
    /// frame (fail-closed into the exact-sRGB fallback).
    ///
    /// `scale` is the output scale the elements were built for, as the scanout
    /// assembly's damage tracker has it. Smithay sizes a surface element from
    /// the tracker's scale (`view.dst.to_physical(scale)`), so compositing a
    /// tree built at scale 2 through a scale-1 tracker drew it at its logical
    /// size into the top-left quarter of its physical-sized texture. Elements
    /// that are physical already (cursor bitmaps, solid rects) pass 1.0.
    fn composite_elements_to_texture(
        renderer: &mut GlesRenderer,
        elements: &[KmsRenderElement],
        size: (i32, i32),
        scale: f64,
    ) -> Option<GlesTexture> {
        if size.0 <= 0 || size.1 <= 0 {
            return None;
        }
        let mut texture =
            Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, size.into())
                .map_err(|error| {
                    log::debug!("[kms-cm] external element offscreen alloc failed: {error:?}");
                    error
                })
                .ok()?;
        let mut target = renderer
            .bind(&mut texture)
            .map_err(|error| {
                log::debug!("[kms-cm] external element offscreen bind failed: {error:?}");
                error
            })
            .ok()?;
        let phys: Size<i32, Physical> = size.into();
        let mut tracker = OutputDamageTracker::new(phys, Scale::from(scale), Transform::Normal);
        // age=0 forces a full redraw; the transparent clear keeps uncovered
        // texels see-through so the compositor blends exactly the element.
        tracker
            .render_output(
                renderer,
                &mut target,
                0,
                elements,
                smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 0.0),
            )
            .map_err(|error| {
                log::debug!("[kms-cm] external element offscreen render failed: {error:?}");
                error
            })
            .ok()?;
        drop(target);
        // `render_output` flips Y in its projection, so the texture is stored
        // top-to-bottom and the compositor samples it with a plain 0..1 UV.
        Some(texture)
    }

    /// The common-linear adapter carries no per-element color transform, so
    /// every drawable surface in an external tree must be undescribed or
    /// exactly sRGB-default. A described PQ/HLG/wide-gamut tree fails this
    /// check and its class stays on the external assembly path — fail-closed
    /// rather than guessing at the source domain.
    fn tree_descriptions_stay_srgb_default(
        surface: &WlSurface,
        surface_params: Option<&SurfaceColorDescriptions>,
    ) -> bool {
        let Some(params) = surface_params else {
            return true;
        };
        let mut supported = true;
        with_surface_tree_downward(
            surface,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |child_surface, _, _| {
                if let Some(params) = params.get(&child_surface.id()) {
                    supported &=
                        crate::backend::wayland_udev::color_pipeline::description_is_srgb_default(
                            params,
                        );
                }
            },
            |_, _, _| true,
        );
        supported
    }

    /// Stage one external surface tree: import through the renderer and
    /// composite it into an offscreen texture at `scale`, mirroring the KMS
    /// assembly's `render_elements` placement (root at `root_global` in global
    /// physical pixels, subsurface offsets scaled). The returned rectangle is
    /// the tree's visible bounding box in global physical pixels.
    fn stage_surface_tree(
        renderer: &mut GlesRenderer,
        surface: &WlSurface,
        root_global: (i32, i32),
        scale: f64,
        surface_params: Option<&SurfaceColorDescriptions>,
        draws: &mut Vec<super::super::compositor::ExternalElementVisual>,
    ) -> bool {
        if !Self::tree_descriptions_stay_srgb_default(surface, surface_params) {
            return false;
        }
        let bbox = smithay::desktop::utils::bbox_from_surface_tree(
            surface,
            Point::<i32, smithay::utils::Logical>::from((0, 0)),
        );
        if bbox.size.w <= 0 || bbox.size.h <= 0 {
            return false;
        }
        if import_surface_tree(renderer, surface).is_err() {
            return false;
        }
        let offset: Point<i32, Physical> = (
            (-f64::from(bbox.loc.x) * scale).round() as i32,
            (-f64::from(bbox.loc.y) * scale).round() as i32,
        )
            .into();
        let elements: Vec<KmsRenderElement> = render_elements_from_surface_tree(
            renderer,
            surface,
            offset,
            Scale::from(scale),
            1.0,
            Kind::Unspecified,
        );
        if elements.is_empty() {
            return false;
        }
        let size = (
            (f64::from(bbox.size.w) * scale).ceil() as i32,
            (f64::from(bbox.size.h) * scale).ceil() as i32,
        );
        let Some(texture) = Self::composite_elements_to_texture(renderer, &elements, size, scale)
        else {
            return false;
        };
        let rect = [
            root_global.0 + (f64::from(bbox.loc.x) * scale).round() as i32,
            root_global.1 + (f64::from(bbox.loc.y) * scale).round() as i32,
            size.0,
            size.1,
        ];
        let tex_id = texture.tex_id();
        draws.push(super::super::compositor::ExternalElementVisual {
            texture: tex_id,
            owner: Some(texture),
            rect,
            content_key: surface_tree_content_key(&elements, size, scale),
        });
        true
    }

    /// Stage the pointer cursor (theme bitmap or procedural fallback) at its
    /// hotspot-adjusted global physical position, mirroring the KMS assembly's
    /// per-output scale selection through the pointer's host output.
    fn stage_cursor(
        &mut self,
        plan: &ExternalElementColorPlan,
        surface_params: Option<&SurfaceColorDescriptions>,
        draws: &mut Vec<super::super::compositor::ExternalElementVisual>,
    ) -> bool {
        if !class_is_staging_candidate(plan, ExternalElementClass::Cursor) {
            return false;
        }
        // The plan resolves the pointer's host output once for check and draw
        // alike; an unplaceable pointer cannot be staged and keeps its blocker.
        let Some(host_idx) = plan
            .outputs
            .iter()
            .position(|output| output.participating && output.cursor_position.is_some())
        else {
            return false;
        };
        let Some((cursor_x, cursor_y)) = plan.outputs[host_idx].cursor_position else {
            return false;
        };
        let scale: Scale<f64> = self.outputs[host_idx]
            .output
            .current_scale()
            .fractional_scale()
            .into();
        let cursor_kind = match &plan.cursor {
            FrameCursor::Hidden => return false,
            FrameCursor::Named(kind) => *kind,
            FrameCursor::Surface(client) => {
                let Some(location) = client.location((cursor_x, cursor_y), scale) else {
                    return false;
                };
                return Self::stage_surface_tree(
                    &mut self.renderer,
                    &client.surface,
                    (location.x, location.y),
                    scale.x,
                    surface_params,
                    draws,
                );
            }
        };
        let cursor_scale = scale.x.max(1.0).ceil() as u32;

        match self.cursor_bitmaps.bitmap(cursor_kind, cursor_scale) {
            Some(bitmap) => {
                let size = (bitmap.width, bitmap.height);
                if size.0 <= 0 || size.1 <= 0 {
                    return false;
                }
                let element = match MemoryRenderBufferRenderElement::from_buffer(
                    &mut self.renderer,
                    Point::<f64, Physical>::from((0.0, 0.0)),
                    &bitmap.buffer,
                    None,
                    None,
                    None,
                    Kind::Cursor,
                ) {
                    Ok(element) => element,
                    Err(_) => return false,
                };
                // The theme bitmap is rasterised at the physical size already.
                let Some(texture) = Self::composite_elements_to_texture(
                    &mut self.renderer,
                    &[KmsRenderElement::Memory(element)],
                    size,
                    1.0,
                ) else {
                    return false;
                };
                let tex_id = texture.tex_id();
                draws.push(super::super::compositor::ExternalElementVisual {
                    texture: tex_id,
                    owner: Some(texture),
                    rect: [
                        cursor_x - bitmap.xhot,
                        cursor_y - bitmap.yhot,
                        size.0,
                        size.1,
                    ],
                    content_key: cursor_bitmap_content_key(
                        cursor_kind,
                        cursor_scale,
                        self.cursor_bitmaps.generation,
                    ),
                });
                true
            }
            None => {
                // The procedural software fallback: body rects first, then the
                // +1px shadow rects, exactly the KMS front-to-back order.
                let mut min_x = i32::MAX;
                let mut min_y = i32::MAX;
                let mut max_x = i32::MIN;
                let mut max_y = i32::MIN;
                for &(rx, ry, rw, rh) in CURSOR_RECTS {
                    for (x, y) in [(rx, ry), (rx + 1, ry + 1)] {
                        min_x = min_x.min(x);
                        min_y = min_y.min(y);
                        max_x = max_x.max(x + rw);
                        max_y = max_y.max(y + rh);
                    }
                }
                let mut elements: Vec<KmsRenderElement> = Vec::new();
                for &(rx, ry, rw, rh) in CURSOR_RECTS {
                    let geo: Rectangle<i32, Physical> =
                        Rectangle::new((rx - min_x, ry - min_y).into(), (rw, rh).into());
                    elements.push(KmsRenderElement::Solid(SolidColorRenderElement::new(
                        Id::new(),
                        geo,
                        0usize,
                        smithay::backend::renderer::Color32F::new(0.98, 0.98, 0.98, 1.0),
                        Kind::Cursor,
                    )));
                }
                for &(rx, ry, rw, rh) in CURSOR_RECTS {
                    let geo: Rectangle<i32, Physical> =
                        Rectangle::new((rx + 1 - min_x, ry + 1 - min_y).into(), (rw, rh).into());
                    elements.push(KmsRenderElement::Solid(SolidColorRenderElement::new(
                        Id::new(),
                        geo,
                        0usize,
                        smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 0.55),
                        Kind::Cursor,
                    )));
                }
                // The fallback rects are physical pixels.
                let Some(texture) = Self::composite_elements_to_texture(
                    &mut self.renderer,
                    &elements,
                    (max_x - min_x, max_y - min_y),
                    1.0,
                ) else {
                    return false;
                };
                let tex_id = texture.tex_id();
                draws.push(super::super::compositor::ExternalElementVisual {
                    texture: tex_id,
                    owner: Some(texture),
                    rect: [
                        cursor_x + min_x,
                        cursor_y + min_y,
                        max_x - min_x,
                        max_y - min_y,
                    ],
                    content_key: procedural_cursor_content_key(),
                });
                true
            }
        }
    }

    /// Stage the drag-and-drop icon following the pointer, mirroring the KMS
    /// placement (`cursor + icon.offset` in global physical pixels) and the
    /// pointer host output's scale.
    fn stage_drag_icon(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        plan: &ExternalElementColorPlan,
        surface_params: Option<&SurfaceColorDescriptions>,
        draws: &mut Vec<super::super::compositor::ExternalElementVisual>,
    ) -> bool {
        if !class_is_staging_candidate(plan, ExternalElementClass::DragIcon) {
            return false;
        }
        let Some(icon) = state.dnd_icon.as_ref() else {
            return false;
        };
        // Without a resolved pointer the assembly draws nothing but blocks;
        // keep that fail-closed shape here.
        let Some((cursor_x, cursor_y)) = plan.cursor_position else {
            return false;
        };
        let host_scale = plan
            .outputs
            .iter()
            .position(|output| output.participating && output.cursor_position.is_some())
            .map(|idx| self.outputs[idx].output.current_scale().fractional_scale())
            .unwrap_or(1.0);
        Self::stage_surface_tree(
            &mut self.renderer,
            &icon.surface,
            (cursor_x + icon.offset.x, cursor_y + icon.offset.y),
            host_scale,
            surface_params,
            draws,
        )
    }

    /// Stage every overlapping surface of one layer-shell class across the
    /// participating outputs. All-or-nothing per class: any instance that
    /// fails to import or composite rolls back the class's staged draws so
    /// the frame can fall back as a whole.
    fn stage_layer_class(
        &mut self,
        plan: &ExternalElementColorPlan,
        layer: WlrLayer,
        class: ExternalElementClass,
        surface_params: Option<&SurfaceColorDescriptions>,
        draws: &mut Vec<super::super::compositor::ExternalElementVisual>,
    ) -> bool {
        if !class_is_staging_candidate(plan, class) {
            return false;
        }
        let staged_before = draws.len();
        let mut staged_any = false;
        for idx in 0..self.outputs.len() {
            let Some(output_plan) = plan.output(idx) else {
                continue;
            };
            if output_plan.class(class).disposition != ExternalElementDisposition::ExternalAssembly
            {
                continue;
            }
            let output = &self.outputs[idx];
            let (ox, oy) = output.origin;
            let (out_w, out_h) = output.desktop_size();
            let scale = output.output.current_scale().fractional_scale();
            // Collect first: the layer map borrows the output while the
            // composite below needs the renderer.
            let map = layer_map_for_output(&output.output);
            let mut instances: Vec<(WlSurface, Point<i32, smithay::utils::Logical>)> = Vec::new();
            for layer_surface in map.layers_on(layer) {
                let Some(geometry) = map.layer_geometry(layer_surface) else {
                    continue;
                };
                if !rect_overlaps_output(
                    (ox + geometry.loc.x, oy + geometry.loc.y),
                    (geometry.size.w, geometry.size.h),
                    (ox, oy),
                    (out_w, out_h),
                ) {
                    continue;
                }
                instances.push((layer_surface.wl_surface().clone(), geometry.loc));
            }
            drop(map);
            for (surface, loc) in instances {
                if !Self::stage_surface_tree(
                    &mut self.renderer,
                    &surface,
                    (ox + loc.x, oy + loc.y),
                    scale,
                    surface_params,
                    draws,
                ) {
                    draws.truncate(staged_before);
                    return false;
                }
                staged_any = true;
            }
        }
        staged_any
    }

    /// Stage every internalizable external element class visible this frame
    /// into textures the compositor can draw into its common linear-sRGB
    /// target. The draw list is accumulated front-to-back in exactly the KMS
    /// element order (cursor, drag icon, overlay, top) and reversed at the end
    /// for the compositor's back-to-front painter order. Classes that fail
    /// staging keep their `ExternalAssembly`/`ImportBlocked` disposition, so
    /// the untouched plan still forces the exact-sRGB fallback and the KMS
    /// assembly keeps drawing them — never dropped, never mixed-domain.
    pub(super) fn stage_external_elements_for_linear(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        plan: &ExternalElementColorPlan,
    ) -> StagedExternalElements {
        let surface_params = state
            .color_manager
            .as_ref()
            .map(|manager| manager.snapshot_surface_params());
        let mut draws = Vec::new();
        let mut classes = [false; ExternalElementClass::ALL.len()];
        if self.stage_cursor(plan, surface_params.as_ref(), &mut draws) {
            classes[ExternalElementClass::Cursor.index()] = true;
        }
        if self.stage_drag_icon(state, plan, surface_params.as_ref(), &mut draws) {
            classes[ExternalElementClass::DragIcon.index()] = true;
        }
        if self.stage_layer_class(
            plan,
            WlrLayer::Overlay,
            ExternalElementClass::LayerOverlay,
            surface_params.as_ref(),
            &mut draws,
        ) {
            classes[ExternalElementClass::LayerOverlay.index()] = true;
        }
        if self.stage_layer_class(
            plan,
            WlrLayer::Top,
            ExternalElementClass::LayerTop,
            surface_params.as_ref(),
            &mut draws,
        ) {
            classes[ExternalElementClass::LayerTop.index()] = true;
        }
        draws.reverse();
        StagedExternalElements { draws, classes }
    }

    /// Record the current frame's color-delivery decision without claiming it
    /// reached the display. `render_if_needed` attaches the prepared plan to a
    /// successfully queued framebuffer; `on_vblank` is the only promotion
    /// point into the last-success snapshot. The external-element plan that
    /// gated the assembly is recorded alongside, so the IPC diagnosis shows
    /// the same classes the route decision saw.
    ///
    /// The compositor's frame tail arrives as the typed `LinearTailStatus`
    /// from the domain table: when the common-linear target is unavailable the
    /// aggregate `compositor_encoded_tail` name is emitted; otherwise every
    /// visible encoded-only overlay class is reported under its own name, in
    /// `TailOverlayClass::ALL` draw order, ahead of the KMS-side classes.
    pub(super) fn record_color_delivery_attempt(
        &mut self,
        decision: &ColorPipelineDecision,
        external_element_plan: &ExternalElementColorPlan,
        compositor_tail: &super::super::compositor::tail_domain::LinearTailStatus,
        scene_linear_active: bool,
    ) {
        let compositor_tail_safe = compositor_tail.linear_tail_safe();
        let linear_tail_blockers =
            linear_tail_blocker_names(compositor_tail, external_element_plan);
        let linear_tail_safe = compositor_tail_safe && external_element_plan.is_safe();
        debug_assert_eq!(linear_tail_safe, linear_tail_blockers.is_empty());
        let prepared = prepared_color_delivery(decision, linear_tail_safe, scene_linear_active);
        self.color_delivery_policy_sequence = self.color_delivery_policy_sequence.saturating_add(1);
        self.last_color_delivery_policy =
            Some(crate::backend::api::ColorDeliveryPolicyDecisionStatus {
                sequence: self.color_delivery_policy_sequence,
                composited_route: prepared.route.into(),
                blocked: decision.delivery_blocked,
                reason: prepared.fallback_reason.map(str::to_owned),
                scene_linear_active,
                linear_tail_safe,
                linear_tail_blockers: Some(linear_tail_blockers),
                external_elements: Some(external_element_plan.class_statuses()),
            });
        self.prepared_color_delivery = (!decision.delivery_blocked).then_some(prepared);
    }

    fn ensure_legacy_color_delivery_attempt(&mut self) {
        if !legacy_color_delivery_attempt_needed(self.prepared_color_delivery.as_ref()) {
            return;
        }
        let prepared = PreparedColorDelivery {
            route: "legacy_encoded_srgb",
            working_space: "legacy_encoded_srgb",
            targets_output_profile: false,
            fallback_reason: Some("effects_compositor_inactive"),
        };
        self.color_delivery_policy_sequence = self.color_delivery_policy_sequence.saturating_add(1);
        self.last_color_delivery_policy =
            Some(crate::backend::api::ColorDeliveryPolicyDecisionStatus {
                sequence: self.color_delivery_policy_sequence,
                composited_route: prepared.route.into(),
                blocked: false,
                reason: prepared.fallback_reason.map(str::to_owned),
                scene_linear_active: false,
                linear_tail_safe: false,
                linear_tail_blockers: None,
                // The legacy path has no external-element plan; the field
                // stays absent rather than claiming an empty inventory.
                external_elements: None,
            });
        self.prepared_color_delivery = Some(prepared);
    }

    fn color_delivery_plan_for_output(
        &self,
        output_idx: usize,
        direct_scanout: bool,
        direct_pq: bool,
    ) -> Option<ColorDeliveryPlan> {
        let output = self.outputs.get(output_idx)?;
        let hdr_metadata_active = output.installed_hdr_metadata_blob.is_some();
        if direct_scanout {
            return Some(ColorDeliveryPlan {
                policy_sequence: self.color_delivery_policy_sequence,
                route: "direct_scanout".into(),
                working_space: "client_buffer".into(),
                target_transfer_function: if direct_pq {
                    "st2084_pq"
                } else {
                    "source_buffer_unknown"
                }
                .into(),
                target_primaries: if direct_pq {
                    "bt2020"
                } else {
                    "source_buffer_unknown"
                }
                .into(),
                hdr_metadata_active,
                // `set_hdr_metadata_for_output` commits Colorspace and
                // HDR_OUTPUT_METADATA in one request, and the chain gate
                // guarantees the BT2020_RGB enum exists before it can
                // enable — so an active signal is BT.2020, not unspecified.
                // Saying "unspecified" made the only proof of what the
                // display is being told useless for verifying an enable.
                colorspace_signal: if hdr_metadata_active {
                    "bt2020_rgb".into()
                } else {
                    "default_sdr".into()
                },
                fallback_reason: None,
            });
        }

        let prepared = self.prepared_color_delivery.as_ref()?;
        let (target_transfer_function, target_primaries) = if prepared.targets_output_profile {
            (
                transfer_kind_name(output.output_tf),
                output_primaries_name_for_target(output.staged_hdr_caps()),
            )
        } else {
            ("srgb".into(), "srgb".into())
        };
        Some(ColorDeliveryPlan {
            policy_sequence: self.color_delivery_policy_sequence,
            route: prepared.route.into(),
            working_space: prepared.working_space.into(),
            target_transfer_function,
            target_primaries,
            hdr_metadata_active,
            colorspace_signal: if hdr_metadata_active {
                "bt2020_rgb".into()
            } else {
                "default_sdr".into()
            },
            fallback_reason: prepared.fallback_reason.map(str::to_owned),
        })
    }

    /// Rebuild output transfer/gamut targets after the backend has attached
    /// EDID capabilities to each Smithay `Output`.
    ///
    /// KMS construction necessarily precedes that attachment, so the initial
    /// cache is the conservative sRGB default. A changed target invalidates
    /// both pieces of installed hardware state: retaining either the previous
    /// OETF LUT or CTM for even one frame would scan out pixels in the wrong
    /// color domain.
    pub(super) fn refresh_output_color_targets(&mut self) -> bool {
        let targets: Vec<_> = self
            .outputs
            .iter()
            .map(|output| {
                let params =
                    crate::backend::wayland_udev::color_management::params_for_output_target(
                        output.staged_hdr_caps(),
                    );
                output_color_target(&params)
            })
            .collect();

        let mut changed = false;
        let mut ready = true;
        for (index, (output_tf, output_ctm)) in targets.into_iter().enumerate() {
            if self.outputs[index].output_tf == output_tf
                && self.outputs[index].output_ctm == output_ctm
            {
                continue;
            }

            if self.outputs[index].installed_gamma_lut.is_some()
                || self.outputs[index].installed_ctm.is_some()
            {
                // Clear the stale CTM+LUT pair in one atomic request: the two
                // stages must leave scanout together, never one at a time.
                if let Err(error) =
                    self.apply_scanout_color_goals(&[(index, OutputScanoutColorGoal::CLEAR)])
                {
                    log::warn!(
                        "[kms-cm] stale color stage teardown on {} failed: {error}",
                        self.outputs[index].output_name,
                    );
                    // Keep the cached target paired with the tracked hardware
                    // state. The per-frame refresh retries this transition and
                    // suppresses presentation in the meantime.
                    ready = false;
                    continue;
                }
            }

            self.outputs[index].output_tf = output_tf;
            self.outputs[index].output_ctm = output_ctm;
            changed = true;
            log::info!(
                "[kms-cm] refreshed output target for {} (tf={output_tf:?})",
                self.outputs[index].output_name,
            );
        }

        if changed {
            self.needs_render = true;
        }
        ready
    }

    /// Set a single DRM object property. On atomic drivers this issues an atomic
    /// commit (probed with `TEST_ONLY` first); if the property cannot be set
    /// atomically (e.g. the legacy-only DPMS property on some drivers) it cleanly
    /// falls back to the legacy ioctl. The `TEST_ONLY` probe guarantees we never
    /// apply a partial/invalid atomic state, so this can never blank an output by
    /// committing an inconsistent modeset.
    fn set_drm_property<H>(
        dev: &DrmDevice,
        handle: H,
        prop: smithay::reexports::drm::control::property::Handle,
        value: u64,
    ) -> Result<(), String>
    where
        H: smithay::reexports::drm::control::ResourceHandle,
    {
        use smithay::reexports::drm::control::AtomicCommitFlags;
        use smithay::reexports::drm::control::atomic::AtomicModeReq;
        if dev.is_atomic() {
            let mut req = AtomicModeReq::new();
            req.add_raw_property(handle.into(), prop, value);
            if dev
                .atomic_commit(AtomicCommitFlags::TEST_ONLY, req.clone())
                .is_ok()
            {
                return dev
                    .atomic_commit(AtomicCommitFlags::empty(), req)
                    .map_err(|e| format!("DRM atomic_commit failed: {e:?}"));
            }
        }
        dev.set_property(handle, prop, value)
            .map_err(|e| format!("DRM set_property failed: {e:?}"))
    }

    /// Establish the neutral color-domain baseline for every CRTC and
    /// connector claimed by a newly-created KMS state.
    ///
    /// A previous compositor/master may have left blob ids bound even though
    /// this instance starts with `installed_gamma_lut = None` and
    /// `installed_ctm = None`. Clear every blob-valued color stage in one atomic
    /// request so initialization either owns a known encoded-input baseline or
    /// fails without partially invalidating the still-live old KMS state during
    /// a reinit.
    fn reset_scanout_color_properties(
        dev: &DrmDevice,
        crtcs: &[crtc::Handle],
        connectors: &[connector::Handle],
    ) -> Result<usize, String> {
        use smithay::reexports::drm::control::AtomicCommitFlags;
        use smithay::reexports::drm::control::atomic::AtomicModeReq;

        let mut crtc_properties = Vec::new();
        for &crtc in crtcs {
            let props = dev
                .get_properties(crtc)
                .map_err(|e| format!("get CRTC {crtc:?} properties failed: {e:?}"))?;
            let (handles, _values) = props.as_props_and_values();
            for &property in handles {
                let info = dev.get_property(property).map_err(|e| {
                    format!("get CRTC {crtc:?} property {property:?} failed: {e:?}")
                })?;
                let name = info.name().to_str().map_err(|_| {
                    format!("CRTC {crtc:?} property {property:?} has a non-UTF-8 name")
                })?;
                if let Some(kind) = crtc_color_property(name) {
                    crtc_properties.push((crtc, property, kind));
                }
            }
        }

        let mut connector_properties = Vec::new();
        for &connector in connectors {
            let props = dev
                .get_properties(connector)
                .map_err(|e| format!("get connector {connector:?} properties failed: {e:?}"))?;
            let (handles, _values) = props.as_props_and_values();
            for &property in handles {
                let info = dev.get_property(property).map_err(|e| {
                    format!("get connector {connector:?} property {property:?} failed: {e:?}")
                })?;
                let name = info.name().to_str().map_err(|_| {
                    format!("connector {connector:?} property {property:?} has a non-UTF-8 name")
                })?;
                if let Some(neutral_value) = connector_color_property_neutral_value(name) {
                    connector_properties.push((connector, property, neutral_value));
                }
            }
        }

        let property_count = crtc_properties.len() + connector_properties.len();
        if property_count == 0 {
            return Ok(0);
        }
        if !dev.is_atomic() {
            // There is no all-or-nothing transaction with which to protect a
            // still-active old KMS state from a partial reinit reset. Refuse to
            // claim the CRTCs instead of clearing a prefix through legacy
            // SETPROPERTY and then discovering that a later property failed.
            return Err(format!(
                "found {property_count} scanout color properties but atomic modesetting is unavailable"
            ));
        }

        let mut request = AtomicModeReq::new();
        for &(crtc, property, _kind) in &crtc_properties {
            request.add_raw_property(crtc.into(), property, 0);
        }
        for &(connector, property, neutral_value) in &connector_properties {
            request.add_raw_property(connector.into(), property, neutral_value);
        }
        dev.atomic_commit(AtomicCommitFlags::TEST_ONLY, request.clone())
            .map_err(|e| format!("test neutral scanout color reset failed: {e:?}"))?;
        dev.atomic_commit(AtomicCommitFlags::empty(), request)
            .map_err(|e| format!("commit neutral scanout color reset failed: {e:?}"))?;

        Ok(property_count)
    }

    /// Schedule an explicit policy without touching the CRTC until the
    /// output is ready for its own frame. The previous flip can still arrive.
    pub(super) fn set_vrr_for_output(
        &mut self,
        output_idx: usize,
        mode: crate::backend::api::VrrMode,
    ) -> Result<(), String> {
        let output = self
            .outputs
            .get_mut(output_idx)
            .ok_or("output index out of range")?;
        if output.drm_mode_uncertain {
            return Err(format!(
                "output '{}' hardware mode is uncertain after a failed modeset rollback",
                output.output_name
            ));
        }
        let supported = reported_vrr_supported(
            output.vrr_property.is_some(),
            output.vrr_capability.supported(),
        );
        output
            .vrr
            .request(&mut output.vrr_override, mode, supported)?;
        Ok(())
    }

    /// Stage connector HDR signalling for the next compatible framebuffer.
    /// HDR_OUTPUT_METADATA, Colorspace, CRTC stages and FB_ID share that
    /// framebuffer's TEST_ONLY and real request; this method touches no live
    /// properties and does not publish a new output description.
    ///
    /// Pass `Some(profile)` (including CTA-861.3 HDR Static Metadata) to put the
    /// display into HDR mode, or `None` to revert to SDR (blob_id = 0,
    /// Colorspace = Default). Enabling is fail-closed on the complete scanout
    /// chain. A secondary card must receive the render GPU's 10-bit image
    /// intact. The primary plane must accept the framebuffer. The
    /// output also needs the CRTC GAMMA_LUT/CTM stages and both
    /// connector signalling properties. Any gap keeps software SDR delivery
    /// and never claims hardware HDR active. (The compositor-level gate in
    /// `set_hdr_metadata` rejects enables earlier; this layer stays correct
    /// even if that gate is lifted.)
    ///
    /// `color_manager` is notified only by the matching frame's vblank, so
    /// clients cannot observe an HDR preferred description before the output
    /// has presented the framebuffer encoded for that description.
    pub(super) fn set_hdr_metadata_for_output(
        &mut self,
        output_idx: usize,
        profile: Option<HdrOutputProfile>,
        color_manager: Option<&crate::backend::wayland_udev::color_management::ColorManagerState>,
    ) -> Result<(), ColorCommitError> {
        let blob = profile.as_ref().map(|profile| &profile.blob);
        let output = self
            .outputs
            .get(output_idx)
            .ok_or_else(|| ColorCommitError::refused("output index out of range"))?;

        // Withdrawing a previous assertion must still work after a fallback.
        if blob.is_some()
            && let Some(gap) = output.hdr_chain_gap()
        {
            return Err(ColorCommitError::refused(format!(
                "HDR scanout chain incomplete ({gap:?}); keeping software SDR delivery"
            )));
        }

        let handles = output.color_property_handles;
        let current = usize::from(output.installed_gamma_lut.is_some())
            + usize::from(output.installed_ctm.is_some())
            + usize::from(output.installed_hdr_metadata_blob.is_some());
        if !color_blob_budget_allows(
            output.retired_color_blobs.len(),
            current,
            usize::from(blob.is_some()),
        ) {
            return Err(ColorCommitError::new(
                "color blob budget exhausted while waiting for presentation".into(),
                ColorCommitVerdict::DeviceUnavailable,
            ));
        }
        let dev = self.cards.device(output.card);

        let blob_id: u64 = if let Some(bytes) = blob {
            let v = dev
                .create_property_blob(bytes)
                .map_err(|e| ColorCommitError::from_io("create_property_blob failed", &e))?;
            match v {
                smithay::reexports::drm::control::property::Value::Blob(id) if id != 0 => id,
                _ => {
                    return Err(ColorCommitError::refused(
                        "create_property_blob returned no valid blob id",
                    ));
                }
            }
        } else {
            0
        };

        // Chain validation guarantees the BT2020_RGB enum value exists when
        // enabling; clearing always targets the neutral Default (0).
        let colorspace = if blob.is_some() {
            handles.colorspace_bt2020_rgb.unwrap_or(0)
        } else {
            0
        };
        let plan = [AtomicColorOutputPlan {
            crtc: u32::from(output.crtc),
            connector: u32::from(output.connector),
            handles,
            target: ScanoutColorTarget {
                // CRTC stages are owned by `apply_scanout_color_goals` and
                // stay out of the signalling request.
                degamma_lut: None,
                ctm: None,
                gamma_lut: None,
                colorspace: Some(colorspace),
                hdr_output_metadata: Some(blob_id),
            },
        }];
        let commit_result = build_atomic_color_request(&plan)
            .map_err(ColorCommitError::refused)
            .and_then(|assignments| stage_atomic_color_request(dev, &assignments));
        if let Err(error) = commit_result {
            if blob_id != 0 {
                let _ = dev.destroy_property_blob(blob_id);
            }
            return Err(error);
        }
        // The previous handle can still be referenced by current scanout or
        // a pending framebuffer. Keep it until a matching current-generation
        // vblank proves every older per-output frame has retired.
        if let Some((previous, _)) = self.outputs[output_idx].installed_hdr_metadata_blob.take() {
            self.outputs[output_idx].retired_color_blobs.push(previous);
        }
        self.outputs[output_idx].installed_hdr_metadata_blob =
            profile.map(|profile| (blob_id, profile));

        let _ = color_manager; // notified only after the matching frame presents.
        self.outputs[output_idx].desired_color_generation = self.outputs[output_idx]
            .desired_color_generation
            .wrapping_add(1);
        self.request_color_delivery_after_desired_change(output_idx);
        if !self.refresh_output_color_targets() {
            self.color_pipeline_delivery_blocked = true;
        }
        self.needs_render = true;
        Ok(())
    }

    /// Drop the presentation claim on an output without touching the
    /// connector. Used where a commit is not made (a dark output) or failed
    /// on one; the tracked blob stays so the reconciliation withdraws it
    /// with a real commit on the first participating frame, and teardown
    /// still frees it.
    fn drop_hdr_claim(
        &mut self,
        output_idx: usize,
        color_manager: Option<&crate::backend::wayland_udev::color_management::ColorManagerState>,
    ) {
        let Some(output) = self.outputs.get(output_idx) else {
            return;
        };
        if !crate::backend::wayland_udev::color_management::publish_output_hdr_profile(
            &output.output,
            None,
        ) {
            return;
        }
        if let Some(color_manager) = color_manager {
            color_manager.on_output_description_changed(&output.output);
        }
        self.invalidate_color_delivery_after_hardware_change(output_idx);
    }

    /// Withdraw HDR signalling outside the frame loop: at DPMS-off, so the
    /// connector is not left told PQ/BT.2020 while the display is dark, and
    /// at DPMS-on when a dark-time withdrawal had failed. Best-effort, like
    /// the LUT/CTM teardown beside it — a failure here must not hold
    /// presentation for the other outputs. On failure the claim is dropped
    /// anyway (nothing reports HDR active on an output that is not
    /// presenting) and the tracked blob stays, so the reconciliation clears
    /// the connector on the first participating frame.
    fn withdraw_hdr_signalling_outside_frame_loop(
        &mut self,
        output_idx: usize,
        color_manager: Option<&crate::backend::wayland_udev::color_management::ColorManagerState>,
        when: &str,
    ) {
        let Some(output) = self.outputs.get(output_idx) else {
            return;
        };
        let claim_active =
            crate::backend::wayland_udev::color_management::output_hdr_metadata_active(
                &output.output,
            );
        if !claim_active && output.installed_hdr_metadata_blob.is_none() {
            return;
        }
        match self.set_hdr_metadata_for_output(output_idx, None, color_manager) {
            Ok(()) => log::info!(
                "[kms-cm] HDR signalling withdrawal staged for next frame on {} ({when}; not presenting)",
                self.outputs[output_idx].output_name
            ),
            Err(error) => {
                log::warn!(
                    "[kms-cm] {when}: HDR signalling withdrawal failed on {}: {error}; dropping the claim, the connector is cleared on the next participating frame",
                    self.outputs[output_idx].output_name
                );
                self.drop_hdr_claim(output_idx, color_manager);
            }
        }
        self.drop_hdr_claim(output_idx, color_manager);
    }

    pub(super) fn output_index_by_name(&self, name: &str) -> Option<usize> {
        self.outputs.iter().position(|o| o.output.name() == name)
    }

    pub(super) fn output_index_by_identity(&self, output: &Output) -> Option<usize> {
        self.outputs
            .iter()
            .position(|candidate| &candidate.output == output)
    }

    pub(super) fn output_power_is_on(&self, index: usize) -> Option<bool> {
        let output = self.outputs.get(index)?;
        output.supports_dpms.then_some(!output.dpms_off)
    }

    pub(super) fn output_power_modes(&self) -> impl Iterator<Item = (Output, bool)> + '_ {
        self.outputs
            .iter()
            .enumerate()
            .filter_map(|(index, output)| {
                self.output_power_is_on(index)
                    .map(|on| (output.output.clone(), on))
            })
    }

    pub(super) fn set_dpms_for_output(
        &mut self,
        output_idx: usize,
        on: bool,
        color_manager: Option<&crate::backend::wayland_udev::color_management::ColorManagerState>,
    ) -> Result<(), String> {
        let output = self
            .outputs
            .get(output_idx)
            .ok_or("output index out of range")?;
        if on && output.dpms_off {
            // DPMS can retain the last primary and overlay framebuffers. The
            // session may have locked while this connector was dark. Detach
            // those planes *before* waking it, so only a new commit can light
            // it. On atomic KMS Smithay retains the pending mode/connector
            // and programs them together with the next frame. Its legacy
            // clear operation only rewrites DPMS and cannot detach planes.
            output.drm_output.with_compositor(|compositor| {
                if !compositor.surface().is_legacy() {
                    compositor.clear().map_err(|error| {
                        format!("cannot clear retained scanout before wake: {error}")
                    })?;
                    compositor.reset_buffers();
                }
                Ok::<_, String>(())
            })?;
        }
        let conn_handle = output.connector;
        let dev = self.cards.device(output.card);
        let mut result: Result<(), String> =
            Err("DPMS property not found on connector".to_string());
        if let Ok(props) = dev.get_properties(conn_handle) {
            let (handles, _values) = props.as_props_and_values();
            for &prop_handle in handles {
                if let Ok(info) = dev.get_property(prop_handle) {
                    if info.name().to_str() == Ok("DPMS") {
                        let val = if on { 0 } else { 3 }; // 0=On, 3=Off
                        result = Self::set_drm_property(dev, conn_handle, prop_handle, val);
                        break;
                    }
                }
            }
        }
        // Track DPMS state only on success — refresh_color_pipeline_offload
        // reads dpms_off to decide whether to skip the output. If we wrote
        // here on a failed set, the next refresh would either re-install the
        // LUT on a powered-down CRTC or skip a still-powered-on one.
        if result.is_ok() {
            let out = &mut self.outputs[output_idx];
            let participation_changed = out.dpms_off == on;
            out.dpms_off = !on;
            if participation_changed {
                if on {
                    out.reprobe_secondary_storage();
                }
                out.storage_confirmed = false;
                out.redraw.retry = Default::default();
                out.vrr = VrrApplyRecord::new(false);
                out.scanout = None;
                out.confirmed_scanout.invalidate();
                out.decision = Default::default();
                out.redraw.deferred = false;
                out.desktop_damage.invalidate();
                let retired_generation = out.presentation_output_generation;
                out.presentation_output_generation = next_presentation_identity();
                if self
                    .fbo_presentation
                    .as_ref()
                    .and_then(|proof| proof.output())
                    .is_some_and(|route| route.generation == retired_generation)
                {
                    self.fbo_presentation = None;
                }
                crate::backend::compositor_common::companion_scene::invalidate_presentation_evidence();
                if !on {
                    crate::backend::compositor_common::companion_scene::presentation_route(
                        Vec::new(),
                        false,
                    );
                }
                // A presentation observed before a power/participation epoch
                // cannot describe the first frame after re-enable. Keep the
                // aggregate unknown until that frame reaches vblank.
                self.invalidate_color_delivery_after_hardware_change(output_idx);
            }
            if !on {
                self.outputs[output_idx].discard_prime_wait();
            }
            if !on && self.outputs[output_idx].frame_pending {
                // A powered-down connector may never emit the vblank for an
                // already queued flip. Retire the DrmOutput bookkeeping now so
                // it cannot keep every other CRTC behind `can_present=false`,
                // and so power-on starts from a clean full-redraw request.
                self.outputs[output_idx].cancel_pending_frame(false);
                if !self.flush_pending.swap(true, Ordering::SeqCst) {
                    let _ = self.flush_tx.send(());
                }
            }
            // Change the connector power state first. If that write fails the
            // still-visible scanout must retain its matching LUT/CTM instead
            // of being reinterpreted mid-frame. Once blanked, drop both blobs;
            // power-on schedules a fresh frame which reinstalls or replaces
            // the complete delivery plan.
            if !on && self.outputs[output_idx].installed_gamma_lut.is_some() {
                if let Err(e) = self.uninstall_gamma_lut(output_idx) {
                    log::warn!(
                        "[kms-cm] DPMS-off LUT teardown failed on {}: {e}",
                        self.outputs[output_idx].output_name
                    );
                }
            }
            if !on && self.outputs[output_idx].installed_ctm.is_some() {
                if let Err(e) = self.uninstall_ctm(output_idx) {
                    log::warn!(
                        "[kms-cm] DPMS-off CTM teardown failed on {}: {e}",
                        self.outputs[output_idx].output_name
                    );
                }
            }
            // The connector signalling goes with them: DPMS-off does not
            // reset `Colorspace`/`HDR_OUTPUT_METADATA`, and on power-on the
            // driver re-programs the infoframes from that state, so a panel
            // left signalled would re-enter HDR mode under whatever the next
            // frame happens to be encoded as. The reconciliation re-asserts
            // with a fresh commit when the output comes back and the request
            // still stands.
            if !on {
                self.withdraw_hdr_signalling_outside_frame_loop(
                    output_idx,
                    color_manager,
                    "DPMS off",
                );
            } else if self.outputs[output_idx]
                .installed_hdr_metadata_blob
                .is_some()
                && !crate::backend::wayland_udev::color_management::output_hdr_metadata_active(
                    &self.outputs[output_idx].output,
                )
            {
                // A dark-time withdrawal that failed: the display is on now,
                // and without the effects compositor no reconciliation runs
                // to clear it.
                self.withdraw_hdr_signalling_outside_frame_loop(
                    output_idx,
                    color_manager,
                    "DPMS on after a failed dark-time withdrawal",
                );
            }
        }
        result
    }

    /// Return every CRTC to its default encoded-input state before the
    /// compositor (and therefore the common-linear producer) is removed.
    /// Failure keeps the tracked blob alive and blocks scanout so a later
    /// runtime-toggle retry cannot silently feed encoded client buffers
    /// through a stale output transform.
    pub(super) fn disable_color_pipeline(
        &mut self,
        color_manager: Option<&crate::backend::wayland_udev::color_management::ColorManagerState>,
    ) -> Result<(), String> {
        // Clear every output's CTM+LUT pair in one atomic request. Two
        // single-property commits per output scanned out the OETF LUT without
        // its CTM in between. If the request fails nothing changed: every
        // tracked handle stays valid, presentation is blocked and the caller
        // retains the compositor for a retry.
        let clear: Vec<(usize, OutputScanoutColorGoal)> = (0..self.outputs.len())
            .map(|index| (index, OutputScanoutColorGoal::CLEAR))
            .collect();
        if let Err(error) = self.apply_scanout_color_goals(&clear) {
            self.color_pipeline_delivery_blocked = true;
            return Err(error);
        }
        for index in 0..self.outputs.len() {
            self.write_pending_client_gamma(index);
        }
        for index in 0..self.outputs.len() {
            // Withdraw from every connector that holds the signal, not only
            // from outputs whose claim is up: a dark output drops its claim
            // without a commit, and with the compositor gone nothing would
            // reconcile the connector when the display comes back.
            let claim_active =
                crate::backend::wayland_udev::color_management::output_hdr_metadata_active(
                    &self.outputs[index].output,
                );
            if !claim_active && self.outputs[index].installed_hdr_metadata_blob.is_none() {
                continue;
            }
            if let Err(error) = self.set_hdr_metadata_for_output(index, None, color_manager) {
                if self.outputs[index].dpms_off {
                    // A dark display's refusal must not hold the group; the
                    // DPMS-on path retries the withdrawal.
                    log::warn!(
                        "[kms-cm] HDR signalling withdrawal failed on dark output {}: {error}; retried at power-on",
                        self.outputs[index].output_name
                    );
                    self.drop_hdr_claim(index, color_manager);
                    continue;
                }
                self.color_pipeline_delivery_blocked = true;
                return Err(error.into_message());
            }
        }
        self.color_pipeline_delivery_blocked = false;
        self.prepared_color_delivery = None;
        self.needs_render = true;
        Ok(())
    }

    // ============================================================
    // KMS color pipeline activation (GAMMA_LUT + CTM)
    // ============================================================

    /// Stage changed CRTC color goals before rendering their framebuffers.
    /// Each output's complete color chain is attached to its matching FB_ID
    /// by Smithay; allocation failure destroys newly created ids and leaves
    /// desired state untouched. Replaced ids remain owned until presentation.
    /// DEGAMMA is neutralized in the same framebuffer request.
    fn apply_scanout_color_goals(
        &mut self,
        goals: &[(usize, OutputScanoutColorGoal)],
    ) -> Result<(), String> {
        // Only outputs whose tracked state differs from the goal participate
        // in the request; an unchanged output keeps its live blobs.
        let changed: Vec<(usize, OutputScanoutColorGoal)> = goals
            .iter()
            .filter_map(|&(index, goal)| {
                let output = self.outputs.get(index)?;
                (!scanout_color_goal_matches(
                    output.installed_gamma_lut,
                    output.installed_ctm,
                    &goal,
                ))
                .then_some((index, goal))
            })
            .collect();
        if changed.is_empty() {
            return Ok(());
        }

        struct StagedOutputBlobs {
            index: usize,
            gamma_lut: Option<(
                u64,
                crate::backend::wayland_udev::color_pipeline::TransferKind,
            )>,
            ctm: Option<u64>,
        }

        // Create every new blob before touching hardware. A blob is inert
        // until an atomic commit references it, so unwinding after a failure
        // only needs to destroy the freshly created ids.
        let mut created: Vec<(u64, u64)> = Vec::new();
        let mut staged: Vec<StagedOutputBlobs> = Vec::new();
        let result = (|state: &mut Self| {
            for &(index, goal) in &changed {
                let output = &state.outputs[index];
                let dev = state.cards.device(output.card);
                let current = usize::from(output.installed_gamma_lut.is_some())
                    + usize::from(output.installed_ctm.is_some())
                    + usize::from(output.installed_hdr_metadata_blob.is_some());
                if !color_blob_budget_allows(
                    output.retired_color_blobs.len(),
                    current,
                    usize::from(goal.gamma_lut.is_some()) + usize::from(goal.ctm.is_some()),
                ) {
                    return Err("color blob budget exhausted while waiting for presentation".into());
                }
                let caps = output
                    .color_pipeline_caps
                    .as_ref()
                    .ok_or("no color pipeline caps cached for output")?;
                let gamma_lut = match goal.gamma_lut {
                    Some(tf) => {
                        if !caps.gamma_lut_supported {
                            return Err("CRTC does not advertise GAMMA_LUT".to_string());
                        }
                        let id = create_gamma_lut_blob(dev, tf, caps.gamma_lut_size as usize)?;
                        created.push((output.card, id));
                        Some((id, tf))
                    }
                    None => None,
                };
                let ctm = match goal.ctm {
                    Some(matrix) => {
                        if !caps.ctm_supported {
                            return Err("CRTC does not advertise CTM".to_string());
                        }
                        let id = create_ctm_blob(dev, matrix)?;
                        created.push((output.card, id));
                        Some(id)
                    }
                    None => None,
                };
                let plan = AtomicColorOutputPlan {
                    crtc: u32::from(output.crtc),
                    connector: u32::from(output.connector),
                    handles: output.color_property_handles,
                    target: ScanoutColorTarget {
                        degamma_lut: Some(0),
                        ctm: Some(ctm.unwrap_or(0)),
                        gamma_lut: Some(gamma_lut.map(|(id, _)| id).unwrap_or(0)),
                        // Connector signalling transitions are owned by
                        // `set_hdr_metadata_for_output` and stay out of
                        // the CRTC stage request.
                        colorspace: None,
                        hdr_output_metadata: None,
                    },
                };
                // Object and property IDs are scoped to the DRM file.
                let assignments = build_atomic_color_request(&[plan])?;
                stage_atomic_color_request(dev, &assignments)
                    .map_err(ColorCommitError::into_message)?;
                staged.push(StagedOutputBlobs {
                    index,
                    gamma_lut,
                    ctm,
                });
            }
            Ok::<_, String>(staged.len())
        })(self);

        let committed = match result {
            Ok(committed) => committed,
            Err(error) => {
                for (card, id) in created {
                    let _ = self.cards.device(card).destroy_property_blob(id);
                }
                return Err(error);
            }
        };

        // Publish desired state to the frame planner only. No hardware has
        // changed; replaced ids remain owned until a current-generation frame
        // completes. Public color descriptions stay on the presented state.
        for entry in staged {
            let output = &mut self.outputs[entry.index];
            if let Some((id, _)) = output.installed_gamma_lut {
                output.retired_color_blobs.push(id);
            }
            if let Some(id) = output.installed_ctm {
                output.retired_color_blobs.push(id);
            }
            output.installed_gamma_lut = entry.gamma_lut;
            output.installed_ctm = entry.ctm;
            output.desired_color_generation = output.desired_color_generation.wrapping_add(1);
            self.request_color_delivery_after_desired_change(entry.index);
        }
        log::info!("[kms-cm] staged frame-associated color stages for {committed} output(s)");
        Ok(())
    }

    /// Zero the output's `GAMMA_LUT` (revert to driver default) and destroy
    /// any tracked blob. No-op when nothing is installed.
    pub(super) fn uninstall_gamma_lut(&mut self, output_idx: usize) -> Result<(), String> {
        let output = self
            .outputs
            .get(output_idx)
            .ok_or("output index out of range")?;
        let blob = match output.installed_gamma_lut {
            Some((id, _)) => id,
            None => return Ok(()),
        };
        let crtc = output.crtc;
        let dev = self.cards.device(output.card);
        // Set GAMMA_LUT to 0 first so the CRTC reverts before the blob is
        // destroyed. If clearing fails, retain both the blob handle and the
        // tracked state: the CRTC may still reference this transform and the
        // next refresh must be able to retry instead of falsely selecting a
        // software-encoded route underneath it.
        let mut prop_result: Result<(), String> =
            Err("GAMMA_LUT property not found on CRTC".to_string());
        if let Ok(props) = dev.get_properties(crtc) {
            let (handles, _values) = props.as_props_and_values();
            for &prop_handle in handles {
                if let Ok(info) = dev.get_property(prop_handle) {
                    if info.name().to_str() == Ok("GAMMA_LUT") {
                        prop_result = Self::set_drm_property(dev, crtc, prop_handle, 0);
                        break;
                    }
                }
            }
        }
        prop_result?;
        let _ = dev.destroy_property_blob(blob);

        self.outputs[output_idx].installed_gamma_lut = None;
        self.invalidate_color_delivery_after_hardware_change(output_idx);
        log::info!(
            "[kms-cm] uninstalled GAMMA_LUT on {}",
            self.outputs[output_idx].output_name
        );
        Ok(())
    }

    /// Zero the output's `CTM` and destroy any tracked blob. No-op when
    /// nothing is installed.
    pub(super) fn uninstall_ctm(&mut self, output_idx: usize) -> Result<(), String> {
        let output = self
            .outputs
            .get(output_idx)
            .ok_or("output index out of range")?;
        let blob = match output.installed_ctm {
            Some(id) => id,
            None => return Ok(()),
        };
        let crtc = output.crtc;
        let dev = self.cards.device(output.card);
        let mut prop_result: Result<(), String> = Err("CTM property not found on CRTC".to_string());
        if let Ok(props) = dev.get_properties(crtc) {
            let (handles, _values) = props.as_props_and_values();
            for &prop_handle in handles {
                if let Ok(info) = dev.get_property(prop_handle) {
                    if info.name().to_str() == Ok("CTM") {
                        prop_result = Self::set_drm_property(dev, crtc, prop_handle, 0);
                        break;
                    }
                }
            }
        }
        prop_result?;
        let _ = dev.destroy_property_blob(blob);

        self.outputs[output_idx].installed_ctm = None;
        self.invalidate_color_delivery_after_hardware_change(output_idx);
        log::info!(
            "[kms-cm] uninstalled CTM on {}",
            self.outputs[output_idx].output_name
        );
        Ok(())
    }

    /// Returns the per-frame color-pipeline decision. Hardware ownership is a
    /// paired CTM+LUT transaction across every participating output; otherwise
    /// independently described software regions consume the common scene.
    ///
    /// `source_peaks` carries the frame's per-output aggregation of visible
    /// surface source peaks (working-space units, keyed by output name); it
    /// feeds each software region's delivery tone-map plan. Outputs missing
    /// from the map default to the SDR reference (1.0), which selects the
    /// pass-through policy — the exact pre-tone-map behavior.
    /// Per-output assert/withdraw for HDR signalling. Returns whether every
    /// transition landed; a failure keeps presentation blocked so a frame is
    /// never scanned out under a signal the compositor could not change.
    ///
    /// Both the IPC enable request and this loop go through the same
    /// [`hdr_enable_refusal`] policy, so the gate and the frame loop cannot
    /// drift apart — the discipline the tail-domain table established for
    /// overlays.
    fn reconcile_hdr_signalling(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        linear_tail_safe: bool,
        scene_linear_active: bool,
    ) -> bool {
        let mut ready = true;
        let color_manager = state.color_manager.as_ref();
        for index in 0..self.outputs.len() {
            let participating = Self::output_participates(&self.outputs[index], state);
            let refusal = self.hdr_enable_refusal_for_output(
                index,
                state,
                linear_tail_safe,
                scene_linear_active,
            );
            // A permanent refusal drops the request. Keeping it would leave
            // `hdr_route_requested` true forever — suppressing the CRTC
            // CTM+LUT route for the whole delivery group and paying the
            // software shader route with no HDR to show for it — after, say,
            // the HDR panel was swapped for an SDR one on the same connector,
            // with no log line and no way back but a disable the user has no
            // reason to think of.
            if let Some(refusal) = refusal
                && self.outputs[index].hdr_requested
                && hdr_enable_refusal_is_permanent(refusal)
                && !(refusal == HdrEnableRefusal::ScanoutChain(HdrScanoutChainGap::CrossDevice)
                    && self.outputs[index].awaiting_hdr_storage())
            {
                log::info!(
                    "[kms-cm] dropping the HDR request on {}: {}",
                    self.outputs[index].output_name,
                    refusal.wire_name()
                );
                self.outputs[index].hdr_requested = false;
            }
            // A dark output can still have a presented HDR description
            // while a withdrawal is pending. Never program it in this loop.
            if !hdr_withdrawal_reaches_connector(participating) {
                self.drop_hdr_claim(index, color_manager);
                continue;
            }
            let requested = self.outputs[index].hdr_requested;
            let desired = if requested && refusal.is_none() {
                self.hdr_profile_for_output(index)
            } else {
                None
            };
            let staged = self.outputs[index]
                .installed_hdr_metadata_blob
                .as_ref()
                .map(|(_, profile)| profile);
            let want = match hdr_profile_action(staged, desired.as_ref()) {
                HdrSignallingAction::Hold => continue,
                HdrSignallingAction::Assert => true,
                HdrSignallingAction::Withdraw => false,
            };
            let replacing = want && staged.is_some();
            let result = self.set_hdr_metadata_for_output(index, desired, color_manager);
            // If a replacement fails, the previous profile may belong to
            // another panel. Withdraw it before letting a new frame through.
            if replacing
                && result.is_err()
                && let Err(error) = self.set_hdr_metadata_for_output(index, None, color_manager)
            {
                log::warn!(
                    "[kms-cm] failed to withdraw obsolete HDR metadata on {}: {error}",
                    self.outputs[index].output_name
                );
                ready = false;
            }
            match result {
                Ok(()) => log::info!(
                    "[kms-cm] HDR signalling {} staged for frame on {}",
                    if want { "assertion" } else { "withdrawal" },
                    self.outputs[index].output_name
                ),
                Err(error) => match hdr_commit_failure_response(want, error.verdict()) {
                    HdrCommitFailureResponse::LatchRefusal => {
                        // Retry a driver rejection only on explicit enable.
                        // Initial assertions already have an SDR fallback;
                        // replacements have to stage the withdrawal above.
                        log::warn!(
                            "[kms-cm] the driver rejected asserting HDR signalling on {}: {error}; not retried until asked again",
                            self.outputs[index].output_name
                        );
                        self.outputs[index].hdr_connector_commit_rejected = true;
                    }
                    HdrCommitFailureResponse::RetryTheAssert => {
                        // The commit never reached the driver's judgement, so
                        // there is nothing to remember about it. Latching
                        // here dropped the user's request on the next frame
                        // over a VT switch or a session that had not become
                        // DRM master yet, and only an explicit re-enable
                        // could bring it back.
                        log::warn!(
                            "[kms-cm] could not assert HDR signalling on {}: {error}; the device was not ours to program, so the request stands and the next frame that owns it asks again",
                            self.outputs[index].output_name
                        );
                    }
                    HdrCommitFailureResponse::HoldPresentation => {
                        log::warn!(
                            "[kms-cm] failed to withdraw HDR signalling on {}: {error}",
                            self.outputs[index].output_name
                        );
                        ready = false;
                    }
                },
            }
        }
        ready
    }

    /// `!dpms_off && !soft_disabled`: the one definition of "participating"
    /// the reconciliation, the evidence, and the dark-withdrawal rule share.
    fn output_participates(
        output: &KmsOutputState,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> bool {
        !output.dpms_off && !state.soft_disabled_outputs.contains(&output.output_name)
    }

    /// Assemble one output's evidence for [`hdr_enable_refusal`]. `None`
    /// for an index that names no output.
    fn hdr_enable_evidence_for_output(
        &self,
        index: usize,
        state: &crate::backend::wayland::state::JwmWaylandState,
        linear_tail_safe: bool,
        scene_linear_active: bool,
    ) -> Option<HdrEnableEvidence> {
        let output = self.outputs.get(index)?;
        let behavior = crate::config::CONFIG.load();
        let offload_gate_on = behavior.behavior().kms_color_pipeline_offload
            && crate::config::scene_linear_render_path_requested(
                behavior.behavior().color_management_render_path,
                behavior.behavior().scene_linear_compositing,
            );
        drop(behavior);
        Some(HdrEnableEvidence {
            chain_gap: output.hdr_chain_gap(),
            edid_supports_hdr:
                crate::backend::wayland_udev::color_management::output_edid_hdr_capabilities(
                    &output.output,
                )
                // PQ or HLG: the two EOTFs a CTA-861.3 blob can name. A panel
                // with neither has no HDR profile to describe.
                .is_some_and(|caps| caps.supports_pq || caps.supports_hlg),
            connector_commit_rejected: output.hdr_connector_commit_rejected,
            advanced_color_management:
                crate::backend::color_policy::advanced_color_management_enabled(),
            // The region planner rejects the whole layout on one bad output,
            // so this is a group fact: every participating output's placement
            // has to be coverable.
            region_topology_supported: self.outputs.iter().all(|other| {
                !Self::output_participates(other, state)
                    || software_region_topology_supported(
                        other.origin,
                        other.mode_size,
                        other.output.current_scale().fractional_scale(),
                        other.output.current_transform(),
                    )
            }),
            scene_linear_active,
            linear_tail_safe,
            offload_gate_on,
            legacy_gamma_override: output.legacy_gamma_override,
            participating: Self::output_participates(output, state),
            software_region_planned: output.last_software_region_planned,
            hardware_pair_active: output.last_hardware_pair_active,
            delivery_blocked: self.color_pipeline_delivery_blocked,
            overlaps_participating_output: self.outputs.iter().enumerate().any(
                |(other_index, other)| {
                    other_index != index
                        && Self::output_participates(other, state)
                        && rect_overlaps_output(
                            other.origin,
                            other.mode_size,
                            output.origin,
                            output.mode_size,
                        )
                },
            ),
        })
    }

    /// Assemble one output's evidence and run the policy, as the frame loop
    /// sees it. `None` means the assertion is legal for this frame.
    pub(super) fn hdr_enable_refusal_for_output(
        &self,
        index: usize,
        state: &crate::backend::wayland::state::JwmWaylandState,
        linear_tail_safe: bool,
        scene_linear_active: bool,
    ) -> Option<HdrEnableRefusal> {
        let Some(evidence) = self.hdr_enable_evidence_for_output(
            index,
            state,
            linear_tail_safe,
            scene_linear_active,
        ) else {
            return Some(HdrEnableRefusal::OutputNotParticipating);
        };
        hdr_enable_refusal(&evidence)
    }

    /// The same policy as an explicit enable command sees it. A driver
    /// rejection the frame loop recorded is forgiven here, because the
    /// command is the one way to ask for a retry (`set_hdr_requested` clears
    /// it) — so the command's permanence check and the "enable available"
    /// report answer the same question, whether the request would be
    /// accepted, and cannot drift apart on this reason.
    pub(super) fn hdr_enable_command_refusal_for_output(
        &self,
        index: usize,
        state: &crate::backend::wayland::state::JwmWaylandState,
        linear_tail_safe: bool,
        scene_linear_active: bool,
    ) -> Option<HdrEnableRefusal> {
        let Some(mut evidence) = self.hdr_enable_evidence_for_output(
            index,
            state,
            linear_tail_safe,
            scene_linear_active,
        ) else {
            return Some(HdrEnableRefusal::OutputNotParticipating);
        };
        evidence.connector_commit_rejected = false;
        hdr_enable_refusal(&evidence)
    }

    /// Drive one output's `VRR_ENABLED` to `want`, through Smithay so the
    /// value survives the next page flip. Returns whether an attempt was
    /// made, so the caller knows to re-read the surface's pending state.
    ///
    /// Edge-triggered against the last *attempt*, not against Smithay's
    /// cached value: `use_vrr` leaves that cache untouched when it fails, so
    /// comparing against it would repeat a rejected change every frame — and
    /// each attempt allocates a mode-size dumb buffer and runs test commits.
    /// A new request, mode or output lifetime permits another attempt.
    ///
    /// "Without a modeset" is Smithay's interface heuristic: its
    /// `vrr_supported` never test-commits, and its `use_vrr` falls back to a
    /// modeset test on any non-modeset failure, leaving only `pending`
    /// updated — so the frame after would be a full modesetting commit, the
    /// outcome the probe exists to refuse. That fallback is detected here by
    /// `commit_pending` flipping across the call; the previous value is
    /// restored and VRR control is withdrawn from this output for the life
    /// of the KMS state.
    fn apply_vrr(&mut self, index: usize, want: bool) -> bool {
        let Some(output) = self.outputs.get(index) else {
            return false;
        };
        if !output.vrr_capability.permits(want) || !output.vrr.should_attempt(want) {
            return false;
        }
        let crtc = output.crtc;
        let (pending_before, previous) = output
            .drm_output
            .with_compositor(|c| (c.surface().commit_pending(), c.vrr_enabled()));
        let result = output.drm_output.with_compositor(|c| c.use_vrr(want));
        let pending_after = output
            .drm_output
            .with_compositor(|c| c.surface().commit_pending());
        let took = match result {
            Err(error) => {
                log::warn!("[kms] could not set VRR on crtc {crtc:?}: {error:?}");
                false
            }
            Ok(()) => {
                log::info!(
                    "[kms] staged VRR {} on crtc {crtc:?}",
                    if want { "enabled" } else { "disabled" }
                );
                true
            }
        };
        let needs_modeset = took && vrr_toggle_needed_a_modeset(pending_before, pending_after);
        let mut staged = took;
        if needs_modeset {
            let restored = output.drm_output.with_compositor(|c| c.use_vrr(previous));
            match restored {
                Ok(()) => {
                    log::warn!(
                        "[kms] VRR on crtc {crtc:?} cannot change without a modeset; restored the previous value and withdrew VRR control from this output"
                    );
                    staged = false;
                }
                Err(error) => {
                    // The pending modeset still carries `want`. Verify
                    // on the next flip before reporting it.
                    log::warn!(
                        "[kms] VRR on crtc {crtc:?} cannot change without a modeset and the restore failed ({error:?}); the next frame commits the modeset and VRR control is withdrawn from this output"
                    );
                }
            }
        }
        // Recorded either way: a driver that refuses this value will refuse
        // it again, and a per-frame retry is a per-frame allocation.
        if let Some(output) = self.outputs.get_mut(index) {
            output.vrr.record(want, staged.then_some(previous));
            output.vrr_capability.attempted(needs_modeset);
        }
        true
    }

    /// Latch (or drop) the user's HDR request for one output. The commit
    /// itself belongs to the next frame's reconciliation. An explicit enable
    /// is also the one thing that retries a connector commit the driver
    /// rejected.
    pub(super) fn set_hdr_requested(&mut self, index: usize, requested: bool) {
        if let Some(output) = self.outputs.get_mut(index) {
            output.hdr_requested = requested;
            output.recheck_hdr_after_flip = false;
            if requested {
                output.hdr_connector_commit_rejected = false;
                output.scanout_color_commit_rejected = false;
            }
            self.needs_render = true;
        }
    }

    fn hdr_profile_for_output(&self, index: usize) -> Option<HdrOutputProfile> {
        let caps = crate::backend::wayland_udev::color_management::output_edid_hdr_capabilities(
            &self.outputs.get(index)?.output,
        )?;
        HdrOutputProfile::from_edid(caps, crate::config::CONFIG.load().behavior().hdr_peak_nits)
    }

    pub(super) fn refresh_color_pipeline_offload(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        linear_tail_safe: bool,
        scene_linear_active: bool,
        source_peaks: &std::collections::HashMap<String, f32>,
        sole_window: Option<WindowId>,
    ) -> ColorPipelineDecision {
        use crate::backend::wayland_udev::color_pipeline::TransferKind;

        // Reconcile HDR signalling against this frame's evidence, before
        // anything else reads the per-output color targets: flipping the
        // signal changes `params_for_output`, and therefore each output's
        // transfer function and CTM.
        //
        // This used to withdraw only when the scene-linear target was gone,
        // which left HDR asserted across a toast, a session lock, an
        // unimportable cursor tree, a gamma-control takeover, and an
        // unsupported output topology — every one of which puts encoded sRGB
        // on the wire under a PQ/BT.2020 signal.
        let hdr_metadata_ready =
            self.reconcile_hdr_signalling(state, linear_tail_safe, scene_linear_active);

        // EDID/user-data can change independently of a modeset, and a failed
        // property teardown must be retried before any differently encoded
        // framebuffer reaches scanout.
        let output_targets_ready = hdr_metadata_ready && self.refresh_output_color_targets();

        let behavior = crate::config::CONFIG.load();
        let direct_enabled =
            behavior.behavior().direct_scanout_enabled && behavior.behavior().fullscreen_unredirect;
        let mut gate_on = behavior.behavior().kms_color_pipeline_offload
            && crate::config::scene_linear_render_path_requested(
                behavior.behavior().color_management_render_path,
                behavior.behavior().scene_linear_compositing,
            )
            && linear_tail_safe;
        // CTM transforms linear RGB, and the installed GAMMA_LUT contains the
        // output OETF. Both therefore require an actually allocated linear
        // scene target. `linear_tail_safe` also rejects compositor and
        // KMS-side elements that would otherwise enter after output delivery
        // in the wrong domain.
        drop(behavior);
        let n = self.outputs.len();

        // Precompute participation once — `participating` is read in many
        // passes below and each pass also takes `&mut self` to call
        // install/uninstall, so a closure borrowing `self.outputs` can't
        // coexist with the mutable calls.
        let participating: Vec<bool> = self
            .outputs
            .iter()
            .map(|o| !o.dpms_off && !state.soft_disabled_outputs.contains(&o.output_name))
            .collect();
        if self
            .outputs
            .iter()
            .enumerate()
            .any(|(index, output)| participating[index] && output.legacy_gamma_override)
        {
            gate_on = false;
        }

        // PQ's code range extends to 10,000 nits. Only an explicitly
        // output-matched fullscreen root can narrow that bound, on its own
        // head only. A second visible source keeps the ordinary aggregate.
        let pq_primary = sole_window.filter(|_| {
            gate_on
                && scene_linear_active
                && output_targets_ready
                && direct_enabled
                && !self.capture_readback_pending()
        });
        let mut region_candidates: Vec<OutputColorRegionCandidate> = self
            .outputs
            .iter()
            .enumerate()
            .map(|(index, output)| OutputColorRegionCandidate {
                participating: participating[index],
                origin: output.origin,
                mode_size: output.mode_size,
                scale: output.output.current_scale().fractional_scale(),
                transform: output.output.current_transform(),
                output_tf: output.output_tf,
                working_to_output_row_major: output.output_ctm,
                staged_hdr_peak_nits: output.staged_hdr_caps().map(|caps| caps.max_luminance_nits),
                source_peak_working: source_peaks
                    .get(&output.output_name)
                    .copied()
                    .unwrap_or(1.0),
            })
            .collect();
        let mut pq_output = None;
        if let Some(win) = pq_primary
            && let Some(geometry) = state.window_geometry.get(&win)
        {
            let mut heads = self.outputs.iter().enumerate().filter(|(index, head)| {
                participating[*index]
                    && output_coverage(*geometry, head.origin, head.desktop_size())
                        != OutputCoverage::Disjoint
            });
            if let Some((index, head)) = heads.next()
                && heads.next().is_none()
                && let Some((_, peak)) = head.matching_pq_source(state, win)
                && committed_primary_blocker(state, win, head, self.scanout_node, true).is_none()
            {
                region_candidates[index].source_peak_working =
                    crate::backend::wayland_udev::color_pipeline::nits_to_working_linear(peak);
                pq_output = Some(index);
            }
        }
        let software_regions = plan_software_color_regions(&region_candidates);

        let uniform_tf: Option<TransferKind> = {
            let mut tf: Option<TransferKind> = None;
            for i in 0..n {
                if !participating[i] {
                    continue;
                }
                match tf {
                    None => tf = Some(self.outputs[i].output_tf),
                    Some(t) if t != self.outputs[i].output_tf => {
                        tf = None;
                        break;
                    }
                    _ => {}
                }
            }
            tf
        };

        let mut decision = ColorPipelineDecision {
            hw_encode_active: false,
            hw_ctm_active: false,
            delivery_blocked: !output_targets_ready,
            software_regions,
        };

        // --- CRTC color stage activation, one controlled atomic request.
        //
        // A CTM is linear-light math and only valid paired with the hardware
        // OETF in GAMMA_LUT; both stages therefore move in the same commit
        // instead of sequentially. `apply_scanout_color_goals` covers every
        // output (participating or not) whose tracked state differs from the
        // goal, so gate-off, DPMS-off participation drops, target changes,
        // and capability shortfalls all converge on the same neutral-state
        // request.
        let target = uniform_tf.filter(|_| gate_on);

        let mut any_participating = false;
        let mut lut_capable = true;
        let mut ctm_capable = true;
        for i in 0..n {
            if !participating[i] {
                continue;
            }
            any_participating = true;
            if self.outputs[i].scanout_color_commit_rejected {
                lut_capable = false;
                ctm_capable = false;
            }
            let caps = self.outputs[i].color_pipeline_caps.as_ref();
            if !caps
                .map(|c| c.gamma_lut_supported && c.gamma_lut_size >= 256)
                .unwrap_or(false)
            {
                lut_capable = false;
            }
            if !caps.map(|c| c.ctm_supported).unwrap_or(false) {
                ctm_capable = false;
            }
        }
        // An HDR request steers the delivery route, and has to.
        //
        // The CRTC pair route writes working-linear into the compositor's
        // RGB10_A2/RGBA8 output FBO and applies the OETF afterwards in the
        // GAMMA_LUT, so everything above 1.0 is clipped by the unorm write
        // before the LUT sees it. The software route applies the OETF in the
        // encode shader *before* that write, so PQ-encoded values land inside
        // [0,1] with their headroom intact. Since the pair is all-or-nothing
        // across the delivery group, one output asking for HDR moves the
        // whole group to the software route — which is the visible cost, and
        // cheaper than the alternative: the hardware pair is preferred
        // wherever the CRTC has the stages, so without this an enable would
        // be refused forever on exactly the hardware that can do HDR.
        let hdr_route_requested = (0..n).any(|i| participating[i] && self.outputs[i].hdr_requested);
        let hw_pair_target = target
            .filter(|_| any_participating && lut_capable && ctm_capable && !hdr_route_requested);

        // When `hw_pair_target` is set, the per-surface ColorTransform pass in
        // backend.rs targets sRGB primaries so the FBO is uniform-sRGB and
        // each CRTC's CTM converts to native primaries at scanout.
        let goals: Vec<(usize, OutputScanoutColorGoal)> = (0..n)
            .map(|i| {
                let goal = match hw_pair_target.filter(|_| participating[i]) {
                    Some(tf) => OutputScanoutColorGoal {
                        gamma_lut: Some(tf),
                        ctm: Some(self.outputs[i].output_ctm),
                    },
                    None => OutputScanoutColorGoal::CLEAR,
                };
                (i, goal)
            })
            .collect();
        if let Err(error) = self.apply_scanout_color_goals(&goals) {
            // Mirror the old rollback: return every output to neutral in a
            // second all-or-nothing request so software delivery can proceed
            // under a known domain. If even that fails, the tracked state no
            // longer describes the hardware and the coherence check in
            // `finish_color_pipeline_decision` blocks presentation until a
            // later refresh resolves ownership.
            log::warn!(
                "[kms-cm] atomic color stage commit failed ({error}); clearing all stages to neutral"
            );
            let clear_goals: Vec<(usize, OutputScanoutColorGoal)> =
                (0..n).map(|i| (i, OutputScanoutColorGoal::CLEAR)).collect();
            if let Err(clear_error) = self.apply_scanout_color_goals(&clear_goals) {
                log::warn!("[kms-cm] neutral clear commit also failed: {clear_error}");
            }
        }
        // A gamma takeover whose stage teardown failed left its ramp pending
        // and the override set, so this frame's goals were CLEAR for that
        // output: that was the retry, and the ramp lands once it took.
        for i in 0..n {
            self.write_pending_client_gamma(i);
        }

        // Report what the hardware actually owns now, not what was requested:
        // a failed commit leaves the previous state installed, and the
        // coherence check below blocks presentation until a retry resolves
        // ownership.
        decision.hw_encode_active = hw_pair_target.is_some_and(|tf| {
            (0..n).all(|i| {
                !participating[i]
                    || matches!(self.outputs[i].installed_gamma_lut, Some((_, t)) if t == tf)
            })
        });
        decision.hw_ctm_active = hw_pair_target.is_some()
            && (0..n).all(|i| !participating[i] || self.outputs[i].installed_ctm.is_some());

        if decision.hw_encode_active && decision.hw_ctm_active {
            // The CRTC pair consumes the common linear-sRGB texture directly;
            // no software output conversion remains.
            decision.software_regions = None;
        }

        // Record which route each output ended on, for the *next* frame's HDR
        // reconciliation: that runs before this frame's route exists, and
        // asserting HDR on a route that has not been chosen yet would be a
        // prediction rather than evidence.
        let hardware_pair_active = decision.hw_encode_active && decision.hw_ctm_active;
        let covered: Vec<bool> = decision
            .software_regions
            .as_ref()
            .map(|regions| {
                (0..n)
                    .map(|i| {
                        let output = &self.outputs[i];
                        let (w, h) = output.desktop_size();
                        participating[i]
                            && regions.iter().any(|region| {
                                region.rect == [output.origin.0, output.origin.1, w, h]
                            })
                    })
                    .collect()
            })
            .unwrap_or_else(|| vec![false; n]);
        for (i, output) in self.outputs.iter_mut().enumerate() {
            let action = hdr_route_action(
                output.hdr_requested,
                participating[i] && output.staged_hdr_caps().is_some(),
                output.last_software_region_planned && !self.color_pipeline_delivery_blocked,
                covered[i],
            );
            // A missing partition would send the global sRGB fallback
            // under PQ/HLG metadata. Hold the old scanout and let the next
            // reconciliation withdraw the signal before submitting SDR.
            decision.delivery_blocked |= action == HdrRouteAction::HoldUntilWithdrawal;
            output.recheck_hdr_after_flip = action == HdrRouteAction::RecheckAfterSdr;
            output.last_hardware_pair_active = hardware_pair_active && participating[i];
            output.last_software_region_planned = covered[i];
            output.pq_primary = pq_primary.filter(|_| pq_output == Some(i) && covered[i]);
        }

        self.finish_color_pipeline_decision(decision, &participating)
    }

    fn finish_color_pipeline_decision(
        &mut self,
        mut decision: ColorPipelineDecision,
        participating: &[bool],
    ) -> ColorPipelineDecision {
        let hardware_pair_active = decision.hw_encode_active && decision.hw_ctm_active;
        if decision.hw_encode_active != decision.hw_ctm_active {
            decision.delivery_blocked = true;
        }

        for (index, output) in self.outputs.iter().enumerate() {
            if !participating.get(index).copied().unwrap_or(false) {
                continue;
            }
            let has_lut = output.installed_gamma_lut.is_some();
            let has_ctm = output.installed_ctm.is_some();
            let coherent = if hardware_pair_active {
                has_lut && has_ctm
            } else {
                !has_lut && !has_ctm
            };
            if !coherent {
                decision.delivery_blocked = true;
                break;
            }
        }

        self.color_pipeline_delivery_blocked = decision.delivery_blocked;
        if decision.delivery_blocked {
            log::warn!(
                "[kms-cm] holding the last scanout until the output color route is coherent"
            );
        }
        decision
    }

    pub(super) fn set_gamma_for_output(
        &mut self,
        output_idx: usize,
        gamma_size: u32,
        ramp: &[u16],
    ) -> Result<(), String> {
        let sz = gamma_size as usize;
        let expected_len = sz.checked_mul(3).ok_or("gamma ramp length overflow")?;
        if ramp.len() != expected_len {
            return Err(format!(
                "gamma ramp length mismatch: got {} expected {}",
                ramp.len(),
                expected_len
            ));
        }
        let output = self
            .outputs
            .get(output_idx)
            .ok_or("output index out of range")?;
        let stages_installed =
            output.installed_ctm.is_some() || output.installed_gamma_lut.is_some();
        let identity = gamma_ramp_is_identity(gamma_size, ramp);
        let client_gamma = (!identity).then(|| ClientGammaRamp {
            gamma_size,
            ramp: ramp.to_vec(),
        });

        if self.session_suspended {
            // The new VT owns the hardware. Keep only the latest intent,
            // including control destruction (identity). Activation resets
            // the CRTC to neutral before replaying any surviving ramp.
            let out = &mut self.outputs[output_idx];
            out.legacy_gamma_override = client_gamma.is_some();
            out.client_gamma_pending = client_gamma.is_some();
            out.client_gamma = client_gamma;
            return Ok(());
        }

        // zwlr-gamma-control and the compositor output OETF both own the CRTC
        // GAMMA_LUT. Never let them coexist: move gamut/OETF delivery back to
        // shaders before installing the client ramp. The CTM+LUT pair leaves
        // scanout in one atomic request: clearing it as two single-property
        // commits scanned out the OETF LUT without its CTM in between, and a
        // failure between them stranded half the pair while the next frame
        // re-installed it over the client's request. Identity restoration on
        // resource destruction releases the override for the next frame.
        if stages_installed
            && let Err(error) =
                self.apply_scanout_color_goals(&[(output_idx, OutputScanoutColorGoal::CLEAR)])
        {
            // Nothing changed on the hardware. Hand the CRTC to the client
            // anyway: with the override set, the next frame's decision plans
            // CLEAR for this output (retrying the teardown) instead of
            // re-installing the pair, and the pending ramp is written as soon
            // as that clear lands.
            let output = &mut self.outputs[output_idx];
            output.legacy_gamma_override = client_gamma.is_some();
            output.client_gamma_pending = client_gamma.is_some();
            output.client_gamma = client_gamma;
            self.invalidate_color_delivery_after_hardware_change(output_idx);
            return Err(error);
        }

        if self.outputs[output_idx].applied_color_generation
            != self.outputs[output_idx].desired_color_generation
        {
            let output = &mut self.outputs[output_idx];
            output.legacy_gamma_override = client_gamma.is_some();
            output.client_gamma_pending = true;
            output.client_gamma = client_gamma;
            self.needs_render = true;
            return Ok(());
        }
        let result = self.write_legacy_gamma(output_idx, gamma_size, ramp);
        let output = &mut self.outputs[output_idx];
        output.legacy_gamma_override = result.is_err() || !identity;
        output.client_gamma = client_gamma;
        output.client_gamma_pending = false;
        self.invalidate_color_delivery_after_hardware_change(output_idx);
        result
    }

    /// Program a legacy gamma ramp (`gamma_size` entries per channel, red
    /// then green then blue) on a CRTC.
    fn write_legacy_gamma(
        &mut self,
        output_idx: usize,
        gamma_size: u32,
        ramp: &[u16],
    ) -> Result<(), String> {
        let sz = gamma_size as usize;
        let (Some(red), Some(green), Some(blue)) = (
            ramp.get(..sz),
            ramp.get(sz..sz.saturating_mul(2)),
            ramp.get(sz.saturating_mul(2)..sz.saturating_mul(3)),
        ) else {
            return Err(format!(
                "gamma ramp length mismatch: got {} expected {}",
                ramp.len(),
                sz.saturating_mul(3)
            ));
        };
        self.cards
            .device(self.outputs[output_idx].card)
            .set_gamma(self.outputs[output_idx].crtc, red, green, blue)
            .map_err(|e| format!("DRM set_gamma failed: {e:?}"))
    }

    /// Write a client ramp left pending by a takeover whose CRTC-stage
    /// teardown failed, once the stages are gone. One attempt only: a legacy
    /// write the driver refuses would otherwise be retried every frame, and
    /// the override keeps the output on the software route either way.
    fn write_pending_client_gamma(&mut self, output_idx: usize) {
        let Some(output) = self.outputs.get(output_idx) else {
            return;
        };
        if output.applied_color_generation != output.desired_color_generation {
            return;
        }
        if !client_gamma_ready_to_write(
            output.client_gamma_pending,
            output.installed_gamma_lut.is_some(),
            output.installed_ctm.is_some(),
        ) {
            return;
        }
        let gamma = output.client_gamma.clone();
        self.outputs[output_idx].client_gamma_pending = false;
        let Some(gamma) = gamma else {
            return;
        };
        match self.write_legacy_gamma(output_idx, gamma.gamma_size, &gamma.ramp) {
            Ok(()) => log::info!(
                "[kms-cm] wrote the pending gamma ramp on {} after the CRTC stages cleared",
                self.outputs[output_idx].output_name
            ),
            Err(error) => log::warn!(
                "{}: {}: {error}",
                device_ctx("write pending gamma ramp"),
                self.outputs[output_idx].output_name
            ),
        }
        self.invalidate_color_delivery_after_hardware_change(output_idx);
    }

    fn output_configuration_state(
        &self,
        output_idx: usize,
    ) -> Result<OutputConfigurationState, String> {
        let output = self
            .outputs
            .get(output_idx)
            .ok_or("output index out of range")?;
        let mode = output
            .output
            .current_mode()
            .ok_or_else(|| format!("output '{}' has no current mode", output.output_name))?;
        let location = output.output.current_location();
        let position = (location.x, location.y);
        if output.origin != position {
            return Err(format!(
                "output '{}' has divergent KMS {:?} and wl_output {:?} positions",
                output.output_name, output.origin, position
            ));
        }
        if output.mode_size != (mode.size.w, mode.size.h) {
            return Err(format!(
                "output '{}' has divergent KMS {:?} and wl_output {:?} modes",
                output.output_name,
                output.mode_size,
                (mode.size.w, mode.size.h)
            ));
        }
        Ok(OutputConfigurationState {
            mode: (mode.size.w, mode.size.h, mode.refresh),
            position,
            scale: output.output.current_scale().fractional_scale(),
            wl_transform: smithay_transform_to_wl(output.output.current_transform()),
            dpms_on: !output.dpms_off,
        })
    }

    /// The output's configuration plus the connector's own description of
    /// the monitor, as the rebuild snapshot and replay compare them.
    fn applied_output_configuration(
        &self,
        output_idx: usize,
    ) -> Option<AppliedOutputConfiguration> {
        let state = self.output_configuration_state(output_idx).ok()?;
        let output = &self.outputs.get(output_idx)?.output;
        let physical_size = output.physical_properties().size;
        Some(AppliedOutputConfiguration {
            state,
            preferred_mode: output
                .preferred_mode()
                .map(|mode| (mode.size.w, mode.size.h, mode.refresh)),
            physical_size_mm: (physical_size.w, physical_size.h),
        })
    }

    /// Capture every requested output before the first transaction mutation.
    /// Unknown outputs and internally divergent advertised/KMS state reject the
    /// transaction while it is still side-effect free.
    pub(super) fn snapshot_output_configuration(
        &self,
        output_names: &[String],
    ) -> Result<OutputConfigurationSnapshot, String> {
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for name in output_names {
            if !seen.insert(name.as_str()) {
                continue;
            }
            let output_idx = self
                .output_index_by_name(name)
                .ok_or_else(|| format!("unknown output '{name}'"))?;
            entries.push(OutputConfigurationSnapshotEntry {
                name: name.clone(),
                state: self.output_configuration_state(output_idx)?,
            });
        }
        Ok(OutputConfigurationSnapshot { entries })
    }

    /// Restore every output whose mutation was attempted, in reverse order.
    /// The existing single-output modeset rollback remains the inner safety
    /// net; this outer transaction rollback repairs outputs which succeeded
    /// before a later output failed.
    pub(super) fn rollback_output_configuration(
        &mut self,
        snapshot: &OutputConfigurationSnapshot,
        touched_outputs: &[String],
        color_manager: Option<&crate::backend::wayland_udev::color_management::ColorManagerState>,
    ) -> Result<usize, String> {
        let snapshot_names: Vec<_> = snapshot
            .entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        let plan = plan_output_configuration_rollback(&snapshot_names, touched_outputs)?;
        let planned = plan.len();
        let mut restored = 0;
        let mut failures = Vec::new();

        for snapshot_index in plan {
            let entry = snapshot.entries[snapshot_index].clone();
            let Some(output_idx) = self.output_index_by_name(&entry.name) else {
                failures.push(format!(
                    "'{}': output disappeared during rollback",
                    entry.name
                ));
                continue;
            };

            let before = self.output_configuration_state(output_idx);
            let mode_changed = rollback_mode_requires_restore(
                before.as_ref().ok().map(|current| current.mode),
                entry.state.mode,
                self.outputs[output_idx].drm_mode_uncertain,
            );
            let configuration_changed = before.as_ref().map_or(true, |current| {
                mode_changed
                    || current.position != entry.state.position
                    || current.scale != entry.state.scale
                    || current.wl_transform != entry.state.wl_transform
            });
            let mut operation_errors = Vec::new();

            // A real modeset is most reliable on a powered connector. An
            // originally-off output is blanked again after its mode and
            // advertised state have been restored.
            if mode_changed && self.outputs[output_idx].dpms_off {
                if let Err(error) = self.set_dpms_for_output(output_idx, true, color_manager) {
                    operation_errors.push(format!("temporary DPMS-on failed: {error}"));
                }
            }

            if configuration_changed {
                let restore_mode = mode_changed.then_some(entry.state.mode);
                if let Err(error) = self.configure_output_with_modeset_policy(
                    &entry.name,
                    restore_mode,
                    Some(entry.state.position),
                    Some(entry.state.wl_transform),
                    Some(entry.state.scale),
                    true,
                ) {
                    operation_errors.push(format!("configuration restore failed: {error}"));
                }
            }

            let dpms_on = !self.outputs[output_idx].dpms_off;
            if dpms_on != entry.state.dpms_on
                && let Err(error) =
                    self.set_dpms_for_output(output_idx, entry.state.dpms_on, color_manager)
            {
                operation_errors.push(format!("DPMS restore failed: {error}"));
            }

            let hardware_mode_certain = !self.outputs[output_idx].drm_mode_uncertain;
            match self.output_configuration_state(output_idx) {
                Ok(current) if current == entry.state && hardware_mode_certain => {
                    restored += 1;
                    if !operation_errors.is_empty() {
                        log::debug!(
                            "[output-mgmt] '{}' rollback reached the snapshot after transient errors: {}",
                            entry.name,
                            operation_errors.join(", ")
                        );
                    }
                }
                Ok(current) => {
                    let mut mismatches = Vec::new();
                    if current.mode != entry.state.mode || !hardware_mode_certain {
                        mismatches.push("mode/refresh");
                    }
                    if current.position != entry.state.position {
                        mismatches.push("position");
                    }
                    if current.scale != entry.state.scale {
                        mismatches.push("scale");
                    }
                    if current.wl_transform != entry.state.wl_transform {
                        mismatches.push("transform");
                    }
                    if current.dpms_on != entry.state.dpms_on {
                        mismatches.push("DPMS");
                    }
                    let operations = if operation_errors.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", operation_errors.join(", "))
                    };
                    failures.push(format!(
                        "'{}': final state differs in {}{}",
                        entry.name,
                        mismatches.join("/"),
                        operations
                    ));
                }
                Err(error) => {
                    let operations = if operation_errors.is_empty() {
                        String::new()
                    } else {
                        format!("; {}", operation_errors.join(", "))
                    };
                    failures.push(format!("'{}': {error}{operations}", entry.name));
                }
            }
        }

        self.needs_render = true;
        if failures.is_empty() {
            Ok(restored)
        } else {
            Err(format!(
                "restored {restored}/{planned} touched output(s): {}",
                failures.join("; ")
            ))
        }
    }

    /// Apply a client-requested output configuration (wlr-output-management).
    ///
    /// `mode` is `(width, height, refresh_mhz)`; a `None` field keeps the current
    /// value. A mode change performs a real DRM modeset via `DrmCompositor::use_mode`
    /// and is the riskiest step (it can fail or, on broken hardware, blank the
    /// output); position/scale/transform only update the advertised wl_output
    /// state and the compositor-space origin.
    ///
    /// Safety:
    /// - Modeset is gated by `behavior.wlr_output_mgmt_allow_modeset` (default
    ///   false); when disabled, the transaction is rejected before mutation
    ///   rather than acknowledging a silently ignored mode request.
    /// - On `DrmCompositor::use_mode` failure we attempt a best-effort rollback to
    ///   the previously-active DRM mode so the output is not stranded mid-
    ///   modeset.
    pub(super) fn configure_output(
        &mut self,
        name: &str,
        mode: Option<(i32, i32, i32)>,
        position: Option<(i32, i32)>,
        transform: Option<i32>,
        scale: Option<f64>,
    ) -> Result<(), String> {
        let allow_modeset = crate::config::CONFIG
            .load()
            .behavior()
            .wlr_output_mgmt_allow_modeset;
        self.configure_output_with_modeset_policy(
            name,
            mode,
            position,
            transform,
            scale,
            allow_modeset,
        )
    }

    fn configure_output_with_modeset_policy(
        &mut self,
        name: &str,
        mode: Option<(i32, i32, i32)>,
        position: Option<(i32, i32)>,
        transform: Option<i32>,
        scale: Option<f64>,
        allow_modeset: bool,
    ) -> Result<(), String> {
        let idx = self
            .output_index_by_name(name)
            .ok_or_else(|| format!("unknown output '{name}'"))?;

        // Resolve a DRM mode if a *different* mode was requested.
        let mut prev_drm_mode: Option<smithay::reexports::drm::control::Mode> = None;
        let drm_mode = if let Some((w, h, refresh)) = mode {
            if w <= 0 || h <= 0 || refresh < 0 {
                return Err(format!("invalid mode {w}x{h}@{refresh} for '{name}'"));
            }
            if !allow_modeset {
                // Defense-in-depth: build_changes should have rejected this
                // at validation time. If we reach here the gate was bypassed
                // and we MUST return Err so the client's succeeded() ack is
                // not sent over a silently-dropped mode change.
                return Err(format!(
                    "mode change to {w}x{h}@{refresh} for '{name}' rejected: \
                     behavior.wlr_output_mgmt_allow_modeset = false"
                ));
            } else {
                let conn = self.outputs[idx].connector;
                let force_drm_mode = self.outputs[idx].drm_mode_uncertain;
                let info = self
                    .cards
                    .device(self.outputs[idx].card)
                    .get_connector(conn, false)
                    .map_err(|e| format!("get_connector failed: {e:?}"))?;
                // Prefer the exact refresh captured by a transaction snapshot;
                // retain the protocol's ±200 mHz tolerance as a fallback for
                // ordinary client requests.
                let found = info
                    .modes()
                    .iter()
                    .copied()
                    .find(|m| {
                        let wl = WlMode::from(*m);
                        wl.size.w == w && wl.size.h == h && wl.refresh == refresh
                    })
                    .or_else(|| {
                        info.modes().iter().copied().find(|m| {
                            let wl = WlMode::from(*m);
                            wl.size.w == w
                                && wl.size.h == h
                                && (refresh == 0
                                    || (i64::from(wl.refresh) - i64::from(refresh)).abs() <= 200)
                        })
                    });
                // Capture the currently-active DRM mode (not just the
                // smithay-advertised WlMode) so we can roll back on failure.
                let current_wl = self.outputs[idx].output.current_mode();
                if let Some(cur) = current_wl {
                    prev_drm_mode = info.modes().iter().copied().find(|m| {
                        let wl = WlMode::from(*m);
                        wl.size == cur.size && wl.refresh == cur.refresh
                    });
                }
                match found {
                    Some(m)
                        if force_drm_mode
                            || self.outputs[idx].output.current_mode() != Some(WlMode::from(m)) =>
                    {
                        Some(m)
                    }
                    Some(_) => None, // already the current mode; skip the modeset
                    None => {
                        return Err(format!(
                            "requested mode {w}x{h}@{refresh} not available on '{name}'"
                        ));
                    }
                }
            }
        } else {
            None
        };

        // Riskiest step first: perform the DRM modeset before advertising it.
        if let Some(m) = drm_mode {
            // Test only this CRTC. The manager's bandwidth fallback can
            // submit black frames on sibling heads, bypassing our pending
            // page flips, session lock and colour transactions.
            // The driver's mode probe can succeed with a local dumb
            // buffer even if the new stride cannot be imported via PRIME.
            // Test the real exporter before publishing geometry to clients.
            let mut apply_mode = |mode| {
                let out = &mut self.outputs[idx];
                out.drm_output
                    .with_compositor(|c| c.use_mode(mode))
                    .map_err(|err| format!("{err:?}"))?;
                if out.cross_device {
                    out.drm_output
                        .retest_swapchain()
                        .map_err(|err| format!("scanout allocation: {err:?}"))?;
                }
                Ok::<_, String>(())
            };
            if let Err(e) = apply_mode(m) {
                // Best-effort rollback to the previous mode so the output is not
                // left in an undefined state. If rollback also fails, the output
                // may be black; the user will need to physically replug or
                // re-trigger DPMS via output-power-management.
                let mut primary_err = format!("DRM use_mode failed: {e}");
                if let Some(prev) = prev_drm_mode {
                    match apply_mode(prev) {
                        Ok(()) => {
                            self.outputs[idx].adopt_mode_timing(WlMode::from(prev));
                            log::warn!(
                                "{}: '{name}': modeset failed, rolled back to previous mode ({primary_err})",
                                device_ctx("apply output mode")
                            );
                        }
                        Err(rollback_err) => {
                            self.outputs[idx].drm_mode_uncertain = true;
                            primary_err.push_str(&format!(
                                "; previous-mode rollback failed: {rollback_err:?}"
                            ));
                            log::error!(
                                "{}: '{name}': modeset failed AND rollback failed: \
                                 primary={primary_err}, rollback={rollback_err:?}",
                                device_ctx("apply output mode")
                            );
                        }
                    }
                } else {
                    self.outputs[idx].drm_mode_uncertain = true;
                    primary_err.push_str("; no previous mode available for rollback");
                    log::error!(
                        "{}: '{name}': modeset failed, no previous mode captured for rollback ({primary_err})",
                        device_ctx("apply output mode")
                    );
                }
                return Err(primary_err);
            }
            self.outputs[idx].mode_size = (m.size().0 as i32, m.size().1 as i32);
            self.outputs[idx].adopt_mode_timing(WlMode::from(m));
        }

        // Advertise updated state to wl_output clients and update layout origin.
        let new_wl_mode = drm_mode.map(WlMode::from);
        let new_transform = transform.map(wl_transform_to_smithay);
        let new_scale = scale.map(smithay::output::Scale::Fractional);
        let new_loc = position.map(Point::from);
        self.outputs[idx].output.change_current_state(
            new_wl_mode,
            new_transform,
            new_scale,
            new_loc,
        );
        if let Some((x, y)) = position {
            self.outputs[idx].origin = (x, y);
        }

        self.needs_render = true;
        Ok(())
    }

    /// Wrap one compositor-owned raw texture in a Smithay `GlesTexture`,
    /// caching the wrapper per texture identity. Every wrapper generation is
    /// retained in `keepalive`: the compositor owns and may explicitly
    /// recreate/delete the raw GL name, so a stale wrapper must never delete
    /// a recycled id belonging to a newer texture.
    fn wrap_compositor_texture(
        renderer: &GlesRenderer,
        cache: &mut Option<(u32, u32, u32, u32, u64, GlesTexture)>,
        keepalive: &mut Vec<(u64, GlesTexture)>,
        tex_id: u32,
        width: u32,
        height: u32,
        internal_format: u32,
        generation: u64,
    ) -> GlesTexture {
        if let Some((cached_id, cached_w, cached_h, cached_format, cached_generation, cached_tex)) =
            cache.as_ref()
            && *cached_id == tex_id
            && *cached_w == width
            && *cached_h == height
            && *cached_format == internal_format
            && *cached_generation == generation
        {
            return cached_tex.clone();
        }
        let size: Size<i32, BufferCoord> = (width as i32, height as i32).into();
        let tex =
            unsafe { GlesTexture::from_raw(renderer, Some(internal_format), false, tex_id, size) };
        keepalive.push((generation, tex.clone()));
        *cache = Some((
            tex_id,
            width,
            height,
            internal_format,
            generation,
            tex.clone(),
        ));
        tex
    }

    /// The full-screen compositor-frame element for one output. `origin` is
    /// the output's global layout origin: subtracting it slices the output's
    /// rectangle out of the single global framebuffer. Used for both the
    /// scanout texture and, during offscreen capture renders, the explicitly
    /// encoded capture view.
    fn compositor_frame_element(
        renderer: &GlesRenderer,
        texture: GlesTexture,
        origin: (i32, i32),
        id: Id,
    ) -> KmsRenderElement {
        let context_id = renderer.context_id();
        KmsRenderElement::Texture(PhysicalRenderElement(
            TextureRenderElement::from_static_texture(
                id,
                context_id,
                (-f64::from(origin.0), -f64::from(origin.1)),
                texture,
                1,
                Transform::Flipped180,
                None,
                None,
                None,
                None,
                Kind::Unspecified,
            ),
        ))
    }

    /// Render all elements to an offscreen buffer and save as PNG.
    /// Split out as a free-standing function so it can borrow `self.renderer`
    /// without conflicting with the mutable borrow on `self.outputs`.
    #[allow(dead_code)]
    fn capture_screenshot_offscreen_impl(
        renderer: &mut GlesRenderer,
        width: i32,
        height: i32,
        elements: &[KmsRenderElement],
        path: crate::backend::compositor_common::screenshot::ScreenshotDestination,
        permit: crate::backend::compositor_common::screenshot::ScreenshotPermit,
    ) {
        if path.is_cancelled() {
            return;
        }
        let expected_len = match crate::backend::compositor_common::capture::rgba_capture_len(
            width as u32,
            height as u32,
        ) {
            Ok(len) => len,
            Err(error) => {
                log::warn!("screenshot extent refused: {error}");
                return;
            }
        };
        let size: Size<i32, BufferCoord> = (width, height).into();

        // 1. Create offscreen renderbuffer
        let mut renderbuffer: GlesRenderbuffer =
            match Offscreen::create_buffer(renderer, Fourcc::Abgr8888, size) {
                Ok(rb) => rb,
                Err(e) => {
                    log::error!(
                        "{}: {e:?}",
                        renderer_ctx("screenshot: create offscreen buffer")
                    );
                    return;
                }
            };

        // 2. Bind the offscreen renderbuffer
        let mut target = match renderer.bind(&mut renderbuffer) {
            Ok(t) => t,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("screenshot: bind offscreen"));
                return;
            }
        };

        // 3. Render all elements using OutputDamageTracker
        let phys_size: smithay::utils::Size<i32, Physical> = (width, height).into();
        let mut damage_tracker =
            OutputDamageTracker::new(phys_size, Scale::from(1.0f64), Transform::Normal);
        let clear_color = smithay::backend::renderer::Color32F::new(0.1, 0.15, 0.25, 1.0);
        if let Err(e) = damage_tracker.render_output(
            renderer,
            &mut target,
            0, // age=0 forces full redraw
            elements,
            clear_color,
        ) {
            log::error!("{}: {e:?}", renderer_ctx("screenshot: render_output"));
            return;
        }

        // 4. Read pixels back via ExportMem
        let region = Rectangle::from_size(size);
        let mapping = match renderer.copy_framebuffer(&target, region, Fourcc::Abgr8888) {
            Ok(m) => m,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("screenshot: copy_framebuffer"));
                return;
            }
        };

        let pixels = match renderer.map_texture(&mapping) {
            Ok(p) => p,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("screenshot: map_texture"));
                return;
            }
        };

        // PNG compression and filesystem I/O are deliberately outside the
        // compositor frame. Readback still has to happen on the GL thread,
        // but encoding a 4K frame must not block input and presentation.
        if pixels.len() != expected_len {
            log::warn!("screenshot mapping length mismatch");
            return;
        }
        if path.is_cancelled() {
            return;
        }
        let pixels = match crate::backend::compositor_common::capture::copy_rgba_capture(
            pixels,
            width as u32,
            height as u32,
        ) {
            Ok(pixels) => pixels,
            Err(error) => {
                log::warn!("screenshot CPU allocation refused: {error}");
                return;
            }
        };
        spawn_screenshot_png_write(
            path,
            width as u32,
            height as u32,
            pixels,
            "screenshot",
            permit,
        );
    }

    /// Render to offscreen, then crop a region and save as PNG.
    fn capture_screenshot_region_impl(
        renderer: &mut GlesRenderer,
        width: i32,
        height: i32,
        elements: &[KmsRenderElement],
        path: crate::backend::compositor_common::screenshot::ScreenshotDestination,
        rx: i32,
        ry: i32,
        rw: u32,
        rh: u32,
        permit: crate::backend::compositor_common::screenshot::ScreenshotPermit,
    ) {
        if path.is_cancelled() {
            return;
        }
        let expected_len = match crate::backend::compositor_common::capture::rgba_capture_len(
            width as u32,
            height as u32,
        ) {
            Ok(len) => len,
            Err(error) => {
                log::warn!("screenshot extent refused: {error}");
                return;
            }
        };
        let size: Size<i32, BufferCoord> = (width, height).into();

        let mut renderbuffer: GlesRenderbuffer =
            match Offscreen::create_buffer(renderer, Fourcc::Abgr8888, size) {
                Ok(rb) => rb,
                Err(e) => {
                    log::error!(
                        "{}: {e:?}",
                        renderer_ctx("screenshot-region: create offscreen buffer")
                    );
                    return;
                }
            };

        let mut target = match renderer.bind(&mut renderbuffer) {
            Ok(t) => t,
            Err(e) => {
                log::error!(
                    "{}: {e:?}",
                    renderer_ctx("screenshot-region: bind offscreen")
                );
                return;
            }
        };

        let phys_size: smithay::utils::Size<i32, Physical> = (width, height).into();
        let mut damage_tracker =
            OutputDamageTracker::new(phys_size, Scale::from(1.0f64), Transform::Normal);
        let clear_color = smithay::backend::renderer::Color32F::new(0.1, 0.15, 0.25, 1.0);
        if let Err(e) =
            damage_tracker.render_output(renderer, &mut target, 0, elements, clear_color)
        {
            log::error!(
                "{}: {e:?}",
                renderer_ctx("screenshot-region: render_output")
            );
            return;
        }

        // Read full framebuffer
        let full_region = Rectangle::from_size(size);
        let mapping = match renderer.copy_framebuffer(&target, full_region, Fourcc::Abgr8888) {
            Ok(m) => m,
            Err(e) => {
                log::error!(
                    "{}: {e:?}",
                    renderer_ctx("screenshot-region: copy_framebuffer")
                );
                return;
            }
        };
        let full_pixels = match renderer.map_texture(&mapping) {
            Ok(p) => p,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("screenshot-region: map_texture"));
                return;
            }
        };

        // Crop the region from the full pixel buffer.
        // Pixels are in top-to-bottom order (smithay flips Y in projection).
        let Some(region) = crate::backend::compositor_common::capture::clip_region(
            width as u32,
            height as u32,
            rx,
            ry,
            rw,
            rh,
        ) else {
            log::warn!("screenshot region is empty");
            return;
        };
        if full_pixels.len() != expected_len {
            log::warn!("screenshot region mapping length mismatch");
            return;
        }
        let (cw, ch) = (region.width, region.height);
        if path.is_cancelled() {
            return;
        }
        let cropped =
            match screenshot_route::crop_rgba(full_pixels, width as u32, height as u32, region) {
                Ok(pixels) => pixels,
                Err(error) => {
                    log::warn!("screenshot crop refused: {error}");
                    return;
                }
            };

        spawn_screenshot_png_write(path, cw, ch, cropped, "screenshot-region", permit);
    }

    /// Fulfill pending wlr-screencopy copy requests for a given output.
    ///
    /// This renders the given elements to an offscreen buffer and copies the
    /// RGBA pixels into each waiting client's wl_shm buffer, then sends the
    /// `flags` + `ready` events on the screencopy frame.
    /// Get a reusable offscreen renderbuffer of the requested size, recreating
    /// the cached one only when the dimensions change. Returns `None` if creation
    /// fails. The buffer lives in `cache` so consecutive frames (continuous
    /// capture) avoid reallocating a full-screen GPU buffer every frame.
    fn screencopy_offscreen_buffer<'a>(
        renderer: &mut GlesRenderer,
        cache: &'a mut Option<(i32, i32, GlesRenderbuffer)>,
        width: i32,
        height: i32,
    ) -> Option<&'a mut GlesRenderbuffer> {
        let needs_new = !matches!(cache, Some((w, h, _)) if *w == width && *h == height);
        if needs_new {
            let size: Size<i32, BufferCoord> = (width, height).into();
            match Offscreen::create_buffer(renderer, Fourcc::Abgr8888, size) {
                Ok(rb) => *cache = Some((width, height, rb)),
                Err(e) => {
                    log::error!(
                        "{}: {e:?}",
                        renderer_ctx("screencopy: create offscreen buffer")
                    );
                    *cache = None;
                    return None;
                }
            }
        }
        cache.as_mut().map(|(_, _, rb)| rb)
    }

    /// Render `elements` directly into a client-provided dmabuf buffer, avoiding
    /// the offscreen + GPU readback + R/B-swap CPU copy of the SHM path. The
    /// renderer binds the dmabuf as the render target and the GPU writes the
    /// composited frame straight into the client's buffer. We wait on the
    /// resulting `SyncPoint` so the GPU work is complete before the caller signals
    /// `ready`. Returns `false` (caller fails the frame) if bind/render fails.
    fn render_into_client_dmabuf(
        renderer: &mut GlesRenderer,
        dmabuf: &Dmabuf,
        width: i32,
        height: i32,
        transform: Transform,
        elements: &[KmsRenderElement],
        clear: smithay::backend::renderer::Color32F,
    ) -> bool {
        let mut dmabuf = dmabuf.clone();
        let mut target = match renderer.bind(&mut dmabuf) {
            Ok(t) => t,
            Err(e) => {
                log::error!(
                    "{}: {e:?}",
                    renderer_ctx("capture/dmabuf: bind client dmabuf")
                );
                return false;
            }
        };
        let phys: Size<i32, Physical> = (width, height).into();
        let mut dt = OutputDamageTracker::new(phys, Scale::from(1.0f64), transform);
        match dt.render_output(renderer, &mut target, 0, elements, clear) {
            Ok(res) => res.sync.wait().is_ok(),
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("capture/dmabuf: render_output"));
                false
            }
        }
    }

    /// Answer every queued output capture no render pass will reach: its
    /// output is dark (DPMS off or soft-disabled) or is not one of this
    /// state's outputs any more (replaced by a rebuild, or unplugged).
    ///
    /// Captures are otherwise answered only inside the per-output pass of
    /// `render_if_needed`, which skips dark outputs and never visits a
    /// replaced one, so a screencast of a display that went to sleep or a
    /// `grim -o` of a disabled head waited forever and pinned its buffer.
    /// Toplevel captures are output-independent and stay queued.
    fn fail_unservable_output_captures(&self, soft_disabled_outputs: &HashSet<String>) {
        use crate::backend::wayland_udev::image_copy_capture::CaptureSource;
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;

        let disposition = |target: &Output| {
            queued_capture_disposition(
                target,
                self.outputs.iter().map(|output| {
                    (
                        &output.output,
                        !output.dpms_off && !soft_disabled_outputs.contains(&output.output_name),
                    )
                }),
            )
        };
        let counters = self.capture_counters.as_ref();

        if let Some(queue) = self.screencopy_pending.as_ref() {
            let unservable: Vec<_> = queue
                .lock_safe()
                .extract_if(.., |frame| {
                    disposition(&frame.output) != QueuedCaptureDisposition::Fulfill
                })
                .collect();
            for frame in unservable {
                let frame_disposition = disposition(&frame.output);
                log::debug!(
                    "[screencopy] failing a capture of {:?}: {frame_disposition:?}",
                    frame.output.name()
                );
                Self::note_screencopy_frame_failed(counters, frame_disposition);
                frame.frame.failed();
            }
        }

        if let Some(queue) = self.image_capture_pending.as_ref() {
            let unservable: Vec<_> = queue
                .lock_safe()
                .extract_if(.., |frame| match &frame.source {
                    CaptureSource::Output(output, _) => {
                        disposition(output) != QueuedCaptureDisposition::Fulfill
                    }
                    CaptureSource::Toplevel(_) => false,
                })
                .collect();
            for frame in unservable {
                let CaptureSource::Output(output, _) = &frame.source else {
                    continue;
                };
                let reason = match disposition(output) {
                    // The session's source is gone for good.
                    QueuedCaptureDisposition::FailGone => FailureReason::Stopped,
                    // The client may retry once the display wakes.
                    QueuedCaptureDisposition::FailDark | QueuedCaptureDisposition::Fulfill => {
                        FailureReason::Unknown
                    }
                };
                log::debug!(
                    "[image-copy-capture] failing a capture of {:?}: {reason:?}",
                    output.name()
                );
                Self::note_image_capture_frame_failed(counters, reason);
                frame.frame.failed(reason);
            }
        }
    }

    fn fulfill_screencopy_frames(
        renderer: &mut GlesRenderer,
        offscreen_cache: &mut Option<(i32, i32, GlesRenderbuffer)>,
        output: &Output,
        width: i32,
        height: i32,
        elements: &[KmsRenderElement],
        pending: &crate::backend::wayland_udev::screencopy::PendingScreencopyQueue,
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
    ) {
        use smithay::reexports::wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_frame_v1;
        use smithay::wayland::shm::with_buffer_contents_mut;

        let frames: Vec<crate::backend::wayland_udev::screencopy::PendingScreencopyFrame> = {
            let mut queue = pending.lock_safe();
            // Drain frames that match this output.
            let mut matching = Vec::new();
            let mut remaining = Vec::new();
            for f in queue.drain(..) {
                if f.output == *output {
                    matching.push(f);
                } else {
                    remaining.push(f);
                }
            }
            *queue = remaining;
            matching
        };

        if frames.is_empty() {
            return;
        }

        log::debug!(
            "[screencopy] fulfilling {} frames for output {}",
            frames.len(),
            output.name(),
        );

        // Split out dmabuf-backed frames and render directly into them (no GPU
        // readback, no CPU R/B swap). The rest keep the SHM offscreen path below.
        let mut shm_frames = Vec::with_capacity(frames.len());
        for f in frames {
            let dmabuf = get_dmabuf(&f.buffer).ok().cloned();
            match dmabuf {
                Some(dmabuf) => {
                    // We render the full output into the client buffer; sub-region
                    // capture into a dmabuf is unsupported, so fail those (rare) and
                    // let the client fall back to SHM.
                    if f.region.is_some() {
                        log::warn!(
                            "{}: region capture into dmabuf unsupported",
                            renderer_ctx("screencopy: dmabuf capture")
                        );
                        Self::note_screencopy_render_failed(counters);
                        f.frame.failed();
                        continue;
                    }
                    let clear = smithay::backend::renderer::Color32F::new(0.1, 0.15, 0.25, 1.0);
                    if Self::render_into_client_dmabuf(
                        renderer,
                        &dmabuf,
                        width,
                        height,
                        output.current_transform(),
                        elements,
                        clear,
                    ) {
                        f.frame.flags(zwlr_screencopy_frame_v1::Flags::empty());
                        if f.with_damage {
                            f.frame.damage(0, 0, width as u32, height as u32);
                        }
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default();
                        let tv_sec = now.as_secs();
                        f.frame.ready(
                            (tv_sec >> 32) as u32,
                            (tv_sec & 0xFFFFFFFF) as u32,
                            now.subsec_nanos(),
                        );
                        Self::note_screencopy_fulfilled(counters);
                    } else {
                        Self::note_screencopy_render_failed(counters);
                        f.frame.failed();
                    }
                }
                None => shm_frames.push(f),
            }
        }
        let mut frames = shm_frames;
        if frames.is_empty() {
            return;
        }

        // Render to a cached offscreen buffer (reused across frames).
        let size: Size<i32, BufferCoord> = (width, height).into();
        let renderbuffer =
            match Self::screencopy_offscreen_buffer(renderer, offscreen_cache, width, height) {
                Some(rb) => rb,
                None => {
                    for f in &frames {
                        Self::note_screencopy_render_failed(counters);
                        f.frame.failed();
                    }
                    return;
                }
            };

        let mut target = match renderer.bind(renderbuffer) {
            Ok(t) => t,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("screencopy: bind offscreen"));
                for f in &frames {
                    Self::note_screencopy_render_failed(counters);
                    f.frame.failed();
                }
                return;
            }
        };

        let phys_size: smithay::utils::Size<i32, Physical> = (width, height).into();
        let mut damage_tracker =
            OutputDamageTracker::new(phys_size, Scale::from(1.0f64), output.current_transform());
        let clear_color = smithay::backend::renderer::Color32F::new(0.1, 0.15, 0.25, 1.0);
        if let Err(e) =
            damage_tracker.render_output(renderer, &mut target, 0, elements, clear_color)
        {
            log::error!("{}: {e:?}", renderer_ctx("screencopy: render_output"));
            for f in &frames {
                Self::note_screencopy_render_failed(counters);
                f.frame.failed();
            }
            return;
        }

        // Read back pixels (ABGR8888 from GL).
        let region = Rectangle::from_size(size);
        let mapping = match renderer.copy_framebuffer(&target, region, Fourcc::Abgr8888) {
            Ok(m) => m,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("screencopy: copy_framebuffer"));
                for f in &frames {
                    Self::note_screencopy_render_failed(counters);
                    f.frame.failed();
                }
                return;
            }
        };

        let pixels = match renderer.map_texture(&mapping) {
            Ok(p) => p,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("screencopy: map_texture"));
                for f in &frames {
                    Self::note_screencopy_render_failed(counters);
                    f.frame.failed();
                }
                return;
            }
        };

        // GL gives us ABGR (little-endian RGBA bytes).
        // wl_shm ARGB8888 is native-endian: on little-endian it's [B, G, R, A] in memory.
        // GL ABGR8888 is [R, G, B, A] in memory.
        // We need to convert RGBA → BGRA (swap R and B channels).

        for frame_info in frames.drain(..) {
            let copy_result =
                with_buffer_contents_mut(&frame_info.buffer, |ptr, pool_len, buf_data| {
                    let buf_offset = buf_data.offset as usize;
                    let buf_stride = buf_data.stride as usize;
                    let buf_h = buf_data.height as usize;
                    let buf_w = buf_data.width as usize;

                    // Source region
                    let (src_x, src_y, src_w, src_h) =
                        if let Some((rx, ry, rw, rh)) = frame_info.region {
                            (rx as usize, ry as usize, rw as usize, rh as usize)
                        } else {
                            (0usize, 0usize, width as usize, height as usize)
                        };

                    let copy_h = src_h.min(buf_h);
                    let copy_w = src_w.min(buf_w);
                    let src_stride = width as usize * 4;

                    for row in 0..copy_h {
                        let src_row = src_y + row;
                        if src_row >= height as usize {
                            break;
                        }
                        let src_row_start = src_row * src_stride + src_x * 4;
                        let dst_row_start = buf_offset + row * buf_stride;

                        if dst_row_start + copy_w * 4 > pool_len {
                            break;
                        }

                        for col in 0..copy_w {
                            let si = src_row_start + col * 4;
                            let di = dst_row_start + col * 4;
                            if si + 3 >= pixels.len() {
                                break;
                            }
                            // ABGR (GL) = [R, G, B, A] in memory → ARGB8888 (shm) = [B, G, R, A] in memory
                            unsafe {
                                *ptr.add(di) = pixels[si + 2]; // B
                                *ptr.add(di + 1) = pixels[si + 1]; // G
                                *ptr.add(di + 2) = pixels[si]; // R
                                *ptr.add(di + 3) = pixels[si + 3]; // A
                            }
                        }
                    }
                });

            match copy_result {
                Ok(()) => {
                    // Send flags (no y-invert) then ready.
                    frame_info
                        .frame
                        .flags(zwlr_screencopy_frame_v1::Flags::empty());
                    // copy_with_damage requires a damage event before ready. We
                    // don't track per-frame damage for screencopy, so report the
                    // whole captured area as damaged.
                    if frame_info.with_damage {
                        let (dmg_w, dmg_h) = match frame_info.region {
                            Some((_, _, rw, rh)) => (rw as u32, rh as u32),
                            None => (width as u32, height as u32),
                        };
                        frame_info.frame.damage(0, 0, dmg_w, dmg_h);
                    }
                    // Timestamp: use current time.
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    let tv_sec = now.as_secs();
                    let tv_nsec = now.subsec_nanos();
                    frame_info.frame.ready(
                        (tv_sec >> 32) as u32,
                        (tv_sec & 0xFFFFFFFF) as u32,
                        tv_nsec,
                    );
                    log::debug!("[screencopy] frame ready for output {}", output.name());
                    Self::note_screencopy_fulfilled(counters);
                }
                Err(e) => {
                    log::warn!("{}: {e:?}", renderer_ctx("screencopy: buffer access"));
                    Self::note_screencopy_render_failed(counters);
                    frame_info.frame.failed();
                }
            }
        }
    }

    /// Fulfill pending ext-image-copy-capture-v1 frames for `output`. Mirrors
    /// `fulfill_screencopy_frames` (render to offscreen, read back, copy into the
    /// client SHM buffer) but sends the ext protocol completion events.
    /// Never remove the cursor from an unrelated screencast of the same output.
    fn fulfill_image_capture_frames(
        renderer: &mut GlesRenderer,
        offscreen_cache: &mut Option<(i32, i32, GlesRenderbuffer)>,
        output: &Output,
        width: i32,
        height: i32,
        elements: &[KmsRenderElement],
        separate_prefix: usize,
        pending: &crate::backend::wayland_udev::image_copy_capture::PendingImageCaptureQueue,
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
    ) -> bool {
        use crate::backend::wayland_udev::image_copy_capture::CaptureSource;
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;

        let (frames, clean) = {
            let mut queue = pending.lock_safe();
            let mut matching = Vec::new();
            let mut clean = Vec::new();
            let mut remaining = Vec::new();
            for f in queue.drain(..) {
                match &f.source {
                    CaptureSource::Output(o, grant) if o == output => {
                        if !f.output_grant_live() {
                            f.frame.failed(FailureReason::Stopped);
                        } else if grant.is_some() && separate_prefix > 0 {
                            clean.push(f);
                        } else {
                            matching.push(f);
                        }
                    }
                    // Toplevel frames are output-independent; leave them queued for
                    // `fulfill_image_capture_toplevel_frames`, which runs once after
                    // the per-output loop with access to per-window surface state.
                    CaptureSource::Output(..) | CaptureSource::Toplevel(_) => remaining.push(f),
                }
            }
            *queue = remaining;
            (matching, clean)
        };
        let mut captured = false;
        for (batch, scene) in [(frames, elements), (clean, &elements[separate_prefix..])] {
            if !batch.is_empty() {
                captured |= Self::render_image_capture_batch(
                    renderer,
                    offscreen_cache,
                    width,
                    height,
                    scene,
                    batch,
                    counters,
                );
            }
        }
        captured
    }

    fn render_image_capture_batch(
        renderer: &mut GlesRenderer,
        offscreen_cache: &mut Option<(i32, i32, GlesRenderbuffer)>,
        width: i32,
        height: i32,
        elements: &[KmsRenderElement],
        frames: Vec<crate::backend::wayland_udev::image_copy_capture::PendingImageCapture>,
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
    ) -> bool {
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;
        use smithay::reexports::wayland_server::protocol::wl_output;
        use smithay::wayland::shm::with_buffer_contents_mut;

        let mut captured = false;
        // Render dmabuf-backed frames directly into the client buffer (no readback).
        let mut shm_frames = Vec::with_capacity(frames.len());
        for f in frames {
            let dmabuf = get_dmabuf(&f.buffer).ok().cloned();
            match dmabuf {
                Some(dmabuf) => {
                    let clear = smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 1.0);
                    if Self::render_into_client_dmabuf(
                        renderer,
                        &dmabuf,
                        width,
                        height,
                        Transform::Normal,
                        elements,
                        clear,
                    ) {
                        f.frame.transform(wl_output::Transform::Normal);
                        f.frame.damage(0, 0, width, height);
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default();
                        let tv_sec = now.as_secs();
                        f.frame.presentation_time(
                            (tv_sec >> 32) as u32,
                            (tv_sec & 0xFFFFFFFF) as u32,
                            now.subsec_nanos(),
                        );
                        captured |= f.output_ready();
                        Self::note_image_capture_fulfilled(counters);
                    } else {
                        Self::note_image_capture_render_failed(counters);
                        f.frame.failed(FailureReason::Unknown);
                    }
                }
                None => shm_frames.push(f),
            }
        }
        let frames = shm_frames;
        if frames.is_empty() {
            return captured;
        }

        let fail_all =
            |frames: &[crate::backend::wayland_udev::image_copy_capture::PendingImageCapture]| {
                for f in frames {
                    Self::note_image_capture_render_failed(counters);
                    f.frame.failed(FailureReason::Unknown);
                }
            };

        let size: Size<i32, BufferCoord> = (width, height).into();
        let renderbuffer =
            match Self::screencopy_offscreen_buffer(renderer, offscreen_cache, width, height) {
                Some(rb) => rb,
                None => {
                    fail_all(&frames);
                    return captured;
                }
            };

        let mut target = match renderer.bind(renderbuffer) {
            Ok(t) => t,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("image-capture: bind offscreen"));
                fail_all(&frames);
                return captured;
            }
        };

        let phys_size: smithay::utils::Size<i32, Physical> = (width, height).into();
        let mut damage_tracker =
            OutputDamageTracker::new(phys_size, Scale::from(1.0f64), Transform::Normal);
        let clear_color = smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 1.0);
        if let Err(e) =
            damage_tracker.render_output(renderer, &mut target, 0, elements, clear_color)
        {
            log::error!("{}: {e:?}", renderer_ctx("image-capture: render_output"));
            fail_all(&frames);
            return captured;
        }

        let region = Rectangle::from_size(size);
        let mapping = match renderer.copy_framebuffer(&target, region, Fourcc::Abgr8888) {
            Ok(m) => m,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("image-capture: copy_framebuffer"));
                fail_all(&frames);
                return captured;
            }
        };
        let pixels = match renderer.map_texture(&mapping) {
            Ok(p) => p,
            Err(e) => {
                log::error!("{}: {e:?}", renderer_ctx("image-capture: map_texture"));
                fail_all(&frames);
                return captured;
            }
        };

        for frame_info in frames {
            let copy_result =
                with_buffer_contents_mut(&frame_info.buffer, |ptr, pool_len, buf_data| {
                    let buf_offset = buf_data.offset as usize;
                    let buf_stride = buf_data.stride as usize;
                    let buf_h = buf_data.height as usize;
                    let buf_w = buf_data.width as usize;
                    let src_stride = width as usize * 4;
                    let copy_h = buf_h.min(height as usize);
                    let copy_w = buf_w.min(width as usize);

                    for row in 0..copy_h {
                        let src_row_start = row * src_stride;
                        let dst_row_start = buf_offset + row * buf_stride;
                        if dst_row_start + copy_w * 4 > pool_len {
                            break;
                        }
                        for col in 0..copy_w {
                            let si = src_row_start + col * 4;
                            let di = dst_row_start + col * 4;
                            if si + 3 >= pixels.len() {
                                break;
                            }
                            // GL ABGR8888 [R,G,B,A] → shm ARGB8888 [B,G,R,A].
                            unsafe {
                                *ptr.add(di) = pixels[si + 2];
                                *ptr.add(di + 1) = pixels[si + 1];
                                *ptr.add(di + 2) = pixels[si];
                                *ptr.add(di + 3) = pixels[si + 3];
                            }
                        }
                    }
                });

            match copy_result {
                Ok(()) => {
                    frame_info.frame.transform(wl_output::Transform::Normal);
                    frame_info.frame.damage(0, 0, width, height);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    let tv_sec = now.as_secs();
                    frame_info.frame.presentation_time(
                        (tv_sec >> 32) as u32,
                        (tv_sec & 0xFFFFFFFF) as u32,
                        now.subsec_nanos(),
                    );
                    captured |= frame_info.output_ready();
                    Self::note_image_capture_fulfilled(counters);
                }
                Err(e) => {
                    log::warn!("{}: {e:?}", renderer_ctx("image-capture: buffer access"));
                    Self::note_image_capture_render_failed(counters);
                    frame_info.frame.failed(FailureReason::Unknown);
                }
            }
        }
        captured
    }

    /// Fulfill pending ext-image-copy-capture-v1 *toplevel* (single window) frames.
    ///
    /// Unlike output capture, this renders only one window's surface tree into a
    /// window-sized offscreen buffer and reads it back into the client buffer.
    /// Runs once per render cycle since toplevel frames are not tied to an output.
    pub(crate) fn fulfill_image_capture_toplevel_frames(
        renderer: &mut GlesRenderer,
        offscreen_cache: &mut Option<(i32, i32, GlesRenderbuffer)>,
        state: &crate::backend::wayland::state::JwmWaylandState,
        pending: &crate::backend::wayland_udev::image_copy_capture::PendingImageCaptureQueue,
        counters: Option<
            &std::sync::Arc<std::sync::Mutex<crate::backend::wayland::state::CaptureCounters>>,
        >,
    ) {
        use crate::backend::wayland_udev::image_copy_capture::CaptureSource;
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;
        use smithay::reexports::wayland_server::protocol::wl_output;
        use smithay::wayland::shm::with_buffer_contents_mut;

        let frames = {
            let mut queue = pending.lock_safe();
            let mut matching = Vec::new();
            let mut remaining = Vec::new();
            for f in queue.drain(..) {
                match &f.source {
                    CaptureSource::Toplevel(_) => matching.push(f),
                    CaptureSource::Output(..) => remaining.push(f),
                }
            }
            *queue = remaining;
            matching
        };

        if frames.is_empty() {
            return;
        }

        for frame_info in frames {
            let CaptureSource::Toplevel(authority) = &frame_info.source else {
                continue;
            };
            if !frame_info.authorized(state) {
                Self::note_image_capture_frame_failed(counters, FailureReason::Stopped);
                frame_info.frame.failed(FailureReason::Stopped);
                continue;
            }
            // Freeze the interactive layout before rendering any pixel. The
            // same immutable proof is checked again by every write/ready fence.
            let family_proof = if let Some(family) = &authority.family {
                let Some(proof) = family.snapshot(state) else {
                    Self::note_image_capture_frame_failed(counters, FailureReason::Stopped);
                    frame_info.frame.failed(FailureReason::Stopped);
                    continue;
                };
                let Some(data) = frame_info
                    .frame
                    .data::<crate::backend::wayland_udev::image_copy_capture::CaptureFrameData>(
                ) else {
                    continue;
                };
                *data.family_proof.lock().unwrap() = Some(proof.clone());
                Some(proof)
            } else {
                None
            };
            let surface = &authority.surface;
            // Session authorities are immutable snapshots, including for a
            // resize-follow source. Never render using the mutable root layout.
            let (width, height) = (authority.width as i32, authority.height as i32);

            // Shift the surface buffer origin by -window_geometry.loc so client-side
            // shadow/CSD margins don't push the content off the capture buffer.
            // Follow snapshots freeze the actual committed crop origin, including
            // the legal no-set_window_geometry case. Ordinary capture retains
            // its existing xdg geometry behavior.
            let (off_x, off_y) = authority.follow_origin.unwrap_or_else(|| {
                with_states(surface, |states| {
                    let mut cached = states.cached_state.get::<SurfaceCachedState>();
                    cached
                        .current()
                        .geometry
                        .map(|r| (r.loc.x, r.loc.y))
                        .unwrap_or((0, 0))
                })
            });

            let scale = Scale::from(1.0f64);
            let (Some(x), Some(y)) = (off_x.checked_neg(), off_y.checked_neg()) else {
                Self::note_image_capture_frame_failed(counters, FailureReason::BufferConstraints);
                frame_info.frame.failed(FailureReason::BufferConstraints);
                continue;
            };
            let location: Point<i32, Physical> = (x, y).into();
            // Only the selected root inherits the client's contour. A
            // separately authorized popup has its own surface geometry.
            let mask = state.bounding_shape(authority.window);
            let mut render_tree = |root: &WlSurface, origin| {
                KmsRenderElement::window_tree(
                    renderer,
                    root,
                    mask.filter(|_| root == surface),
                    origin,
                    scale,
                    Kind::Unspecified,
                    false,
                )
            };
            let elements: Vec<KmsRenderElement> =
                if authority.include_popups || family_proof.is_some() {
                    let trees = if let Some(proof) = &family_proof {
                        let mut trees = Vec::new();
                        if let Some(popup) = &proof.layout.popup {
                            trees.push(capture_popup_snapshot::CaptureTree {
                                surface: popup.surface.clone(),
                                origin: (popup.rect.0, popup.rect.1),
                                mapped: 1,
                            });
                        }
                        trees.push(capture_popup_snapshot::CaptureTree {
                            surface: proof.layout.root.clone(),
                            origin: (0, 0),
                            mapped: 1,
                        });
                        Some(trees)
                    } else {
                        capture_popup_snapshot::snapshot(state, surface, (x, y))
                    };
                    let Some(trees) = trees else {
                        Self::note_image_capture_frame_failed(
                            counters,
                            FailureReason::BufferConstraints,
                        );
                        frame_info.frame.failed(FailureReason::BufferConstraints);
                        continue;
                    };
                    let mut elements = Vec::new();
                    let mut complete = true;
                    for item in trees {
                        let rendered = render_tree(&item.surface, item.origin.into());
                        complete &= rendered.len() == item.mapped;
                        elements.extend(rendered);
                    }
                    if !complete {
                        Self::note_image_capture_frame_failed(counters, FailureReason::Unknown);
                        frame_info.frame.failed(FailureReason::Unknown);
                        continue;
                    }
                    elements
                } else {
                    render_tree(surface, location)
                };

            // dmabuf fast path: render the window straight into the client buffer.
            if let Some(dmabuf) = get_dmabuf(&frame_info.buffer).ok().cloned() {
                use smithay::backend::allocator::Buffer as _;
                if dmabuf.size() != (width, height).into()
                    || !renderer
                        .egl_context()
                        .dmabuf_render_formats()
                        .contains(&dmabuf.format())
                {
                    Self::note_image_capture_frame_failed(
                        counters,
                        FailureReason::BufferConstraints,
                    );
                    frame_info.frame.failed(FailureReason::BufferConstraints);
                    continue;
                }
                if !frame_info.authorized(state) {
                    Self::note_image_capture_frame_failed(counters, FailureReason::Stopped);
                    frame_info.frame.failed(FailureReason::Stopped);
                    continue;
                }
                let clear = smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 0.0);
                if Self::render_into_client_dmabuf(
                    renderer,
                    &dmabuf,
                    width,
                    height,
                    Transform::Normal,
                    &elements,
                    clear,
                ) {
                    if !frame_info.authorized(state) {
                        Self::note_image_capture_frame_failed(counters, FailureReason::Stopped);
                        frame_info.frame.failed(FailureReason::Stopped);
                        continue;
                    }
                    frame_info.frame.transform(wl_output::Transform::Normal);
                    frame_info.frame.damage(0, 0, width, height);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    let tv_sec = now.as_secs();
                    frame_info.frame.presentation_time(
                        (tv_sec >> 32) as u32,
                        (tv_sec & 0xFFFFFFFF) as u32,
                        now.subsec_nanos(),
                    );
                    frame_info.mark_ready(state, elements.len());
                    frame_info.frame.ready();
                    Self::note_image_capture_fulfilled(counters);
                } else {
                    Self::note_image_capture_render_failed(counters);
                    frame_info.frame.failed(FailureReason::Unknown);
                }
                continue;
            }

            let size: Size<i32, BufferCoord> = (width, height).into();
            let renderbuffer =
                match Self::screencopy_offscreen_buffer(renderer, offscreen_cache, width, height) {
                    Some(rb) => rb,
                    None => {
                        Self::note_image_capture_render_failed(counters);
                        frame_info.frame.failed(FailureReason::Unknown);
                        continue;
                    }
                };

            let mut target = match renderer.bind(renderbuffer) {
                Ok(t) => t,
                Err(e) => {
                    log::error!(
                        "{}: {e:?}",
                        renderer_ctx("image-capture/toplevel: bind offscreen")
                    );
                    Self::note_image_capture_render_failed(counters);
                    frame_info.frame.failed(FailureReason::Unknown);
                    continue;
                }
            };

            let phys_size: smithay::utils::Size<i32, Physical> = (width, height).into();
            let mut damage_tracker =
                OutputDamageTracker::new(phys_size, Scale::from(1.0f64), Transform::Normal);
            // Transparent clear so areas outside the window's content stay clear.
            let clear_color = smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 0.0);
            if let Err(e) =
                damage_tracker.render_output(renderer, &mut target, 0, &elements, clear_color)
            {
                log::error!(
                    "{}: {e:?}",
                    renderer_ctx("image-capture/toplevel: render_output")
                );
                Self::note_image_capture_render_failed(counters);
                frame_info.frame.failed(FailureReason::Unknown);
                continue;
            }

            // A resize-follow frame belongs to its original session layout.
            // Never read back an old render target after that session expires.
            if !frame_info.authorized(state) {
                Self::note_image_capture_frame_failed(counters, FailureReason::Stopped);
                frame_info.frame.failed(FailureReason::Stopped);
                continue;
            }
            let region = Rectangle::from_size(size);
            let mapping = match renderer.copy_framebuffer(&target, region, Fourcc::Abgr8888) {
                Ok(m) => m,
                Err(e) => {
                    log::error!(
                        "{}: {e:?}",
                        renderer_ctx("image-capture/toplevel: copy_framebuffer")
                    );
                    Self::note_image_capture_render_failed(counters);
                    frame_info.frame.failed(FailureReason::Unknown);
                    continue;
                }
            };
            let pixels = match renderer.map_texture(&mapping) {
                Ok(p) => p,
                Err(e) => {
                    log::error!(
                        "{}: {e:?}",
                        renderer_ctx("image-capture/toplevel: map_texture")
                    );
                    Self::note_image_capture_render_failed(counters);
                    frame_info.frame.failed(FailureReason::Unknown);
                    continue;
                }
            };

            let copy_result =
                with_buffer_contents_mut(&frame_info.buffer, |ptr, pool_len, buf_data| {
                    if !frame_info.authorized(state) {
                        return Err(FailureReason::Stopped);
                    }
                    let layout = toplevel_shm_layout((width, height), &buf_data, pool_len)
                        .ok_or(FailureReason::BufferConstraints)?;
                    let source_len = layout
                        .row_bytes
                        .checked_mul(layout.height)
                        .ok_or(FailureReason::BufferConstraints)?;
                    if pixels.len() < source_len {
                        return Err(FailureReason::Unknown);
                    }
                    // SAFETY: layout was checked against this pool above.
                    // The GL readback is a separate mapping of source_len bytes.
                    unsafe { write_toplevel_pixels(ptr, &layout, &pixels[..source_len]) };
                    Ok(())
                });

            match copy_result {
                Ok(Ok(())) => {
                    if !frame_info.authorized(state) {
                        Self::note_image_capture_frame_failed(counters, FailureReason::Stopped);
                        frame_info.frame.failed(FailureReason::Stopped);
                        continue;
                    }
                    frame_info.frame.transform(wl_output::Transform::Normal);
                    frame_info.frame.damage(0, 0, width, height);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    let tv_sec = now.as_secs();
                    frame_info.frame.presentation_time(
                        (tv_sec >> 32) as u32,
                        (tv_sec & 0xFFFFFFFF) as u32,
                        now.subsec_nanos(),
                    );
                    frame_info.mark_ready(state, elements.len());
                    frame_info.frame.ready();
                    Self::note_image_capture_fulfilled(counters);
                }
                Ok(Err(reason)) => {
                    Self::note_image_capture_frame_failed(counters, reason);
                    frame_info.frame.failed(reason);
                }
                Err(e) => {
                    log::warn!(
                        "{}: {e:?}",
                        renderer_ctx("image-capture/toplevel: buffer access")
                    );
                    Self::note_image_capture_render_failed(counters);
                    frame_info.frame.failed(FailureReason::Unknown);
                }
            }
        }
    }

    pub(super) fn outputs(&self) -> Vec<Output> {
        self.outputs.iter().map(|o| o.output.clone()).collect()
    }

    /// Actual hardware gamma LUT size per output (output name -> entries).
    /// Queried from the CRTC; falls back to 256 if the driver doesn't report it.
    pub(super) fn gamma_sizes(&mut self) -> Vec<(String, u32)> {
        self.outputs
            .iter()
            .map(|o| {
                let size = self
                    .cards
                    .device(o.card)
                    .get_crtc(o.crtc)
                    .ok()
                    .map(|info| info.gamma_length())
                    .filter(|n| *n > 0)
                    .unwrap_or(256);
                (o.output.name(), size)
            })
            .collect()
    }

    pub(super) fn direct_scanout_output_statuses(
        &self,
    ) -> Vec<crate::backend::api::DirectScanoutOutputStatus> {
        self.outputs
            .iter()
            .filter_map(|out| {
                let (eligible, reason) = out.scanout?;
                Some(
                    out.confirmed_scanout
                        .status(&out.output_name, eligible, reason),
                )
            })
            .collect()
    }

    pub(super) fn confirmed_scanout(&self) -> kms_flip::ScanoutTotals {
        kms_flip::ScanoutTotals::collect(self.outputs.iter().map(|out| &out.confirmed_scanout))
    }

    fn observed_vrr(
        &self,
        out: &KmsOutputState,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> Option<bool> {
        out.vrr.observed(
            !self.session_suspended,
            Self::output_participates(out, state),
            !out.drm_mode_uncertain && !out.presentation_uncertain,
        )
    }

    fn effective_vrr(
        &self,
        out: &KmsOutputState,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> bool {
        self.observed_vrr(out, state).unwrap_or(false)
    }

    fn confirmed_vrr_override(
        &self,
        out: &KmsOutputState,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> Option<bool> {
        out.vrr.confirmed_override(
            out.vrr_override,
            out.vrr_property.is_some() && out.vrr_capability.supported(),
            self.observed_vrr(out, state).is_some(),
        )
    }

    pub(super) fn accepts_vrr_echo(
        &self,
        name: &str,
        expected: bool,
        keeps_mode: bool,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> bool {
        self.output_index_by_name(name).is_some_and(|index| {
            let out = &self.outputs[index];
            out.vrr_capability.accepts_echo(
                expected,
                self.observed_vrr(out, state),
                self.confirmed_vrr_override(out, state),
                keeps_mode,
            )
        })
    }

    /// Publish one consistent snapshot after dispatching flips, DPMS and
    /// session events. Visit every head, even after the first active one.
    pub(super) fn publish_adaptive_sync(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) {
        let mut changed = false;
        for out in &self.outputs {
            changed |= crate::backend::wayland_udev::output_management::update_adaptive_sync(
                &out.output,
                self.effective_vrr(out, state),
                self.confirmed_vrr_override(out, state).is_some(),
            );
        }
        if changed
            && state.output_management.as_ref().is_some_and(|manager| {
                manager.refresh(
                    &state.display_handle,
                    &state.outputs,
                    &state.soft_disabled_outputs,
                )
            })
        {
            state.request_client_flush();
        }
    }

    pub(super) fn presentation_vrr_states<'a>(
        &'a self,
        state: &'a crate::backend::wayland::state::JwmWaylandState,
    ) -> impl Iterator<Item = bool> + 'a {
        self.outputs
            .iter()
            .map(move |out| self.effective_vrr(out, state))
    }

    pub(super) fn presentation_output_statuses(
        &self,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) -> Vec<crate::backend::api::PresentationOutputStatus> {
        self.outputs
            .iter()
            .map(|out| {
                out.decision
                    .status(&out.output_name, self.effective_vrr(out, state))
            })
            .collect()
    }

    /// Output names in index order, so a caller can pair an index-addressed
    /// per-output answer with the name that identifies it on the wire.
    pub(super) fn output_names(&self) -> Vec<String> {
        self.outputs
            .iter()
            .map(|output| output.output_name.clone())
            .collect()
    }

    /// Snapshot every output's latched intent, taken from the old state
    /// before a rebuild replaces it.
    pub(super) fn latched_intents(&self) -> Vec<OutputLatchedIntent> {
        self.outputs
            .iter()
            .enumerate()
            .map(|(index, output)| OutputLatchedIntent {
                name: output.output_name.clone(),
                hdr_requested: output.hdr_requested,
                vrr_override: output.vrr_override,
                configuration: self.applied_output_configuration(index),
                client_gamma: output.client_gamma.clone(),
            })
            .collect()
    }

    /// Re-apply intents snapshotted from the previous state, by output name.
    /// A carried HDR request is re-asserted by the first reconciliation on
    /// the fresh connector; the applied output configuration and the gamma
    /// client's ramp are put back on the fresh outputs; an intent whose
    /// output is gone is logged, not lost silently.
    pub(super) fn restore_latched_intents(&mut self, intents: &[OutputLatchedIntent]) {
        let names: Vec<&str> = self
            .outputs
            .iter()
            .map(|output| output.output_name.as_str())
            .collect();
        let (carried, dropped) = carry_latched_intents(intents, &names);
        let carried: Vec<(usize, OutputLatchedIntent)> = carried
            .into_iter()
            .map(|(index, intent)| (index, intent.clone()))
            .collect();
        for name in dropped {
            log::info!(
                "[kms] output {name} is gone after the rebuild; its latched HDR request / VRR override / gamma ramp is dropped"
            );
        }
        let mut changed = false;
        for (index, intent) in &carried {
            let output = &mut self.outputs[*index];
            if intent.hdr_requested && !output.hdr_requested {
                log::info!(
                    "[kms-cm] carrying the HDR request on {} across the rebuild",
                    output.output_name
                );
            }
            changed |= output.hdr_requested != intent.hdr_requested
                || output.vrr_override != intent.vrr_override;
            output.hdr_requested = intent.hdr_requested;
            output.vrr_override = intent.vrr_override;
        }

        changed |= self.replay_output_configuration(intents);

        let gamma_sizes = self.gamma_sizes();
        for (index, intent) in &carried {
            let Some(gamma) = intent.client_gamma.as_ref() else {
                continue;
            };
            let output_name = self.outputs[*index].output_name.clone();
            let fresh_size = gamma_sizes.get(*index).map(|(_, size)| *size);
            if fresh_size != Some(gamma.gamma_size) {
                // The ramp is sized for the old CRTC; resampling it would
                // invent a curve the client never asked for.
                log::warn!(
                    "[kms] gamma ramp on {output_name} not carried across the rebuild: sized for {} entries, the new CRTC has {fresh_size:?}",
                    gamma.gamma_size
                );
                continue;
            }
            match self.set_gamma_for_output(*index, gamma.gamma_size, &gamma.ramp) {
                Ok(()) => {
                    log::info!("[kms] carried the gamma ramp on {output_name} across the rebuild");
                }
                Err(error) => log::warn!(
                    "{}: {output_name}: {error}",
                    device_ctx("restore gamma ramp after rebuild")
                ),
            }
            changed = true;
        }
        if changed {
            self.needs_render = true;
        }
    }

    /// Put the configuration the outputs had before a rebuild back on the
    /// fresh ones, as [`plan_output_configuration_replay`] allows. Returns
    /// whether anything was replayed.
    fn replay_output_configuration(&mut self, intents: &[OutputLatchedIntent]) -> bool {
        let previous: Vec<(&str, AppliedOutputConfiguration)> = intents
            .iter()
            .filter_map(|intent| {
                intent
                    .configuration
                    .map(|configuration| (intent.name.as_str(), configuration))
            })
            .collect();
        let fresh_states: Vec<(String, AppliedOutputConfiguration)> = (0..self.outputs.len())
            .filter_map(|index| {
                self.applied_output_configuration(index)
                    .map(|state| (self.outputs[index].output_name.clone(), state))
            })
            .collect();
        let fresh: Vec<(&str, AppliedOutputConfiguration)> = fresh_states
            .iter()
            .map(|(name, state)| (name.as_str(), *state))
            .collect();
        let plan = plan_output_configuration_replay(&previous, &fresh);
        let replayed = !plan.is_empty();
        for (name, replay) in plan {
            // The modeset gate is not consulted: this restores a mode that
            // already passed it when it was applied, as the transaction
            // rollback does.
            match self.configure_output_with_modeset_policy(
                name,
                replay.mode,
                replay.position,
                replay.wl_transform,
                replay.scale,
                true,
            ) {
                Ok(()) => log::info!(
                    "[kms] carried the output configuration of {name} across the rebuild: {replay:?}"
                ),
                Err(error) => log::warn!(
                    "{}: {name}: {error}",
                    device_ctx("restore output configuration after rebuild")
                ),
            }
        }
        replayed
    }

    pub(super) fn presentation_timing_status(
        &self,
    ) -> crate::backend::api::PresentationTimingStatus {
        let now = std::time::Instant::now();
        let config = crate::config::CONFIG.load();
        crate::backend::api::PresentationTimingStatus {
            session_started_ns: self.session_started_ns,
            sampled_at_ns: monotonic_ns(),
            mixed_refresh_enabled: config.behavior().wayland_mixed_refresh,
            async_flip_enabled: config.behavior().wayland_allow_async_flip,
            any_frame_pending: self.outputs.iter().any(|o| o.frame_pending),
            outputs: self
                .outputs
                .iter()
                .map(|o| {
                    let watchdog = frame_watchdog_timeout(o.refresh_interval);
                    let card = &self.cards.by_id[&o.card];
                    // A client primary never establishes the compositor's
                    // HDR storage. Only expose it to timing diagnostics.
                    let storage = o.committed_storage().or_else(|| {
                        (o.cross_device
                            && o.storage_confirmed
                            && !o.dpms_off
                            && !o.drm_mode_uncertain
                            && !o.presentation_uncertain
                            && o.confirmed_scanout.window().is_some())
                        .then(|| {
                            o.drm_output.with_compositor(|c| {
                                c.current_client_framebuffer().map(|fb| fb.storage())
                            })
                        })
                        .flatten()
                    });
                    crate::backend::api::PresentationTimingOutputStatus {
                        output_name: o.output_name.clone(),
                        render_device: Some(
                            self.cards.by_id[&self.cards.primary]
                                .path
                                .display()
                                .to_string(),
                        ),
                        scanout_device: Some(card.path.display().to_string()),
                        scanout_buffer_path: storage.map(|fb| fb.path),
                        scanout_sync: storage.and_then(|fb| match fb.path {
                            crate::backend::api::ScanoutBufferPath::CpuCopy => {
                                Some("cpu_copy".to_owned())
                            }
                            crate::backend::api::ScanoutBufferPath::Prime => {
                                o.scanout_sync.map(str::to_owned)
                            }
                            _ => None,
                        }),
                        scanout_fourcc: storage.map(kms_scanout::Storage::fourcc),
                        scanout_modifier: storage.and_then(kms_scanout::Storage::modifier),
                        output_generation: o.presentation_output_generation,
                        refresh_interval_ms: o.refresh_interval.as_secs_f64() * 1000.0,
                        last_vblank_monotonic_ms: o
                            .last_vblank
                            .map(|t| t.as_millis().min(u128::from(u64::MAX)) as u64),
                        last_vblank_ago_ms: o.last_vblank_received_at.map(|t| {
                            now.duration_since(t).as_millis().min(u128::from(u64::MAX)) as u64
                        }),
                        frame_pending: o.frame_pending,
                        frame_pending_for_ms: o.frame_pending_since.map(|t| {
                            now.duration_since(t).as_millis().min(u128::from(u64::MAX)) as u64
                        }),
                        watchdog_timeout_ms: watchdog.as_millis().min(u128::from(u64::MAX)) as u64,
                        frame_callback_roots: o.frame_callback_roots.len(),
                        visible_surface_count: o.frame_callback_visible.len(),
                        send_frame_callbacks: o.send_frame_callbacks,
                        coalesced_redraws: o.redraw.coalesced,
                        resumed_redraws: o.redraw.resumed,
                        redraw_deferred: o.redraw.deferred || o.prime_wait.is_some(),
                        cursor_reuses: o.redraw.cursor_reuses,
                        direct_repaints: o.redraw.direct_repaints,
                        flips: Some(o.flips.snapshot()),
                    }
                })
                .collect(),
        }
    }

    pub(super) fn color_delivery_status(
        &self,
        soft_disabled_outputs: &HashSet<String>,
    ) -> crate::backend::api::ColorDeliveryStatus {
        let now = std::time::Instant::now();
        crate::backend::api::ColorDeliveryStatus {
            schema_version: 1,
            observation: "last_successful_presentation".into(),
            generation: self.color_delivery_generation,
            last_policy_decision: self.last_color_delivery_policy.clone(),
            outputs: self
                .outputs
                .iter()
                .map(|output| {
                    let participating = !self.session_suspended
                        && !output.dpms_off
                        && !soft_disabled_outputs.contains(&output.output_name);
                    crate::backend::api::ColorDeliveryOutputStatus {
                        output_name: output.output_name.clone(),
                        participating,
                        last_success: if participating {
                            output.color_delivery.last_success_status(now)
                        } else {
                            None
                        },
                    }
                })
                .collect(),
        }
    }

    pub(super) fn dmabuf_render_formats(&self) -> Vec<DmabufFormat> {
        self.renderer
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .chain(self.renderer.probed_linear_formats())
            .copied()
            .collect()
    }

    pub(super) fn dev_t(&self) -> libc::dev_t {
        self.cards.primary
    }

    pub(super) fn new(
        session: &mut LibSeatSession,
        dev_path: &Path,
        dev_id: u64,
        scan: &mut super::OutputInventory,
        display_handle: &smithay::reexports::wayland_server::DisplayHandle,
        flush_tx: Sender<()>,
        flush_pending: Arc<AtomicBool>,
        event_loop_handle: LoopHandle<'static, crate::backend::wayland::state::JwmWaylandState>,
    ) -> Result<KmsHandle, KmsInitError> {
        let fd = session
            .open(
                dev_path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(KmsInitError::DeviceOpen)?;
        let device = DeviceFd::from(fd);
        let result = Self::on_device(
            session.clone(),
            DrmDeviceFd::new(device.clone()),
            dev_path,
            dev_id,
            scan,
            display_handle,
            flush_tx,
            flush_pending,
            event_loop_handle,
        );
        if result.is_err() {
            // Every object built on the device went down with the error. A
            // dropped fd would keep the seat's reference: seatd leaks it, and
            // logind keeps the device taken, so each later rebuild of it
            // failed too.
            return_device_to_seat(session, device);
        }
        result
    }

    /// Build the KMS state on an already opened DRM device.
    fn on_device(
        seat_session: LibSeatSession,
        fd: DrmDeviceFd,
        dev_path: &Path,
        dev_id: u64,
        scan: &mut super::OutputInventory,
        display_handle: &smithay::reexports::wayland_server::DisplayHandle,
        flush_tx: Sender<()>,
        flush_pending: Arc<AtomicBool>,
        event_loop_handle: LoopHandle<'static, crate::backend::wayland::state::JwmWaylandState>,
    ) -> Result<KmsHandle, KmsInitError> {
        let (drm, notifier) = DrmDevice::new(fd.clone(), true).map_err(KmsInitError::DrmInit)?;
        let gbm = GbmDevice::new(fd.clone()).map_err(KmsInitError::GbmInit)?;

        let display = unsafe { EGLDisplay::new(gbm.clone()).map_err(KmsInitError::EglInit)? };
        let context = EGLContext::new_with_priority(&display, ContextPriority::High)
            .map_err(KmsInitError::EglInit)?;
        let mut renderer = unsafe { GlesRenderer::new(context).map_err(KmsInitError::GlesInit)? };

        if super::env_flag("JWM_DMABUF") {
            kms_scanout::probe_client_formats(&gbm, &mut renderer);
        }
        let allocator = ScanoutAllocator::Local(GbmAllocator::new(
            gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        ));
        let scanout_node = DrmNode::from_file(&fd).ok();
        let exporter = ScanoutExporter::local(gbm.clone(), NodeFilter::from(scanout_node));

        let render_formats: FormatSet = renderer
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .copied()
            .collect();

        let mut drm_output_manager = DrmOutputManager::new(
            drm,
            allocator,
            exporter,
            Some(gbm.clone()),
            kms_scanout::COLOR_FORMATS.into_iter(),
            render_formats,
        );

        // Probe the async page-flip capability once. A driver that does not
        // advertise it rejects an async atomic commit outright, and the
        // render loop treats a rejected queue as a device fault and tries to
        // re-activate the backend — so an unconditional attempt would spin
        // that recovery path every frame.
        let driver_supports_monotonic_timestamp = {
            use smithay::reexports::drm::Device as _;
            drm_output_manager
                .device()
                .get_driver_capability(
                    smithay::reexports::drm::DriverCapability::MonotonicTimestamp,
                )
                .is_ok_and(|value| value != 0)
        };
        let driver_supports_async_flip = {
            use smithay::reexports::drm::Device as _;
            drm_output_manager
                .device()
                .get_driver_capability(
                    smithay::reexports::drm::DriverCapability::AtomicASyncPageFlip,
                )
                .is_ok_and(|value| value != 0)
        };
        log::info!(
            "[kms] atomic async page flip {} by the driver",
            if driver_supports_async_flip {
                "supported"
            } else {
                "unsupported"
            }
        );

        // The unprivileged inventory only selects a card. Reprobe on its
        // master fd so a seat ACL or a racing plug cannot leave gaps in the
        // metadata used to build wl_output and the policy inventory.
        let connected = super::scan_card_outputs(dev_id, drm_output_manager.device())
            .map_err(|error| KmsInitError::InitializeOutput(error.to_string()))?;
        scan.replace_card(dev_id, connected);
        let pending = Self::scan_output_candidates(
            drm_output_manager.device(),
            dev_id,
            &scan.connector_info(),
            &[],
            false,
        )?;
        let outputs = Self::initialize_outputs(
            pending,
            &mut drm_output_manager,
            &mut renderer,
            display_handle,
            &event_loop_handle,
        )?;

        if outputs.is_empty() {
            return Err(KmsInitError::NoConnector);
        }

        // Cursor shape (theme) and size follow the `[appearance]` config, with
        // the XCURSOR_THEME/XCURSOR_SIZE environment as a compatibility fallback.

        crate::backend::compositor_common::companion_scene::presentation_route(Vec::new(), false);
        let handle: KmsHandle = Rc::new(RefCell::new(KmsState {
            seat_session,
            session_started_ns: monotonic_ns(),
            session_suspended: false,
            retry_drm_at: None,
            scanout_node,
            drm_device_fd: fd.clone(),

            flush_tx,
            flush_pending,
            cards: Cards {
                primary: dev_id,
                failed: HashSet::new(),
                heads_removed: false,
                by_id: [(
                    dev_id,
                    Card {
                        manager: drm_output_manager,
                        path: dev_path.to_path_buf(),
                        token: None,
                        monotonic: driver_supports_monotonic_timestamp,
                    },
                )]
                .into_iter()
                .collect(),
            },
            gbm,
            renderer,
            needs_render: true,
            desktop_stale: false,
            compositor_texture_cache: None,
            fbo_presentation: None,
            direct_presentation_waiting: Vec::new(),
            capture_texture_cache: None,
            compositor_texture_keepalive: Vec::new(),
            background_id: Id::new(),

            cursor_bitmaps: CursorBitmaps::new(),
            cursor_fallback_body_ids: (0..CURSOR_RECTS.len()).map(|_| Id::new()).collect(),
            cursor_fallback_shadow_ids: (0..CURSOR_RECTS.len()).map(|_| Id::new()).collect(),

            screenshot_requests: Default::default(),
            routed_screenshots: Default::default(),
            screencopy_pending: None,
            image_capture_pending: None,
            capture_counters: None,

            outputs,
            layouts: kms_layout::Layouts::default(),
            screencopy_offscreen: None,
            image_capture_toplevel_offscreen: None,
            last_presentation_time: None,
            driver_supports_async_flip,
            // Construction has not established the neutral hardware baseline
            // yet. Even though the event loop cannot dispatch this handle until
            // `new` returns, keep the invariant explicit in the state itself.
            color_pipeline_delivery_blocked: true,
            prepared_color_delivery: None,
            color_delivery_policy_sequence: 0,
            color_delivery_generation: 0,
            last_color_delivery_policy: None,
            internalized_external_frame: None,
            owns_scanout_color_state: false,
            presented_locked_frames: Vec::new(),
        }));

        let token = kms_cards::register(&handle, dev_id, notifier, &event_loop_handle)?;
        handle
            .borrow_mut()
            .cards
            .by_id
            .get_mut(&dev_id)
            .unwrap()
            .token = Some(token);

        // Do not inherit a previous DRM master's color blobs under an empty
        // userspace tracker. This is deliberately the constructor's final
        // fallible hardware step and one all-output transaction:
        // `maybe_reinit_kms` keeps the old KMS state alive until construction
        // succeeds, so a partial reset would make its next framebuffer use the
        // wrong domain. Only the CRTCs/connectors selected and initialized
        // above are touched. DEGAMMA is reset because an inherited decoder
        // changes the input domain; HDR_OUTPUT_METADATA is reset because an
        // inherited output signal would make the sink reinterpret safe sRGB.
        let reset_result = {
            let state = handle.borrow();
            let crtcs: Vec<_> = state.outputs.iter().map(|output| output.crtc).collect();
            let connectors: Vec<_> = state
                .outputs
                .iter()
                .map(|output| output.connector)
                .collect();
            Self::reset_scanout_color_properties(state.cards.device(dev_id), &crtcs, &connectors)
        };
        let cleared = match reset_result {
            Ok(cleared) => cleared,
            Err(error) => {
                // Remove the callback's strong Rc before returning. Because
                // owns_scanout_color_state is still false, dropping this failed
                // construction cannot retry the reset and mutate color state
                // still tracked by the old live KMS instance.
                if let Some(token) = handle
                    .borrow_mut()
                    .cards
                    .by_id
                    .get_mut(&dev_id)
                    .unwrap()
                    .token
                    .take()
                {
                    let _ = event_loop_handle.remove(token);
                }
                return Err(KmsInitError::InitializeOutput(format!(
                    "failed to establish neutral scanout color state: {error}"
                )));
            }
        };
        {
            let mut state = handle.borrow_mut();
            state.owns_scanout_color_state = true;
            state.color_pipeline_delivery_blocked = false;
        }
        if cleared > 0 {
            log::info!(
                "[kms-cm] reset {cleared} inherited DEGAMMA_LUT/CTM/GAMMA_LUT/HDR_OUTPUT_METADATA/Colorspace properties"
            );
        }

        Ok(handle)
    }

    fn scan_output_candidates(
        drm_device: &DrmDevice,
        dev_id: u64,
        connector_info: &std::collections::HashMap<u64, &crate::backend::api::OutputInfo>,
        existing: &[KmsOutputState],
        cross_device: bool,
    ) -> Result<Vec<PendingOutputInit>, KmsInitError> {
        let res = drm_device.resource_handles().map_err(|e| {
            KmsInitError::InitializeOutput(format!("resource_handles failed: {e:?}"))
        })?;

        let mut connected = Vec::new();
        for &handle in res.connectors() {
            let conn = drm_device.get_connector(handle, false).map_err(|e| {
                KmsInitError::InitializeOutput(format!("get_connector failed: {e:?}"))
            })?;
            if conn.state() == connector::State::Connected && !conn.modes().is_empty() {
                connected.push(conn);
            }
        }

        // Reserve working CRTCs before allocating any new ones. A dock can
        // add a connector earlier than the built-in panel in DRM order.
        let routes: Vec<_> = connected
            .iter()
            .map(|conn| crtc_candidates(drm_device, &res, conn))
            .collect();
        let fixed: Vec<_> = connected
            .iter()
            .zip(&routes)
            .map(|(conn, routes)| {
                // An MST reprobe can change the routing mask of an existing
                // port. A failed encoder probe alone must not evict a live CRTC.
                existing
                    .iter()
                    .find(|out| {
                        out.card == dev_id
                            && out.connector == conn.handle()
                            && res.crtcs().contains(&out.crtc)
                            && (routes.is_empty() || routes.contains(&out.crtc))
                    })
                    .map(|out| out.crtc)
            })
            .collect();
        let assigned = kms_layout::assign_crtcs(&fixed, &routes);
        let mut pending = Vec::new();
        let mut packing = kms_layout::Packing::default();
        for (conn, crtc) in connected.into_iter().zip(assigned) {
            let Some(crtc) = crtc else {
                log::warn!("[kms] no available CRTC for connector {:?}", conn.handle());
                continue;
            };

            let Some(mode) = conn
                .modes()
                .iter()
                .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                .copied()
                .or_else(|| conn.modes().first().copied())
            else {
                log::warn!(
                    "[kms] connector {:?}-{} reported no usable mode; skipping",
                    conn.interface(),
                    conn.interface_id()
                );
                continue;
            };

            let wl_mode = WlMode::from(mode);
            let (frame_callback_throttle, refresh_interval) = refresh_timing_for_mode(wl_mode);

            let key = (dev_id << 32) | u64::from(u32::from(conn.handle()));
            let name = format!("{:?}-{}", conn.interface(), conn.interface_id());
            let output_name = super::scoped_connector_name(dev_id, cross_device, &name);
            let info = connector_info
                .get(&key)
                .filter(|info| info.name == output_name)
                .ok_or_else(|| {
                    KmsInitError::InitializeOutput(format!(
                        "connector {output_name} changed during probe"
                    ))
                })?;
            let output = Output::new(output_name, panel_properties(info));

            for m in conn.modes() {
                output.add_mode(WlMode::from(*m));
            }
            output.set_preferred(wl_mode);

            // No framebuffer space for connectors skipped by CRTC allocation.
            // A rebuild replays the user's layout after this initial packing.
            let Some(origin) = packing.push((wl_mode.size.w, wl_mode.size.h)) else {
                log::warn!("[kms] no framebuffer space for {}", output.name());
                continue;
            };
            output.change_current_state(Some(wl_mode), None, None, Some(origin.into()));

            pending.push(PendingOutputInit {
                card: dev_id,
                cross_device,
                identity: info.identity.clone(),
                crtc,
                mode,
                returning_mode: None,
                connector: conn.handle(),
                output,
                mode_size: (mode.size().0 as i32, mode.size().1 as i32),
                origin,
                frame_callback_throttle,
                refresh_interval,
            });
        }

        Ok(pending)
    }

    fn initialize_outputs(
        pending: Vec<PendingOutputInit>,
        drm_output_manager: &mut KmsOutputManager,
        renderer: &mut GlesRenderer,
        display_handle: &smithay::reexports::wayland_server::DisplayHandle,
        event_loop_handle: &LoopHandle<'static, crate::backend::wayland::state::JwmWaylandState>,
    ) -> Result<Vec<KmsOutputState>, KmsInitError> {
        let render_elements: DrmOutputRenderElements<GlesRenderer, SolidColorRenderElement> =
            DrmOutputRenderElements::default();
        let mut outputs: Vec<KmsOutputState> = Vec::new();

        for mut p in pending {
            // initialize_output renders and synchronously commits a black
            // frame, exercising PRIME or the copy before exposing the head.
            let mut initialize = |mode| {
                p.output
                    .change_current_state(Some(WlMode::from(mode)), None, None, None);
                drm_output_manager
                    .lock()
                    .initialize_output::<_, SolidColorRenderElement>(
                        p.crtc,
                        mode,
                        &[p.connector],
                        &p.output,
                        None,
                        renderer,
                        &render_elements,
                    )
            };
            let restored = p.returning_mode.and_then(|mode| match initialize(mode) {
                Ok(output) => Some((output, mode)),
                Err(error) => {
                    log::warn!(
                        "[kms] {} rejected saved mode, retrying preferred: {error}",
                        p.output.name()
                    );
                    None
                }
            });
            let drm_output = if let Some((output, mode)) = restored {
                p.mode = mode;
                p.mode_size = (i32::from(mode.size().0), i32::from(mode.size().1));
                (p.frame_callback_throttle, p.refresh_interval) =
                    refresh_timing_for_mode(WlMode::from(mode));
                output
            } else {
                initialize(p.mode).map_err(|e| KmsInitError::InitializeOutput(format!("{e}")))?
            };

            // Owned by the output state from here on, so a failed
            // construction or the replaced state's teardown withdraws it.
            let wl_output_global = OutputGlobal {
                display: display_handle.clone(),
                id: p
                    .output
                    .create_global::<crate::backend::wayland::state::JwmWaylandState>(
                        display_handle,
                    ),
                event_loop: event_loop_handle.clone(),
                removal_grace: OUTPUT_GLOBAL_REMOVAL_GRACE,
            };

            // VRR is *not* asserted here any more. It used to be written
            // straight onto the CRTC property at init, which never survived:
            // Smithay re-asserts its own cached VRR value in every atomic
            // request it builds, including every page flip, so the enable was
            // undone by the very next frame. It now belongs to the per-frame
            // presentation policy, applied through Smithay's `use_vrr` so the
            // cache and the hardware agree.

            // Probe color-pipeline caps inline (the standalone helper takes
            // &mut self which isn't available here). The same scan also
            // captures the raw property handles the controlled atomic commit
            // programs later, plus the connector signalling handles.
            let mut supports_dpms = false;
            let mut vrr_property = None;
            let mut crtc_active = false;
            let mut vrr_enabled = false;
            let (color_pipeline_caps, color_property_handles) = {
                let mgr = drm_output_manager.lock();
                let dev = mgr.device();
                let mut caps = crate::backend::api::KmsColorPipelineCaps::default();
                let mut color_handles = ScanoutColorPropertyHandles::default();
                if let Ok(props) = dev.get_properties(p.crtc) {
                    let (handles, values) = props.as_props_and_values();
                    for (i, &prop_handle) in handles.iter().enumerate() {
                        if let Ok(info) = dev.get_property(prop_handle) {
                            match info.name().to_str().unwrap_or("") {
                                "ACTIVE" => crtc_active = values[i] != 0,
                                "VRR_ENABLED" => {
                                    vrr_property = Some(prop_handle);
                                    vrr_enabled = values[i] != 0;
                                }
                                "DEGAMMA_LUT" => {
                                    caps.degamma_lut_supported = true;
                                    color_handles.degamma_lut = Some(u32::from(prop_handle));
                                }
                                "GAMMA_LUT" => {
                                    caps.gamma_lut_supported = true;
                                    color_handles.gamma_lut = Some(u32::from(prop_handle));
                                }
                                "CTM" => {
                                    caps.ctm_supported = true;
                                    color_handles.ctm = Some(u32::from(prop_handle));
                                }
                                "DEGAMMA_LUT_SIZE" => caps.degamma_lut_size = values[i] as u32,
                                "GAMMA_LUT_SIZE" => caps.gamma_lut_size = values[i] as u32,
                                _ => {}
                            }
                        }
                    }
                }
                if let Ok(props) = dev.get_properties(p.connector) {
                    let (handles, _values) = props.as_props_and_values();
                    for &prop_handle in handles {
                        if let Ok(info) = dev.get_property(prop_handle) {
                            match info.name().to_str().unwrap_or("") {
                                "DPMS" => supports_dpms = true,
                                "Colorspace" => {
                                    color_handles.colorspace = Some(u32::from(prop_handle));
                                    // The BT2020_RGB enum value is required to
                                    // signal BT.2020 primaries for HDR; capture
                                    // it from the property's enum table.
                                    if let smithay::reexports::drm::control::property::ValueType::Enum(enums) = info.value_type() {
                                        let (_raw, enum_values) = enums.values();
                                        color_handles.colorspace_bt2020_rgb =
                                            enum_values.iter().find_map(|entry| {
                                                (entry.name().to_str() == Ok("BT2020_RGB"))
                                                    .then_some(entry.value())
                                            });
                                    }
                                }
                                "HDR_OUTPUT_METADATA" => {
                                    color_handles.hdr_output_metadata =
                                        Some(u32::from(prop_handle));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                (Some(caps), color_handles)
            };

            // Snapshot the framebuffer side of the scanout chain: the format
            // the swapchain allocates for this output and the formats its
            // primary plane can scan out. HDR signalling stays fail-closed
            // unless this whole chain is 10-bit or deeper.
            let swapchain_fourcc = drm_output.with_compositor(|compositor| compositor.format());
            let primary_plane_formats: Vec<u32> = drm_output.with_compositor(|compositor| {
                // Smithay's PlaneInfo carries a FormatSet (fourcc + modifiers);
                // the chain validation only needs the fourccs.
                compositor
                    .surface()
                    .plane_info()
                    .formats
                    .iter()
                    .map(|format| format.code as u32)
                    .collect()
            });

            let refresh_interval = p.refresh_interval;
            let output_name = p.output.name();
            let vrr_capability = VrrCapability::new(drm_output.with_compositor(|c| {
                classify_vrr_probe(
                    c.vrr_supported(p.connector).ok(),
                    !c.surface().is_legacy(),
                    vrr_property.is_some(),
                )
            }));
            // Device reset disables CRTCs but can leave VRR_ENABLED
            // inherited from the previous session until the first commit.
            let vrr_applied = crtc_active && vrr_enabled;
            crate::backend::wayland_udev::output_management::init_adaptive_sync(
                &p.output,
                vrr_capability.fixed_rate(),
                vrr_applied,
            );
            let output_params =
                crate::backend::wayland_udev::color_management::params_for_output(&p.output);
            let (output_tf, output_ctm) = output_color_target(&output_params);
            outputs.push(KmsOutputState {
                card: p.card,
                cross_device: p.cross_device,
                identity: p.identity,
                crtc: p.crtc,
                connector: p.connector,
                mode_size: p.mode_size,
                origin: p.origin,
                drm_mode_uncertain: false,
                output: p.output,
                _wl_output_global: wl_output_global,
                drm_output,
                frame_pending: false,
                prime_wait: None,
                redraw: kms_pacing::Redraw::default(),
                desktop_damage: DesktopDamage::default(),
                remote_slice: RemoteSlice::default(),
                scanout: None,
                confirmed_scanout: Default::default(),
                // initialize_output synchronously committed the first image.
                storage_confirmed: true,
                scanout_sync: None,
                decision: Default::default(),
                frame_pending_boundary: None,
                presentation_output_generation: next_presentation_identity(),
                presentation_submission: None,
                flips: FlipTracker::default(),
                presentation_uncertain: false,
                color_delivery_observation_uncertain: false,
                color_delivery_retry_required: false,
                color_delivery: OutputColorDeliveryTracker::default(),
                frame_pending_since: None,
                frame_pending_lock_epoch: None,
                send_frame_callbacks: false,
                frame_callback_roots: Vec::new(),
                frame_callback_cutoff: FrameCallbackCutoff::default(),
                frame_callback_throttle: p.frame_callback_throttle,
                frame_callback_visible: HashSet::new(),
                surfaces_on_output: HashSet::new(),
                last_vblank: None,
                last_vblank_received_at: None,
                refresh_interval,
                output_name,
                color_pipeline_caps,
                installed_gamma_lut: None,
                installed_ctm: None,
                color_property_handles,
                swapchain_fourcc,
                primary_plane_formats,
                output_tf,
                output_ctm,
                legacy_gamma_override: false,
                client_gamma: None,
                client_gamma_pending: false,
                installed_hdr_metadata_blob: None,
                desired_color_generation: 0,
                applied_color_generation: 0,
                retired_color_blobs: Vec::new(),
                hdr_connector_commit_rejected: false,
                scanout_color_commit_rejected: false,
                vrr_capability,
                vrr_property,
                vrr: VrrApplyRecord::new(vrr_applied),
                vrr_override: None,
                hdr_requested: false,
                last_software_region_planned: false,
                pq_primary: None,
                last_hardware_pair_active: false,
                recheck_hdr_after_flip: false,
                dpms_off: false,
                supports_dpms,
            });
        }

        Ok(outputs)
    }

    /// The live device owns DRM master, its notifier, and all current framebuffers.
    pub(super) fn active_card(&self, id: u64, path: &Path) -> Option<&DrmDevice> {
        let card = self.cards.by_id.get(&id)?;
        let device = card.manager.device();
        (card.path == path && device.is_active()).then_some(device)
    }

    fn invalidate_output_set(&mut self) {
        for out in &mut self.outputs {
            out.discard_prime_wait();
        }
        self.fbo_presentation = None;
        self.direct_presentation_waiting.clear();
        self.presented_locked_frames.clear();
        self.cancel_routed_screenshots();
        self.prepared_color_delivery = None;
        self.internalized_external_frame = None;
        self.last_color_delivery_policy = None;
        self.needs_render = true;
    }

    pub(super) fn session_suspended(&self) -> bool {
        self.session_suspended
    }

    pub(super) fn suspend_session(
        &mut self,
        color_manager: Option<&crate::backend::wayland_udev::color_management::ColorManagerState>,
    ) {
        self.session_suspended = true;
        self.retry_drm_at = None;
        self.invalidate_output_set();
        // libseat has already acknowledged the seat's revocation. A second
        // DROP_MASTER on the same open file would race the incoming owner.
        for card in self.cards.by_id.values_mut() {
            card.manager.device_mut().pause_after_master_revocation();
        }
        self.owns_scanout_color_state = false;
        for index in 0..self.outputs.len() {
            self.drop_hdr_claim(index, color_manager);
            let out = &mut self.outputs[index];
            out.vrr = VrrApplyRecord::new(false);
            out.redraw.retry = Default::default();
            out.storage_confirmed = false;
            if out.frame_pending {
                out.cancel_pending_frame(false);
            }
            out.scanout = None;
            out.confirmed_scanout.invalidate();
            out.decision = Default::default();
            out.color_delivery.invalidate();
            out.clear_frame_callbacks();
            out.desktop_damage.invalidate();
        }
    }

    /// Reactivate each card's original DRM file. Retaking the same device
    /// through a second DrmDeviceFd would give two owners of the master lock.
    /// Reset even on a retry following a partially failed modeset. Keep
    /// rendering suspended until discovery and the color reset succeed.
    pub(super) fn reactivate_device(&mut self) -> Result<(), KmsInitError> {
        for (&id, card) in &mut self.cards.by_id {
            let device = card.manager.device_mut();
            if let Err(error) = device.activate(false).and_then(|()| device.reset_state()) {
                if id == self.cards.primary {
                    return Err(KmsInitError::DrmInit(error));
                }
                log::warn!("[kms] retiring {} on resume: {error}", card.path.display());
                self.cards.failed.insert(id);
            }
        }
        Ok(())
    }

    pub(super) fn resume_session(&mut self) -> Result<(), KmsInitError> {
        self.cards.reset_outputs(&self.outputs)?;
        self.owns_scanout_color_state = true;
        for out in &mut self.outputs {
            // reset_state disabled the old planes synchronously. The next
            // frame must reprogram the mode, full plane state and color.
            out.drm_output.prepare_color_transition();
            out.reprobe_secondary_storage();
            out.storage_confirmed = false;
            out.presentation_output_generation = next_presentation_identity();
            out.presentation_uncertain = false;
            out.color_delivery_observation_uncertain = false;
            out.color_delivery_retry_required = true;
            out.desired_color_generation = out.applied_color_generation.wrapping_add(1);
            out.client_gamma_pending = out.client_gamma.is_some();
            out.last_hardware_pair_active = false;
            out.last_software_region_planned = false;
            out.recheck_hdr_after_flip = false;
            out.vrr = VrrApplyRecord::new(false);
            out.redraw = Default::default();
            out.flips = Default::default();
            out.confirmed_scanout = Default::default();
            out.last_vblank = None;
            out.last_vblank_received_at = None;
        }
        self.last_presentation_time = None;
        self.session_started_ns = monotonic_ns();
        self.session_suspended = false;
        self.needs_render = true;
        Ok(())
    }

    /// A seat can lose DRM master before calloop dispatches PauseSession.
    /// Give that notification a chance to cancel recovery before trying to
    /// acquire master again. A persistent failure cannot spin the frame loop.
    pub(super) fn retry_drm_access(&mut self) {
        let Some(deadline) = self.retry_drm_at else {
            return;
        };
        if self.session_suspended
            || std::time::Instant::now() < deadline
            || self.seat_session.poll_pause_pending()
        {
            return;
        }
        self.retry_drm_at = None;
        for (&id, card) in &mut self.cards.by_id {
            if let Err(error) = card.manager.lock().activate(false) {
                log::warn!(
                    "{} on {}: {error:?}",
                    renderer_ctx("reactivate DRM backend"),
                    card.path.display()
                );
                if id != self.cards.primary {
                    self.cards.failed.insert(id);
                } else {
                    self.retry_drm_at =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
                }
            }
        }
        self.needs_render = true;
    }

    /// Reconcile connectors on the live DRM master. Opening a second handle
    /// while this manager owns framebuffer ids can fail property discovery,
    /// and dropping a second seat handle can release this one's mastership.
    /// A disconnected last head leaves the device ready for the next plug.
    pub(super) fn refresh_connectors(
        &mut self,
        connector_info: &std::collections::HashMap<u64, &crate::backend::api::OutputInfo>,
        replaced: &HashSet<String>,
        state: &crate::backend::wayland::state::JwmWaylandState,
        event_loop_handle: LoopHandle<'static, crate::backend::wayland::state::JwmWaylandState>,
    ) -> Result<bool, KmsInitError> {
        // The policy scan has just force-probed these connectors on this fd.
        let mut pending = Vec::new();
        for card in self.cards.ordered_ids() {
            pending.extend(Self::scan_output_candidates(
                self.cards.device(card),
                card,
                connector_info,
                &self.outputs,
                card != self.cards.primary,
            )?);
        }
        // DRM object handles are scoped to a device. Even adjacent GPUs
        // routinely assign identical connector and CRTC handles.
        let order: Vec<_> = pending.iter().map(|p| (p.card, p.connector)).collect();
        let keep: HashSet<_> = self
            .outputs
            .iter()
            .filter(|out| {
                !replaced.contains(&out.output_name)
                    && !out.drm_mode_uncertain
                    && pending.iter().any(|p| {
                        p.card == out.card
                            && p.connector == out.connector
                            && p.crtc == out.crtc
                            && output_can_survive_hotplug(&out.output, &p.output)
                    })
            })
            .map(|out| (out.card, out.connector))
            .collect();
        // Also run before the unchanged-topology fast path. Every retained
        // output must be checked, even if an earlier probe changed.
        for out in &mut self.outputs {
            if keep.contains(&(out.card, out.connector)) {
                self.needs_render |= out.reprobe_vrr(self.cards.device(out.card));
            }
        }
        let removed = std::mem::take(&mut self.cards.heads_removed);
        if !removed && keep.len() == self.outputs.len() && keep.len() == pending.len() {
            return Ok(false);
        }

        // The old frame's proof and color plan refer to the old output set.
        // Pending submissions on surviving CRTCs keep their own userdata and
        // must still be retired by the matching DRM event.
        if !removed && self.outputs.iter().all(|out| !out.drm_mode_uncertain) {
            self.layouts.remember(
                self.outputs
                    .iter()
                    .map(kms_layout::Head::from_output)
                    .collect(),
            );
        }
        self.invalidate_output_set();
        self.withdraw_surface_membership(state, |output| {
            !keep.contains(&(output.card, output.connector))
        });
        let retired: Vec<_> = self
            .outputs
            .extract_if(.., |out| !keep.contains(&(out.card, out.connector)))
            .collect();
        for out in &mut self.outputs {
            out.desktop_damage.invalidate();
            out.redraw.deferred = false;
        }
        Self::release_output_colors(&self.cards, &retired, self.owns_scanout_color_state);
        // Release CRTCs before initializing their replacements, outside the
        // manager lock. DrmOutput::drop takes that same lock.
        drop(retired);
        if crate::config::CONFIG
            .load()
            .behavior()
            .wlr_output_mgmt_allow_modeset
        {
            let panels = pending
                .iter()
                .map(|p| {
                    let mm = p.output.physical_properties().size;
                    (&p.identity, (mm.w, mm.h))
                })
                .collect::<Vec<_>>();
            if let Some(modes) = self.layouts.returning_modes(&panels) {
                for (p, mode) in pending.iter_mut().zip(modes) {
                    if keep.contains(&(p.card, p.connector)) {
                        continue;
                    }
                    if let Ok(info) = self.cards.device(p.card).get_connector(p.connector, false) {
                        p.returning_mode =
                            kms_layout::returning_mode(info.modes(), p.mode, mode, |m| {
                                let wl = WlMode::from(m);
                                (wl.size.w, wl.size.h, wl.refresh)
                            });
                    }
                }
            }
        }
        pending.retain(|p| !keep.contains(&(p.card, p.connector)));
        for id in self.cards.ordered_ids() {
            let additions = pending.extract_if(.., |p| p.card == id).collect::<Vec<_>>();
            if additions.is_empty() {
                continue;
            }
            let fresh = Self::initialize_outputs(
                additions,
                &mut self.cards.by_id.get_mut(&id).unwrap().manager,
                &mut self.renderer,
                &state.display_handle,
                &event_loop_handle,
            )
            .and_then(|outputs| {
                // Start the new signal neutral. Preserve surviving color state.
                if !self.session_suspended {
                    self.cards.reset_outputs(&outputs)?;
                }
                Ok(outputs)
            });
            match fresh {
                Ok(outputs) => self.outputs.extend(outputs),
                Err(error) if id != self.cards.primary => {
                    log::warn!(
                        "[kms] cannot drive secondary {}: {error}",
                        self.cards.by_id[&id].path.display()
                    );
                }
                Err(error) => return Err(error),
            }
        }
        self.outputs.sort_by_key(|out| {
            order
                .iter()
                .position(|&key| key == (out.card, out.connector))
        });
        let retained: Vec<_> = self
            .outputs
            .iter()
            .map(|out| keep.contains(&(out.card, out.connector)))
            .collect();
        let mut heads: Vec<_> = self
            .outputs
            .iter()
            .map(kms_layout::Head::from_output)
            .collect();
        if !self.layouts.place(&mut heads, &retained) {
            // No positions have been published yet. Drop the new neutral
            // heads and leave the live scanouts at their old positions.
            self.outputs
                .retain(|out| keep.contains(&(out.card, out.connector)));
            return Err(KmsInitError::InitializeOutput(
                "new layout exceeds the framebuffer limit".into(),
            ));
        }
        for (out, head) in self.outputs.iter_mut().zip(heads) {
            let location = (out.origin != head.origin).then_some(head.origin.into());
            let scale = (out.output.current_scale().fractional_scale() != head.scale)
                .then_some(smithay::output::Scale::Fractional(head.scale));
            let transform =
                (out.output.current_transform() != head.transform).then_some(head.transform);
            if location.is_some() || scale.is_some() || transform.is_some() {
                out.origin = head.origin;
                out.output
                    .change_current_state(None, transform, scale, location);
            }
        }
        Ok(true)
    }

    fn withdraw_surface_membership(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        withdraw: impl Fn(&KmsOutputState) -> bool,
    ) {
        for output in self.outputs.iter_mut().filter(|output| withdraw(output)) {
            leave_output_surfaces(state, &output.output, output.surfaces_on_output.drain());
        }
    }

    pub(super) fn withdraw_disabled_surfaces(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) {
        self.withdraw_surface_membership(state, |output| {
            state.soft_disabled_outputs.contains(&output.output_name)
        });
    }

    pub(super) fn withdraw_all_surfaces(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) {
        self.withdraw_surface_membership(state, |_| true);
    }

    pub(super) fn native_presentation_supported(&self) -> bool {
        self.outputs
            .iter()
            .all(|out| self.cards.by_id[&out.card].monotonic)
            && self
                .outputs
                .iter()
                .any(|out| !out.dpms_off && !out.drm_mode_uncertain)
    }

    pub(super) fn render_if_needed(
        &mut self,
        state: &mut crate::backend::wayland::state::JwmWaylandState,
        cursor_override: Option<StdCursorKind>,
        cursor_motion: bool,
        callback_refresh: bool,
        primary_repaint: Option<PrimaryRepaint>,
        compositor: Option<&super::super::compositor::WaylandCompositor>,
        deferred_fbo: &mut Option<super::fbo_presentation::Prepared>,
        frame_started: std::time::Instant,
        builtin_session_lock_shield: bool,
    ) {
        crate::backend::compositor_common::companion_scene::presentation_route(
            self.outputs
                .iter()
                .filter(|out| {
                    !out.dpms_off
                        && !out.drm_mode_uncertain
                        && !state.soft_disabled_outputs.contains(&out.output_name)
                })
                .map(|out| out.output_name.clone())
                .collect(),
            compositor.is_some() && self.native_presentation_supported(),
        );
        // Output management can change the layout after the input loop.
        // Retire the previous grant before a queued output readback runs.
        crate::backend::wayland_udev::remote_desktop::check(state);
        desktop_cursor::available(
            state,
            !compositor.is_some_and(|c| c.scene_linear_color_path_active()),
        );
        // Ahead of the early return: a capture of a dark or replaced output
        // must be answered even when nothing on screen needs a frame.
        self.fail_unservable_output_captures(&state.soft_disabled_outputs);
        self.poll_routed_screenshots(&state.soft_disabled_outputs);
        // A callback alone needs a new snapshot of the visible surfaces,
        // but must not invalidate the desktop texture on unrelated heads.
        let desktop_changed = self.needs_render;
        let fresh =
            desktop_changed || callback_refresh || cursor_motion || primary_repaint.is_some();
        let ready_deferred = || {
            self.outputs.iter().any(|out| {
                out.redraw.deferred
                    && !out.frame_pending
                    && out.prime_wait.is_none()
                    && Self::output_participates(out, state)
            })
        };
        if self.color_pipeline_delivery_blocked || (!fresh && !ready_deferred()) {
            return;
        }
        if primary_repaint.is_some() {
            // Only raw client elements may be used for this submission.
            // Even a refused import requires a fresh desktop before fallback.
            self.desktop_stale = true;
        } else if self.desktop_stale && compositor.is_some() {
            self.needs_render = true;
            return;
        }
        // A disabled effects compositor still has a concrete, diagnosable
        // encoded-sRGB delivery path even though no color-policy refresh ran.
        // Force replacement of a plan retained from the last composited frame.
        if compositor.is_none() {
            self.ensure_legacy_color_delivery_attempt();
        }

        // The same per-frame plan that fed the color-delivery route also
        // gates the element assembly below: visibility is decided in exactly
        // one place (`external_element_color_plan`), never re-derived here.
        // The plan is then overlaid with the verdict of what the compositor
        // actually internalized into its output texture (pinned to that exact
        // texture by id+generation), so a staged class is never drawn twice
        // and a texture without the staged content is never skipped.
        let mut external_plan = self.external_element_color_plan(state, cursor_override);
        if let Some(compositor) = compositor
            && let Some(frame) = self.internalized_external_frame
        {
            frame.apply_to_plan(
                &mut external_plan,
                compositor.output_texture_id(),
                compositor.output_texture_generation(),
            );
        }

        let separate_cursor = desktop_cursor::enabled(state);
        if separate_cursor {
            let output = self
                .outputs
                .iter()
                .enumerate()
                .find(|(i, _)| {
                    external_plan.output(*i).is_some_and(|o| {
                        o.participating
                            && o.cursor_position.is_some()
                            && o.assembles(ExternalElementClass::Cursor)
                    })
                })
                .map(|(_, o)| &o.output);
            desktop_cursor::begin(state, output);
        }

        // One lock per frame, not one per output: the render body has an
        // explicit no-allocation, no-churn contract.
        let tearing_control_enabled = state.tearing_hints.is_some();
        let (vrr_configured, allow_async_flip, fullscreen_unredirect, direct_scanout_enabled) = {
            let config = crate::config::CONFIG.load();
            let b = config.behavior();
            (
                b.vrr_enabled,
                b.wayland_allow_async_flip,
                b.fullscreen_unredirect,
                b.direct_scanout_enabled,
            )
        };
        // Same rule: the IME anchors are global — they are built from the
        // parent window's geometry, never from the output's — so they are
        // resolved once per frame. Per output they cost a `Vec` and a
        // `WlSurface` clone per popup, on every output, for as long as a
        // candidate window is up.
        let im_popups = state.im_popup_positions();
        let mut any_failed = false;
        let single_presentation_output = self.outputs.len() == 1;
        let direct_presentation_roots = self.direct_presentation_roots(state, compositor.is_none());
        let deferred_route = deferred_fbo.as_ref().and_then(|prepared| {
            self.fbo_presentation_output(
                state,
                prepared.candidate().rect,
                compositor?.screen_size(),
            )
        });
        // Take ownership once. Any skipped output/render error drops callbacks;
        // no cached texture or subsequent client commit can reacquire them.
        let mut fbo_presentation = self.fbo_presentation.take().filter(|proof| {
            let valid = proof.output().is_some_and(|output| {
                compositor.is_some_and(|comp| {
                    self.presentation_output_ready(output)
                        && self.fbo_presentation_output(
                            state,
                            proof.source_rect(),
                            comp.screen_size(),
                        ) == Some(output)
                })
            });
            if !valid {
                log::debug!(target: "jwm::kms::presentation",
                    "compositor_feedback_rejected=unproven_output_domain target={:?} route={:?}",
                    proof.target_rect(), proof.output());
            }
            valid
        });
        for out_idx in 0..self.outputs.len() {
            if primary_repaint.is_some_and(|update| {
                self.outputs[out_idx].presentation_output_generation != update.output_generation
            }) {
                continue;
            }
            // Invalidate before any skip. When the busy head resumes with
            // no new input it must draw the latest scene even if the same
            // texture allocation was reused by a faster head.
            if desktop_changed || primary_repaint.is_some() {
                self.outputs[out_idx].desktop_damage.invalidate();
            }
            // Outputs marked soft-disabled by wlr-output-management
            // `disable_head` Apply stop receiving frames but keep their
            // DrmOutput alive so a later `enable_head` Apply can resume.
            // Use the cached name throughout this per-output/per-frame path:
            // Smithay's `Output::name()` returns a newly allocated `String`.
            // Every output gets a row, including the ones this frame skips.
            // A busy head keeps its last observed VRR setting. An
            // inactive head cannot contribute to the active count.
            let presenting = !state
                .soft_disabled_outputs
                .contains(&self.outputs[out_idx].output_name)
                && !self.outputs[out_idx].dpms_off;
            if !presenting {
                // VRR is left alone while the output is dark. No commit
                // reaches a dark CRTC, so `use_vrr(false)` here changed
                // nothing on the hardware; what it did was allocate a
                // mode-size dumb buffer and, on a DPMS-off CRTC (inactive,
                // while Smithay's request always says ACTIVE=1), fall through
                // to the modeset test and leave pending state behind for the
                // wake-up frame. The policy re-applies when presenting.
                self.outputs[out_idx].redraw.deferred = false;
                self.outputs[out_idx].desktop_damage.invalidate();
                self.outputs[out_idx].scanout = Some((false, "output not presenting"));
                self.outputs[out_idx].confirmed_scanout.invalidate();
                self.outputs[out_idx].decision = kms_flip::Decision {
                    asked: false,
                    blocker: Some(PresentationBlocker::OutputNotPresenting),
                };
                continue;
            }
            // The plan is aligned with the output list. A deferred scene
            // must still resume even if the pointer has since left it.
            let Some(external_output) = external_plan.output(out_idx) else {
                continue;
            };
            let cursor_visible = external_output.shows(ExternalElementClass::Cursor);
            let callback_refresh = callback_refresh
                && self
                    .callback_targets(state, frame_started)
                    .any(|(target, delay)| target == out_idx && delay.is_zero());
            let head = &mut self.outputs[out_idx];
            let changed = desktop_changed
                || callback_refresh
                || primary_repaint.is_some()
                || (cursor_motion && head.desktop_damage.cursor_damage(cursor_visible));
            if !head
                .redraw
                .take(changed, head.frame_pending || head.prime_wait.is_some())
            {
                // Nothing about this output changed; repeat last frame's
                // verdict rather than dropping it out of the report.
                continue;
            }
            if callback_refresh {
                log::trace!(target: "jwm::kms::presentation",
                    "output={} idle_callback_period_ns={}",
                    head.output_name, head.refresh_interval.as_nanos());
            }
            if self.outputs[out_idx].presentation_uncertain {
                // Recovery must not consume or display any fresh client
                // commit on this output while a canceled flip can race it.
                // Other outputs can keep making progress.
                any_failed = true;
                continue;
            }
            let color_delivery_retry_required = self.outputs[out_idx].color_delivery_retry_required;
            let manual_surface_path = compositor.is_none();
            let scale: Scale<f64> = self.outputs[out_idx]
                .output
                .current_scale()
                .fractional_scale()
                .into();
            let (out_w, out_h) = self.outputs[out_idx].desktop_size();
            let (ox, oy) = self.outputs[out_idx].origin;
            let output_rect_global = Rectangle::<i32, smithay::utils::Logical>::new(
                (ox, oy).into(),
                (out_w, out_h).into(),
            );
            // `origin` comes from the physical-pixel OutputInfo layout and
            // the desktop extent has its axes swapped for quarter turns.
            // These coordinates slice the compositor's global output FBO,
            // matching the Dock-facing CompositorRect contract. Do not apply
            // wl_output scale here: that scale belongs to client logical space.
            let output_rect_global_physical =
                CompositorRect::new(ox as f32, oy as f32, out_w as f32, out_h as f32);

            // DrmOutput::render_frame expects elements in front-to-back order.
            // So: cursor/top-most surfaces first, solid background last.
            let mut elements: Vec<KmsRenderElement> = Vec::new();
            // Position of the full-screen compositor-texture element, so the
            // capture path below can temporarily point it at the compositor's
            // explicitly encoded capture view.
            let mut compositor_element_index: Option<usize> = None;

            // Cursor will be pushed FIRST (front-most), when the frame's
            // external element plan places it on this output. The plan
            // resolves the pointer coordinate once for check and draw alike;
            // an unrepresentable coordinate contributes a blocker but no
            // placement, so nothing is drawn for it.
            if external_output.assembles(ExternalElementClass::Cursor)
                && let FrameCursor::Named(cursor_kind) = external_plan.cursor
                && let Some((cursor_x, cursor_y)) = external_output.cursor_position
            {
                // Approximate a cursor scale factor from the output scale.
                let cursor_scale = scale.x.max(1.0).ceil() as u32;
                let cursor_bitmap = self.cursor_bitmaps.bitmap(cursor_kind, cursor_scale);

                if let Some(bitmap) = cursor_bitmap.as_ref() {
                    let loc: Point<i32, Physical> =
                        ((cursor_x - ox) - bitmap.xhot, (cursor_y - oy) - bitmap.yhot).into();
                    if let Ok(elem) = MemoryRenderBufferRenderElement::from_buffer(
                        &mut self.renderer,
                        loc.to_f64(),
                        &bitmap.buffer,
                        None,
                        None,
                        None,
                        Kind::Cursor,
                    ) {
                        // The bitmap and its hotspot were already rasterized in
                        // physical pixels by cursor_bitmap at this output scale.
                        elements.push(KmsRenderElement::PhysicalMemory(PhysicalRenderElement(
                            elem,
                        )));
                    }
                } else {
                    // Fallback: simple software pointer so we still have a visible cursor.
                    let base_x = cursor_x - ox;
                    let base_y = cursor_y - oy;

                    for (idx, (rx, ry, rw, rh)) in CURSOR_RECTS.iter().copied().enumerate() {
                        let geo: Rectangle<i32, Physical> =
                            Rectangle::new((base_x + rx, base_y + ry).into(), (rw, rh).into());
                        let body = SolidColorRenderElement::new(
                            self.cursor_fallback_body_ids[idx].clone(),
                            geo,
                            0usize,
                            smithay::backend::renderer::Color32F::new(0.98, 0.98, 0.98, 1.0),
                            Kind::Cursor,
                        );
                        elements.push(KmsRenderElement::Solid(body));
                    }
                    for (idx, (rx, ry, rw, rh)) in CURSOR_RECTS.iter().copied().enumerate() {
                        let geo: Rectangle<i32, Physical> = Rectangle::new(
                            (base_x + rx + 1, base_y + ry + 1).into(),
                            (rw, rh).into(),
                        );
                        let shadow = SolidColorRenderElement::new(
                            self.cursor_fallback_shadow_ids[idx].clone(),
                            geo,
                            0usize,
                            smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 0.55),
                            Kind::Cursor,
                        );
                        elements.push(KmsRenderElement::Solid(shadow));
                    }
                }
            }

            // Provenance is the exact prefix assembled above, including every
            // fallback body and shadow rectangle. Do not derive it from Kind.
            let cursor_prefix_len = elements.len();

            let out = &mut self.outputs[out_idx];

            #[allow(
                clippy::mutable_key_type,
                reason = "Wayland Weak hashes by stable protocol-object identity; a set is required for frame visibility and output enter/leave differences"
            )]
            let mut visible_surfaces: HashSet<wayland_server::Weak<WlSurface>> = HashSet::new();
            let mut frame_roots: Vec<WlSurface> = Vec::new();
            let mut ime_regions = Vec::new();

            // Client cursor trees participate in visibility and callbacks
            // exactly like other surfaces. Keep them outside the trusted
            // software-cursor prefix used for presentation feedback proofs.
            if external_output.shows(ExternalElementClass::Cursor)
                && let FrameCursor::Surface(client) = &external_plan.cursor
                && let Some((x, y)) = external_output.cursor_position
            {
                client.enter(&out.output, &mut frame_roots, &mut visible_surfaces);
                if external_output.assembles(ExternalElementClass::Cursor) {
                    let pos = (x.saturating_sub(ox), y.saturating_sub(oy));
                    elements.extend(
                        client
                            .elements(&mut self.renderer, pos, scale)
                            .into_iter()
                            .map(KmsRenderElement::Surface),
                    );
                }
            }

            // The desktop share includes client-provided cursors as well as
            // named ones. Keep this separate from the trusted prefix used
            // for presentation. No drag icons, popups or windows enter it.
            let separate_prefix = if separate_cursor {
                if let Some((x, y)) = external_output.cursor_position
                    && external_output.assembles(ExternalElementClass::Cursor)
                {
                    desktop_cursor::observe(
                        state,
                        &out.output,
                        &mut self.renderer,
                        (x.saturating_sub(ox), y.saturating_sub(oy)),
                        &elements,
                    );
                }
                elements.len()
            } else {
                0
            };

            if state.session_locked {
                if external_output.assembles(ExternalElementClass::SessionLock)
                    && let Some(lock_surface) = state.lock_surfaces.get(&out.output_name)
                {
                    let surface = lock_surface.wl_surface().clone();
                    frame_roots.push(surface.clone());

                    with_surface_tree_downward(
                        &surface,
                        (),
                        |_, _, _| TraversalAction::DoChildren(()),
                        |child_surface, child_states, _| {
                            let data = child_states.data_map.get::<RendererSurfaceStateUserData>();
                            let Some(data) = data else {
                                return;
                            };
                            if data.lock_safe().view().is_some() {
                                out.output.enter(child_surface);
                                visible_surfaces.insert(child_surface.downgrade());
                            }
                        },
                        |_, _, _| true,
                    );

                    let tree = SurfaceTree::from_surface(&surface);
                    let lock_elements: Vec<KmsRenderElement> =
                        AsRenderElements::<GlesRenderer>::render_elements(
                            &tree,
                            &mut self.renderer,
                            Point::<i32, Physical>::from((0, 0)),
                            scale,
                            1.0,
                        );
                    elements.extend(lock_elements);
                }

                // Opaque shield behind the lock surface and above regular clients.
                elements.push(KmsRenderElement::Solid(SolidColorRenderElement::new(
                    Id::new(),
                    Rectangle::<i32, Physical>::from_size((out_w, out_h).into()),
                    0usize,
                    smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 1.0),
                    Kind::Unspecified,
                )));
            }

            // The built-in lock is compositor UI, not an ext-session-lock
            // client. If GPU reconstruction failed (or effects were disabled),
            // keep its session opaque until a frame paints the replayed UI. This does
            // not satisfy or alter the native protocol's confirmation epoch.
            if builtin_session_lock_shield {
                elements.push(KmsRenderElement::Solid(SolidColorRenderElement::new(
                    Id::new(),
                    Rectangle::<i32, Physical>::from_size((out_w, out_h).into()),
                    0usize,
                    smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 1.0),
                    Kind::Unspecified,
                )));
            }

            // DnD drag icon: rendered just below the cursor, in front of all windows.
            // Placed before the compositor/element branch split so it overlays both
            // render paths identically. The plan's resolved pointer position places
            // it; without one the class reports a blocker but draws nothing.
            // An internalized icon is drawn by the compositor instead, but its
            // tree still needs the output-enter and frame-callback bookkeeping.
            if external_output.shows(ExternalElementClass::DragIcon)
                && let Some(icon) = state.dnd_icon.as_ref()
            {
                let surface = icon.surface.clone();
                frame_roots.push(surface.clone());
                with_surface_tree_downward(
                    &surface,
                    (),
                    |_, _, _| TraversalAction::DoChildren(()),
                    |child_surface, child_states, _| {
                        let data = child_states.data_map.get::<RendererSurfaceStateUserData>();
                        let Some(data) = data else {
                            return;
                        };
                        if data.lock_safe().view().is_some() {
                            out.output.enter(child_surface);
                            visible_surfaces.insert(child_surface.downgrade());
                        }
                    },
                    |_, _, _| true,
                );
                if external_output.assembles(ExternalElementClass::DragIcon)
                    && let Some((cursor_x, cursor_y)) = external_plan.cursor_position
                {
                    let loc: Point<i32, Physical> = (
                        (cursor_x - ox) + icon.offset.x,
                        (cursor_y - oy) + icon.offset.y,
                    )
                        .into();
                    let tree = SurfaceTree::from_surface(&surface);
                    let icon_elements: Vec<KmsRenderElement> =
                        AsRenderElements::<GlesRenderer>::render_elements(
                            &tree,
                            &mut self.renderer,
                            loc,
                            scale,
                            1.0,
                        );
                    elements.extend(icon_elements);
                }
            }

            // Layer surfaces above normal windows, gated per class by the same
            // plan that reported them to the color-delivery route.
            {
                let map = layer_map_for_output(&out.output);
                for (layer, class) in [
                    (WlrLayer::Overlay, ExternalElementClass::LayerOverlay),
                    (WlrLayer::Top, ExternalElementClass::LayerTop),
                ] {
                    if !external_output.shows(class) {
                        continue;
                    }
                    for ls in map.layers_on(layer) {
                        let Some(geo) = map.layer_geometry(ls) else {
                            continue;
                        };
                        if !rect_overlaps_output(
                            (ox + geo.loc.x, oy + geo.loc.y),
                            (geo.size.w, geo.size.h),
                            (ox, oy),
                            (out_w, out_h),
                        ) {
                            continue;
                        }

                        let surface = ls.wl_surface().clone();
                        frame_roots.push(surface.clone());

                        with_surface_tree_downward(
                            &surface,
                            (),
                            |_, _, _| TraversalAction::DoChildren(()),
                            |child_surface, child_states, _| {
                                let data =
                                    child_states.data_map.get::<RendererSurfaceStateUserData>();
                                let Some(data) = data else {
                                    return;
                                };
                                if data.lock_safe().view().is_some() {
                                    out.output.enter(child_surface);
                                    visible_surfaces.insert(child_surface.downgrade());
                                }
                            },
                            |_, _, _| true,
                        );

                        // Internalized layers are inside the compositor
                        // texture already; only the external assembly pushes
                        // elements.
                        if external_output.assembles(class) {
                            let location: Point<i32, Physical> = (geo.loc.x, geo.loc.y).into();
                            let tree = SurfaceTree::from_surface(&surface);
                            let layer_elements: Vec<KmsRenderElement> =
                                AsRenderElements::<GlesRenderer>::render_elements(
                                    &tree,
                                    &mut self.renderer,
                                    location,
                                    scale,
                                    1.0,
                                );
                            elements.extend(layer_elements);
                        }
                    }
                }
            }

            // Direct scanout detection: if there's a single fullscreen window and no
            // top/overlay layer surfaces, bypass the compositor FBO and let DRM attempt
            // direct scanout via the primary plane (zero-copy, no GPU composition).
            // Respect both direct-scanout controls. `fullscreen_unredirect`
            // keeps parity with the X11 fullscreen bypass, while
            // `direct_scanout_enabled` is the explicit KMS fast-path gate.
            let covering_window = covering_window_in(&state.window_stack, |win| {
                state.mapped_windows.contains(&win)
                    && state
                        .window_is_fullscreen
                        .get(&win)
                        .copied()
                        .unwrap_or(false)
                    && state.window_geometry.get(&win).is_some_and(|geo| {
                        output_coverage(*geo, (ox, oy), (out_w, out_h)) == OutputCoverage::Covers
                    })
            });
            let system_ui_active = compositor.as_ref().is_some_and(|c| c.has_system_ui());
            let lock_covers_output = state.session_locked
                || builtin_session_lock_shield
                || compositor.is_some_and(|c| c.has_session_lock_ui())
                || state.output_has_monitor_shade(output_rect_global);
            let recording_requires_composition = compositor
                .as_ref()
                .is_some_and(|c| c.recording_requires_composition());
            let pq_transform = covering_window
                .filter(|&win| {
                    out.pq_primary == Some(win)
                        && compositor.is_some()
                        && out.vrr_ready_for_primary(vrr_configured)
                })
                .and_then(|win| out.matching_pq_source(state, win))
                .map(|(params, _)| {
                    crate::backend::wayland_udev::color_pipeline::ColorTransform::build_to_linear_srgb(
                        &params,
                    )
                });
            let compositor_effect_reason = compositor.as_ref().and_then(|c| {
                let candidate = Some(covering_window?.raw());
                if pq_transform.is_some() {
                    c.output_scanout_with_profile(
                        output_rect_global_physical,
                        candidate,
                        pq_transform,
                    )
                } else {
                    c.output_scanout_block_reason(output_rect_global_physical, candidate)
                }
            });
            let (direct_scanout_policy_eligible, direct_scanout_policy_reason) =
                if lock_covers_output || out.drm_mode_uncertain {
                    (false, "session lock or uncertain display mode")
                } else if recording_requires_composition {
                    (
                        false,
                        "recording or recording-region overlay requires composition",
                    )
                } else if system_ui_active {
                    (false, "JWM system UI requires composition")
                } else if out.cross_device
                    && (self.capture_readback_pending()
                        || (pq_transform.is_none()
                            && compositor.is_some_and(|c| c.scene_linear_color_path_active())))
                {
                    (
                        false,
                        "secondary color processing or capture requires composition",
                    )
                } else if !direct_scanout_enabled {
                    (false, "direct_scanout_enabled disabled")
                } else if !fullscreen_unredirect {
                    (false, "fullscreen_unredirect disabled")
                } else if covering_window.is_none() {
                    (false, "no mapped fullscreen window covers output")
                } else if let Some(reason) = compositor_effect_reason {
                    (false, reason)
                } else if !elements.is_empty() {
                    (
                        false,
                        "cursor or overlay/layer surface requires composition",
                    )
                } else if covering_window.is_some_and(|candidate| {
                    scanout_stack_obstructed(
                        &state.window_stack,
                        candidate,
                        compositor.is_some(),
                        |win| {
                            state.mapped_windows.contains(&win).then(|| {
                                state
                                    .window_geometry
                                    .get(&win)
                                    .map_or(OutputCoverage::Unknown, |geo| {
                                        output_coverage(*geo, (ox, oy), (out_w, out_h))
                                    })
                            })
                        },
                    )
                }) {
                    (
                        false,
                        "another mapped window may cover the fullscreen surface",
                    )
                } else if !state.popups.is_empty() || !im_popups.is_empty() {
                    (false, "popup requires composition")
                } else if let Some(reason) = covering_window.and_then(|win| {
                    committed_primary_blocker(
                        state,
                        win,
                        &self.outputs[out_idx],
                        self.scanout_node,
                        pq_transform.is_some(),
                    )
                }) {
                    (false, reason)
                } else {
                    (true, "eligible")
                };
            let direct_scanout_eligible = direct_scanout_allowed_for_color_retry(
                direct_scanout_policy_eligible,
                color_delivery_retry_required,
            );
            let direct_scanout_reason =
                if direct_scanout_policy_eligible && !direct_scanout_eligible {
                    "color-delivery observation retry requires one composited frame"
                } else {
                    direct_scanout_policy_reason
                };
            if deferred_route.is_some_and(|route| {
                route.generation == self.outputs[out_idx].presentation_output_generation
            }) {
                log::debug!(target: "jwm::kms::presentation",
                    "output={} fbo_feedback_direct_eligible={} reason={direct_scanout_reason:?}",
                    self.outputs[out_idx].output_name, direct_scanout_eligible);
            }
            self.outputs[out_idx].scanout = Some((direct_scanout_eligible, direct_scanout_reason));
            if primary_repaint.is_some_and(|update| {
                !direct_scanout_eligible || covering_window != Some(update.window)
            }) {
                // Policy changed during update. Leave callbacks with the
                // current surface and retry via a new compositor frame.
                any_failed = true;
                break;
            }

            // A committed hint belongs to the actual surface, not a window
            // number shared by its toplevel, subsurfaces and popups.
            let covering_surface = covering_window.and_then(|win| state.surface_for_window(win));
            let hinted_surface = state.tearing_hints.as_ref().and_then(|hints| {
                use crate::backend::wayland_udev::tearing_control::{TearingHint, committed_hint};
                let surface = covering_surface.as_ref()?;
                (committed_hint(hints, &surface.id()) == TearingHint::Async)
                    .then(|| Id::from_wayland_resource(surface))
            });
            self.outputs[out_idx]
                .flips
                .observe_hint(hinted_surface.as_ref());
            let client_asked_to_tear = hinted_surface.is_some();
            let out = &self.outputs[out_idx];
            let vrr_supported_without_modeset = out.vrr_capability.supported();
            let (commit_pending, atomic) = out
                .drm_output
                .with_compositor(|c| (c.surface().commit_pending(), !c.surface().is_legacy()));
            let evidence = PresentationEvidence {
                vrr_configured,
                vrr_supported_without_modeset,
                tearing_control_enabled,
                client_asked_to_tear,
                driver_supports_async_flip: self.driver_supports_async_flip,
                fullscreen_client_covers_output: covering_window.is_some(),
                lock_covers_output,
                composited_frame_required: !direct_scanout_policy_eligible,
                color_delivery_retry_required,
                commit_pending,
                output_presenting: true,
                submission_supports_async_flip: async_submission_available(
                    atomic,
                    out.cross_device,
                ),
                allow_async_flip,
                vrr_override: out.vrr_override,
            };
            let mut plan = presentation_plan(&evidence);
            if self.apply_vrr(out_idx, plan.vrr) {
                // An attempt can leave the surface with pending state (the
                // modeset fallback whose restore failed), and the evidence
                // above was read before it. The row must name the submission
                // branch this frame actually takes.
                let commit_pending = self.outputs[out_idx]
                    .drm_output
                    .with_compositor(|compositor| compositor.surface().commit_pending());
                if commit_pending != evidence.commit_pending {
                    plan = presentation_plan(&PresentationEvidence {
                        commit_pending,
                        ..evidence
                    });
                }
            }
            let out = &mut self.outputs[out_idx];
            // Empty frames, render errors and failed submissions never
            // advertise speculative success. Update only after queueing.
            out.decision = kms_flip::Decision {
                asked: client_asked_to_tear,
                blocker: Some(
                    plan.blocker
                        .unwrap_or(PresentationBlocker::FrameNotSubmitted),
                ),
            };

            let use_compositor = compositor.is_some() && !direct_scanout_eligible;
            let x11_feedback = state.x11_feedback.as_ref().filter(|_| {
                !state.session_locked
                    && !builtin_session_lock_shield
                    && !out.drm_mode_uncertain
                    && !state.output_has_monitor_shade(output_rect_global)
            });
            let direct_x11_snapshot = x11_feedback
                .filter(|_| !use_compositor)
                .and_then(XWaylandFeedback::sample);

            if use_compositor {
                let comp = compositor.unwrap();
                // Use the desktop FBO's actual draw positions, including
                // layout animation and popup placement, for this output's
                // surface membership and frame callbacks.
                let mut collect_composited_root = |surface: &WlSurface, window_id| {
                    if !comp
                        .composited_window_overlaps_output(window_id, output_rect_global_physical)
                    {
                        return false;
                    }
                    frame_roots.push(surface.clone());
                    with_surface_tree_downward(
                        surface,
                        (),
                        |_, _, _| TraversalAction::DoChildren(()),
                        |child_surface, child_states, _| {
                            let data = child_states.data_map.get::<RendererSurfaceStateUserData>();
                            let Some(data) = data else {
                                return;
                            };
                            if data.lock_safe().view().is_some() {
                                out.output.enter(child_surface);
                                visible_surfaces.insert(child_surface.downgrade());
                            }
                        },
                        |_, _, _| true,
                    );
                    true
                };
                for win in state.window_stack.iter().rev() {
                    if state.mapped_windows.contains(win)
                        && let Some(surface) = state.surface_for_window(*win)
                    {
                        collect_composited_root(&surface, win.raw());
                    }
                }
                for popup in state.popups.values() {
                    let surface = popup.wl_surface();
                    let window_id =
                        crate::backend::wayland_udev::compositor::XDG_POPUP_WINDOW_ID_PREFIX
                            | crate::backend::wayland_udev::compositor::popup_surface_id(surface);
                    collect_composited_root(surface, window_id);
                }
                for anchor in &im_popups {
                    let surface = &anchor.surface;
                    let window_id =
                        crate::backend::wayland_udev::compositor::IME_POPUP_WINDOW_ID_PREFIX
                            | crate::backend::wayland_udev::compositor::popup_surface_id(surface);
                    if collect_composited_root(surface, window_id) {
                        ime_regions.push(anchor.region(output_rect_global));
                    }
                }
                // Wrap the compositor's output FBO texture as a full-screen render element.
                let (sw, sh) = comp.screen_size();
                let output_tex = Self::wrap_compositor_texture(
                    &self.renderer,
                    &mut self.compositor_texture_cache,
                    &mut self.compositor_texture_keepalive,
                    comp.output_texture_id(),
                    sw,
                    sh,
                    comp.output_texture_internal_format(),
                    comp.output_texture_generation(),
                );
                // Position is output-relative: subtract the output's global origin so each
                // output sees the correct slice of the single full-screen FBO.
                compositor_element_index = Some(elements.len());
                let (desktop_id, reused) = out.desktop_damage.for_frame(
                    comp.output_texture_id(),
                    comp.output_texture_generation(),
                    !desktop_changed,
                    cursor_visible,
                );
                if reused && (!callback_refresh || cursor_motion) {
                    out.redraw.cursor_reuses = out.redraw.cursor_reuses.saturating_add(1);
                }
                elements.push(Self::compositor_frame_element(
                    &self.renderer,
                    output_tex,
                    (ox, oy),
                    desktop_id,
                ));
            } else {
                // smithay's try_assign_overlay_plane only considers Kind::ScanoutCandidate
                // elements; the kernel atomic test still has final say.
                let overlay_candidate_window = covering_window.filter(|_| direct_scanout_eligible);
                for win in state.window_stack.iter().rev() {
                    if !state.mapped_windows.contains(win) {
                        continue;
                    }
                    let Some(geo) = state.window_geometry.get(win) else {
                        continue;
                    };
                    let Some(surface) = state.surface_for_window(*win) else {
                        continue;
                    };

                    // Many toolkits set an xdg_surface window-geometry with a non-zero loc (e.g. to
                    // exclude client-side shadows). `state.window_geometry` tracks the window-geometry
                    // origin in global coords, but the wl_surface buffer origin must be shifted by
                    // -committed_geometry.loc to visually align.
                    let offset = state.surface_window_geometry_loc(&surface);

                    // Render any popups belonging to this toplevel above it (but below cursor).
                    // Popups are separate wl_surfaces, not subsurfaces, so they won't appear in the
                    // parent's SurfaceTree.
                    for (popup_surface, popup_rect) in state.popup_rects_for_toplevel(*win) {
                        if !popup_rect.overlaps(output_rect_global) {
                            continue;
                        }

                        frame_roots.push(popup_surface.clone());

                        with_surface_tree_downward(
                            &popup_surface,
                            (),
                            |_, _, _| TraversalAction::DoChildren(()),
                            |child_surface, child_states, _| {
                                let data =
                                    child_states.data_map.get::<RendererSurfaceStateUserData>();
                                let Some(data) = data else {
                                    return;
                                };
                                if data.lock_safe().view().is_some() {
                                    out.output.enter(child_surface);
                                    visible_surfaces.insert(child_surface.downgrade());
                                }
                            },
                            |_, _, _| true,
                        );

                        let origin = state.popup_buffer_origin(&popup_surface, popup_rect);
                        let location: Point<i32, Physical> = (origin.x - ox, origin.y - oy).into();
                        let tree = SurfaceTree::from_surface(&popup_surface);
                        let popup_elements: Vec<KmsRenderElement> =
                            AsRenderElements::<GlesRenderer>::render_elements(
                                &tree,
                                &mut self.renderer,
                                location,
                                scale,
                                1.0,
                            );
                        elements.extend(popup_elements);
                    }

                    let win_rect = Rectangle::<i32, smithay::utils::Logical>::new(
                        (geo.x, geo.y).into(),
                        (geo.w as i32, geo.h as i32).into(),
                    );
                    if !win_rect.overlaps(output_rect_global) {
                        continue;
                    }

                    // Front-to-back order puts IME candidates below xdg menus
                    // and above their text field, as on the desktop FBO path.
                    for anchor in im_popups.iter().filter(|anchor| {
                        anchor.parent_window == *win && anchor.rect.overlaps(output_rect_global)
                    }) {
                        let im_surface = anchor.surface.clone();
                        frame_roots.push(im_surface.clone());
                        with_surface_tree_downward(
                            &im_surface,
                            (),
                            |_, _, _| TraversalAction::DoChildren(()),
                            |child_surface, child_states, _| {
                                let data =
                                    child_states.data_map.get::<RendererSurfaceStateUserData>();
                                let Some(data) = data else {
                                    return;
                                };
                                if data.lock_safe().view().is_some() {
                                    out.output.enter(child_surface);
                                    visible_surfaces.insert(child_surface.downgrade());
                                }
                            },
                            |_, _, _| true,
                        );
                        let location: Point<i32, Physical> =
                            (anchor.origin.x - ox, anchor.origin.y - oy).into();
                        let tree = SurfaceTree::from_surface(&im_surface);
                        let im_elements: Vec<KmsRenderElement> =
                            AsRenderElements::<GlesRenderer>::render_elements(
                                &tree,
                                &mut self.renderer,
                                location,
                                scale,
                                1.0,
                            );
                        if !im_elements.is_empty() {
                            ime_regions.push(anchor.region(output_rect_global));
                            elements.extend(im_elements);
                        }
                    }

                    frame_roots.push(surface.clone());

                    with_surface_tree_downward(
                        &surface,
                        (),
                        |_, _, _| TraversalAction::DoChildren(()),
                        |child_surface, child_states, _| {
                            let data = child_states.data_map.get::<RendererSurfaceStateUserData>();
                            let Some(data) = data else {
                                return;
                            };
                            if data.lock_safe().view().is_some() {
                                out.output.enter(child_surface);
                                visible_surfaces.insert(child_surface.downgrade());
                            }
                        },
                        |_, _, _| true,
                    );

                    let location: Point<i32, Physical> =
                        (geo.x - ox - offset.x, geo.y - oy - offset.y).into();
                    let window_kind = if Some(*win) == overlay_candidate_window {
                        Kind::ScanoutCandidate
                    } else {
                        Kind::Unspecified
                    };
                    // Native toplevels receive physical WM dimensions in
                    // xdg_toplevel.configure. The committed surface view
                    // already removes the client's buffer scale. Keep its
                    // destination and tree offsets in the WM pixel domain;
                    // applying the output scale again clips large viewers.
                    let physical_window = scale.x != 1.0
                        && out.output.current_transform() == Transform::Normal
                        && state.toplevels.contains_key(win);
                    let window_scale = if physical_window {
                        Scale::from(1.0)
                    } else {
                        scale
                    };
                    let shape = state.bounding_shape(*win);
                    elements.extend(KmsRenderElement::window_tree(
                        &mut self.renderer,
                        &surface,
                        shape,
                        location,
                        window_scale,
                        window_kind,
                        physical_window,
                    ));

                    // A solid rectangle behind a shaped client would fill its holes.
                    if geo.border > 0 && shape.is_none() {
                        let bw = geo.border as i32;
                        let [cr, cg, cb, ca] = state
                            .window_border_color
                            .get(win)
                            .copied()
                            .unwrap_or([0.3, 0.3, 0.35, 1.0]);
                        let border_color =
                            smithay::backend::renderer::Color32F::new(cr, cg, cb, ca);
                        let full_geo: Rectangle<i32, Physical> = Rectangle::new(
                            (geo.x - ox - bw, geo.y - oy - bw).into(),
                            (geo.w as i32 + 2 * bw, geo.h as i32 + 2 * bw).into(),
                        );
                        elements.push(KmsRenderElement::Solid(SolidColorRenderElement::new(
                            Id::new(),
                            full_geo,
                            0usize,
                            border_color,
                            Kind::Unspecified,
                        )));
                    }
                }

                // Layer surfaces below normal windows.
                {
                    let map = layer_map_for_output(&out.output);
                    for layer in [WlrLayer::Bottom, WlrLayer::Background] {
                        for ls in map.layers_on(layer) {
                            let Some(geo) = map.layer_geometry(ls) else {
                                continue;
                            };
                            let rect_global = Rectangle::<i32, smithay::utils::Logical>::new(
                                (ox + geo.loc.x, oy + geo.loc.y).into(),
                                geo.size,
                            );
                            if !rect_global.overlaps(output_rect_global) {
                                continue;
                            }

                            let surface = ls.wl_surface().clone();
                            frame_roots.push(surface.clone());

                            with_surface_tree_downward(
                                &surface,
                                (),
                                |_, _, _| TraversalAction::DoChildren(()),
                                |child_surface, child_states, _| {
                                    let data =
                                        child_states.data_map.get::<RendererSurfaceStateUserData>();
                                    let Some(data) = data else {
                                        return;
                                    };
                                    if data.lock_safe().view().is_some() {
                                        out.output.enter(child_surface);
                                        visible_surfaces.insert(child_surface.downgrade());
                                    }
                                },
                                |_, _, _| true,
                            );

                            let location: Point<i32, Physical> = (geo.loc.x, geo.loc.y).into();
                            let tree = SurfaceTree::from_surface(&surface);
                            let layer_elements: Vec<KmsRenderElement> =
                                AsRenderElements::<GlesRenderer>::render_elements(
                                    &tree,
                                    &mut self.renderer,
                                    location,
                                    scale,
                                    1.0,
                                );
                            elements.extend(layer_elements);
                        }
                    }
                }

                // Solid background LAST (back-most). When the effects
                // compositor is disabled there is no compositor-owned
                // wallpaper, so keep the desktop predictably pure black.
                let bg_geo = Rectangle::<i32, Physical>::from_size((out_w, out_h).into());
                let bg = SolidColorRenderElement::new(
                    self.background_id.clone(),
                    bg_geo,
                    0usize,
                    smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 1.0),
                    Kind::Unspecified,
                );
                elements.push(KmsRenderElement::Solid(bg));
            }

            // Notify the wp-color-management state of surface→output changes
            // before the leave events go out, so a client receiving leave on
            // wl_surface can correlate it with a preferred_changed firing on
            // the corresponding feedback object. Done as a diff against the
            // previous set so we hit each transition exactly once.
            if let Some(cm) = state.color_manager.as_ref() {
                for entering in visible_surfaces.difference(&out.surfaces_on_output) {
                    if let Ok(surf) = entering.upgrade() {
                        cm.on_surface_enters_output(&surf.id(), &out.output);
                    }
                }
                for leaving in out.surfaces_on_output.difference(&visible_surfaces) {
                    if let Ok(surf) = leaving.upgrade() {
                        cm.on_surface_leaves_output(&surf.id(), &out.output);
                    }
                }
            }
            for gone in out.surfaces_on_output.difference(&visible_surfaces) {
                if let Ok(surf) = gone.upgrade() {
                    out.output.leave(&surf);
                }
            }
            out.surfaces_on_output.clone_from(&visible_surfaces);
            // Drop the `out` borrow so we can access other `self` fields below.
            let _ = out;

            // ── Capture view selection ─────────────────────────────────────
            // Capture consumers re-render this element list offscreen. On
            // deferred color-delivery routes the scanout compositor texture is
            // output-referred (linear for CRTC delivery, per-output encoded
            // for region delivery), which is not capture semantics, so the
            // compositor element temporarily points at the explicitly encoded
            // capture view (compositor render.rs section 18c). The scanout
            // list is restored before render_frame below: capture never
            // changes the physical route.
            // The capture view only matters when this output's element list
            // actually carries the compositor texture; a direct-scanout list
            // of client surface elements is route-independent already.
            let capture_view =
                if self.capture_readback_pending() && compositor_element_index.is_some() {
                    compositor.map(|comp| comp.capture_view())
                } else {
                    None
                };
            let capture_unavailable = matches!(
                capture_view,
                Some(super::super::compositor::CompositorCaptureView::Unavailable)
            );
            let mut swapped_compositor_element = None;
            if let (
                Some(comp),
                Some(element_index),
                Some(super::super::compositor::CompositorCaptureView::Dedicated {
                    texture,
                    internal_format,
                    generation,
                }),
            ) = (compositor, compositor_element_index, capture_view)
            {
                // The capture view spans the same global framebuffer as the
                // scanout texture, so the wrapper size is the compositor's
                // screen size, not this output's mode size.
                let (sw, sh) = comp.screen_size();
                let capture_tex = Self::wrap_compositor_texture(
                    &self.renderer,
                    &mut self.capture_texture_cache,
                    &mut self.compositor_texture_keepalive,
                    texture,
                    sw,
                    sh,
                    internal_format,
                    generation,
                );
                let capture_element = Self::compositor_frame_element(
                    &self.renderer,
                    capture_tex,
                    (ox, oy),
                    Id::new(),
                );
                swapped_compositor_element = Some(std::mem::replace(
                    &mut elements[element_index],
                    capture_element,
                ));
            }
            if capture_unavailable {
                // A deferred route without a fresh capture view (its
                // allocation failed): skip this frame's captures instead of
                // reading pixels in the wrong color domain. The pending
                // queues stay armed, so the next frame retries.
                any_failed = true;
                log::warn!(
                    "[kms] capture skipped: compositor has no encoded capture view this frame"
                );
            }

            // ── Screenshot capture (offscreen render) ───────────────────────
            if out_idx == 0 && capture_unavailable {
                // The capture view could not be allocated this frame, and it
                // is the same allocation next frame. Leaving the queue armed
                // kept `any_failed` — and with it `needs_render` — set, so an
                // otherwise static desktop re-rendered forever while the file
                // the user asked for never appeared. Fail them now, loudly,
                // exactly as the compositor path does (render.rs section 19);
                // this is the queue the udev backend actually uses.
                for request in self.screenshot_requests.take_all() {
                    let path = match &request {
                        crate::backend::compositor_common::screenshot::ScreenshotRequest::Full { path, .. }
                        | crate::backend::compositor_common::screenshot::ScreenshotRequest::Region {
                            path,
                            ..
                        } => path,
                    };
                    log::error!(
                        "[kms] screenshot {} dropped: encoded capture view unavailable",
                        path.display()
                    );
                }
            }
            if out_idx == 0 && !capture_unavailable {
                for request in self.screenshot_requests.take_all() {
                    match request {
                        crate::backend::compositor_common::screenshot::ScreenshotRequest::Full { path, permit } => Self::capture_screenshot_offscreen_impl(
                            &mut self.renderer,
                            out_w,
                            out_h,
                            &elements,
                            path,
                            permit,
                        ),
                        crate::backend::compositor_common::screenshot::ScreenshotRequest::Region {
                            path,
                            x,
                            y,
                            width,
                            height,
                            permit,
                        } => Self::capture_screenshot_region_impl(
                            &mut self.renderer,
                            out_w,
                            out_h,
                            &elements,
                            path,
                            x,
                            y,
                            width,
                            height,
                            permit,
                        ),
                    }
                }
            }

            // Native region routes already pin output identity and Normal/1
            // geometry. Only this output can consume its local crop.
            for (request, local) in self.routed_screenshots.take_for_output(out_idx) {
                if let crate::backend::compositor_common::screenshot::ScreenshotRequest::Region {
                    path,
                    permit,
                    ..
                } = request
                {
                    let source_covers_output = compositor.is_none_or(|comp| {
                        screenshot_route::output_fits_source(
                            (ox, oy),
                            (out_w, out_h),
                            comp.screen_size(),
                        )
                    });
                    if capture_unavailable || !source_covers_output {
                        log::error!(
                            "[kms] routed screenshot {} dropped: encoded output capture view unavailable",
                            path.display()
                        );
                        continue;
                    }
                    Self::capture_screenshot_region_impl(
                        &mut self.renderer,
                        out_w,
                        out_h,
                        &elements,
                        path,
                        local.x as i32,
                        local.y as i32,
                        local.width,
                        local.height,
                        permit,
                    );
                }
            }

            // ── wlr-screencopy fulfillment ──────────────────────────────────
            if !capture_unavailable && let Some(ref pending_queue) = self.screencopy_pending {
                let output_ref = &self.outputs[out_idx].output;
                // wlr-screencopy delivers the native scanout buffer; the
                // consumer applies wl_output.transform. Image-copy below
                // delivers the upright desktop and reports Normal.
                let (mode_w, mode_h) = self.outputs[out_idx].mode_size;
                Self::fulfill_screencopy_frames(
                    &mut self.renderer,
                    &mut self.screencopy_offscreen,
                    output_ref,
                    mode_w,
                    mode_h,
                    &elements,
                    pending_queue,
                    self.capture_counters.as_ref(),
                );
            }

            // ── ext-image-copy-capture fulfillment ──────────────────────────
            let mut desktop_captured = false;
            if !capture_unavailable && let Some(ref pending_queue) = self.image_capture_pending {
                let output_ref = &self.outputs[out_idx].output;
                desktop_captured = Self::fulfill_image_capture_frames(
                    &mut self.renderer,
                    &mut self.screencopy_offscreen,
                    output_ref,
                    out_w,
                    out_h,
                    &elements,
                    separate_prefix,
                    pending_queue,
                    self.capture_counters.as_ref(),
                );
            }

            // Restore the scanout compositor texture before the DRM render:
            // the physical route must be exactly what it would have been
            // without any capture consumer.
            if let (Some(element_index), Some(original)) =
                (compositor_element_index, swapped_compositor_element)
            {
                elements[element_index] = original;
            }

            // Compare the stable scene after restoring the scanout element.
            // The dedicated capture texture is transient. Hash only an armed
            // output, excluding exactly the separately delivered cursor.
            state.remote_desktop.observe_output(
                &self.outputs[out_idx].output,
                desktop_captured,
                || {
                    let slice = compositor_element_index
                        .and_then(|slot| slot.checked_sub(separate_prefix))
                        .zip(compositor)
                        .filter(|_| self.outputs[out_idx].remote_slice.key.is_some())
                        .map(|(index, c)| {
                            (
                                index,
                                c.output_texture_generation(),
                                self.outputs[out_idx].remote_slice.revision,
                            )
                        });
                    scene_content_key(&elements[separate_prefix..], (out_w, out_h), 1.0, slice)
                },
            );

            // Re-borrow for render_frame + queue_frame.
            let flush_tx = self.flush_tx.clone();
            let flush_pending = self.flush_pending.clone();
            let out = &mut self.outputs[out_idx];

            if out.desired_color_generation != out.applied_color_generation
                || out.vrr.needs_frame()
                || out.recheck_hdr_after_flip
                || out.redraw.retry.retrying()
            {
                // Force full plane state even on an unchanged desktop.
                // This preserves direct-primary eligibility while avoiding
                // an empty or async frame for a CRTC property transition.
                out.drm_output.prepare_color_transition();
            } else if out.color_delivery_retry_required {
                // `needs_render` alone is insufficient on a static desktop:
                // Smithay will return an empty frame when its damage history
                // still matches the current buffer. Resetting the swapchain
                // guarantees a real replacement queue/vblank observation.
                out.drm_output.reset_buffers();
            }
            let output_generation = out.presentation_output_generation;
            let fbo_for_output = fbo_presentation
                .as_ref()
                .and_then(|proof| proof.output())
                .is_some_and(|route| route.generation == output_generation);
            let direct_for_output = !use_compositor
                && direct_presentation_roots
                    .iter()
                    .any(|root| root.output_generation == output_generation);
            let approved_primary = covering_surface
                .as_ref()
                .filter(|_| direct_scanout_eligible)
                .and_then(|surface| {
                    imported_primary_format(
                        &mut self.renderer,
                        &elements,
                        surface,
                        self.scanout_node,
                    )
                });
            if primary_repaint.is_some() && approved_primary.is_none() {
                any_failed = true;
                break;
            }
            let frame_flags = frame_flags_for_color_delivery(
                color_delivery_retry_required,
                manual_surface_path,
                approved_primary.map(|(format, _)| format),
                out.swapchain_fourcc,
            );
            let frame_flags =
                presentation_proof_frame_flags(frame_flags, fbo_for_output || direct_for_output);
            let frame_flags = if out.cross_device {
                // Never hand the render card's cursor or overlay allocations
                // to a different device. Only the approved root may bypass.
                frame_flags
                    & (FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
                        | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY)
            } else {
                frame_flags
            };

            match out.drm_output.render_frame(
                &mut self.renderer,
                &elements,
                smithay::backend::renderer::Color32F::new(0.0, 0.0, 0.0, 1.0),
                frame_flags,
            ) {
                Ok(res) => {
                    // A secondary must never stall the render thread on an
                    // EGL client wait. The producer is probed after assembly.
                    if !out.cross_device
                        && !res.is_empty
                        && res.needs_sync()
                        && let PrimaryPlaneElement::Swapchain(primary) = &res.primary_element
                        && let Err(error) = primary.sync.wait()
                    {
                        log::warn!("{}: {error:?}", renderer_ctx("wait for DRM frame"));
                        out.drm_output.reset_buffers();
                        any_failed = true;
                        continue;
                    }
                    let fenced_swapchain = out.cross_device
                        && !res.needs_sync()
                        && matches!(res.primary_element, PrimaryPlaneElement::Swapchain(_));
                    let client_direct_scanout = client_direct_scanout_presented(
                        direct_scanout_eligible && approved_primary.is_some(),
                        matches!(
                            &res.primary_element,
                            PrimaryPlaneElement::Element(element)
                                if matches!(element, KmsRenderElement::Surface(_) | KmsRenderElement::PhysicalSurface(_))
                                    && covering_surface.as_ref().is_some_and(|surface| element.id() == &Id::from_wayland_resource(surface))
                                    && res.cursor_element.is_none()
                                    && res.overlay_elements.is_empty()
                                    && exclusive_zero_copy(&res.states, element.id())
                        ),
                    );
                    if direct_scanout_eligible
                        && pq_transform.is_some()
                        && !res.is_empty
                        && (!client_direct_scanout
                            || !approved_primary
                                .is_some_and(|(code, _)| pq_primary_source_format(code)))
                    {
                        // Smithay may have rendered the raw surfaces into
                        // a swapchain after its plane test failed. That is
                        // not our color-managed desktop. Never queue it or
                        // consume feedback for it. The next render discards
                        // this prepared frame and forces the real FBO route.
                        out.scanout = Some((false, "HDR client plane refused"));
                        out.color_delivery_retry_required = true;
                        out.desktop_damage.invalidate();
                        out.redraw.deferred = true;
                        out.drm_output.prepare_color_transition();
                        any_failed = true;
                        continue;
                    }
                    // Render and callback extraction occur without dispatching
                    // another client commit. Direct surfaces use actual element
                    // states; the narrow FBO route consumes only the earlier
                    // owned import/draw receipt. An output cannot drain a
                    // direct root routed to a different CRTC.
                    let direct_rendered =
                        !use_compositor && !res.is_empty && !out.drm_mode_uncertain;
                    let mut waited_callbacks = Vec::new();
                    let waiting = &mut self.direct_presentation_waiting;
                    let mut callbacks = take_rendered_presentation_callbacks(
                        &frame_roots,
                        &res.states,
                        |surface| {
                            if single_presentation_output {
                                return Some(direct_rendered);
                            }
                            match direct_presentation_roots
                                .iter()
                                .find(|root| &root.surface == surface)
                            {
                                Some(root) if root.output_generation != output_generation => None,
                                Some(root) => {
                                    let proven = direct_rendered
                                        && root.has_visible_opaque_area(&elements, scale);
                                    if proven
                                        && presentation_element_visible(&res.states, surface)
                                        && let Some(index) =
                                            waiting.iter().position(|wait| &wait.surface == surface)
                                    {
                                        waited_callbacks
                                            .append(&mut waiting.swap_remove(index).callbacks);
                                    }
                                    if log::log_enabled!(target: "jwm::kms::presentation", log::Level::Debug)
                                    {
                                        let render_state = res.states.element_render_state(surface);
                                        if !proven
                                            || render_state.is_none_or(|r| r.visible_area == 0)
                                        {
                                            log::debug!(target: "jwm::kms::presentation",
                                                "output={} direct_feedback_sample surface={:?} proven={proven} state={render_state:?} use_compositor={use_compositor} empty_frame={}",
                                                out.output_name, surface.id(), res.is_empty);
                                        }
                                    }
                                    Some(proven)
                                }
                                None => Some(false),
                            }
                        },
                    );
                    callbacks.append(&mut waited_callbacks);
                    let scanout_fallback = (direct_scanout_eligible && !client_direct_scanout)
                        .then(|| {
                            primary_fallback_reason(
                                approved_primary.is_some(),
                                covering_surface
                                    .as_ref()
                                    .and_then(|surface| res.states.element_render_state(surface))
                                    .map(|state| state.presentation_state),
                            )
                        });
                    // The import pass can own the only callback list by the
                    // time the actual primary is known. A raw surface sampled
                    // into Smithay's swapchain still reached the frame when
                    // its attempted plane assignment was refused.
                    if direct_rendered
                        && direct_scanout_eligible
                        && fbo_for_output
                        && let Some(surface) = covering_surface.as_ref()
                        && presentation_element_visible(&res.states, surface)
                        && let Some(proof) = fbo_presentation.take()
                    {
                        callbacks.extend(proof.into_rendered_root_callbacks(
                            state,
                            surface,
                            output_generation,
                        ));
                    }
                    if direct_rendered
                        && client_direct_scanout
                        && let Some(route) =
                            deferred_route.filter(|r| r.generation == output_generation)
                        && let Some(surface) = covering_surface.as_ref()
                    {
                        callbacks.extend(super::fbo_presentation::Prepared::take_direct_callbacks(
                            deferred_fbo,
                            state,
                            surface,
                            route,
                            frame_started,
                        ));
                    }
                    let desktop_visible = || {
                        compositor_element_index
                            .and_then(|index| elements.get(index))
                            .is_some_and(|element| {
                                presentation_element_visible(&res.states, element.id().clone())
                            })
                    };
                    let direct_feedback_count = callbacks.len();
                    let mut compositor_feedback_debug = None;
                    if use_compositor
                        && fbo_for_output
                        && let (Some(proof), Some(comp)) = (fbo_presentation.take(), compositor)
                    {
                        let local_target = proof
                            .output()
                            .and_then(|route| route.local_rect(proof.target_rect()));
                        let rejection = if local_target.is_none() {
                            Some("unproven_output_domain")
                        } else if res.is_empty {
                            Some("empty_frame")
                        } else if !local_target.is_some_and(|target| {
                            fbo_cursor_composition_is_safe(
                                &elements,
                                cursor_prefix_len,
                                compositor_element_index,
                                target,
                                scale,
                            )
                        }) {
                            Some("unsafe_cursor_or_overlay")
                        } else if !desktop_visible() {
                            Some("compositor_element_not_visible")
                        } else {
                            None
                        };
                        if let Some(reason) = rejection {
                            log::debug!(target: "jwm::kms::presentation",
                                "output={} compositor_feedback_rejected={reason} target={:?} cursor_elements={} elements={}",
                                out.output_name, proof.target_rect(), cursor_prefix_len, elements.len());
                        } else if let Some(local_target) = local_target {
                            let visible_rect = proof.target_rect();
                            let feedback = proof.consume(
                                state,
                                comp.output_texture_id(),
                                comp.output_texture_generation(),
                                comp.output_content_serial(),
                            );
                            if !feedback.is_empty()
                                && log::log_enabled!(target: "jwm::kms::presentation", log::Level::Debug)
                            {
                                // The admission check above validated the size
                                // and the exact list of software cursor elements.
                                let (x, y, width, height) = local_target;
                                let rect = Rectangle::<i32, Physical>::new(
                                    (x, y).into(),
                                    (width as i32, height as i32).into(),
                                );
                                let overlapping = elements[..cursor_prefix_len]
                                    .iter()
                                    .filter(|cursor| rect.overlaps(cursor.geometry(scale)))
                                    .count();
                                compositor_feedback_debug =
                                    Some((feedback.len(), visible_rect, local_target, overlapping));
                            }
                            callbacks.extend(feedback);
                        }
                    }
                    if res.is_empty {
                        callbacks
                            .into_iter()
                            .for_each(PresentationFeedbackCallback::discarded);
                        if out.discard_if_revoked(&self.seat_session) {
                            // An empty frame must not acknowledge a lock or
                            // deliver idle frame requests across revocation.
                            self.needs_render = true;
                            return;
                        }
                        if out.redraw.retry.retrying() {
                            // A retry has not succeeded until the CRTC accepts
                            // a new frame. Do not acknowledge an empty lock frame.
                            out.defer_output_retry(
                                state.session_locked.then_some(state.session_lock_epoch),
                                false,
                            );
                        } else if out.color_delivery_retry_required || out.vrr.needs_frame() {
                            // Keep the outer render wakeup armed and try again
                            // after resetting damage/buffer history.
                            out.drm_output.reset_buffers();
                            any_failed = true;
                        } else if state.session_locked {
                            // Nothing to queue: the scanout already shows
                            // exactly this locked scene.
                            self.presented_locked_frames
                                .push((out.output_name.clone(), state.session_lock_epoch));
                        }
                        out.send_frame_callbacks = true;
                        out.frame_callback_cutoff.capture_empty(
                            &frame_roots,
                            &mut state.idle_frame_callbacks,
                            frame_started,
                            out.refresh_interval,
                        );
                        out.frame_callback_roots = frame_roots;
                        out.frame_callback_visible = visible_surfaces;
                        Self::deliver_frame_callbacks(out, &flush_tx, &flush_pending);
                        continue;
                    }

                    // A desktop frame can acknowledge only the bindings drawn
                    // into this texture and overlapping this output. Direct
                    // paths use Smithay’s actual visible element states.
                    let x11_frames = if let Some(snapshot) = direct_x11_snapshot {
                        XWaylandFeedback::direct_frames(state, &snapshot, |surface| {
                            if let Some(mask) = state
                                .surface_to_window
                                .get(&surface.id())
                                .and_then(|win| state.bounding_shape(*win))
                            {
                                presentation_element_visible(&res.states, mask.id().clone())
                            } else {
                                presentation_element_visible(&res.states, surface)
                            }
                        })
                    } else if let (Some(feedback), Some(comp)) = (x11_feedback, compositor)
                        && use_compositor
                        && desktop_visible()
                    {
                        feedback.composited_frames(state, comp, &frame_roots)
                    } else {
                        Vec::new()
                    };

                    let primary = match &res.primary_element {
                        PrimaryPlaneElement::Element(element) if client_direct_scanout => {
                            Some(element.id())
                        }
                        _ => None,
                    };

                    // Built only now, for the route actually taken. Both
                    // plans used to be assembled for every output on every
                    // frame — six owned strings each, plus the output-params
                    // lookups behind `output_primaries_name` — and one was
                    // always discarded; on an empty frame, both. The render
                    // result borrows only `elements`, so the output borrow
                    // can be dropped and re-taken around the lookup.
                    let color_delivery = self.color_delivery_plan_for_output(
                        out_idx,
                        client_direct_scanout,
                        client_direct_scanout && pq_transform.is_some(),
                    );
                    let properties = match self.frame_color_properties(out_idx) {
                        Ok(properties) => properties,
                        Err(error) => {
                            log::warn!(
                                "[kms-cm] refusing framebuffer with invalid color properties: {error}"
                            );
                            callbacks
                                .into_iter()
                                .for_each(PresentationFeedbackCallback::discarded);
                            any_failed = true;
                            continue;
                        }
                    };
                    let out = &mut self.outputs[out_idx];
                    let companion = compositor
                        .and_then(|comp| comp.companion_frame_evidence.clone())
                        .map(|mut ticket| {
                            ticket.body_drawn &= ticket.rect.is_some_and(|r| {
                                r[0] < (ox + out_w) as f32
                                    && r[1] < (oy + out_h) as f32
                                    && r[0] + r[2] > ox as f32
                                    && r[1] + r[3] > oy as f32
                            });
                            ticket
                        });
                    let request = out
                        .flips
                        .request(
                            plan,
                            hinted_surface.as_ref(),
                            primary,
                            std::time::Instant::now(),
                        )
                        .and_then(|()| {
                            if !properties.is_empty()
                                || out.desired_color_generation != out.applied_color_generation
                            {
                                Err(PresentationBlocker::ColorDeliveryRetryPending)
                            } else if out.vrr.requires_sync_submission() {
                                Err(PresentationBlocker::VrrChangePending)
                            } else {
                                Ok(())
                            }
                        });

                    let scanout_sync = if !out.cross_device {
                        None
                    } else if client_direct_scanout {
                        approved_primary.map(|(_, sync)| sync)
                    } else if fenced_swapchain {
                        Some(PrimeSync::RenderFence)
                    } else {
                        Some(PrimeSync::RenderComplete)
                    };
                    if scanout_sync == Some(PrimeSync::ClientAcquire) {
                        out.drm_output.with_compositor(|c| c.prepare_client_fence());
                    }

                    // Bind the attachment and frame callback cutoff before any
                    // deferred wait. A later client commit belongs to a later frame.
                    let submission = Submission {
                        output_generation: out.presentation_output_generation,
                        serial: next_presentation_identity(),
                    };
                    let presentation = PresentationBatch::new(
                        submission,
                        std::time::Duration::ZERO,
                        callbacks,
                        PresentationFeedbackCallback::discarded,
                    );
                    let frame_data = QueuedFrameData {
                        scanout_window: covering_window
                            .filter(|_| client_direct_scanout)
                            .map(|id| id.raw()),
                        scanout_fallback,
                        scanout_sync,
                        presentation: Some(presentation),
                        presentation_generation: state.presentation_generation,
                        color_transaction: Some(FrameColorTransaction {
                            generation: out.desired_color_generation,
                            hdr: out.staged_hdr_caps().cloned(),
                        }),
                        color_delivery,
                        companion,
                    };
                    out.frame_callback_cutoff.capture(&frame_roots);
                    out.frame_callback_cutoff
                        .retire_idle(&mut state.idle_frame_callbacks);
                    out.frame_callback_roots = frame_roots;
                    out.frame_callback_visible = visible_surfaces;
                    let packet = FramePacket {
                        data: frame_data,
                        properties,
                        request,
                        hinted_surface,
                        output_rect: output_rect_global,
                        ime_regions,
                        x11_frames,
                        primary_repaint: primary_repaint.is_some(),
                        direct_feedback_count,
                        compositor_feedback_debug,
                    };
                    if out.cross_device
                        && let PrimaryPlaneElement::Swapchain(primary) = &res.primary_element
                        && kms_fence::requires_probe(
                            fenced_swapchain,
                            !packet.properties.is_empty()
                                || out
                                    .drm_output
                                    .with_compositor(|c| c.surface().commit_pending()),
                            &primary.sync,
                        )
                    {
                        out.prime_wait = Some(Box::new(PrimeWait {
                            producer: kms_fence::Producer::new(
                                primary.sync.clone(),
                                std::time::Instant::now(),
                                kms_fence::RENDER_TIMEOUT,
                            ),
                            packet,
                            lock: (
                                state.session_locked,
                                state.session_lock_epoch,
                                builtin_session_lock_shield,
                            ),
                            vrr: out.vrr,
                            rect: (out.origin, out.desktop_size()),
                        }));
                        continue;
                    }
                    if !self.submit_frame(out_idx, state, packet) {
                        return;
                    }
                }
                Err(err) => {
                    log::warn!(
                        "{} on {}: {err:?}",
                        renderer_ctx("render DRM frame"),
                        out.output_name
                    );
                    let recovery = kms_scanout::render_recovery(out.cross_device, &err);
                    if recovery != kms_scanout::RenderRecovery::RecoverDrm {
                        out.defer_output_retry(
                            state.session_locked.then_some(state.session_lock_epoch),
                            false,
                        );
                        // An import on a later slot may fail even though
                        // the first one passed. Re-negotiate only on actual
                        // storage failures and keep the normal retry delay.
                        if recovery == kms_scanout::RenderRecovery::ReprobeSecondary {
                            out.reprobe_secondary_storage();
                        }
                        continue;
                    }
                    any_failed = true;
                    self.retry_drm_at =
                        Some(std::time::Instant::now() + std::time::Duration::from_millis(250));
                    break;
                }
            }
        }

        if separate_cursor {
            desktop_cursor::flush(state);
        }

        // ── ext-image-copy-capture toplevel (single-window) fulfillment ──
        // Output-independent: run once after all outputs are rendered.
        if let Some(ref pending_queue) = self.image_capture_pending {
            Self::fulfill_image_capture_toplevel_frames(
                &mut self.renderer,
                &mut self.image_capture_toplevel_offscreen,
                state,
                pending_queue,
                self.capture_counters.as_ref(),
            );
        }

        self.needs_render = any_failed || !self.direct_presentation_waiting.is_empty();

        // Rendering can enqueue Wayland events (enter/leave, etc.).
        if !self.flush_pending.swap(true, Ordering::SeqCst) {
            let _ = self.flush_tx.send(());
        }
    }

    /// The seat, CRTC or lock may have changed while the producer was busy.
    /// A rejected wait owns no flip and must never retire another frame.
    pub(super) fn resume_prime(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        active: bool,
        shield: bool,
    ) {
        let now = std::time::Instant::now();
        for index in 0..self.outputs.len() {
            let out = &mut self.outputs[index];
            let Some(wait) = &out.prime_wait else {
                continue;
            };
            let data = &wait.packet.data;
            if !active
                || self.session_suspended
                || self.retry_drm_at.is_some()
                || self.color_pipeline_delivery_blocked
                || !Self::output_participates(out, state)
                || out.drm_mode_uncertain
                || (out.origin, out.desktop_size()) != wait.rect
                || out.vrr != wait.vrr
                || wait.lock != (state.session_locked, state.session_lock_epoch, shield)
                || data.presentation_generation.is_none()
                || data.presentation_generation != state.presentation_generation
                || data.presentation.as_ref().is_none_or(|batch| {
                    batch.submission().output_generation != out.presentation_output_generation
                })
                || data.color_transaction.as_ref().is_none_or(|transaction| {
                    !transaction.fulfills_desired(out.desired_color_generation)
                })
            {
                out.discard_prime_wait();
                state.request_client_flush();
                self.needs_render = true;
                continue;
            }
            let progress = out.prime_wait.as_mut().unwrap().producer.poll(now);
            // The event loop flushes after dispatch. Dropping the batch below
            // can emit discarded even if no subsequent repaint is scheduled.
            if progress != kms_fence::Progress::Waiting {
                state.request_client_flush();
            }
            match progress {
                kms_fence::Progress::Waiting => {}
                kms_fence::Progress::Expired => {
                    log::warn!(
                        "[kms] {}: render fence timed out before submission",
                        out.output_name
                    );
                    out.discard_prime_wait();
                    out.defer_output_retry(
                        state.session_locked.then_some(state.session_lock_epoch),
                        false,
                    );
                }
                kms_fence::Progress::Ready => {
                    let wait = out.prime_wait.take().unwrap();
                    if !self.submit_frame(index, state, wait.packet) {
                        return;
                    }
                }
            }
        }
    }

    /// Return false if this dispatch must stop submitting on all heads.
    fn submit_frame(
        &mut self,
        index: usize,
        state: &crate::backend::wayland::state::JwmWaylandState,
        packet: FramePacket,
    ) -> bool {
        let out = &mut self.outputs[index];
        // A seat disable can arrive during rendering or a producer wait.
        if out.discard_if_revoked(&self.seat_session) {
            out.clear_frame_callbacks();
            self.needs_render = true;
            return false;
        }
        let FramePacket {
            data: mut frame_data,
            properties,
            request,
            hinted_surface,
            output_rect: output_rect_global,
            ime_regions,
            x11_frames,
            primary_repaint,
            direct_feedback_count,
            compositor_feedback_debug,
        } = packet;
        let client_direct_scanout = frame_data.scanout_window.is_some();
        let fenced_swapchain = frame_data.scanout_sync == Some(PrimeSync::RenderFence);
        // This timestamp excludes producer latency and is sampled only
        // after color, companion, plane and seat checks have all completed.
        let queue_boundary = FrameQueueBoundary::now();
        let batch = frame_data.presentation.as_mut().expect("prepared feedback");
        batch.mark_queued(queue_boundary.monotonic);
        let submission = batch.submission();
        let color_commit = !properties.is_empty();
        let result = if request.is_ok() {
            out.drm_output.queue_frame_prefer_async(frame_data)
        } else {
            out.drm_output
                .queue_frame_with_properties(frame_data, properties)
                .map(|()| FrameSubmission::Synchronous)
        };
        match result {
            Err(err) => {
                out.clear_frame_callbacks();
                out.flips.queue_failed();
                let (driver_rejected, local_retry) = match &err {
                    smithay::backend::drm::compositor::FrameError::DrmError(
                        smithay::backend::drm::DrmError::TestFailed(_),
                    ) => (true, true),
                    smithay::backend::drm::compositor::FrameError::DrmError(
                        smithay::backend::drm::DrmError::Access(access),
                    ) => {
                        let errno = access.source.raw_os_error();
                        (
                            color_commit_verdict_from_errno(errno)
                                == ColorCommitVerdict::DriverRefused,
                            queue_retry_is_local(errno),
                        )
                    }
                    smithay::backend::drm::compositor::FrameError::EmptyFrame => (false, true),
                    _ => (false, false),
                };
                // Retry one rejected native producer fence with a
                // render wait before blaming PRIME storage or
                // combined color/VRR properties. Other heads keep
                // their own synchronization and deadlines.
                if driver_rejected
                    && local_retry
                    && fenced_swapchain
                    && !(out.scanout_sync == Some("in_fence_fd")
                        && (color_commit || out.vrr.requires_sync_submission()))
                {
                    out.drm_output.with_compositor(|c| c.require_render_wait());
                    out.defer_output_retry(
                        state.session_locked.then_some(state.session_lock_epoch),
                        false,
                    );
                    log::warn!(
                        "[kms] {}: retrying PRIME after waiting for the producer",
                        out.output_name
                    );
                    return true;
                }
                let vrr_rejected = out.rollback_rejected_vrr(driver_rejected);
                if driver_rejected
                    && !vrr_rejected
                    && out.desired_color_generation != out.applied_color_generation
                {
                    out.scanout_color_commit_rejected = true;
                    if out.installed_hdr_metadata_blob.is_some() {
                        out.hdr_connector_commit_rejected = true;
                    }
                }
                log::warn!(
                    "{} on {}: {err:?}",
                    renderer_ctx("queue DRM frame"),
                    out.output_name
                );
                if local_retry {
                    // A rejected VRR or colour transition is not
                    // evidence against the underlying import.
                    let storage_refused = driver_rejected
                        && !client_direct_scanout
                        && !vrr_rejected
                        && out.desired_color_generation == out.applied_color_generation;
                    out.defer_output_retry(
                        state.session_locked.then_some(state.session_lock_epoch),
                        storage_refused,
                    );
                    return true;
                }

                self.needs_render = true;
                self.retry_drm_at =
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(250));
                return false;
            }
            Ok(outcome) => {
                out.redraw.retry.submitted();
                let hdr_plane_changed = out.installed_hdr_metadata_blob.is_some()
                    && out.cross_device
                    && client_direct_scanout != out.confirmed_scanout.window().is_some();
                out.vrr_committed(color_commit || hdr_plane_changed);
                state.submit_ime_regions(output_rect_global, ime_regions);
                if let Some(feedback) = &state.x11_feedback {
                    feedback.queued(x11_frames, queue_boundary.monotonic);
                }
                if primary_repaint && client_direct_scanout {
                    out.redraw.direct_repaints = out.redraw.direct_repaints.saturating_add(1);
                }
                let now = std::time::Instant::now();
                let blocker = out.flips.queued(
                    submission,
                    queue_boundary.monotonic,
                    outcome,
                    request,
                    hinted_surface.as_ref(),
                    now,
                );
                out.decision.blocker = blocker;
                debug_assert_eq!(blocker.is_none(), outcome == FrameSubmission::AsyncAccepted);
                if let FrameSubmission::AsyncFallback(errno) = outcome {
                    log::debug!(
                        "[kms] {} async flip refused (errno {errno}), queued synchronously",
                        out.output_name
                    );
                }
                if direct_feedback_count != 0 {
                    log::debug!(target: "jwm::kms::presentation",
                    "output={} submission={} direct_feedback_callbacks={direct_feedback_count}",
                    out.output_name, submission.serial);
                }
                if let Some((count, visible_rect, local_rect, overlapping)) =
                    compositor_feedback_debug
                {
                    log::debug!(target: "jwm::kms::presentation",
                    "output={} submission={} compositor_feedback_callbacks={count} visible_rect={visible_rect:?} overlapping_cursor_elements={overlapping} output_visible_rect={local_rect:?}",
                    out.output_name, submission.serial);
                }
                out.frame_pending = true;
                out.frame_pending_since = Some(now);
                out.frame_pending_boundary = Some(FrameQueueBoundary {
                    refresh: presentation_refresh(
                        out.frame_callback_throttle,
                        outcome,
                        !out.drm_mode_uncertain
                            && ((out.vrr_capability.fixed_rate() && out.vrr_property.is_none())
                                || out.vrr.confirmed_fixed()),
                    ),
                    ..queue_boundary
                });
                out.presentation_submission = Some(submission);
                out.frame_pending_lock_epoch =
                    state.session_locked.then_some(state.session_lock_epoch);
                out.send_frame_callbacks = true;
            }
        }
        true
    }

    pub(super) fn on_vblank(
        &mut self,
        card: u64,
        crtc: crtc::Handle,
        metadata: &mut Option<DrmEventMetadata>,
        state: &crate::backend::wayland::state::JwmWaylandState,
    ) {
        let color_manager = state.color_manager.as_ref();
        let presentation_generation = state.presentation_generation;
        let flush_tx = self.flush_tx.clone();
        let flush_pending = self.flush_pending.clone();
        let Some(output_idx) = self
            .outputs
            .iter()
            .position(|output| (output.card, output.crtc) == (card, crtc))
        else {
            return;
        };

        // A watchdog or DPMS cancellation may leave its page-flip event in the
        // DRM fd. Recovery completes a synchronous commit before sampling the
        // next queue boundary. Events from the older commit remain too early
        // to acknowledge that newer frame.
        {
            let out = &mut self.outputs[output_idx];
            if !out.frame_pending {
                out.color_delivery_observation_uncertain = false;
                return;
            }
            let matches_queue = out.frame_pending_boundary.is_some_and(|boundary| {
                vblank_is_not_older_than_queue(metadata.as_ref(), boundary)
            });
            if !matches_queue {
                // A stale event cannot clear uncertainty about the pending
                // frame, nor contribute a queue-to-flip measurement.
                out.flips.stale_event();
                if let (Some(boundary), Some(submission), Some(event)) = (
                    out.frame_pending_boundary,
                    out.presentation_submission,
                    *metadata,
                ) && let smithay::backend::drm::DrmEventTime::Monotonic(time) = event.time
                {
                    log::debug!(target: "jwm::kms::presentation",
                        "output={} submission={} stale_flip_ns={} queued_ns={} early_ns={} sequence={} watchdog_repolled={}",
                        out.output_name, submission.serial, time.as_nanos(), boundary.monotonic.as_nanos(),
                        boundary.monotonic.saturating_sub(time).as_nanos(), event.sequence, boundary.watchdog_repolled);
                }
                if metadata.is_some()
                    && !self.session_suspended
                    && Self::output_participates(out, state)
                    && out.retire_blocking_frame(
                        state.session_locked.then_some(state.session_lock_epoch),
                    )
                {
                    self.desktop_stale = true;
                    self.needs_render = true;
                    if !flush_pending.swap(true, Ordering::SeqCst) {
                        let _ = flush_tx.send(());
                    }
                }
                log::debug!(
                    "[kms-cm] ignored a page-flip event older than the queued frame on {}",
                    out.output_name
                );
                return;
            }
        }

        // Extract precise flip timestamp from DRM metadata for presentation feedback
        let presentation_time = metadata.as_ref().and_then(|m| match m.time {
            smithay::backend::drm::DrmEventTime::Monotonic(t) => Some(t),
            smithay::backend::drm::DrmEventTime::Realtime(_) => None,
        });

        let received_at = std::time::Instant::now();
        let (submitted_color_delivery, retry_color_delivery_observation, recheck_scanout) = {
            let out = &mut self.outputs[output_idx];
            let uncertain = out.color_delivery_observation_uncertain;
            let awaiting_storage = out.awaiting_hdr_storage();
            let mut submitted_frame = match out.drm_output.frame_submitted() {
                Ok(frame) => frame,
                Err(err) => {
                    log::debug!("drm frame_submitted error: {err:?}");
                    None
                }
            };
            let mut observation = presentation_batch::BatchOutcome::default();
            let mut hardware_frame_matched = false;
            if let Some(frame) = submitted_frame.as_mut()
                && let Some(batch) = frame.presentation.take()
            {
                if let Some(submission) = out.presentation_submission.take() {
                    let evidence = Completion {
                        submission,
                        monotonic_time: presentation_time,
                        uncertain: out.presentation_uncertain
                            || uncertain
                            || submission.output_generation != out.presentation_output_generation,
                        scene_current: presentation_generation.is_some()
                            && frame.presentation_generation == presentation_generation,
                    };
                    // The queue boundary was checked above for either DRM
                    // clock. Hardware observations need no monotonic timestamp.
                    hardware_frame_matched = batch.matches_submission(evidence);
                    let callbacks = batch.callback_count();
                    let sequence = metadata.as_ref().map_or(0, |m| u64::from(m.sequence));
                    let flags = if frame.scanout_window.is_some() {
                        PresentationKind::ZeroCopy
                    } else {
                        PresentationKind::empty()
                    };
                    observation = batch.complete(evidence, |callback, time| {
                        // A DRM event can carry a software timestamp. Its
                        // monotonic clock alone cannot certify hw_clock.
                        let refresh = out
                            .frame_pending_boundary
                            .filter(|_| !out.drm_mode_uncertain)
                            .map_or(Refresh::Unknown, |boundary| boundary.refresh);
                        callback.presented(&out.output, time, refresh, sequence, flags);
                    });
                    if callbacks > 0 {
                        log::debug!(target: "jwm::kms::presentation",
                            "output={} submission={} flip_ns={} sequence={} callbacks={} completed={}",
                            out.output_name, submission.serial,
                            presentation_time.map_or(0, |time| time.as_nanos()),
                            sequence, callbacks, observation.scene_confirmed);
                    }
                }
                // Missing queue identity drops the batch and discards.
            }
            let window = submitted_frame
                .as_ref()
                .and_then(|frame| frame.scanout_window);
            let confirmed = out
                .flips
                .completed(observation.matched_flip, window.is_some());
            if let Some(property) = out.vrr_property {
                out.vrr.presented(hardware_frame_matched, || {
                    let props = self.cards.device(card).get_properties(crtc).ok()?;
                    let (handles, values) = props.as_props_and_values();
                    handles
                        .iter()
                        .position(|handle| *handle == property)
                        .map(|index| values[index] != 0)
                });
                self.needs_render |= hardware_frame_matched && out.vrr.needs_frame();
            }
            let fallback = submitted_frame
                .as_ref()
                .and_then(|frame| frame.scanout_fallback);
            let recheck_scanout = out.confirmed_scanout.observe(
                confirmed.filter(|_| observation.scene_confirmed),
                window,
                fallback,
            );
            out.storage_confirmed = hardware_frame_matched;
            out.scanout_sync = submitted_frame
                .as_ref()
                .and_then(|frame| frame.scanout_sync)
                .and_then(|sync| {
                    sync.confirmed(hardware_frame_matched, || {
                        out.drm_output.with_compositor(|c| c.current_client_fence())
                    })
                });
            // The first SDR flip can establish this output's storage or
            // finish moving the desktop off the CRTC pair. Re-run the
            // compositor's color policy, not just the KMS blit of the old
            // SDR texture. A missing or uncertain flip cannot certify either.
            if hardware_frame_matched
                && out.hdr_requested
                && (std::mem::take(&mut out.recheck_hdr_after_flip)
                    || (awaiting_storage && out.committed_storage().is_some()))
            {
                self.desktop_stale = true;
                self.needs_render = true;
            }
            // Keep HDR publication, blob retirement and delivery diagnostics
            // tied to the same output lifetime and submission as VRR. The
            // client's scene may already have advanced past that framebuffer.
            if let Some(transaction) = submitted_frame
                .as_ref()
                .and_then(|frame| frame.color_transaction.as_ref())
                .filter(|transaction| {
                    transaction.is_reliable_observation(!hardware_frame_matched, metadata.is_some())
                })
            {
                out.applied_color_generation = transaction.generation;
                if crate::backend::wayland_udev::color_management::publish_output_hdr_profile(
                    &out.output,
                    transaction.hdr.as_ref(),
                ) && let Some(manager) = color_manager
                {
                    manager.on_output_description_changed(&out.output);
                }
                if transaction.fulfills_desired(out.desired_color_generation) {
                    let dev = self.cards.device(card);
                    for blob in std::mem::take(&mut out.retired_color_blobs) {
                        let _ = dev.destroy_property_blob(blob);
                    }
                }
            }
            // Consume the queued lock epoch even on a failed observation.
            // A later flip must never acknowledge an earlier lock frame.
            let observation = submitted_frame_observation(
                submitted_frame,
                hardware_frame_matched,
                out.frame_pending_lock_epoch.take(),
                presentation_time,
            );
            out.presentation_uncertain = false;
            out.frame_pending = false;
            out.frame_pending_since = None;
            out.frame_pending_boundary = None;
            out.presentation_submission = None;
            out.color_delivery_observation_uncertain = false;
            if let Some(vblank_time) = presentation_time {
                out.last_vblank = Some(vblank_time);
                out.last_vblank_received_at = Some(received_at);
            }
            if let Some(observation) = observation {
                if let Some(epoch) = observation.lock_epoch {
                    self.presented_locked_frames
                        .push((out.output_name.clone(), epoch));
                }
                if let Some((ticket, serial)) = observation.companion {
                    crate::backend::compositor_common::companion_scene::confirm_frame_evidence(
                        &out.output_name,
                        ticket,
                        serial,
                    );
                }
                (observation.color_delivery, false, recheck_scanout)
            } else {
                // Missing userdata or an ambiguous flip must force a fresh
                // frame even on an otherwise idle, locked desktop.
                (None, true, false)
            }
        };

        if presentation_time.is_some() {
            self.last_presentation_time = Some(received_at);
        }
        let promoted = self.outputs[output_idx].color_delivery.present(
            submitted_color_delivery,
            &mut self.color_delivery_generation,
            presentation_time,
            received_at,
        );
        let desired_pending = self.outputs[output_idx].applied_color_generation
            != self.outputs[output_idx].desired_color_generation;
        if desired_pending {
            // An accepted older framebuffer is a real observation, not
            // completion of the newest target. Keep its replacement armed.
            self.outputs[output_idx].color_delivery_retry_required = true;
            self.needs_render = true;
        } else if promoted {
            self.outputs[output_idx].color_delivery_retry_required = false;
            if recheck_scanout
                && !self.session_suspended
                && !state.session_locked
                && Self::output_participates(&self.outputs[output_idx], state)
                && self.outputs[output_idx].stable_sdr()
            {
                // Rebuild the current scene and run all eligibility checks.
                // Only a fresh submission can establish direct scanout.
                self.desktop_stale = true;
                self.needs_render = true;
            }
        }
        if retry_color_delivery_observation
            || self.outputs[output_idx].color_delivery_retry_required
        {
            self.outputs[output_idx].drm_output.reset_buffers();
            self.needs_render = true;
        }

        self.write_pending_client_gamma(output_idx);
        let out = &mut self.outputs[output_idx];
        Self::deliver_frame_callbacks(out, &flush_tx, &flush_pending);
    }
}

impl Drop for KmsState {
    /// Best-effort cleanup of CRTC/connector color state and tracked blobs at teardown.
    /// Color properties can survive the userspace FD/master which installed
    /// them, so clear the hardware references before releasing our blob ids.
    /// The next KMS owner also performs a mandatory reset during initialization;
    /// Drop remains best-effort because orderly teardown may run after DRM
    /// master/session ownership has already been revoked.
    fn drop(&mut self) {
        crate::backend::compositor_common::companion_scene::presentation_route(Vec::new(), false);
        Self::release_output_colors(&self.cards, &self.outputs, self.owns_scanout_color_state);
    }
}

impl KmsState {
    fn release_output_colors(
        cards: &Cards,
        outputs: &[KmsOutputState],
        owns_scanout_color_state: bool,
    ) {
        for (&id, card) in &cards.by_id {
            let outputs: Vec<_> = outputs.iter().filter(|o| o.card == id).collect();
            if outputs.is_empty() {
                continue;
            }
            let crtcs: Vec<_> = outputs.iter().map(|output| output.crtc).collect();
            let connectors: Vec<_> = outputs.iter().map(|output| output.connector).collect();
            let blobs: Vec<u64> = outputs
                .iter()
                .flat_map(|o| {
                    o.installed_gamma_lut
                        .map(|(id, _)| id)
                        .into_iter()
                        .chain(o.installed_ctm)
                        .chain(o.installed_hdr_metadata_blob.as_ref().map(|(id, _)| *id))
                        .chain(o.retired_color_blobs.iter().copied())
                })
                .collect();
            let dev = card.manager.device();
            if owns_scanout_color_state {
                match Self::reset_scanout_color_properties(dev, &crtcs, &connectors) {
                    Ok(cleared) if cleared > 0 => {
                        log::debug!(
                            "[kms-cm] cleared {cleared} scanout color properties during teardown"
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        log::warn!(
                            "[kms-cm] failed to clear scanout color properties during teardown: {error}"
                        );
                    }
                }
            }
            for id in blobs {
                if let Err(error) = dev.destroy_property_blob(id) {
                    log::debug!("[kms-cm] destroy tracked color blob {id} failed: {error:?}");
                }
            }
        }
    }
}

/// Hand a device opened through the seat back to it after a failed build.
/// Only a sole owner can be returned; a device something still holds is
/// left to that holder.
fn return_device_to_seat(session: &mut LibSeatSession, device: DeviceFd) {
    let returned = release_sole_device(device, |fd| {
        if let Err(error) = session.close(fd) {
            log::warn!("[kms] failed to return a DRM device to the seat: {error}");
        }
    });
    if !returned {
        log::warn!(
            "[kms] a DRM device from a failed KMS build is still referenced; not returned to the seat"
        );
    }
}

/// Pass `device` to `close` when nothing else holds it. Returns whether it
/// did.
fn release_sole_device(device: DeviceFd, close: impl FnOnce(std::os::fd::OwnedFd)) -> bool {
    match TryInto::<std::os::fd::OwnedFd>::try_into(device) {
        Ok(fd) => {
            close(fd);
            true
        }
        Err(_) => false,
    }
}

fn smithay_transform_to_wl(transform: Transform) -> i32 {
    match transform {
        Transform::Normal => 0,
        Transform::_90 => 1,
        Transform::_180 => 2,
        Transform::_270 => 3,
        Transform::Flipped => 4,
        Transform::Flipped90 => 5,
        Transform::Flipped180 => 6,
        Transform::Flipped270 => 7,
    }
}

/// A disabled or withdrawn CRTC will never run the render-loop leave diff.
/// Clear both Smithay's entered set and our per-frame membership so the next
/// enable issues a fresh enter, even for an otherwise unchanged scene.
fn leave_output_surfaces(
    state: &crate::backend::wayland::state::JwmWaylandState,
    output: &Output,
    surfaces: impl Iterator<Item = wayland_server::Weak<WlSurface>>,
) {
    if let Some(cm) = &state.color_manager {
        for surface in surfaces.filter_map(|weak| weak.upgrade().ok()) {
            cm.on_surface_leaves_output(&surface.id(), output);
        }
    }
    output.leave_all();
}

/// Feed wl_output and wlr-output-management the same EDID information that
/// JWM reports through IPC. The optional text descriptors take precedence.
fn panel_properties(info: &crate::backend::api::OutputInfo) -> PhysicalProperties {
    let id = &info.identity;
    PhysicalProperties {
        size: (info.physical_width_mm, info.physical_height_mm).into(),
        subpixel: Subpixel::Unknown,
        make: id.vendor.clone().unwrap_or_else(|| "Unknown".into()),
        model: id
            .monitor_name
            .clone()
            .or_else(|| id.product_code.map(|code| format!("{code:04X}")))
            .unwrap_or_else(|| "Unknown".into()),
        serial_number: id
            .monitor_serial
            .clone()
            .or_else(|| {
                id.serial_number
                    .filter(|serial| *serial != 0)
                    .map(|serial| serial.to_string())
            })
            .unwrap_or_else(|| "Unknown".into()),
    }
}

fn output_can_survive_hotplug(current: &Output, probed: &Output) -> bool {
    let modes = probed.modes();
    current.name() == probed.name()
        && current.physical_properties().size == probed.physical_properties().size
        && current.preferred_mode() == probed.preferred_mode()
        && current
            .current_mode()
            .is_some_and(|mode| modes.contains(&mode))
        && current.modes() == modes
}

fn crtc_candidates(
    drm_device: &DrmDevice,
    res: &smithay::reexports::drm::control::ResourceHandles,
    conn: &connector::Info,
) -> Vec<crtc::Handle> {
    let mut current = Vec::new();
    let mut candidates = Vec::new();
    for enc_handle in conn.encoders() {
        let Ok(enc) = drm_device.get_encoder(*enc_handle) else {
            continue;
        };
        for crtc in res.filter_crtcs(enc.possible_crtcs()) {
            if Some(crtc) == enc.crtc() && !current.contains(&crtc) {
                current.push(crtc);
            }
            if !candidates.contains(&crtc) {
                candidates.push(crtc);
            }
        }
    }
    candidates.retain(|crtc| !current.contains(crtc));
    current.extend(candidates);
    current
}

/// Persist a completed readback without holding up the compositor's frame
/// loop. The pixel buffer is owned before this is called, so the renderer and
/// its GL mapping can be released immediately. Smithay's projection already
/// returns rows in top-to-bottom order for either destination.
fn spawn_screenshot_png_write(
    path: crate::backend::compositor_common::screenshot::ScreenshotDestination,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    label: &'static str,
    permit: crate::backend::compositor_common::screenshot::ScreenshotPermit,
) {
    if path.is_cancelled() {
        return;
    }
    let destination = path.display().to_string();
    match crate::backend::compositor_common::screenshot::spawn_screenshot_worker(
        "jwm-screenshot-png",
        permit,
        move || match crate::backend::compositor_common::screenshot::save_screenshot_owned(
            path, pixels, width, height,
        ) {
            Ok(()) => log::info!("[{label}] saved to {destination}"),
            Err(error) => log::error!("[{label}: save PNG] {error}"),
        },
    ) {
        Ok(_) => {}
        Err(error) => log::error!("[screenshot] could not start PNG writer: {error}"),
    }
}

#[cfg(test)]
mod screenshot_memory_tests {
    use super::spawn_screenshot_png_write;
    use crate::backend::compositor_common::screenshot::{
        ScreenshotDestination, ScreenshotPermit, ScreenshotQueue, ScreenshotRequest,
        screenshot_memory_channel,
    };

    fn permit(queue: &mut ScreenshotQueue) -> ScreenshotPermit {
        queue.request_full("unused-kms-test.png".into()).unwrap();
        let ScreenshotRequest::Full { permit, .. } = queue.take_all().pop_front().unwrap() else {
            unreachable!()
        };
        permit
    }

    #[test]
    fn routed_request_keeps_admission_until_teardown_and_disconnects_receiver() {
        use super::screenshot_route::{OutputSnapshot, RoutedQueue, select_nonprimary};
        let topology = vec![
            OutputSnapshot {
                identity: 0,
                x: 0,
                y: 0,
                width: 4,
                height: 3,
                unscaled_normal: true,
            },
            OutputSnapshot {
                identity: 1,
                x: 4,
                y: 0,
                width: 4,
                height: 3,
                unscaled_normal: true,
            },
        ];
        let route = select_nonprimary(&topology, (5, 1, 1, 1)).unwrap();
        let mut admission = ScreenshotQueue::isolated_for_test();
        let (sender, receiver, _cancellation) = screenshot_memory_channel();
        admission
            .request_region(ScreenshotDestination::Memory(sender), 5, 1, 1, 1)
            .unwrap();
        let request = admission.take_all().pop_front().unwrap();
        let mut routed = RoutedQueue::default();
        routed.push(request, topology, route, std::time::Instant::now());
        assert_eq!(admission.in_flight_for_test(), 1);
        assert!(routed.take_for_output(0).is_empty());
        assert_eq!(admission.in_flight_for_test(), 1);
        routed.clear();
        assert_eq!(admission.in_flight_for_test(), 0);
        assert!(
            receiver
                .recv_timeout(std::time::Duration::ZERO)
                .unwrap_err()
                .contains("disconnected")
        );
    }

    #[test]
    fn cancelled_kms_memory_writer_releases_admission_without_spawning() {
        let mut queue = ScreenshotQueue::isolated_for_test();
        let (sender, _receiver, cancellation) = screenshot_memory_channel();
        cancellation.cancel();
        spawn_screenshot_png_write(
            ScreenshotDestination::Memory(sender),
            1,
            1,
            vec![1, 2, 3, 255],
            "test",
            permit(&mut queue),
        );
        assert_eq!(queue.in_flight_for_test(), 0);
    }

    #[test]
    fn kms_memory_writer_delivers_png_and_releases_admission() {
        let mut queue = ScreenshotQueue::isolated_for_test();
        let (sender, receiver, _cancellation) = screenshot_memory_channel();
        spawn_screenshot_png_write(
            ScreenshotDestination::Memory(sender),
            1,
            1,
            vec![1, 2, 3, 255],
            "test",
            permit(&mut queue),
        );
        let bytes = receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let png = image::load_from_memory(&bytes).unwrap().to_rgba8();
        assert_eq!(png.dimensions(), (1, 1));
        assert_eq!(png.as_raw(), &[1, 2, 3, 255]);
        // Delivery precedes the worker's final permit drop by a few instructions.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while queue.in_flight_for_test() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(queue.in_flight_for_test(), 0);
    }
}

#[cfg(test)]
mod compositor_texture_ownership_tests {
    use super::{
        AtomicColorAssignment, AtomicColorOutputPlan, ColorDeliveryPlan, ColorPipelineDecision,
        CrtcColorProperty, ExternalElementClass, ExternalElementColorPlan,
        ExternalElementDisposition, FrameQueueBoundary, HdrEnableEvidence, HdrScanoutChainGap,
        InternalizedExternalFrame, LinearTailBlocker, OutputColorDeliveryTracker,
        OutputColorRegionCandidate, OutputExternalElementPlan, OutputScanoutColorGoal,
        PresentationEvidence, QueuedFrameData, ScanoutColorPropertyHandles, ScanoutColorTarget,
        build_atomic_color_request, class_is_staging_candidate, classify_external_element,
        client_direct_scanout_presented, commit_staged_internalization,
        compositor_output_texture_identity_matches, connector_color_property_neutral_value,
        crtc_color_property, direct_scanout_allowed_for_color_retry,
        frame_flags_for_color_delivery, frame_watchdog_remaining, frame_watchdog_timeout,
        gamma_ramp_is_identity, hdr_enable_refusal, hdr_scanout_chain_gap,
        legacy_color_delivery_attempt_needed, linear_tail_blocker_names, output_color_target,
        plan_output_configuration_rollback, plan_software_color_regions, point_in_output,
        prepared_color_delivery, presentation_plan, rect_overlaps_output,
        rollback_mode_requires_restore, rounded_pointer_location, scanout_color_goal_matches,
        scanout_format_channel_bits, smithay_transform_to_wl, submitted_frame_observation,
        vblank_is_not_older_than_queue, wl_transform_to_smithay,
    };
    use crate::backend::wayland_udev::color_management::ParametricParams;
    use crate::backend::wayland_udev::color_pipeline::{IDENTITY_CTM, TransferKind};
    use crate::backend::wayland_udev::compositor::tail_domain::{
        LinearTailStatus, TailOverlayVisibility, tail_overlay_blockers,
    };
    use smithay::backend::drm::compositor::FrameFlags;
    use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
    use smithay::utils::Transform;

    fn color_region_candidate(
        origin: (i32, i32),
        output_tf: TransferKind,
    ) -> OutputColorRegionCandidate {
        OutputColorRegionCandidate {
            participating: true,
            origin,
            mode_size: (1920, 1080),
            scale: 1.0,
            transform: Transform::Normal,
            output_tf,
            working_to_output_row_major: IDENTITY_CTM,
            source_peak_working: 1.0,
            staged_hdr_peak_nits: None,
        }
    }

    #[test]
    fn renderer_wrapper_identity_includes_generation_not_only_recycled_gl_name() {
        assert!(compositor_output_texture_identity_matches(17, 4, 17, 4));
        assert!(!compositor_output_texture_identity_matches(17, 4, 17, 3));
        assert!(!compositor_output_texture_identity_matches(17, 4, 18, 4));
    }

    #[test]
    fn render_hot_path_reuses_cached_output_names() {
        const SOURCE: &str = include_str!("udev_kms.rs");
        let render = SOURCE
            .split_once("pub(super) fn render_if_needed(")
            .expect("render_if_needed exists")
            .1
            .split_once("pub(super) fn on_vblank(")
            .expect("on_vblank follows render_if_needed")
            .0;

        assert!(
            !render.contains(".output.name()"),
            "the per-frame render path must not allocate output names"
        );
        assert!(render.contains("contains(&self.outputs[out_idx].output_name)"));
        assert!(render.contains("state.lock_surfaces.get(&out.output_name)"));
    }

    /// A capable HDR panel on a live output, on the software delivery route,
    /// with a clean frame tail — the one shape where every clause is
    /// satisfied. Each test below spoils exactly one field.
    fn hdr_ready() -> HdrEnableEvidence {
        HdrEnableEvidence {
            chain_gap: None,
            edid_supports_hdr: true,
            connector_commit_rejected: false,
            advanced_color_management: true,
            region_topology_supported: true,
            scene_linear_active: true,
            linear_tail_safe: true,
            offload_gate_on: true,
            legacy_gamma_override: false,
            participating: true,
            software_region_planned: true,
            hardware_pair_active: false,
            delivery_blocked: false,
            overlaps_participating_output: false,
        }
    }

    #[test]
    fn hdr_signalling_is_legal_only_when_every_precondition_holds() {
        use super::HdrEnableRefusal as R;

        assert_eq!(hdr_enable_refusal(&hdr_ready()), None);

        let spoil = |mutate: fn(&mut HdrEnableEvidence)| {
            let mut evidence = hdr_ready();
            mutate(&mut evidence);
            hdr_enable_refusal(&evidence)
        };

        // Hardware first, so a permanently incapable output reports the same
        // reason regardless of what is on screen — and, since dc6adaf's
        // successor, regardless of whether it is lit.
        assert_eq!(
            spoil(|e| e.chain_gap = Some(HdrScanoutChainGap::FramebufferBitDepth)),
            Some(R::ScanoutChain(HdrScanoutChainGap::FramebufferBitDepth))
        );
        assert_eq!(
            spoil(|e| e.edid_supports_hdr = false),
            Some(R::EdidLacksHdrProfile)
        );
        assert_eq!(
            spoil(|e| e.connector_commit_rejected = true),
            Some(R::ConnectorCommitRejected)
        );
        // Then configuration.
        assert_eq!(
            spoil(|e| e.advanced_color_management = false),
            Some(R::AdvancedColorManagementDisabled)
        );
        assert_eq!(
            spoil(|e| e.scene_linear_active = false),
            Some(R::SceneLinearTargetInactive)
        );
        assert_eq!(
            spoil(|e| e.offload_gate_on = false),
            Some(R::ColorPipelineOffloadDisabled)
        );
        // A scaled, rotated or negatively-placed participating output makes
        // the region planner reject the whole layout, so no output can take
        // the software route HDR needs. That is configuration, and naming it
        // is the difference between "change your scale" and a region that
        // merely happens to be missing this frame.
        assert_eq!(
            spoil(|e| e.region_topology_supported = false),
            Some(R::SoftwareRegionTopologyUnsupported)
        );
        // Participation is momentary, so it comes after everything the user
        // would have to change something to fix.
        assert_eq!(
            spoil(|e| e.participating = false),
            Some(R::OutputNotParticipating)
        );
        // Then this frame. A toast, a session lock, or an unimportable
        // cursor tree puts encoded sRGB on the wire; signalling PQ over it is
        // a whole-screen error, not a subtle one.
        assert_eq!(
            spoil(|e| e.linear_tail_safe = false),
            Some(R::LinearTailUnsafe)
        );
        assert_eq!(
            spoil(|e| e.legacy_gamma_override = true),
            Some(R::LegacyGammaOverrideActive)
        );
        assert_eq!(
            spoil(|e| e.delivery_blocked = true),
            Some(R::DeliveryBlocked)
        );
        // The CRTC pair route writes working-linear into a unorm FBO, which
        // clips exactly the above-reference-white content HDR exists for.
        assert_eq!(
            spoil(|e| e.hardware_pair_active = true),
            Some(R::HardwareLutRouteClipsHdrHeadroom)
        );
        assert_eq!(
            spoil(|e| e.software_region_planned = false),
            Some(R::NoSoftwareDeliveryRegion)
        );
        assert_eq!(
            spoil(|e| e.overlaps_participating_output = true),
            Some(R::OverlappingOutputProfileConflict)
        );

        // Configuration is tested before frame content. These two were the
        // other way round, and with the render path switched off
        // `scene_linear_active` is false *because* `offload_gate_on` is — so
        // the momentary refusal masked the permanent one and the enable
        // command answered Ok to a request configuration can never honour.
        let mut unconfigured = hdr_ready();
        unconfigured.offload_gate_on = false;
        unconfigured.scene_linear_active = false;
        assert_eq!(
            hdr_enable_refusal(&unconfigured),
            Some(R::ColorPipelineOffloadDisabled)
        );
    }

    #[test]
    fn a_dark_output_is_withdrawn_without_a_commit_to_a_display_that_is_off() {
        use super::hdr_withdrawal_reaches_connector as commits;

        // DPMS off or soft-disabled is the one withdrawal that must not
        // reach the connector: the commit's acceptance is driver-dependent
        // with the output down, and a failure sets delivery_blocked for the
        // whole group — switching one monitor off would hold presentation on
        // every other one. The claim is dropped instead.
        assert!(!commits(false));
        // Every other withdrawal still commits: those are outputs that are
        // presenting, where leaving the sink told BT.2020 over sRGB pixels is
        // the error this whole queue exists to prevent. Keyed on
        // participation itself, not on which refusal happened to be
        // reported — the previous version asserted `assert_ne!` between two
        // distinct enum literals, which cannot fail and pinned nothing.
        assert!(commits(true));
    }

    #[test]
    fn a_request_dropped_while_the_display_was_dark_still_clears_the_connector() {
        use super::HdrSignallingAction as A;
        use super::hdr_signalling_action as act;
        use super::hdr_withdrawal_reaches_connector as commits;

        // The sequence that used to leave a panel in PQ mode under sRGB
        // pixels for the rest of the session.
        //
        // 1. HDR is up: the claim and the connector agree.
        assert_eq!(act(true, false, true, true), A::Hold);
        // 2. The display goes dark. The refusal is momentary, so the request
        //    stands; the withdrawal drops the claim without a commit, so the
        //    connector still holds BT.2020 + the metadata blob.
        assert_eq!(act(true, true, true, true), A::Withdraw);
        assert!(!commits(false));
        // 3. While it is dark the user disables HDR. Nothing commits — and
        //    with only the claim to read, this was `Hold` forever after.
        assert_eq!(act(false, false, false, true), A::Withdraw);
        // 4. The display comes back. The connector bit is what makes this a
        //    real withdrawal commit rather than a no-op.
        assert!(commits(true));
        // 5. And once the connector is clear, it stays quiet.
        assert_eq!(act(false, false, false, false), A::Hold);

        // The mirror image: a request that survived the dark period
        // re-asserts, because the claim is down even though the connector
        // is still signalling. Reading only the claim would have said
        // `Assert` too, but reading only the connector would have said
        // `Hold` and left the presentation claim false forever.
        assert_eq!(act(true, false, false, true), A::Assert);
        assert_eq!(act(true, false, true, false), A::Assert);
    }

    #[test]
    fn a_rejected_assert_is_reported_and_dropped_rather_than_retried_every_other_frame() {
        use super::HdrEnableRefusal as R;
        use super::HdrSignallingAction as A;
        use super::hdr_signalling_action as act;

        // A driver that refuses the connector commit changed nothing: the
        // connector is still SDR and the frame is correct. Blocking delivery
        // for it dropped every second frame forever — blocked, then `Hold`
        // under the momentary `DeliveryBlocked`, then retried.
        let mut rejected = hdr_ready();
        rejected.connector_commit_rejected = true;
        assert_eq!(
            hdr_enable_refusal(&rejected),
            Some(R::ConnectorCommitRejected)
        );
        assert!(super::hdr_enable_refusal_is_permanent(
            R::ConnectorCommitRejected
        ));
        // Permanent, so the reconciliation drops the request; with nothing
        // asked for and nothing installed there is nothing left to do.
        assert_eq!(act(false, true, false, false), A::Hold);

        // It masks nothing permanent that came before it — an SDR panel is
        // still reported as an SDR panel — and it is only reached once the
        // hardware itself is capable.
        rejected.edid_supports_hdr = false;
        assert_eq!(hdr_enable_refusal(&rejected), Some(R::EdidLacksHdrProfile));
    }

    #[test]
    fn an_unsupported_region_layout_is_named_instead_of_latched_as_a_missing_region() {
        use super::HdrEnableRefusal as R;
        use super::software_region_topology_supported as supported;

        // The predicate the region planner rejects the whole layout on.
        assert!(supported((0, 0), (1920, 1080), 1.0, Transform::Normal));
        assert!(!supported((0, 0), (1920, 1080), 2.0, Transform::Normal));
        assert!(!supported((0, 0), (1920, 1080), 1.0, Transform::_90));
        assert!(!supported((-1, 0), (1920, 1080), 1.0, Transform::Normal));
        assert!(!supported((0, 0), (0, 1080), 1.0, Transform::Normal));
        assert!(!supported(
            (i32::MAX, 0),
            (1920, 1080),
            1.0,
            Transform::Normal
        ));

        // Reported as configuration, so the command fails with something the
        // user can act on instead of latching a request that steers the whole
        // delivery group off the CRTC pair for nothing. `no_software_delivery_region`
        // is the downstream consequence and must not be the reported reason.
        let mut scaled = hdr_ready();
        scaled.region_topology_supported = false;
        scaled.software_region_planned = false;
        assert_eq!(
            hdr_enable_refusal(&scaled),
            Some(R::SoftwareRegionTopologyUnsupported)
        );
        assert!(super::hdr_enable_refusal_is_permanent(
            R::SoftwareRegionTopologyUnsupported
        ));
        assert!(!super::hdr_enable_refusal_is_permanent(
            R::NoSoftwareDeliveryRegion
        ));
    }

    #[test]
    fn a_request_steers_the_route_so_the_headroom_refusal_stays_a_backstop() {
        use super::HdrEnableRefusal as R;

        // The refusal fires when the hardware pair is active under a
        // request...
        let mut paired = hdr_ready();
        paired.hardware_pair_active = true;
        assert_eq!(
            hdr_enable_refusal(&paired),
            Some(R::HardwareLutRouteClipsHdrHeadroom)
        );

        // ...but it must not be where a request normally lands, because the
        // pair is *preferred* wherever the CRTC has GAMMA_LUT+CTM. Without
        // the route steering an enable would be refused forever on exactly
        // the hardware capable of HDR: implemented-looking, never firing.
        // `refresh_color_pipeline_offload` needs a device, so the clause is
        // pinned by reading the source of the function it lives in — the
        // haystack is narrowed to that function, and the needle assembled at
        // runtime, so this cannot match its own literal the way a
        // whole-file scan of a written-out needle would.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let body = SOURCE
            .split_once("pub(super) fn refresh_color_pipeline_offload(")
            .expect("refresh_color_pipeline_offload exists")
            .1
            .split_once("fn finish_color_pipeline_decision(")
            .expect("finish_color_pipeline_decision follows it")
            .0;
        let needle = format!("&& !{}", "hdr_route_requested");
        assert!(
            body.contains(&needle),
            "hw_pair_target must be filtered by hdr_route_requested"
        );
        assert!(
            !SOURCE
                .split_once("pub(super) fn refresh_color_pipeline_offload(")
                .expect("split")
                .0
                .contains(&needle),
            "the needle must not appear before the function, or this proves nothing"
        );
    }

    #[test]
    fn a_mirrored_output_is_refused_rather_than_flipped_every_frame() {
        use super::HdrEnableRefusal as R;

        // Asserting HDR on one of two cloned outputs gives it a transfer
        // function its twin does not have, and the region planner rejects a
        // plan whose overlapping regions carry different profiles. The next
        // frame would then refuse for want of a region, withdraw, restore the
        // plan, and re-assert — mode-switching the display in and out of HDR
        // forever, and signalling PQ over an sRGB fallback frame each time
        // round. A stable refusal is the only correct answer.
        let mut mirrored = hdr_ready();
        mirrored.overlaps_participating_output = true;
        assert_eq!(
            hdr_enable_refusal(&mirrored),
            Some(R::OverlappingOutputProfileConflict)
        );
        // It is momentary — unplug the clone and HDR comes back — so it must
        // not fail the enable command.
        assert!(!super::hdr_enable_refusal_is_permanent(
            R::OverlappingOutputProfileConflict
        ));
        // And it is tested before the route refusals, which are downstream
        // consequences of the same overlap.
        mirrored.software_region_planned = false;
        assert_eq!(
            hdr_enable_refusal(&mirrored),
            Some(R::OverlappingOutputProfileConflict)
        );
    }

    #[test]
    fn the_signalling_loop_withdraws_on_a_toast_and_re_asserts_when_it_clears() {
        use super::HdrSignallingAction as A;
        use super::hdr_signalling_action as act;

        // The claim and the connector agree except after a dark output
        // dropped its claim without a commit, which
        // `a_request_dropped_while_the_display_was_dark_still_clears_the_connector`
        // covers; here both halves move together.
        // Nobody asked: nothing to do, and nothing to withdraw.
        assert_eq!(act(false, false, false, false), A::Hold);
        assert_eq!(act(false, true, false, false), A::Hold);

        // Asked, allowed, not yet on: assert. Then hold.
        assert_eq!(act(true, false, false, false), A::Assert);
        assert_eq!(act(true, false, true, true), A::Hold);

        // A toast appears — the frame tail is no longer safe, so the signal
        // comes off even though the request stands. That is the whole reason
        // the request is latched separately from the state.
        assert_eq!(act(true, true, true, true), A::Withdraw);
        // It stays off while the toast is up...
        assert_eq!(act(true, true, false, false), A::Hold);
        // ...and comes back on its own when the toast clears. Without the
        // latch the first toast would drop HDR until the user re-issued the
        // command.
        assert_eq!(act(true, false, false, false), A::Assert);

        // The user turns it off while it is on: withdraw, then hold.
        assert_eq!(act(false, false, true, true), A::Withdraw);
        assert_eq!(act(false, false, false, false), A::Hold);

        // Turning it off while a refusal is already keeping it off is a
        // no-op, not a redundant commit every frame.
        assert_eq!(act(false, true, false, false), A::Hold);
    }

    #[test]
    fn hdr_refusal_precedence_names_the_condition_that_explains_the_rest() {
        use super::HdrEnableRefusal as R;

        // A dark output that is also an SDR panel reports the SDR panel.
        // Testing participation first — a momentary reason — let a
        // soft-disabled or DPMS-off output latch a request configuration can
        // never honour, count as "enable available", and report
        // `output_not_participating` where the real answer never changes.
        let mut off = hdr_ready();
        off.participating = false;
        off.edid_supports_hdr = false;
        off.linear_tail_safe = false;
        assert_eq!(hdr_enable_refusal(&off), Some(R::EdidLacksHdrProfile));

        // A dark output with nothing permanent wrong still reports being
        // dark, not the frame-content reasons that are also true of it.
        let mut dark = hdr_ready();
        dark.participating = false;
        dark.linear_tail_safe = false;
        dark.software_region_planned = false;
        assert_eq!(hdr_enable_refusal(&dark), Some(R::OutputNotParticipating));

        // An SDR panel reports having no HDR profile, not a route problem it
        // could never reach anyway.
        let mut sdr = hdr_ready();
        sdr.edid_supports_hdr = false;
        sdr.software_region_planned = false;
        assert_eq!(hdr_enable_refusal(&sdr), Some(R::EdidLacksHdrProfile));
    }

    #[test]
    fn only_refusals_the_user_cannot_wait_out_fail_the_enable_request() {
        use super::HdrEnableRefusal as R;
        use super::hdr_enable_refusal_is_permanent as permanent;

        // Answering the command with these is useful: waiting will not fix
        // an SDR panel, an incomplete scanout chain, or a switch that is off.
        assert!(permanent(R::EdidLacksHdrProfile));
        assert!(permanent(R::AdvancedColorManagementDisabled));
        assert!(permanent(R::ColorPipelineOffloadDisabled));
        assert!(permanent(R::ScanoutChain(
            HdrScanoutChainGap::ConnectorHdrMetadataMissing
        )));
        assert!(permanent(R::ConnectorCommitRejected));
        assert!(permanent(R::SoftwareRegionTopologyUnsupported));

        // These are momentary, and the latch is exactly what carries the
        // request across them — failing the command would make enabling HDR
        // depend on whether a toast happened to be on screen.
        assert!(!permanent(R::LinearTailUnsafe));
        assert!(!permanent(R::SceneLinearTargetInactive));
        assert!(!permanent(R::DeliveryBlocked));
        assert!(!permanent(R::LegacyGammaOverrideActive));
        assert!(!permanent(R::HardwareLutRouteClipsHdrHeadroom));
        assert!(!permanent(R::NoSoftwareDeliveryRegion));
        assert!(!permanent(R::OutputNotParticipating));
    }

    #[test]
    fn the_documented_refusal_table_is_the_order_and_the_permanence_the_policy_uses() {
        use super::hdr_enable_refusal_is_permanent as permanent;

        // `docs/hdr.md`'s table is what a user reads to learn which reason
        // wins and whether waiting helps, and the prose above it makes each
        // row's *position* load bearing: everything above
        // `output_not_participating` is permanent — it fails the enable
        // command and drops a latched request — and everything from that row
        // down is momentary, carried across by the latch. A row on the wrong
        // side of that boundary tells the user to change a setting for
        // something that clears itself, or to wait out something that never
        // will; a row in the wrong place names a reason the gate would never
        // report there. The table is parsed and driven rather than restated,
        // so it cannot be satisfied by a literal of its own.
        const DOC: &str = include_str!("../../docs/hdr.md");
        let table = DOC
            .split_once("| Reason | Meaning |")
            .expect("docs/hdr.md carries the refusal table")
            .1
            .split_once("\n\n")
            .expect("the table ends at a blank line")
            .0;
        let documented: Vec<&str> = table
            .lines()
            .filter_map(|line| line.trim().strip_prefix("| `"))
            .filter_map(|row| row.split_once('`').map(|(name, _)| name))
            .collect();

        // (documented name, make this condition true, make it false again).
        type Edit = fn(&mut HdrEnableEvidence);
        let steps: Vec<(&str, Edit, Edit)> = vec![
            (
                "scanout_chain_*",
                |e| e.chain_gap = Some(HdrScanoutChainGap::FramebufferBitDepth),
                |e| e.chain_gap = None,
            ),
            (
                "edid_lacks_hdr_profile",
                |e| e.edid_supports_hdr = false,
                |e| e.edid_supports_hdr = true,
            ),
            (
                "connector_commit_rejected",
                |e| e.connector_commit_rejected = true,
                |e| e.connector_commit_rejected = false,
            ),
            (
                "advanced_color_management_disabled",
                |e| e.advanced_color_management = false,
                |e| e.advanced_color_management = true,
            ),
            (
                "color_pipeline_offload_disabled",
                |e| e.offload_gate_on = false,
                |e| e.offload_gate_on = true,
            ),
            (
                "software_region_topology_unsupported",
                |e| e.region_topology_supported = false,
                |e| e.region_topology_supported = true,
            ),
            (
                "output_not_participating",
                |e| e.participating = false,
                |e| e.participating = true,
            ),
            (
                "scene_linear_target_inactive",
                |e| e.scene_linear_active = false,
                |e| e.scene_linear_active = true,
            ),
            (
                "linear_tail_unsafe",
                |e| e.linear_tail_safe = false,
                |e| e.linear_tail_safe = true,
            ),
            (
                "legacy_gamma_override_active",
                |e| e.legacy_gamma_override = true,
                |e| e.legacy_gamma_override = false,
            ),
            (
                "color_delivery_blocked",
                |e| e.delivery_blocked = true,
                |e| e.delivery_blocked = false,
            ),
            (
                "overlapping_output_profile_conflict",
                |e| e.overlaps_participating_output = true,
                |e| e.overlaps_participating_output = false,
            ),
            (
                "hardware_lut_route_clips_hdr_headroom",
                |e| e.hardware_pair_active = true,
                |e| e.hardware_pair_active = false,
            ),
            (
                "no_software_delivery_region",
                |e| e.software_region_planned = false,
                |e| e.software_region_planned = true,
            ),
        ];

        assert_eq!(
            documented,
            steps.iter().map(|(name, _, _)| *name).collect::<Vec<_>>(),
            "docs/hdr.md's table and this evidence map must name the same reasons in the same order"
        );
        let boundary = documented
            .iter()
            .position(|name| *name == "output_not_participating")
            .expect("the boundary row the prose names");

        // Everything wrong at once; repairing one condition at a time must
        // uncover exactly the next documented row.
        let mut evidence = hdr_ready();
        for (_, spoil, _) in &steps {
            spoil(&mut evidence);
        }
        for (index, (name, _, repair)) in steps.iter().enumerate() {
            let reported = hdr_enable_refusal(&evidence).expect("something is still wrong");
            if *name == "scanout_chain_*" {
                assert!(
                    reported.wire_name().starts_with("scanout_chain_"),
                    "docs/hdr.md row {index} says a chain gap wins here, got {}",
                    reported.wire_name()
                );
            } else {
                assert_eq!(
                    reported.wire_name(),
                    *name,
                    "docs/hdr.md row {index} says `{name}` wins here"
                );
            }
            assert_eq!(
                permanent(reported),
                index < boundary,
                "docs/hdr.md puts `{name}` {} `output_not_participating`, so the policy must call it {}",
                if index < boundary {
                    "above"
                } else {
                    "at or below"
                },
                if index < boundary {
                    "permanent"
                } else {
                    "momentary"
                }
            );
            repair(&mut evidence);
        }
        assert_eq!(
            hdr_enable_refusal(&evidence),
            None,
            "every documented reason repaired leaves the assertion legal"
        );
    }

    #[test]
    fn crtc_queue_backoff_is_separate_from_vrr_rollback_and_seat_recovery() {
        use super::{
            ColorCommitVerdict, VrrApplyRecord, color_commit_verdict_from_errno,
            queue_retry_is_local,
        };

        for errno in [libc::EBUSY, libc::EAGAIN, libc::EINTR] {
            assert!(queue_retry_is_local(Some(errno)));
            let mut record = VrrApplyRecord::new(false);
            record.record(true, Some(false));
            let rejected =
                color_commit_verdict_from_errno(Some(errno)) == ColorCommitVerdict::DriverRefused;
            assert_eq!(record.queue_rejected(rejected), None);
            assert!(record.needs_frame());
            record.presented(false, || panic!("no flip on queue failure"));
            assert_eq!(record.observed(true, true, true), Some(false));
            record.presented(true, || Some(true));
            assert!(record.confirmed_adaptive());
        }
        for errno in [libc::EINVAL, libc::ERANGE, libc::ENOSPC, libc::EOPNOTSUPP] {
            assert!(queue_retry_is_local(Some(errno)));
            let mut record = VrrApplyRecord::new(true);
            record.record(false, Some(true));
            let rejected =
                color_commit_verdict_from_errno(Some(errno)) == ColorCommitVerdict::DriverRefused;
            assert_eq!(record.queue_rejected(rejected), Some(true));
            assert_eq!(record.queue_rejected(rejected), None);
            assert!(!record.should_attempt(false));
            assert!(!record.confirmed_fixed());
        }
        for errno in [
            libc::EACCES,
            libc::EPERM,
            libc::ENODEV,
            libc::ENXIO,
            libc::EIO,
        ] {
            assert!(!queue_retry_is_local(Some(errno)));
        }
        assert!(!queue_retry_is_local(None));
    }

    #[test]
    fn a_commit_the_driver_never_answered_is_not_a_refusal() {
        use super::ColorCommitVerdict as V;
        use super::color_commit_verdict_from_errno as verdict;

        // Nothing about the request is known to be wrong here: DRM master
        // belongs to another client for the whole VT-switch window (and from
        // startup until we become master), the device is being pulled out, or
        // the kernel wants the same request again.
        for errno in [
            libc::EACCES,
            libc::EPERM,
            libc::ENODEV,
            libc::ENXIO,
            libc::EBUSY,
            libc::EAGAIN,
            libc::EINTR,
        ] {
            assert_eq!(
                verdict(Some(errno)),
                V::DeviceUnavailable,
                "errno {errno} is not the driver refusing the values"
            );
        }

        // The driver evaluated the request and said no. `EINVAL` is how it
        // says it.
        for errno in [libc::EINVAL, libc::ENOSPC, libc::ERANGE, libc::EOPNOTSUPP] {
            assert_eq!(
                verdict(Some(errno)),
                V::DriverRefused,
                "errno {errno} is an answer"
            );
        }

        // Our own failures carry no errno and describe permanent facts — a
        // property this connector does not have, a legacy-only device.
        assert_eq!(verdict(None), V::DriverRefused);
    }

    #[test]
    fn only_a_driver_verdict_latches_the_permanent_hdr_refusal() {
        use super::ColorCommitVerdict as V;
        use super::HdrCommitFailureResponse as R;
        use super::HdrEnableRefusal;
        use super::hdr_commit_failure_response as response;

        // What the latch costs: it is a *permanent* refusal, so the very
        // next reconciliation drops the user's request, and only an explicit
        // enable or a rebuilt KMS state can bring it back.
        assert!(super::hdr_enable_refusal_is_permanent(
            HdrEnableRefusal::ConnectorCommitRejected
        ));
        let mut latched = hdr_ready();
        latched.connector_commit_rejected = true;
        assert_eq!(
            hdr_enable_refusal(&latched),
            Some(HdrEnableRefusal::ConnectorCommitRejected)
        );

        // So only an answer the driver gave may arm it.
        assert_eq!(response(true, V::DriverRefused), R::LatchRefusal);
        // A VT switch in flight, a session that has not become DRM master
        // yet, an EBUSY racing a modeset: the request stands, and the next
        // frame that owns the device asks again. Nothing is held either —
        // holding was the every-other-frame drop this replaced.
        assert_eq!(response(true, V::DeviceUnavailable), R::RetryTheAssert);
        // A failed withdrawal blocks whatever the answer was: the sink may
        // still be told HDR over pixels that are about to be sRGB.
        assert_eq!(response(false, V::DriverRefused), R::HoldPresentation);
        assert_eq!(response(false, V::DeviceUnavailable), R::HoldPresentation);
    }

    #[test]
    fn the_frame_loop_latches_the_refusal_only_under_the_driver_verdict_arm() {
        // The decision above is only worth having if the reconciliation's one
        // assignment to `hdr_connector_commit_rejected` is reached through
        // it. `reconcile_hdr_signalling` needs a DRM device, so this is a
        // source scan: the haystack is narrowed to that one function and the
        // needles are assembled at runtime, so it cannot match its own text.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let body = SOURCE
            .split_once("fn reconcile_hdr_signalling(")
            .expect("the reconciliation exists")
            .1
            .split_once("fn output_participates(")
            .expect("the reconciliation ends before `output_participates`")
            .0;

        let latch = format!("hdr_connector_commit_rejected = {}", true);
        let arm = format!("HdrCommitFailureResponse::{} =>", "LatchRefusal");
        assert_eq!(
            body.matches(latch.as_str()).count(),
            1,
            "one latch site in the reconciliation, or this proves nothing"
        );
        let arm_at = body.find(arm.as_str()).expect("the driver-verdict arm");
        let latch_at = body.find(latch.as_str()).expect("the latch");
        assert!(
            arm_at < latch_at,
            "the latch must sit under the driver-verdict arm"
        );
        let next_arm = body[arm_at + arm.len()..]
            .find("HdrCommitFailureResponse::")
            .map(|offset| arm_at + arm.len() + offset)
            .expect("another response arm follows the first");
        assert!(
            latch_at < next_arm,
            "the latch must stay inside that arm, not fall through to the next"
        );
    }

    #[test]
    fn an_unavailable_capture_view_fails_the_queued_screenshots_loudly() {
        // `capture_unavailable` means the compositor could not allocate its
        // encoded capture view this frame — the same allocation, and the same
        // failure, on the next one. Leaving the queue armed kept `any_failed`
        // set, and with it `needs_render`, so an otherwise static desktop
        // re-rendered every frame while the file the user asked for never
        // appeared and nothing said so above `warn`. The compositor path
        // already fails them loudly (render.rs section 19); this queue is the
        // one the udev backend actually routes screenshots through.
        //
        // The frame body needs a GL context and a DRM device, so this is a
        // source scan: the haystack is narrowed to `render_if_needed` and the
        // needles are assembled at runtime, so it cannot match its own text.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let body = SOURCE
            .split_once("pub(super) fn render_if_needed(")
            .expect("the frame loop exists")
            .1
            .split_once("pub(super) fn on_vblank(")
            .expect("the frame loop ends before `on_vblank`")
            .0;

        let drain = format!("screenshot_requests.{}()", "take_all");
        assert_eq!(
            body.matches(drain.as_str()).count(),
            2,
            "the queue is drained on both sides of the capture-view branch: captured, or failed"
        );
        let dropped = format!(
            "screenshot {{}} dropped: {}",
            "encoded capture view unavailable"
        );
        assert!(
            body.contains(dropped.as_str()),
            "the dropped requests must name the file the user asked for"
        );
    }

    #[test]
    fn every_hdr_refusal_has_a_distinct_stable_wire_name() {
        use super::HdrEnableRefusal as R;

        let all = [
            R::OutputNotParticipating,
            R::ScanoutChain(HdrScanoutChainGap::CrossDevice),
            R::ScanoutChain(HdrScanoutChainGap::FramebufferBitDepth),
            R::ScanoutChain(HdrScanoutChainGap::PlaneFormatUnsupported),
            R::ScanoutChain(HdrScanoutChainGap::CrtcColorStagesMissing),
            R::ScanoutChain(HdrScanoutChainGap::ConnectorColorspaceMissing),
            R::ScanoutChain(HdrScanoutChainGap::ConnectorHdrMetadataMissing),
            R::EdidLacksHdrProfile,
            R::ConnectorCommitRejected,
            R::AdvancedColorManagementDisabled,
            R::SceneLinearTargetInactive,
            R::ColorPipelineOffloadDisabled,
            R::SoftwareRegionTopologyUnsupported,
            R::LinearTailUnsafe,
            R::LegacyGammaOverrideActive,
            R::DeliveryBlocked,
            R::HardwareLutRouteClipsHdrHeadroom,
            R::NoSoftwareDeliveryRegion,
            R::OverlappingOutputProfileConflict,
        ];
        let mut names: Vec<&str> = all.iter().map(|refusal| refusal.wire_name()).collect();
        names.sort_unstable();
        let unique = names.len();
        names.dedup();
        assert_eq!(names.len(), unique, "two refusals share a wire name");
        assert!(
            names.iter().all(|name| {
                !name.is_empty()
                    && name.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    })
            }),
            "{names:?}"
        );
    }

    #[test]
    fn every_presented_signalling_change_tells_the_clients_on_the_output() {
        const SOURCE: &str = include_str!("udev_kms.rs");
        let stage = SOURCE
            .split_once("pub(super) fn set_hdr_metadata_for_output(")
            .unwrap()
            .1
            .split_once("fn drop_hdr_claim(")
            .unwrap()
            .0;
        assert!(
            !stage.contains("on_output_description_changed("),
            "staging must not publish a description before its framebuffer"
        );
        let present = SOURCE
            .split_once("pub(super) fn on_vblank(")
            .unwrap()
            .1
            .split_once("impl Drop for KmsState")
            .unwrap()
            .0;
        assert!(present.contains("is_reliable_observation("));
        assert!(present.contains("manager.on_output_description_changed(&out.output)"));
        let dark = SOURCE
            .split_once("fn drop_hdr_claim(")
            .unwrap()
            .1
            .split_once("fn withdraw_hdr_signalling_outside_frame_loop(")
            .unwrap()
            .0;
        assert!(dark.contains("color_manager.on_output_description_changed("));
    }

    #[test]
    fn a_refused_vrr_toggle_is_reported_as_refused_and_not_retried() {
        use super::VrrApplyRecord;

        // Fresh state: nothing attempted, and the record starts from what
        // Smithay read off the CRTC.
        let mut record = VrrApplyRecord::default();
        assert!(record.should_attempt(true));

        // The driver refuses. The attempt is remembered so the next frame
        // does not repeat it — each attempt allocates a mode-size dumb buffer
        // and runs test commits — but `applied` must not move: reading the
        // attempt as the outcome made `vrr.active` say true for the rest of
        // the session while `VRR_ENABLED` stayed 0.
        record.record(true, None);
        assert_eq!(record.observed(true, true, true), Some(false));
        assert!(
            !record.should_attempt(true),
            "a refused value is not retried"
        );
        // The opposite setting is immediately eligible.
        assert!(record.should_attempt(false));

        // A successful test still needs a real flip and readback.
        let mut ok = VrrApplyRecord::default();
        ok.record(true, Some(false));
        assert_eq!(ok.observed(true, true, true), Some(false));
        ok.presented(true, || Some(true));
        assert_eq!(ok.observed(true, true, true), Some(true));
        assert!(!ok.should_attempt(true));

        // And a later failure leaves the last successful value standing,
        // because that is what the hardware still holds.
        ok.record(false, None);
        assert_eq!(ok.observed(true, true, true), Some(true));
    }

    #[test]
    fn the_vrr_capability_report_reads_the_probe_the_enable_command_gates_on() {
        use super::reported_vrr_supported as reported;

        // Every amdgpu/i915 CRTC exposes VRR_ENABLED whatever panel is
        // attached, so the property alone invited a `set_vrr_enabled` the
        // gate then refused with "VRR is unsupported on this output".
        assert!(!reported(true, false));
        assert!(!reported(false, true));
        assert!(reported(true, true));
        assert!(!reported(false, false));
    }

    #[test]
    fn a_vrr_toggle_that_leaves_pending_state_is_a_modeset_in_disguise() {
        use super::vrr_toggle_needed_a_modeset as needed;

        // Smithay's `use_vrr` reports Ok both when the non-modeset test
        // passed and when it fell back to the ALLOW_MODESET test and only
        // updated `pending` — the second leaves `commit_pending()` set, so
        // the next submission is a full modesetting commit. The flip across
        // the call is the only evidence the caller has.
        assert!(needed(false, true));
        assert!(!needed(false, false));
        assert!(!needed(true, true));
        // Already pending before the call: this frame was going to commit
        // anyway, so nothing is attributable to the toggle.
        assert!(!needed(true, false));
    }

    #[test]
    fn fullscreen_coverage_is_output_local_and_does_not_count_the_border() {
        use super::{OutputCoverage::*, output_coverage};
        use crate::backend::api::Geometry;
        let left = Geometry {
            x: -1920,
            y: 120,
            w: 1920,
            h: 1080,
            border: 0,
        };
        let at = |g| output_coverage(g, (0, 0), (2560, 1440));
        assert_eq!(output_coverage(left, (-1920, 120), (1920, 1080)), Covers);
        assert_eq!(at(left), Disjoint);
        assert_eq!(at(Geometry { border: 1, ..left }), Intersects);
        assert_eq!(at(Geometry { x: -1919, ..left }), Intersects);
        assert_eq!(at(Geometry { h: 0, ..left }), Unknown);
        let right = Geometry {
            x: 0,
            y: 0,
            w: 2560,
            h: 1440,
            border: 0,
        };
        assert_eq!(at(right), Covers);
        assert_eq!(
            at(Geometry {
                h: 1439,
                border: 1,
                ..right
            }),
            Intersects
        );
        assert_eq!(
            at(Geometry {
                x: -2,
                w: 2562,
                ..right
            }),
            Covers
        );
        assert_eq!(
            at(Geometry {
                x: i32::MIN,
                w: u32::MAX,
                ..right
            }),
            Covers
        );
        assert_eq!(
            at(Geometry {
                x: i32::MAX,
                w: u32::MAX,
                ..right
            }),
            Disjoint
        );
        assert_eq!(output_coverage(right, (0, 0), (0, 0)), Unknown);
    }

    #[test]
    fn scanout_waits_for_the_committed_view_at_the_right_size_and_origin() {
        use crate::backend::api::Geometry;
        let window = Geometry {
            x: 1920,
            y: 0,
            w: 2560,
            h: 1440,
            border: 0,
        };
        let eligible = |rect| super::scanout_rect_matches(window, rect, (1920, 0), (2560, 1440));
        assert!(eligible(Some((1920, 0, 2560, 1440))));
        for pending in [
            None,
            Some((1920, 0, 800, 600)),
            Some((1920, 0, 2559, 1440)),
            Some((1919, 0, 2560, 1440)),
            Some((0, 0, 4480, 1440)),
        ] {
            assert!(!eligible(pending));
        }
    }

    #[test]
    fn scanout_requires_matching_stack_order_to_skip_a_lower_client() {
        use super::{OutputCoverage::*, scanout_stack_obstructed};
        use crate::backend::common_define::WindowId;
        let client = WindowId::from_raw(1);
        let other = WindowId::from_raw(2);
        for overlap in [Covers, Intersects] {
            assert!(!scanout_stack_obstructed(
                &[other, client],
                client,
                true,
                |_| Some(overlap)
            ));
            assert!(scanout_stack_obstructed(
                &[client, other],
                client,
                true,
                |_| Some(overlap)
            ));
            assert!(scanout_stack_obstructed(
                &[other, client],
                client,
                false,
                |_| Some(overlap)
            ));
        }
        for elsewhere in [None, Some(Disjoint)] {
            assert!(!scanout_stack_obstructed(
                &[client, other],
                client,
                true,
                |_| elsewhere
            ));
        }
        assert!(scanout_stack_obstructed(
            &[other, client],
            client,
            true,
            |_| Some(Unknown)
        ));
        assert!(scanout_stack_obstructed(&[other], client, true, |_| None));
        assert!(scanout_stack_obstructed(
            &[client, client],
            client,
            true,
            |_| None
        ));
    }

    #[test]
    fn the_covering_window_is_the_one_the_user_can_see() {
        use super::covering_window_in;
        use crate::backend::common_define::WindowId;

        // `window_stack` is bottom-to-top: `raise_window` re-pushes at the
        // end and the hit test walks it in reverse. Searching from the front
        // returned the occluded window, so `client_asked_to_tear` read the
        // hint of the client nobody can see.
        let bottom = WindowId::from_raw(11);
        let top = WindowId::from_raw(22);
        let stack = [bottom, top];
        assert_eq!(covering_window_in(&stack, |_| true), Some(top));
        assert_eq!(
            covering_window_in(&stack, |win| win == bottom),
            Some(bottom)
        );
        assert_eq!(covering_window_in(&stack, |_| false), None);
        assert_eq!(covering_window_in(&[], |_| true), None);
    }

    #[test]
    fn latched_intent_survives_a_rebuild_for_an_output_that_is_still_there() {
        use super::{OutputLatchedIntent, carry_latched_intents};

        let intents = [
            OutputLatchedIntent {
                name: "DP-1".to_string(),
                hdr_requested: true,
                vrr_override: Some(true),
                configuration: None,
                client_gamma: None,
            },
            OutputLatchedIntent {
                name: "HDMI-A-1".to_string(),
                hdr_requested: false,
                vrr_override: None,
                configuration: None,
                client_gamma: None,
            },
            OutputLatchedIntent {
                name: "DP-2".to_string(),
                hdr_requested: true,
                vrr_override: None,
                configuration: None,
                client_gamma: None,
            },
        ];

        // A dock hotplug rebuilds KmsState wholesale. DP-1 is still there and
        // must keep the request the user latched; the new eDP-1 starts clean.
        let (carried, dropped) = carry_latched_intents(&intents, &["eDP-1", "DP-1", "HDMI-A-1"]);
        assert_eq!(
            carried
                .iter()
                .map(|(index, intent)| (*index, intent.name.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "DP-1"), (2, "HDMI-A-1")]
        );
        assert!(carried[0].1.hdr_requested);
        assert_eq!(carried[0].1.vrr_override, Some(true));

        // An output that is gone and carried something is logged, not lost
        // in silence; one that carried nothing is not worth a line.
        assert_eq!(dropped, vec!["DP-2"]);
        let (_, quiet) = carry_latched_intents(&intents[1..2], &[]);
        assert!(quiet.is_empty());
    }

    #[test]
    fn a_client_gamma_ramp_is_carried_across_a_rebuild_like_any_latched_intent() {
        use super::{ClientGammaRamp, OutputLatchedIntent, carry_latched_intents};

        // wlsunset at its night temperature sends the ramp once. The rebuild
        // resets GAMMA_LUT on the fresh CRTC, so the ramp has to travel with
        // the output, and losing it with the output is worth a log line.
        let night_light = OutputLatchedIntent {
            name: "DP-3".to_string(),
            hdr_requested: false,
            vrr_override: None,
            configuration: None,
            client_gamma: Some(ClientGammaRamp {
                gamma_size: 2,
                ramp: vec![0, 65_535, 0, 52_000, 0, 40_000],
            }),
        };
        let (carried, _) = carry_latched_intents(std::slice::from_ref(&night_light), &["DP-3"]);
        assert_eq!(carried[0].1.client_gamma, night_light.client_gamma);
        let (_, dropped) = carry_latched_intents(std::slice::from_ref(&night_light), &[]);
        assert_eq!(dropped, vec!["DP-3"]);

        // The rebuild snapshot takes both, and the restore replays both.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let snapshot = SOURCE
            .split_once("pub(super) fn latched_intents(")
            .expect("the rebuild snapshot exists")
            .1
            .split_once("pub(super) fn restore_latched_intents(")
            .expect("the restore follows the snapshot")
            .0;
        assert!(snapshot.contains("configuration: self.applied_output_configuration(index)"));
        assert!(snapshot.contains("client_gamma: output.client_gamma.clone()"));
        let restore = SOURCE
            .split_once("pub(super) fn restore_latched_intents(")
            .expect("the restore exists")
            .1
            .split_once("fn replay_output_configuration(")
            .expect("the configuration replay follows the restore")
            .0;
        assert!(restore.contains("self.replay_output_configuration(intents)"));
        assert!(
            restore.contains("self.set_gamma_for_output(*index, gamma.gamma_size, &gamma.ramp)")
        );
    }

    #[test]
    fn a_rebuild_gives_back_the_output_configuration_it_can_still_honour() {
        use super::{
            AppliedOutputConfiguration, OutputConfigurationReplay, OutputConfigurationState,
            plan_output_configuration_replay,
        };

        const DP_PREFERRED: (i32, i32, i32) = (2560, 1440, 59_951);
        const HDMI_PREFERRED: (i32, i32, i32) = (1920, 1080, 60_000);
        let applied = |preferred: (i32, i32, i32),
                       mode: (i32, i32, i32),
                       position: (i32, i32),
                       scale: f64,
                       wl_transform: i32| AppliedOutputConfiguration {
            state: OutputConfigurationState {
                mode,
                position,
                scale,
                wl_transform,
                dpms_on: true,
            },
            preferred_mode: Some(preferred),
            physical_size_mm: (600, 340),
        };
        // Applied through wlr-output-management: DP-1 at 144 Hz, scale 2,
        // rotated, placed right of HDMI-A-1.
        let previous = [
            (
                "DP-1",
                applied(DP_PREFERRED, (2560, 1440, 143_912), (1920, 0), 2.0, 1),
            ),
            (
                "HDMI-A-1",
                applied(HDMI_PREFERRED, HDMI_PREFERRED, (0, 0), 1.0, 0),
            ),
        ];
        // A VT switch back rebuilds both at the preferred mode, scale 1, no
        // transform and the auto layout.
        let fresh = [
            ("DP-1", applied(DP_PREFERRED, DP_PREFERRED, (0, 0), 1.0, 0)),
            (
                "HDMI-A-1",
                applied(HDMI_PREFERRED, HDMI_PREFERRED, (2560, 0), 1.0, 0),
            ),
        ];
        assert_eq!(
            plan_output_configuration_replay(&previous, &fresh),
            vec![
                (
                    "DP-1",
                    OutputConfigurationReplay {
                        mode: Some((2560, 1440, 143_912)),
                        position: Some((1920, 0)),
                        wl_transform: Some(1),
                        scale: Some(2.0),
                    }
                ),
                (
                    "HDMI-A-1",
                    OutputConfigurationReplay {
                        position: Some((0, 0)),
                        ..Default::default()
                    }
                ),
            ]
        );

        // A hotplug that adds an output keeps the fresh auto layout: the old
        // positions were valid for a different set of outputs.
        let with_dock = [
            fresh[0],
            fresh[1],
            (
                "eDP-1",
                applied(
                    (1920, 1200, 60_000),
                    (1920, 1200, 60_000),
                    (4480, 0),
                    1.0,
                    0,
                ),
            ),
        ];
        assert_eq!(
            plan_output_configuration_replay(&previous, &with_dock),
            vec![(
                "DP-1",
                OutputConfigurationReplay {
                    mode: Some((2560, 1440, 143_912)),
                    wl_transform: Some(1),
                    scale: Some(2.0),
                    ..Default::default()
                }
            )]
        );

        // Another monitor on the same connector, even one of the same size,
        // gets none of what was chosen for the old one, and the old layout
        // is not trusted around it either.
        for other_monitor in [
            applied((2560, 1440, 165_000), (2560, 1440, 165_000), (0, 0), 1.0, 0),
            applied((3840, 2160, 60_000), (3840, 2160, 60_000), (0, 0), 1.0, 0),
        ] {
            assert!(
                plan_output_configuration_replay(&previous, &[("DP-1", other_monitor), fresh[1]])
                    .is_empty()
            );
        }

        // Nothing was changed from what a rebuild produces: nothing to do.
        assert!(plan_output_configuration_replay(&fresh, &fresh).is_empty());
    }

    /// A stand-in compositor state that can host a `wl_output` global.
    struct OutputGlobalFixture;

    impl smithay::reexports::wayland_server::GlobalDispatch<WlOutput, ()> for OutputGlobalFixture {
        fn bind(
            _state: &mut Self,
            _handle: &smithay::reexports::wayland_server::DisplayHandle,
            _client: &smithay::reexports::wayland_server::Client,
            resource: smithay::reexports::wayland_server::New<WlOutput>,
            _global_data: &(),
            data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl smithay::reexports::wayland_server::Dispatch<WlOutput, ()> for OutputGlobalFixture {
        fn request(
            _state: &mut Self,
            _client: &smithay::reexports::wayland_server::Client,
            _resource: &WlOutput,
            _request: smithay::reexports::wayland_server::protocol::wl_output::Request,
            _data: &(),
            _handle: &smithay::reexports::wayland_server::DisplayHandle,
            _data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
        ) {
        }
    }

    #[test]
    fn a_replaced_output_withdraws_its_wl_output_global_then_destroys_it() {
        use super::OutputGlobal;
        use smithay::reexports::calloop::EventLoop;
        use smithay::reexports::wayland_server::Display;
        use smithay::reexports::wayland_server::backend::GlobalId;

        let mut event_loop: EventLoop<'static, OutputGlobalFixture> =
            EventLoop::try_new().expect("create test event loop");
        let display: Display<OutputGlobalFixture> = Display::new().expect("create test display");
        let handle = display.handle();
        let id = handle.create_global::<OutputGlobalFixture, WlOutput, ()>(4, ());
        let global_info = |id: &GlobalId| handle.backend_handle().global_info(id.clone());

        // Every KMS rebuild advertises a fresh generation of output globals,
        // so the output state that owns one must take it down again.
        let global = OutputGlobal {
            display: handle.clone(),
            id: id.clone(),
            event_loop: event_loop.handle(),
            removal_grace: std::time::Duration::ZERO,
        };
        assert!(!global_info(&id).expect("a live global").disabled);
        drop(global);

        // Withdrawn at once (every registry gets `global_remove`) but still
        // bindable, so a client whose bind raced the removal is not
        // disconnected with a protocol error.
        assert!(
            global_info(&id)
                .expect("a withdrawn global lingers for in-flight binds")
                .disabled
        );

        event_loop
            .dispatch(Some(std::time::Duration::ZERO), &mut OutputGlobalFixture)
            .expect("run the removal timer");
        assert!(
            global_info(&id).is_err(),
            "the withdrawn global is destroyed once its grace period ends"
        );

        // The constructor hands every global it creates to its output state
        // instead of dropping the id on the floor.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let constructor = SOURCE
            .split_once("pub(super) fn new(\n        session: &mut LibSeatSession,")
            .expect("the KMS constructor exists")
            .1
            .split_once("pub(super) fn render_if_needed(")
            .expect("the frame loop follows the constructor")
            .0;
        assert_eq!(constructor.matches(".create_global::<").count(), 1);
        assert!(constructor.contains("let wl_output_global = OutputGlobal {"));
        assert!(constructor.contains("_wl_output_global: wl_output_global,"));
    }

    #[test]
    fn disabled_scanout_leaves_live_surfaces_once_and_can_enter_again() {
        use crate::backend::wayland::state::JwmWaylandState;
        use crate::backend::wayland_udev::image_copy_capture::{
            authority_tests::App,
            wire_test_client::{Server, test_output},
        };
        use smithay::reexports::wayland_server::Resource;
        let mut server = Server::new();
        let output = test_output("DP-1");
        output.create_global::<JwmWaylandState>(&server.display.handle());
        server.state.outputs = vec![output.clone()];
        let mut app = App::new(&mut server);
        let surface = server.state.surface_for_window(app.window).unwrap();
        let wl_output = app.client.bind("wl_output", 4);
        server.roundtrip();
        app.client.events();
        let mut membership = vec![surface.downgrade()];
        let mut events = |server: &mut Server| {
            server.roundtrip();
            app.client
                .events()
                .into_iter()
                .filter(|event| event.sender == app.surface && event.args == [wl_output])
                .map(|event| event.opcode)
                .collect::<Vec<_>>()
        };
        output.enter(&surface);
        assert_eq!(events(&mut server), [0]);
        super::leave_output_surfaces(&server.state, &output, membership.drain(..));
        assert!(membership.is_empty());
        assert_eq!(events(&mut server), [1]);
        super::leave_output_surfaces(&server.state, &output, membership.drain(..));
        assert!(events(&mut server).is_empty());
        output.enter(&surface);
        assert_eq!(events(&mut server), [0]);
    }

    #[test]
    fn output_properties_use_edid_descriptors_and_numeric_fallbacks() {
        use crate::backend::api::{OutputIdentity, OutputInfo};
        let mut info = OutputInfo {
            id: crate::backend::common_define::OutputId(1),
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            refresh_rate: 60_000,
            transform: 0,
            hdr_capable: false,
            hdr_metadata: None,
            identity: OutputIdentity::connector_only("DP-1"),
            physical_width_mm: 600,
            physical_height_mm: 330,
            preferred_width: 1920,
            preferred_height: 1080,
            preferred_refresh_mhz: 60_000,
        };
        info.identity.serial_number = Some(0);
        let unknown = super::panel_properties(&info);
        assert_eq!(unknown.make, "Unknown");
        assert_eq!(unknown.model, "Unknown");
        assert_eq!(unknown.serial_number, "Unknown");
        info.identity.vendor = Some("JWM".into());
        info.identity.product_code = Some(0xAB);
        info.identity.serial_number = Some(42);
        let numeric = super::panel_properties(&info);
        assert_eq!(numeric.make, "JWM");
        assert_eq!(numeric.model, "00AB");
        assert_eq!(numeric.serial_number, "42");
        info.identity.monitor_name = Some("Panel 1".into());
        info.identity.monitor_serial = Some("SN-01".into());
        let text = super::panel_properties(&info);
        assert_eq!(text.model, "Panel 1");
        assert_eq!(text.serial_number, "SN-01");
        assert_eq!((text.size.w, text.size.h), (600, 330));
    }

    #[test]
    fn hotplug_keeps_a_custom_mode_only_on_a_compatible_panel() {
        use super::output_can_survive_hotplug;
        use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
        let preferred = Mode {
            size: (1920, 1080).into(),
            refresh: 74_993,
        };
        let selected = Mode {
            size: (1280, 720).into(),
            refresh: 59_940,
        };
        let panel = |width: i32| {
            let output = Output::new(
                "DP-1".to_string(),
                PhysicalProperties {
                    size: (width, 300).into(),
                    subpixel: Subpixel::Unknown,
                    make: "test".into(),
                    model: "test".into(),
                    serial_number: "test".into(),
                },
            );
            output.set_preferred(preferred);
            output.add_mode(selected);
            output.change_current_state(Some(preferred), None, None, None);
            output
        };
        let current = panel(600);
        current.change_current_state(Some(selected), None, None, Some((200, 50).into()));
        assert!(output_can_survive_hotplug(&current, &panel(600)));
        assert!(!output_can_survive_hotplug(&current, &panel(700)));
        let changed = panel(600);
        changed.set_preferred(selected);
        assert!(!output_can_survive_hotplug(&current, &changed));
        let missing = panel(600);
        missing.delete_mode(selected);
        assert!(!output_can_survive_hotplug(&current, &missing));
    }

    #[test]
    fn a_capture_no_render_pass_will_reach_is_failed_instead_of_left_queued() {
        use super::{QueuedCaptureDisposition, queued_capture_disposition};
        use smithay::output::{Output, PhysicalProperties, Subpixel};

        let output = |name: &str| {
            Output::new(
                name.to_string(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "test".into(),
                    model: "test".into(),
                    serial_number: "test".into(),
                },
            )
        };
        let lit = output("DP-1");
        let dark = output("HDMI-A-1");
        // Same connector name, previous KmsState generation: a client still
        // bound to the withdrawn global resolves to this one.
        let replaced = output("DP-1");
        let live = [(&lit, true), (&dark, false)];

        assert_eq!(
            queued_capture_disposition(&lit, live),
            QueuedCaptureDisposition::Fulfill
        );
        assert_eq!(
            queued_capture_disposition(&dark, live),
            QueuedCaptureDisposition::FailDark
        );
        assert_eq!(
            queued_capture_disposition(&replaced, live),
            QueuedCaptureDisposition::FailGone
        );

        // The drain runs ahead of the frame loop's early return: a dark
        // desktop needs no frame, and the capture must be answered anyway.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let body = SOURCE
            .split_once("pub(super) fn render_if_needed(")
            .expect("the frame loop exists")
            .1
            .split_once("pub(super) fn on_vblank(")
            .expect("the frame loop ends before `on_vblank`")
            .0;
        let drain = body
            .find("self.fail_unservable_output_captures(&state.soft_disabled_outputs);")
            .expect("the frame loop fails unservable captures");
        let early_return = body.find("return;").expect("the frame loop's early return");
        assert!(drain < early_return);
    }

    #[test]
    fn toplevel_capture_pixel_conversion_preserves_alpha_padding_and_tails() {
        use smithay::reexports::wayland_server::protocol::wl_shm::Format;
        use smithay::wayland::shm::BufferData;
        for width in 1..=19 {
            for format in [Format::Argb8888, Format::Xrgb8888] {
                for (offset, padding) in [(0, 0), (1, 3), (7, 17)] {
                    let stride = width * 4 + padding;
                    let data = BufferData {
                        offset,
                        stride,
                        width,
                        height: 3,
                        format,
                    };
                    let size = (offset + 2 * stride + width * 4) as usize;
                    let layout = super::toplevel_shm_layout((width, 3), &data, size).unwrap();
                    let src = (0..width * 4 * 3)
                        .map(|n| (n * 53 + 7) as u8)
                        .collect::<Vec<_>>();
                    let mut actual = vec![0x5a; size + 16];
                    let mut expected = actual.clone();
                    for (index, pixel) in src.chunks_exact(4).enumerate() {
                        let row = index / width as usize;
                        let col = index % width as usize;
                        let dst = offset as usize + row * stride as usize + col * 4;
                        let alpha = if format == Format::Argb8888 {
                            pixel[3]
                        } else {
                            255
                        };
                        expected[dst..dst + 4]
                            .copy_from_slice(&[pixel[2], pixel[1], pixel[0], alpha]);
                    }
                    // SAFETY: checked exact layout, separate source and destination buffers.
                    unsafe { super::write_toplevel_pixels(actual.as_mut_ptr(), &layout, &src) };
                    assert_eq!(actual, expected, "width={width} {format:?} offset={offset}");
                }
            }
        }
    }

    #[test]
    fn toplevel_capture_shm_requires_exact_complete_supported_buffer() {
        use smithay::reexports::wayland_server::protocol::wl_shm::Format;
        use smithay::wayland::shm::BufferData;
        let data = BufferData {
            offset: 8,
            width: 4,
            height: 2,
            stride: 20,
            format: Format::Xrgb8888,
        };
        let layout = super::toplevel_shm_layout((4, 2), &data, 44).unwrap();
        assert!(layout.opaque);
        assert!(super::toplevel_shm_layout((4, 2), &data, 43).is_none());
        assert!(super::toplevel_shm_layout((3, 2), &data, 100).is_none());
        assert!(super::toplevel_shm_layout((5, 2), &data, 100).is_none());
        assert!(
            super::toplevel_shm_layout((4, 2), &BufferData { offset: -1, ..data }, 100).is_none()
        );
        assert!(
            super::toplevel_shm_layout((4, 2), &BufferData { stride: -1, ..data }, 100).is_none()
        );
        assert!(
            super::toplevel_shm_layout((4, 2), &BufferData { stride: 15, ..data }, 100).is_none()
        );
        assert!(
            super::toplevel_shm_layout(
                (4, 2),
                &BufferData {
                    format: Format::Rgb565,
                    ..data
                },
                100
            )
            .is_none()
        );
        assert!(
            !super::toplevel_shm_layout(
                (4, 2),
                &BufferData {
                    format: Format::Argb8888,
                    ..data
                },
                44
            )
            .unwrap()
            .opaque
        );
        assert!(super::toplevel_shm_layout((0, 2), &data, 100).is_none());
    }

    #[test]
    fn a_frame_failed_by_its_gone_source_is_not_counted_as_a_render_failure() {
        use super::{ImageCaptureFailureReason, KmsState};
        use crate::backend::wayland::state::CaptureCounters;
        use std::sync::{Arc, Mutex};

        // A captured window closed (or its output was unplugged) while a frame
        // was queued: the stream ended, nothing failed to render.
        let counters = Arc::new(Mutex::new(CaptureCounters::default()));
        KmsState::note_image_capture_frame_failed(
            Some(&counters),
            ImageCaptureFailureReason::Stopped,
        );
        {
            let counters = counters.lock().expect("counters lock");
            assert_eq!(counters.image_copy_render_failed_total, 0);
            assert_eq!(counters.image_copy_failed_total, 1);
            assert_eq!(
                counters.last_failure_reason.as_deref(),
                Some("image-copy capture source gone")
            );
        }

        // A frame the renderer could not fill is still a render failure.
        KmsState::note_image_capture_frame_failed(
            Some(&counters),
            ImageCaptureFailureReason::Unknown,
        );
        let counters = counters.lock().expect("counters lock");
        assert_eq!(counters.image_copy_render_failed_total, 1);
        assert_eq!(counters.image_copy_failed_total, 1);
        assert_eq!(
            counters.last_failure_reason.as_deref(),
            Some("image-copy render-drain failure")
        );
        drop(counters);

        // Without counters (no capture globals) there is nothing to count.
        KmsState::note_image_capture_frame_failed(None, ImageCaptureFailureReason::Stopped);
    }

    #[test]
    fn a_screencopy_frame_of_a_gone_output_is_not_counted_as_a_render_failure() {
        use super::{KmsState, QueuedCaptureDisposition};
        use crate::backend::wayland::state::CaptureCounters;
        use std::sync::{Arc, Mutex};

        // `grim --watch` on an output that was unplugged while a frame was
        // queued: the stream ended, nothing failed to render.
        let counters = Arc::new(Mutex::new(CaptureCounters::default()));
        KmsState::note_screencopy_frame_failed(Some(&counters), QueuedCaptureDisposition::FailGone);
        {
            let counters = counters.lock().expect("counters lock");
            assert_eq!(counters.screencopy_render_failed_total, 0);
            assert_eq!(counters.screencopy_failed_total, 1);
            assert_eq!(
                counters.last_failure_reason.as_deref(),
                Some("screencopy capture source gone")
            );
        }

        // A dark output stays a render failure, as it does for image-copy.
        KmsState::note_screencopy_frame_failed(Some(&counters), QueuedCaptureDisposition::FailDark);
        {
            let counters = counters.lock().expect("counters lock");
            assert_eq!(counters.screencopy_render_failed_total, 1);
            assert_eq!(counters.screencopy_failed_total, 1);
            assert_eq!(
                counters.last_failure_reason.as_deref(),
                Some("screencopy render-drain failure")
            );
        }

        // Without counters (no capture globals) there is nothing to count.
        KmsState::note_screencopy_frame_failed(None, QueuedCaptureDisposition::FailGone);

        // The drain counts each screencopy frame by its disposition.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let drain = SOURCE
            .split_once("fn fail_unservable_output_captures(")
            .expect("the unservable-capture drain exists")
            .1
            .split_once("\n    fn ")
            .expect("the drain ends")
            .0;
        let counted = format!(
            "Self::{}(counters, frame_disposition);",
            "note_screencopy_frame_failed"
        );
        assert!(drain.contains(&format!("{counted}\n                frame.frame.failed();")));
        assert!(!drain.contains(&format!("Self::{}(", "note_screencopy_render_failed")));
    }

    #[test]
    fn presentation_period_is_per_output_and_only_for_known_synchronous_flips() {
        use super::{FrameSubmission::*, Refresh, presentation_refresh, refresh_timing_for_mode};
        use std::time::Duration;

        let period = |refresh| {
            refresh_timing_for_mode(smithay::output::Mode {
                size: (1280, 768).into(),
                refresh,
            })
            .0
        };
        for (rate, ns) in [
            (74_993, 13_334_577),
            (59_870, 16_702_856),
            (240_000, 4_166_666),
        ] {
            let expected = Refresh::Fixed(Duration::from_nanos(ns));
            for submission in [Synchronous, AsyncFallback(libc::EINVAL)] {
                assert_eq!(
                    presentation_refresh(period(rate), submission, true),
                    expected
                );
                assert_eq!(
                    presentation_refresh(period(rate), submission, false),
                    Refresh::Unknown
                );
            }
            for submission in [AsyncAccepted, Deferred] {
                assert_eq!(
                    presentation_refresh(period(rate), submission, true),
                    Refresh::Unknown
                );
            }
        }
        // No invented 16 ms fallback or wrapping of the 32-bit wire field.
        for missing in [period(0), period(1), Some(Duration::ZERO)] {
            assert_eq!(
                presentation_refresh(missing, Synchronous, true),
                Refresh::Unknown
            );
        }
    }

    #[test]
    fn presentation_period_requires_a_confirmed_fixed_mode_after_each_transition() {
        let mut vrr = super::VrrApplyRecord::new(false);
        assert!(!vrr.confirmed_fixed());
        vrr.presented(true, || Some(false));
        assert!(vrr.confirmed_fixed());
        vrr.record(true, Some(false));
        assert!(!vrr.confirmed_fixed());
        vrr.presented(true, || None);
        assert!(!vrr.confirmed_fixed());
        vrr.presented(true, || Some(true));
        assert!(!vrr.confirmed_fixed());
        vrr.record(false, Some(true));
        vrr.presented(false, || Some(false));
        assert!(!vrr.confirmed_fixed());
        vrr.presented(true, || Some(false));
        assert!(vrr.confirmed_fixed());
        vrr.new_mode();
        assert!(!vrr.confirmed_fixed());
    }

    #[test]
    fn refresh_only_change_excludes_rollback_resize_and_unknown_rates() {
        use super::refresh_only_change;
        use smithay::output::Mode;

        let mode = |w, refresh| Mode {
            size: (w, 1080).into(),
            refresh,
        };
        let previous = mode(1920, 60_000);
        let high = mode(1920, 240_000);
        assert!(refresh_only_change(Some(previous), high));
        assert!(refresh_only_change(Some(high), previous));
        assert!(!refresh_only_change(None, high));
        assert!(!refresh_only_change(Some(previous), previous));
        assert!(!refresh_only_change(Some(previous), mode(2560, 144_000)));
        assert!(!refresh_only_change(Some(previous), mode(1920, 0)));
        assert!(!refresh_only_change(Some(mode(1920, 0)), high));
    }

    #[test]
    fn a_modeset_retimes_frame_callbacks_and_presentation_feedback() {
        use super::refresh_timing_for_mode;
        use smithay::output::Mode;
        use std::time::Duration;

        let timing = |refresh| {
            refresh_timing_for_mode(Mode {
                size: (2560, 1440).into(),
                refresh,
            })
        };
        let sixty = Duration::from_nanos(16_666_666);
        assert_eq!(timing(60_000), (Some(sixty), sixty));
        let one_forty_four = Duration::from_nanos(6_944_444);
        assert_eq!(timing(144_000), (Some(one_forty_four), one_forty_four));
        assert_eq!(timing(0), (None, Duration::from_millis(16)));

        // Both the modeset and its previous-mode rollback re-derive the
        // timing; wp_presentation reported the boot-time refresh otherwise.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let configure = SOURCE
            .split_once("fn configure_output_with_modeset_policy(")
            .expect("the modeset path exists")
            .1
            .split_once("fn wrap_compositor_texture(")
            .expect("the modeset path ends before the texture wrapper")
            .0;
        assert!(configure.contains(".adopt_mode_timing(WlMode::from(m));"));
        assert!(configure.contains(".adopt_mode_timing(WlMode::from(prev));"));
    }

    #[test]
    fn the_gamma_takeover_clears_the_crtc_pair_in_one_request() {
        use super::client_gamma_ready_to_write;

        // A pending ramp waits for both stages to leave: GAMMA_LUT is the
        // same hardware table, and a CTM must never scan out without it.
        assert!(client_gamma_ready_to_write(true, false, false));
        assert!(!client_gamma_ready_to_write(true, true, false));
        assert!(!client_gamma_ready_to_write(true, false, true));
        assert!(!client_gamma_ready_to_write(false, false, false));

        // Neither the takeover nor the compositor disable clears the pair as
        // two single-property commits any more.
        const SOURCE: &str = include_str!("udev_kms.rs");
        let section = |start: &str, end: &str| {
            SOURCE
                .split_once(start)
                .expect("section start")
                .1
                .split_once(end)
                .expect("section end")
                .0
        };
        let per_property = [
            format!("self.{}(", "uninstall_ctm"),
            format!("self.{}(", "uninstall_gamma_lut"),
        ];
        for body in [
            section(
                "pub(super) fn set_gamma_for_output(",
                "fn write_legacy_gamma(",
            ),
            section(
                "pub(super) fn disable_color_pipeline(",
                "fn apply_scanout_color_goals(",
            ),
        ] {
            assert!(body.contains("OutputScanoutColorGoal::CLEAR"));
            for needle in &per_property {
                assert!(!body.contains(needle.as_str()), "{needle} splits the pair");
            }
        }

        // A failed teardown still hands the CRTC to the client, so the next
        // frame retries the clear instead of re-installing the pair.
        let takeover = section(
            "pub(super) fn set_gamma_for_output(",
            "fn write_legacy_gamma(",
        );
        let failure = takeover
            .split_once("OutputScanoutColorGoal::CLEAR")
            .expect("the takeover clears the pair")
            .1
            .split_once("return Err(error);")
            .expect("the failed clear returns its error")
            .0;
        assert!(failure.contains("output.legacy_gamma_override = client_gamma.is_some();"));
        assert!(failure.contains("output.client_gamma_pending = client_gamma.is_some();"));
    }

    #[test]
    fn the_hdr_gate_evidence_answers_what_the_frame_loop_answers() {
        use super::hdr_gate_linear_tail_safe as gate;

        // The frame loop stages the migratable classes before deciding and
        // reads the *committed* plan. A raw plan has an ordinary desktop
        // cursor as `ExternalAssembly`, so reading it directly made the IPC
        // report say `linear_tail_unsafe` on every output at the same moment
        // the loop was asserting HDR — and, because that refusal precedes
        // them, masked every momentary reason after it.
        assert!(gate(true, true, false, true));
        // Already safe without staging: still safe.
        assert!(gate(true, false, true, false));
        // A blocker staging cannot migrate — a session lock — is unsafe
        // either way.
        assert!(!gate(true, true, false, false));
        // Without the scene-linear target there is nothing to stage into.
        assert!(!gate(true, false, false, true));
        // And the compositor's own tail verdict is a veto.
        assert!(!gate(false, true, true, true));
    }

    #[test]
    fn the_enable_plan_signals_bt2020_and_leaves_the_crtc_stages_alone() {
        // The signalling request carries Colorspace and HDR_OUTPUT_METADATA
        // together and nothing else: the CRTC colour stages belong to
        // `apply_scanout_color_goals`, and putting them in the same request
        // would make an enable able to disturb the delivery route.
        let handles = ScanoutColorPropertyHandles {
            degamma_lut: Some(11),
            gamma_lut: Some(12),
            ctm: Some(13),
            colorspace: Some(14),
            colorspace_bt2020_rgb: Some(9),
            hdr_output_metadata: Some(15),
        };
        let plan = [AtomicColorOutputPlan {
            crtc: 40,
            connector: 41,
            handles,
            target: ScanoutColorTarget {
                degamma_lut: None,
                ctm: None,
                gamma_lut: None,
                colorspace: Some(9),
                hdr_output_metadata: Some(77),
            },
        }];
        let assignments = build_atomic_color_request(&plan).expect("enable plan");
        assert_eq!(
            assignments,
            vec![
                AtomicColorAssignment {
                    object: 41,
                    property: 14,
                    value: 9,
                },
                AtomicColorAssignment {
                    object: 41,
                    property: 15,
                    value: 77,
                },
            ]
        );

        // Clearing targets the neutral Default colorspace and a zero blob, on
        // the same two properties, so a withdrawal cannot leave the sink
        // told BT.2020 with no metadata behind it.
        let clear = [AtomicColorOutputPlan {
            crtc: 40,
            connector: 41,
            handles,
            target: ScanoutColorTarget {
                degamma_lut: None,
                ctm: None,
                gamma_lut: None,
                colorspace: Some(0),
                hdr_output_metadata: Some(0),
            },
        }];
        let assignments = build_atomic_color_request(&clear).expect("clear plan");
        assert_eq!(assignments.len(), 2);
        assert!(assignments.iter().all(|a| a.value == 0));
    }

    /// A fullscreen tearing client on a live, capable output — the one shape
    /// where every clause is satisfied. Each test below spoils exactly one
    /// field, so a blocker's precedence is visible rather than incidental.
    fn tearing_ready() -> PresentationEvidence {
        PresentationEvidence {
            vrr_configured: true,
            vrr_supported_without_modeset: true,
            tearing_control_enabled: true,
            client_asked_to_tear: true,
            driver_supports_async_flip: true,
            fullscreen_client_covers_output: true,
            lock_covers_output: false,
            composited_frame_required: false,
            color_delivery_retry_required: false,
            commit_pending: false,
            output_presenting: true,
            submission_supports_async_flip: true,
            allow_async_flip: true,
            vrr_override: None,
        }
    }

    #[test]
    fn cross_device_scanout_is_a_submission_limit_independent_of_vrr() {
        for driver in [false, true] {
            let evidence = PresentationEvidence {
                driver_supports_async_flip: driver,
                submission_supports_async_flip: super::async_submission_available(true, true),
                ..tearing_ready()
            };
            let plan = presentation_plan(&evidence);
            assert!(plan.vrr);
            assert_eq!(
                plan.blocker,
                Some(super::PresentationBlocker::SubmissionCannotRequestAsyncFlip)
            );
        }
        assert!(!super::async_submission_available(false, false));
        assert!(super::async_submission_available(true, false));
    }

    #[test]
    fn retained_vrr_probes_distinguish_unknown_modeset_and_fixed_connectors() {
        use super::{VrrProbe, classify_vrr_probe};
        use smithay::backend::drm::VrrSupport::*;
        assert_eq!(
            classify_vrr_probe(Some(Supported), true, true),
            VrrProbe::Switchable
        );
        for property in [false, true] {
            assert_eq!(
                classify_vrr_probe(Some(NotSupported), true, property),
                VrrProbe::FixedRate
            );
            for support in [None, Some(RequiresModeset)] {
                assert_eq!(
                    classify_vrr_probe(support, true, property),
                    VrrProbe::Unknown
                );
            }
            assert_eq!(
                classify_vrr_probe(Some(NotSupported), false, property),
                VrrProbe::Unknown
            );
        }
        assert_eq!(
            classify_vrr_probe(Some(Supported), true, false),
            VrrProbe::Unknown
        );
    }

    #[test]
    fn tearing_is_refused_for_one_named_reason_at_a_time() {
        use super::PresentationBlocker as B;

        // With every clause satisfied — including a submission path that
        // could ask for an async flip — the frame tears and nothing is
        // reported. Every case below spoils exactly one field.
        let ready = presentation_plan(&tearing_ready());
        assert_eq!(
            presentation_plan(&PresentationEvidence {
                allow_async_flip: false,
                ..tearing_ready()
            })
            .blocker,
            Some(B::AsyncFlipDisabled)
        );
        assert_eq!(ready.blocker, None);

        let spoil = |mutate: fn(&mut PresentationEvidence)| {
            let mut evidence = tearing_ready();
            mutate(&mut evidence);
            presentation_plan(&evidence).blocker
        };

        // Hardware and configuration are tested before content, so a
        // permanently incapable output reports the same reason whatever is
        // on screen.
        assert_eq!(
            spoil(|e| e.output_presenting = false),
            Some(B::OutputNotPresenting)
        );
        assert_eq!(
            spoil(|e| e.tearing_control_enabled = false),
            Some(B::TearingControlDisabled)
        );
        assert_eq!(
            spoil(|e| e.submission_supports_async_flip = false),
            Some(B::SubmissionCannotRequestAsyncFlip)
        );
        assert_eq!(
            spoil(|e| e.client_asked_to_tear = false),
            Some(B::NoClientAskedToTear)
        );
        assert_eq!(
            spoil(|e| e.fullscreen_client_covers_output = false),
            Some(B::CompositedFrameRequired)
        );
        // And the same blocker for a frame that needs composition even
        // though a fullscreen client does cover the output — a cursor, an
        // overlay, an effect. An async flip is primary-plane-only.
        assert_eq!(
            spoil(|e| e.composited_frame_required = true),
            Some(B::CompositedFrameRequired)
        );
        // A colour-delivery retry needs one guaranteed swapchain commit; a
        // tearing flip must never be allowed to defeat it.
        assert_eq!(
            spoil(|e| e.color_delivery_retry_required = true),
            Some(B::ColorDeliveryRetryPending)
        );
        // Pending surface state means the next submission takes Smithay's
        // modesetting `commit` branch, where an async flip does not apply.
        assert_eq!(
            spoil(|e| e.commit_pending = true),
            Some(B::ModesetCommitPending)
        );
        // An async commit on a driver without the capability is rejected,
        // and the render loop reads a rejected queue as a device fault.
        assert_eq!(
            spoil(|e| e.driver_supports_async_flip = false),
            Some(B::DriverCannotFlipAsync)
        );
    }

    #[test]
    fn a_permanently_impossible_flip_reports_the_permanent_reason_whatever_is_on_screen() {
        use super::PresentationBlocker as B;

        // Legacy KMS cannot request an atomic asynchronous flip.
        let mut incapable = tearing_ready();
        incapable.submission_supports_async_flip = false;
        for spoil in [
            |e: &mut PresentationEvidence| e.client_asked_to_tear = false,
            |e: &mut PresentationEvidence| e.composited_frame_required = true,
            |e: &mut PresentationEvidence| e.fullscreen_client_covers_output = false,
            |e: &mut PresentationEvidence| e.color_delivery_retry_required = true,
            |e: &mut PresentationEvidence| e.commit_pending = true,
            |e: &mut PresentationEvidence| e.driver_supports_async_flip = false,
        ] {
            let mut evidence = incapable;
            spoil(&mut evidence);
            let plan = presentation_plan(&evidence);
            assert!(plan.blocker.is_some());
            assert!(
                matches!(
                    plan.blocker,
                    Some(B::SubmissionCannotRequestAsyncFlip | B::DriverCannotFlipAsync)
                ),
                "content must not mask the permanent reason: {:?}",
                plan.blocker
            );
        }

        // Only the two reasons that make the question moot come first: a
        // dark output, and a protocol global nobody could have asked
        // through.
        let mut dark = incapable;
        dark.output_presenting = false;
        assert_eq!(
            presentation_plan(&dark).blocker,
            Some(B::OutputNotPresenting)
        );
        let mut disabled = incapable;
        disabled.tearing_control_enabled = false;
        assert_eq!(
            presentation_plan(&disabled).blocker,
            Some(B::TearingControlDisabled)
        );
    }

    #[test]
    fn blocker_precedence_names_the_condition_a_user_can_act_on_first() {
        use super::PresentationBlocker as B;

        // A dark output reports being dark, not the six other things that
        // are also true of it.
        let mut off = tearing_ready();
        off.output_presenting = false;
        off.client_asked_to_tear = false;
        off.driver_supports_async_flip = false;
        assert_eq!(
            presentation_plan(&off).blocker,
            Some(B::OutputNotPresenting)
        );
        assert!(
            !presentation_plan(&off).vrr,
            "a dark output keeps no adaptive refresh rate"
        );

        // With the protocol global off, "nobody asked" is not the useful
        // answer: nobody *could* ask.
        let mut disabled = tearing_ready();
        disabled.tearing_control_enabled = false;
        disabled.client_asked_to_tear = false;
        assert_eq!(
            presentation_plan(&disabled).blocker,
            Some(B::TearingControlDisabled)
        );
    }

    #[test]
    fn vrr_follows_the_content_and_nothing_else_on_screen() {
        // A fullscreen client covering a live, capable output gets an
        // adaptive refresh rate whether or not it asked to tear — the two
        // mechanisms read overlapping evidence but answer different
        // questions.
        let mut quiet = tearing_ready();
        quiet.client_asked_to_tear = false;
        assert!(presentation_plan(&quiet).vrr);
        assert!(presentation_plan(&tearing_ready()).vrr);

        let denies = |mutate: fn(&mut PresentationEvidence)| {
            let mut evidence = tearing_ready();
            mutate(&mut evidence);
            !presentation_plan(&evidence).vrr
        };
        // A desktop with no fullscreen client does not: VRR on a static
        // screen makes some panels flicker.
        assert!(denies(|e| e.fullscreen_client_covers_output = false));
        assert!(denies(|e| e.output_presenting = false));
        assert!(denies(|e| e.vrr_configured = false));
        // RequiresModeset does not count as supported: Smithay's `use_vrr`
        // falls back to a modesetting test commit there and leaves the
        // surface with pending state, turning the next frame into a full
        // commit.
        assert!(denies(|e| e.vrr_supported_without_modeset = false));

        // But a cursor moving over the game is not a reason to renegotiate
        // the refresh rate — and each change costs a mode-size dumb buffer
        // and a test commit, so an auto-hiding cursor would pay it twice a
        // cycle. Same for a colour-delivery retry, which forces composition
        // and says nothing about refresh.
        let mut composited = tearing_ready();
        composited.composited_frame_required = true;
        assert!(presentation_plan(&composited).vrr);
        assert!(presentation_plan(&composited).blocker.is_some());
        let mut retrying = tearing_ready();
        retrying.color_delivery_retry_required = true;
        assert!(presentation_plan(&retrying).vrr);
    }

    #[test]
    fn lock_replaces_fullscreen_content_without_disabling_the_output() {
        let mut game = tearing_ready();
        assert!(presentation_plan(&game).vrr);
        game.lock_covers_output = true;
        let locked = presentation_plan(&game);
        assert!(!locked.vrr);
        assert_eq!(
            locked.blocker,
            Some(super::PresentationBlocker::CompositedFrameRequired)
        );
        game.vrr_override = Some(true);
        assert!(presentation_plan(&game).vrr);
        game.vrr_override = None;
        game.lock_covers_output = false;
        assert!(presentation_plan(&game).vrr);
    }

    #[test]
    fn an_explicit_vrr_request_survives_the_next_frame_but_not_the_hardware() {
        // The content policy owns VRR, so an explicit request has to be an
        // override the policy reads — otherwise the very next rendered frame
        // recomputes it and undoes the request, which is the same
        // silently-successful call the raw property write used to produce.
        let mut desktop = tearing_ready();
        desktop.fullscreen_client_covers_output = false;
        assert!(!presentation_plan(&desktop).vrr);
        desktop.vrr_override = Some(true);
        assert!(presentation_plan(&desktop).vrr);

        // It overrides the content half in both directions...
        let mut game = tearing_ready();
        game.vrr_override = Some(false);
        assert!(!presentation_plan(&game).vrr);

        // ...and neither direction can force it past the hardware or onto an
        // output that is not presenting.
        let mut incapable = tearing_ready();
        incapable.vrr_override = Some(true);
        incapable.vrr_supported_without_modeset = false;
        assert!(!presentation_plan(&incapable).vrr);
        let mut dark = tearing_ready();
        dark.vrr_override = Some(true);
        dark.output_presenting = false;
        assert!(!presentation_plan(&dark).vrr);

        // An override also does not disable the switch: config off plus an
        // explicit on is an explicit on.
        let mut unconfigured = tearing_ready();
        unconfigured.vrr_configured = false;
        assert!(!presentation_plan(&unconfigured).vrr);
        unconfigured.vrr_override = Some(true);
        assert!(presentation_plan(&unconfigured).vrr);
    }

    #[test]
    fn every_blocker_has_a_distinct_stable_wire_name() {
        use super::PresentationBlocker as B;

        let all = [
            B::OutputNotPresenting,
            B::TearingControlDisabled,
            B::NoClientAskedToTear,
            B::CompositedFrameRequired,
            B::ColorDeliveryRetryPending,
            B::VrrChangePending,
            B::ModesetCommitPending,
            B::DriverCannotFlipAsync,
            B::SubmissionCannotRequestAsyncFlip,
            B::AsyncFlipDisabled,
            B::NoMatchingPrimary,
            B::PlaneStateChanged,
            B::AsyncFlipRejected,
            B::AsyncCompletionTimeout,
            B::FrameNotSubmitted,
            B::SubmissionDeferred,
        ];
        let mut names: Vec<&str> = all.iter().map(|b| b.wire_name()).collect();
        names.sort_unstable();
        let unique = names.len();
        names.dedup();
        assert_eq!(names.len(), unique, "two blockers share a wire name");
        assert!(
            names.iter().all(|name| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            }),
            "{names:?}"
        );
    }

    #[test]
    fn direct_scanout_requires_an_actual_primary_plane_assignment() {
        assert!(client_direct_scanout_presented(true, true));
        assert!(!client_direct_scanout_presented(true, false));
        assert!(!client_direct_scanout_presented(false, true));
        assert!(!client_direct_scanout_presented(false, false));
    }

    #[test]
    fn primary_fallback_only_names_causes_known_to_the_renderer() {
        use super::primary_fallback_reason as reason;
        use smithay::backend::renderer::element::{
            RenderElementPresentationState::Rendering, RenderingReason::*,
        };
        assert_eq!(reason(false, None), "primary_buffer_unavailable");
        assert_eq!(reason(true, None), "primary_not_visible");
        assert_eq!(
            reason(true, Some(Rendering { reason: None })),
            "primary_composited"
        );
        assert_eq!(
            reason(
                true,
                Some(Rendering {
                    reason: Some(FormatUnsupported)
                })
            ),
            "primary_format_unsupported"
        );
        assert_eq!(
            reason(
                true,
                Some(Rendering {
                    reason: Some(ScanoutFailed)
                })
            ),
            "primary_scanout_failed"
        );
    }

    #[test]
    fn zero_copy_feedback_requires_one_visible_direct_root() {
        use smithay::backend::renderer::element::{
            Id, RenderElementPresentationState as State, RenderElementState, RenderElementStates,
        };
        let root = Id::new();
        let other = Id::new();
        let mut states = RenderElementStates::default();
        let element = |visible_area, presentation_state| RenderElementState {
            visible_area,
            presentation_state,
            needs_capture: false,
        };
        assert!(!super::exclusive_zero_copy(&states, &root));
        for state in [
            element(0, State::ZeroCopy),
            element(0, State::Skipped),
            element(80, State::Rendering { reason: None }),
        ] {
            states.states.insert(root.clone(), state);
            assert!(!super::exclusive_zero_copy(&states, &root));
        }
        states
            .states
            .insert(root.clone(), element(80, State::ZeroCopy));
        states
            .states
            .insert(other.clone(), element(0, State::Skipped));
        assert!(super::exclusive_zero_copy(&states, &root));
        assert!(!super::exclusive_zero_copy(&states, &other));
        for state in [State::Rendering { reason: None }, State::ZeroCopy] {
            states.states.insert(other.clone(), element(1, state));
            assert!(!super::exclusive_zero_copy(&states, &root));
        }
    }

    #[test]
    fn trustworthy_retry_temporarily_forces_a_composited_frame() {
        use smithay::backend::allocator::Fourcc;
        let client = Some(Fourcc::Xrgb8888);
        let swapchain = Fourcc::Argb8888;
        assert!(direct_scanout_allowed_for_color_retry(true, false));
        assert!(!direct_scanout_allowed_for_color_retry(true, true));
        assert!(!direct_scanout_allowed_for_color_retry(false, false));

        assert_eq!(
            frame_flags_for_color_delivery(true, false, client, swapchain),
            FrameFlags::empty(),
            "retry must disable every KMS plane fast path"
        );
        assert_eq!(
            frame_flags_for_color_delivery(false, true, None, swapchain),
            FrameFlags::empty(),
            "manual surfaces must not bypass a rejected direct-scanout policy"
        );
        assert_eq!(
            frame_flags_for_color_delivery(false, false, None, swapchain),
            FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        );
        assert_eq!(
            frame_flags_for_color_delivery(false, true, client, swapchain),
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
        );
        assert!(
            frame_flags_for_color_delivery(false, true, client, swapchain)
                .intersects(FrameFlags::ALLOW_SCANOUT)
        );
        for format in [Fourcc::Xrgb2101010, Fourcc::Nv12, Fourcc::Xrgb16161616f] {
            assert!(
                frame_flags_for_color_delivery(false, true, Some(format), swapchain).is_empty()
            );
        }
    }

    #[test]
    fn late_vblank_timestamp_cannot_acknowledge_a_newer_queue() {
        let boundary = FrameQueueBoundary {
            monotonic: std::time::Duration::from_secs(20),
            realtime: std::time::UNIX_EPOCH + std::time::Duration::from_secs(40),
            refresh: super::Refresh::Unknown,
            watchdog_repolled: false,
        };
        let monotonic = |seconds| smithay::backend::drm::DrmEventMetadata {
            time: smithay::backend::drm::DrmEventTime::Monotonic(std::time::Duration::from_secs(
                seconds,
            )),
            sequence: seconds as u32,
        };
        assert!(!vblank_is_not_older_than_queue(
            Some(&monotonic(19)),
            boundary
        ));
        assert!(vblank_is_not_older_than_queue(
            Some(&monotonic(20)),
            boundary
        ));
        // DRM reports whole microseconds. Even one nanosecond of overlap
        // cannot distinguish an older event from a just-queued frame.
        assert!(!vblank_is_not_older_than_queue(
            Some(&monotonic(20)),
            FrameQueueBoundary {
                monotonic: boundary.monotonic + std::time::Duration::from_nanos(1),
                ..boundary
            }
        ));
        assert!(!vblank_is_not_older_than_queue(None, boundary));

        let old_realtime = smithay::backend::drm::DrmEventMetadata {
            time: smithay::backend::drm::DrmEventTime::Realtime(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(39),
            ),
            sequence: 1,
        };
        assert!(!vblank_is_not_older_than_queue(
            Some(&old_realtime),
            boundary
        ));
    }

    #[test]
    fn watchdog_gives_readable_card_one_dispatch_per_submission_without_draining_it() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut first = FrameQueueBoundary::now();
        let queued = (first.monotonic, first.realtime);
        assert!(!first.repoll_readable(&reader));
        writer.write_all(&[42]).unwrap();
        assert!(first.repoll_readable(&reader));
        assert!(!first.repoll_readable(&reader));
        assert_eq!((first.monotonic, first.realtime), queued);

        let mut next = FrameQueueBoundary::now();
        assert!(next.repoll_readable(&reader));
        let mut event = [0];
        reader.read_exact(&mut event).unwrap();
        assert_eq!(event, [42]);
        writer.write_all(&[43]).unwrap();
        assert!(!next.repoll_readable(&reader));
        drop(writer);
        assert!(!FrameQueueBoundary::now().repoll_readable(&reader));
    }

    #[test]
    fn frame_watchdog_has_a_floor_and_becomes_immediately_due() {
        let fast_refresh = std::time::Duration::from_millis(8);
        let slow_refresh = std::time::Duration::from_millis(25);
        assert_eq!(
            frame_watchdog_timeout(fast_refresh),
            std::time::Duration::from_millis(100)
        );
        assert_eq!(
            frame_watchdog_timeout(slow_refresh),
            std::time::Duration::from_millis(125)
        );
        assert_eq!(
            frame_watchdog_remaining(slow_refresh, std::time::Duration::from_millis(80)),
            std::time::Duration::from_millis(45)
        );
        assert_eq!(
            frame_watchdog_remaining(slow_refresh, std::time::Duration::from_millis(130)),
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn color_delivery_attempt_route_matches_the_frame_domain() {
        let mut decision = ColorPipelineDecision {
            hw_encode_active: false,
            hw_ctm_active: false,
            delivery_blocked: false,
            software_regions: Some(Vec::new()),
        };

        assert_eq!(
            prepared_color_delivery(&decision, true, false).route,
            "legacy_encoded_srgb"
        );
        assert_eq!(
            prepared_color_delivery(&decision, false, true).route,
            "global_srgb_fallback"
        );
        assert_eq!(
            prepared_color_delivery(&decision, true, true).route,
            "software_per_output_regions"
        );

        decision.software_regions = None;
        assert_eq!(
            prepared_color_delivery(&decision, true, true).fallback_reason,
            Some("unsupported_output_topology")
        );

        decision.hw_encode_active = true;
        decision.hw_ctm_active = true;
        assert_eq!(
            prepared_color_delivery(&decision, true, true).route,
            "kms_ctm_gamma_lut"
        );

        decision.delivery_blocked = true;
        let blocked = prepared_color_delivery(&decision, true, true);
        assert_eq!(blocked.route, "hold_last_success");
        assert_eq!(blocked.fallback_reason, Some("kms_color_state_unresolved"));
    }

    /// Build a plan with one output carrying the given per-class dispositions,
    /// exercising the same aggregation the frame loop relies on.
    fn plan_with_output(
        participating: bool,
        cursor_position: Option<(i32, i32)>,
        classes: &[(ExternalElementClass, ExternalElementDisposition)],
    ) -> ExternalElementColorPlan {
        let mut output = OutputExternalElementPlan::new("HDMI-A-1".to_owned(), participating);
        output.cursor_position = cursor_position;
        for &(class, disposition) in classes {
            output.observe(class, disposition, "test");
        }
        ExternalElementColorPlan {
            cursor: Default::default(),
            cursor_position,
            outputs: vec![output],
        }
    }

    #[test]
    fn external_element_plan_reports_every_visible_frame_tail_class() {
        let safe = ExternalElementColorPlan::default();
        assert!(safe.is_safe());
        assert!(safe.blockers().is_empty());

        let blocked = plan_with_output(
            true,
            Some((5, 5)),
            &[
                (
                    ExternalElementClass::Cursor,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::DragIcon,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::SessionLock,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::LayerTop,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::LayerOverlay,
                    ExternalElementDisposition::ExternalAssembly,
                ),
            ],
        );
        assert!(!blocked.is_safe());
        // Capture/readback deliberately contributes nothing: it reads the
        // compositor's independent encoded capture view, so the KMS class
        // list is exactly the five external element classes.
        assert_eq!(
            blocked
                .blockers()
                .into_iter()
                .map(LinearTailBlocker::wire_name)
                .collect::<Vec<_>>(),
            [
                "session_lock_surface",
                "drag_icon",
                "cursor",
                "top_layer_surface",
                "overlay_layer_surface",
            ]
        );
    }

    #[test]
    fn external_element_classification_tracks_visibility_and_importability() {
        use ExternalElementDisposition::*;
        // Invisible classes never assemble and never block.
        assert_eq!(classify_external_element(false, false, false), Hidden);
        assert_eq!(classify_external_element(false, true, true), Hidden);
        // An active source without drawable content (e.g. an uncommitted
        // surface tree) produces no pixels and no blocker.
        assert_eq!(classify_external_element(true, false, true), Hidden);
        // Visible and importable: externally assembled today, still blocking
        // until a common-linear adapter owns the class.
        assert_eq!(
            classify_external_element(true, true, true),
            ExternalAssembly
        );
        // Visible but unimportable — including any unimportable subsurface in
        // the tree — stays a hard, named blocker even for a future adapter.
        assert_eq!(classify_external_element(true, true, false), ImportBlocked);

        assert!(!Hidden.assembles_externally());
        assert!(!Hidden.contributes_blocker());
        assert!(ExternalAssembly.assembles_externally());
        assert!(ExternalAssembly.contributes_blocker());
        assert!(ImportBlocked.assembles_externally());
        assert!(ImportBlocked.contributes_blocker());
    }

    #[test]
    fn rect_overlap_matches_smithay_half_open_semantics_without_overflow() {
        let origin = (-1920, 0);
        let size = (1920, 1080);
        assert!(rect_overlaps_output((-1920, 0), (100, 100), origin, size));
        assert!(rect_overlaps_output((-10, 0), (20, 20), origin, size));
        // Edge-touching is not overlapping (strict half-open comparison).
        assert!(!rect_overlaps_output((0, 0), (100, 100), origin, size));
        assert!(!rect_overlaps_output(
            (-1920, 1080),
            (100, 100),
            origin,
            size
        ));
        // Degenerate rectangles follow smithay's `Rectangle::overlaps`.
        assert!(rect_overlaps_output((5, 5), (0, 0), (0, 0), (10, 10)));
        assert!(!rect_overlaps_output((10, 5), (0, 0), (0, 0), (10, 10)));
        // i64 math keeps extreme layout coordinates exact.
        assert!(rect_overlaps_output(
            (i32::MAX - 10, i32::MAX - 10),
            (20, 20),
            (i32::MAX - 20, i32::MAX - 20),
            (30, 30),
        ));
        assert!(!rect_overlaps_output(
            (i32::MIN, i32::MIN),
            (10, 10),
            (i32::MAX - 100, i32::MAX - 100),
            (50, 50),
        ));
    }

    #[test]
    fn every_blocker_wire_name_is_in_the_recognized_name_table() {
        for blocker in LinearTailBlocker::ALL {
            assert!(
                crate::backend::api::is_known_linear_tail_blocker_name(blocker.wire_name()),
                "{}",
                blocker.wire_name()
            );
        }
        // Each external element class owns exactly one blocker, and the class
        // name and blocker name are one vocabulary.
        for class in ExternalElementClass::ALL {
            assert_eq!(class.wire_name(), class.blocker().wire_name());
        }
        // The compositor-owned frame tail is one vocabulary too: every
        // encoded-only overlay class's blocker name is recognized. (The
        // per-class domain matrix itself is tested in the compositor's
        // tail_domain module.)
        for class in crate::backend::wayland_udev::compositor::tail_domain::TailOverlayClass::ALL {
            if let Some(name) = class.blocker_wire_name() {
                assert!(
                    crate::backend::api::is_known_linear_tail_blocker_name(name),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn tail_blocker_inventory_merges_typed_compositor_status_and_plan() {
        let tail_status = |ready: bool, visibility: &TailOverlayVisibility| LinearTailStatus {
            linear_target_ready: ready,
            overlay_blockers: tail_overlay_blockers(visibility),
        };
        let clear = TailOverlayVisibility::default();

        // Clear tail, clear plan: an empty inventory, which is also the safe
        // state (the record path debug-asserts the two agree).
        let safe_plan = ExternalElementColorPlan::default();
        assert!(linear_tail_blocker_names(&tail_status(true, &clear), &safe_plan).is_empty());

        // Common-linear-aware overlays (expose/peek/snap preview/overview/
        // workspace transition/toast/OSD/debug HUD/system UI) are visible but contribute no blocker after their migration.
        let mut migrated = TailOverlayVisibility::default();
        migrated.expose = true;
        migrated.peek = true;
        migrated.snap_preview = true;
        migrated.overview = true;
        migrated.workspace_transition = true;
        migrated.toast = true;
        migrated.debug_hud = true;
        migrated.system_ui = true;
        migrated.osd = true;
        assert!(
            linear_tail_blocker_names(&tail_status(true, &migrated), &safe_plan).is_empty(),
            "migrated common-linear-aware overlays must not appear in the inventory"
        );

        // Editor and local-only capture chrome now share linear delivery.
        let mut encoded = TailOverlayVisibility::default();
        encoded.recording_region_overlay = true;
        encoded.annotation = true;
        encoded.screenshot_toolbar = true;
        assert_eq!(
            linear_tail_blocker_names(&tail_status(true, &encoded), &safe_plan),
            Vec::<&str>::new()
        );

        // Without a live linear target the tail reports the aggregate name,
        // not the per-class list.
        assert_eq!(
            linear_tail_blocker_names(&tail_status(false, &encoded), &safe_plan),
            ["compositor_encoded_tail"]
        );

        // The KMS-assembled classes follow the compositor-owned tail.
        let blocked_plan = plan_with_output(
            true,
            Some((5, 5)),
            &[(
                ExternalElementClass::Cursor,
                ExternalElementDisposition::ExternalAssembly,
            )],
        );
        assert_eq!(
            linear_tail_blocker_names(&tail_status(true, &encoded), &blocked_plan),
            ["cursor"]
        );
        // Capture/readback appears nowhere: it reads the independent encoded
        // capture view and never constrains the route (P0-4 decoupling).
        for visibility in [&clear, &migrated, &encoded] {
            let names = linear_tail_blocker_names(&tail_status(true, visibility), &blocked_plan);
            assert!(!names.iter().any(|name| name == "capture_readback"));
        }
    }

    #[test]
    fn cursor_output_hit_testing_uses_half_open_signed_geometry() {
        let origin = (-1920, -1080);
        let size = (1920, 1080);
        assert!(point_in_output((-1920, -1080), origin, size));
        assert!(point_in_output((-1, -1), origin, size));
        assert!(!point_in_output((0, -1), origin, size));
        assert!(!point_in_output((-1, 0), origin, size));
        assert!(!point_in_output((-1921, -1080), origin, size));
        assert!(!point_in_output((0, 0), origin, (0, 1080)));
    }

    #[test]
    fn cursor_output_hit_testing_cannot_overflow_i32_edges() {
        assert!(point_in_output(
            (i32::MAX, i32::MAX),
            (i32::MAX, i32::MAX),
            (1, 1),
        ));
        assert!(point_in_output(
            (i32::MIN, i32::MIN),
            (i32::MIN, i32::MIN),
            (i32::MAX, i32::MAX),
        ));
        assert!(!point_in_output(
            (i32::MAX, i32::MAX),
            (i32::MIN, i32::MIN),
            (i32::MAX, i32::MAX),
        ));
    }

    #[test]
    fn pointer_rounding_rejects_nonfinite_or_unrepresentable_coordinates() {
        assert_eq!(rounded_pointer_location(4.49, -2.5), Some((4, -3)));
        assert_eq!(rounded_pointer_location(f64::NAN, 0.0), None);
        assert_eq!(rounded_pointer_location(0.0, f64::INFINITY), None);
        assert_eq!(
            rounded_pointer_location(f64::from(i32::MAX) + 1.0, 0.0),
            None
        );
    }

    #[test]
    fn inactive_outputs_contribute_no_blockers_or_assembly() {
        // Defense in depth: even a populated entry on a non-participating
        // output neither assembles nor blocks (the DPMS-off/soft-disabled
        // precedent).
        let plan = plan_with_output(
            false,
            Some((5, 5)),
            &[(
                ExternalElementClass::Cursor,
                ExternalElementDisposition::ExternalAssembly,
            )],
        );
        assert!(plan.is_safe());
        assert!(plan.blockers().is_empty());
        assert!(!plan.outputs[0].assembles(ExternalElementClass::Cursor));
    }

    #[test]
    fn blockers_accumulate_across_outputs_instead_of_last_output_winning() {
        let mut plan = plan_with_output(
            true,
            Some((5, 5)),
            &[
                (
                    ExternalElementClass::Cursor,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::LayerTop,
                    ExternalElementDisposition::ExternalAssembly,
                ),
            ],
        );
        let mut second = OutputExternalElementPlan::new("DP-1".to_owned(), true);
        second.observe(
            ExternalElementClass::LayerOverlay,
            ExternalElementDisposition::ExternalAssembly,
            "test",
        );
        plan.outputs.push(second);
        assert_eq!(
            plan.blockers(),
            [
                LinearTailBlocker::Cursor,
                LinearTailBlocker::TopLayerSurface,
                LinearTailBlocker::OverlayLayerSurface,
            ]
        );
    }

    #[test]
    fn invalid_pointer_state_fails_closed_on_a_participating_output() {
        // `observe_output_external_elements` maps an unresolvable pointer to
        // a blocking cursor class without a placement; assembly then draws
        // nothing while the blocker keeps the frame on exact-sRGB.
        let plan = plan_with_output(
            true,
            None,
            &[(
                ExternalElementClass::Cursor,
                ExternalElementDisposition::ExternalAssembly,
            )],
        );
        assert_eq!(plan.blockers(), [LinearTailBlocker::Cursor]);
        assert!(plan.outputs[0].assembles(ExternalElementClass::Cursor));
        assert_eq!(plan.outputs[0].cursor_position, None);
    }

    #[test]
    fn class_statuses_report_per_class_visibility_importability_and_outputs() {
        let mut plan = plan_with_output(
            true,
            Some((5, 5)),
            &[
                (
                    ExternalElementClass::Cursor,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::LayerTop,
                    ExternalElementDisposition::ImportBlocked,
                ),
            ],
        );
        let mut second = OutputExternalElementPlan::new("DP-1".to_owned(), true);
        second.observe(
            ExternalElementClass::LayerTop,
            ExternalElementDisposition::ExternalAssembly,
            "test",
        );
        plan.outputs.push(second);

        let statuses = plan.class_statuses();
        assert_eq!(statuses.len(), ExternalElementClass::ALL.len());

        let cursor = &statuses[0];
        assert_eq!(cursor.class, "cursor");
        assert!(cursor.visible && cursor.importable);
        assert_eq!(cursor.assembly, "kms_external");
        assert_eq!(cursor.blocker.as_deref(), Some("cursor"));
        assert_eq!(cursor.outputs, ["HDMI-A-1".to_owned()]);

        // One import-blocked output makes the whole class unimportable.
        let layer_top = statuses
            .iter()
            .find(|status| status.class == "top_layer_surface")
            .unwrap();
        assert!(layer_top.visible && !layer_top.importable);
        assert_eq!(layer_top.outputs.len(), 2);
        assert_eq!(layer_top.blocker.as_deref(), Some("top_layer_surface"));

        let lock = statuses
            .iter()
            .find(|status| status.class == "session_lock_surface")
            .unwrap();
        assert!(!lock.visible && !lock.importable);
        assert_eq!(lock.assembly, "none");
        assert_eq!(lock.blocker, None);
        assert!(lock.outputs.is_empty());
    }

    #[test]
    fn internalized_disposition_leaves_kms_assembly_and_stops_blocking() {
        use ExternalElementDisposition::*;
        // The internalized class is drawn by the compositor into the common
        // linear target: KMS must not assemble it again, it still produces
        // pixels (enter/leave and frame callbacks continue), and it no longer
        // forces the exact-sRGB fallback.
        assert!(!Internalized.assembles_externally());
        assert!(Internalized.produces_pixels());
        assert!(!Internalized.contributes_blocker());
        assert!(!Hidden.produces_pixels());
        assert!(ExternalAssembly.produces_pixels());
        assert!(ImportBlocked.produces_pixels());
    }

    #[test]
    fn apply_internalized_flips_only_external_assembly_entries() {
        let mut plan = plan_with_output(
            true,
            Some((5, 5)),
            &[
                (
                    ExternalElementClass::Cursor,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::DragIcon,
                    ExternalElementDisposition::ImportBlocked,
                ),
            ],
        );
        let mut second = OutputExternalElementPlan::new("DP-1".to_owned(), false);
        second.observe(
            ExternalElementClass::Cursor,
            ExternalElementDisposition::Hidden,
            "output_not_participating",
        );
        plan.outputs.push(second);

        let mut classes = [false; ExternalElementClass::ALL.len()];
        classes[ExternalElementClass::Cursor.index()] = true;
        classes[ExternalElementClass::DragIcon.index()] = true;
        plan.apply_internalized(&classes);

        assert_eq!(
            plan.outputs[0]
                .class(ExternalElementClass::Cursor)
                .disposition,
            ExternalElementDisposition::Internalized
        );
        // ImportBlocked is a hard blocker the adapter must never dissolve.
        assert_eq!(
            plan.outputs[0]
                .class(ExternalElementClass::DragIcon)
                .disposition,
            ExternalElementDisposition::ImportBlocked
        );
        // Hidden entries (here: non-participating output) never flip.
        assert_eq!(
            plan.outputs[1]
                .class(ExternalElementClass::Cursor)
                .disposition,
            ExternalElementDisposition::Hidden
        );
        assert!(!plan.outputs[1].shows(ExternalElementClass::Cursor));
        assert!(plan.outputs[0].shows(ExternalElementClass::Cursor));
        assert!(!plan.outputs[0].assembles(ExternalElementClass::Cursor));
    }

    #[test]
    fn internalized_class_unblocks_plan_and_reports_common_linear() {
        let mut plan = plan_with_output(
            true,
            Some((5, 5)),
            &[
                (
                    ExternalElementClass::Cursor,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::LayerTop,
                    ExternalElementDisposition::ExternalAssembly,
                ),
            ],
        );
        assert!(!plan.is_safe());
        assert_eq!(
            plan.blockers(),
            [
                LinearTailBlocker::Cursor,
                LinearTailBlocker::TopLayerSurface
            ]
        );

        let mut classes = [false; ExternalElementClass::ALL.len()];
        classes[ExternalElementClass::Cursor.index()] = true;
        classes[ExternalElementClass::LayerTop.index()] = true;
        plan.apply_internalized(&classes);

        assert!(plan.is_safe());
        assert!(plan.blockers().is_empty());
        let statuses = plan.class_statuses();
        let cursor = &statuses[0];
        assert!(cursor.visible && cursor.importable);
        assert_eq!(cursor.assembly, "common_linear");
        assert_eq!(cursor.blocker, None);
        assert_eq!(cursor.outputs, ["HDMI-A-1".to_owned()]);
        let layer_top = statuses
            .iter()
            .find(|status| status.class == "top_layer_surface")
            .unwrap();
        assert_eq!(layer_top.assembly, "common_linear");
        assert_eq!(layer_top.blocker, None);
    }

    #[test]
    fn staging_candidate_matrix_follows_dispositions() {
        let plan = plan_with_output(
            true,
            Some((5, 5)),
            &[
                (
                    ExternalElementClass::Cursor,
                    ExternalElementDisposition::ExternalAssembly,
                ),
                (
                    ExternalElementClass::DragIcon,
                    ExternalElementDisposition::Hidden,
                ),
            ],
        );
        assert!(class_is_staging_candidate(
            &plan,
            ExternalElementClass::Cursor
        ));
        assert!(!class_is_staging_candidate(
            &plan,
            ExternalElementClass::DragIcon
        ));
        assert!(!class_is_staging_candidate(
            &plan,
            ExternalElementClass::SessionLock
        ));

        // An import-blocked output anywhere disqualifies the whole class.
        let mut blocked = plan_with_output(
            true,
            Some((5, 5)),
            &[(
                ExternalElementClass::LayerTop,
                ExternalElementDisposition::ExternalAssembly,
            )],
        );
        let mut second = OutputExternalElementPlan::new("DP-1".to_owned(), true);
        second.observe(
            ExternalElementClass::LayerTop,
            ExternalElementDisposition::ImportBlocked,
            "test",
        );
        blocked.outputs.push(second);
        assert!(!class_is_staging_candidate(
            &blocked,
            ExternalElementClass::LayerTop
        ));

        // A class already internalized is not a staging candidate anymore.
        let mut internalized = plan_with_output(
            true,
            Some((5, 5)),
            &[(
                ExternalElementClass::Cursor,
                ExternalElementDisposition::Internalized,
            )],
        );
        assert!(!class_is_staging_candidate(
            &internalized,
            ExternalElementClass::Cursor
        ));
        internalized.outputs[0].observe(
            ExternalElementClass::Cursor,
            ExternalElementDisposition::ExternalAssembly,
            "test",
        );
        assert!(class_is_staging_candidate(
            &internalized,
            ExternalElementClass::Cursor
        ));
    }

    #[test]
    fn internalization_gate_rejects_lock_and_import_blocked() {
        use ExternalElementDisposition::*;
        // Only a visible cursor: internalizing it would make the frame safe.
        let cursor_only = plan_with_output(
            true,
            Some((5, 5)),
            &[(ExternalElementClass::Cursor, ExternalAssembly)],
        );
        assert!(cursor_only.internalization_could_make_safe());

        // Session lock is deliberately not migratable: the KMS shield path
        // stays the audited occlusion boundary.
        let locked = plan_with_output(
            true,
            Some((5, 5)),
            &[
                (ExternalElementClass::Cursor, ExternalAssembly),
                (ExternalElementClass::SessionLock, ExternalAssembly),
            ],
        );
        assert!(!locked.internalization_could_make_safe());
        assert!(!ExternalElementClass::SessionLock.supports_internalization());
        for class in [
            ExternalElementClass::Cursor,
            ExternalElementClass::DragIcon,
            ExternalElementClass::LayerTop,
            ExternalElementClass::LayerOverlay,
        ] {
            assert!(class.supports_internalization());
        }

        // Capture/readback requests are no longer frame blockers at all: they
        // read the compositor's independent encoded capture view, so the plan
        // has no capture input to gate (see the domain table in
        // compositor/tail_domain.rs).

        // An import-blocked tree must stay external even though it is
        // otherwise migratable.
        let import_blocked = plan_with_output(
            true,
            Some((5, 5)),
            &[(ExternalElementClass::DragIcon, ImportBlocked)],
        );
        assert!(!import_blocked.internalization_could_make_safe());
    }

    #[test]
    fn commit_staged_internalization_is_all_or_nothing_per_frame() {
        use ExternalElementDisposition::*;
        let plan = plan_with_output(
            true,
            Some((5, 5)),
            &[
                (ExternalElementClass::Cursor, ExternalAssembly),
                (ExternalElementClass::LayerOverlay, ExternalAssembly),
            ],
        );

        // Every visible class staged: the committed plan internalizes both
        // and the frame leaves the exact-sRGB fallback.
        let mut all = [false; ExternalElementClass::ALL.len()];
        all[ExternalElementClass::Cursor.index()] = true;
        all[ExternalElementClass::LayerOverlay.index()] = true;
        let (committed, ok) = commit_staged_internalization(&plan, &all);
        assert!(ok);
        assert!(committed.is_safe());
        assert!(committed.blockers().is_empty());

        // One class failed staging: its blocker survives, so the frame
        // reverts wholesale — the compositor must not draw the other class
        // either, and KMS keeps assembling both.
        let mut partial = [false; ExternalElementClass::ALL.len()];
        partial[ExternalElementClass::Cursor.index()] = true;
        let (committed, ok) = commit_staged_internalization(&plan, &partial);
        assert!(!ok);
        assert_eq!(committed, plan);
        assert!(!committed.is_safe());

        // Nothing to migrate on an already-safe plan: commit is a no-op.
        let safe = ExternalElementColorPlan::default();
        let (committed, ok) =
            commit_staged_internalization(&safe, &[false; ExternalElementClass::ALL.len()]);
        assert!(ok);
        assert_eq!(committed, safe);
    }

    #[test]
    fn internalized_frame_verdict_is_pinned_to_texture_identity() {
        let plan = plan_with_output(
            true,
            Some((5, 5)),
            &[(
                ExternalElementClass::Cursor,
                ExternalElementDisposition::ExternalAssembly,
            )],
        );
        let mut classes = [false; ExternalElementClass::ALL.len()];
        classes[ExternalElementClass::Cursor.index()] = true;
        let verdict = InternalizedExternalFrame::new(42, 7, classes);

        // Matching texture identity: the class flips to internalized.
        let mut matching = plan.clone();
        verdict.apply_to_plan(&mut matching, 42, 7);
        assert_eq!(
            matching.outputs[0]
                .class(ExternalElementClass::Cursor)
                .disposition,
            ExternalElementDisposition::Internalized
        );

        // A recreated or resized compositor produces a new texture identity;
        // the stale verdict must not dissolve the external assembly then.
        for (tex, generation) in [(43, 7), (42, 8)] {
            let mut stale = plan.clone();
            verdict.apply_to_plan(&mut stale, tex, generation);
            assert_eq!(stale, plan);
            assert!(stale.outputs[0].assembles(ExternalElementClass::Cursor));
        }
    }

    #[test]
    fn color_delivery_policy_serializes_observed_tail_inventory() {
        let status = crate::backend::api::ColorDeliveryPolicyDecisionStatus {
            sequence: 3,
            composited_route: "global_srgb_fallback".into(),
            blocked: false,
            reason: Some("linear_tail_unsafe".into()),
            scene_linear_active: true,
            linear_tail_safe: false,
            linear_tail_blockers: Some(vec!["cursor".into(), "drag_icon".into()]),
            external_elements: None,
        };
        let encoded = serde_json::to_value(&status).unwrap();
        assert!(status.linear_tail_inventory_consistent());
        assert_eq!(
            status.observed_linear_tail_blockers().unwrap(),
            ["cursor", "drag_icon"]
        );
        assert_eq!(encoded["linear_tail_blockers"][0], "cursor");
        assert_eq!(encoded["linear_tail_blockers"][1], "drag_icon");

        let mut observed_clear = status.clone();
        observed_clear.linear_tail_safe = true;
        observed_clear.linear_tail_blockers = Some(Vec::new());
        let clear = serde_json::to_value(observed_clear).unwrap();
        assert_eq!(clear["linear_tail_blockers"], serde_json::json!([]));

        let mut legacy = encoded;
        legacy
            .as_object_mut()
            .unwrap()
            .remove("linear_tail_blockers");
        let decoded: crate::backend::api::ColorDeliveryPolicyDecisionStatus =
            serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.linear_tail_blockers, None);
        assert!(decoded.linear_tail_inventory_consistent());

        let mut inconsistent = status;
        inconsistent.linear_tail_safe = true;
        assert!(!inconsistent.linear_tail_inventory_consistent());
        inconsistent.linear_tail_safe = false;
        inconsistent.linear_tail_blockers = Some(vec!["cursor".into(), "cursor".into()]);
        assert!(!inconsistent.linear_tail_inventory_consistent());
        inconsistent.linear_tail_blockers = Some(vec!["future_blocker_2".into()]);
        assert!(inconsistent.linear_tail_inventory_consistent());
    }

    #[test]
    fn compositor_disable_replaces_a_stale_deferred_delivery_plan() {
        let deferred = super::PreparedColorDelivery {
            route: "kms_ctm_gamma_lut",
            working_space: "normalized_linear_srgb",
            targets_output_profile: true,
            fallback_reason: None,
        };
        let legacy = super::PreparedColorDelivery {
            route: "legacy_encoded_srgb",
            working_space: "legacy_encoded_srgb",
            targets_output_profile: false,
            fallback_reason: Some("effects_compositor_inactive"),
        };

        assert!(legacy_color_delivery_attempt_needed(None));
        assert!(legacy_color_delivery_attempt_needed(Some(&deferred)));
        assert!(!legacy_color_delivery_attempt_needed(Some(&legacy)));
    }

    #[test]
    fn color_delivery_tracker_promotes_only_queued_vblank_plans() {
        let plan = |route: &str| ColorDeliveryPlan {
            policy_sequence: 7,
            route: route.into(),
            working_space: "normalized_linear_srgb".into(),
            target_transfer_function: "srgb".into(),
            target_primaries: "srgb".into(),
            hdr_metadata_active: false,
            colorspace_signal: "default_sdr".into(),
            fallback_reason: None,
        };
        let mut tracker = OutputColorDeliveryTracker::default();
        let mut generation = 0;
        let now = std::time::Instant::now();

        assert!(tracker.present(
            Some(plan("software_per_output_regions")),
            &mut generation,
            Some(std::time::Duration::from_millis(100)),
            now,
        ));
        assert_eq!(generation, 1);
        assert_eq!(
            tracker.last_success.as_ref().unwrap().presentation.route,
            "software_per_output_regions"
        );
        assert_eq!(
            tracker
                .last_success
                .as_ref()
                .unwrap()
                .presentation
                .policy_sequence,
            7
        );

        assert!(!tracker.present(
            None,
            &mut generation,
            Some(std::time::Duration::from_millis(116)),
            now,
        ));
        assert_eq!(generation, 1);
        assert_eq!(
            tracker.last_success.as_ref().unwrap().presentation.route,
            "software_per_output_regions",
            "a cancelled/failed attempt must not overwrite last success"
        );

        assert!(tracker.present(
            Some(plan("kms_ctm_gamma_lut")),
            &mut generation,
            Some(std::time::Duration::from_millis(132)),
            now,
        ));
        assert_eq!(generation, 2);
        assert_eq!(
            tracker.last_success.as_ref().unwrap().presentation.route,
            "kms_ctm_gamma_lut"
        );
    }

    #[test]
    fn participation_epoch_invalidates_pre_disable_delivery() {
        let plan = ColorDeliveryPlan {
            policy_sequence: 11,
            route: "kms_ctm_gamma_lut".into(),
            working_space: "normalized_linear_srgb".into(),
            target_transfer_function: "st2084_pq".into(),
            target_primaries: "bt2020".into(),
            hdr_metadata_active: true,
            colorspace_signal: "bt2020_rgb".into(),
            fallback_reason: None,
        };
        let mut tracker = OutputColorDeliveryTracker::default();
        let mut generation = 0;
        assert!(tracker.present(
            Some(plan),
            &mut generation,
            Some(std::time::Duration::from_secs(1)),
            std::time::Instant::now(),
        ));

        // Both a direct DPMS off→on cycle and output-management's
        // disable_head→enable_head cycle pass through the same successful DPMS
        // transition and therefore this invalidation boundary.
        tracker.invalidate();
        assert!(tracker.last_success.is_none());
        assert_eq!(generation, 1, "the global generation stays monotonic");
    }

    #[test]
    fn uncertain_first_vblank_requests_retry_then_second_vblank_promotes() {
        let plan = ColorDeliveryPlan {
            policy_sequence: 14,
            route: "software_per_output_regions".into(),
            working_space: "normalized_linear_srgb".into(),
            target_transfer_function: "srgb".into(),
            target_primaries: "srgb".into(),
            hdr_metadata_active: false,
            colorspace_signal: "default_sdr".into(),
            fallback_reason: None,
        };
        let mut tracker = OutputColorDeliveryTracker::default();
        let mut generation = 0;
        let now = std::time::Instant::now();

        // Model watchdog cancellation followed by no late old event: the
        // first event belongs to the new frame, but uncertainty must still be
        // fail-closed and arm a replacement frame.
        let queued = || QueuedFrameData {
            scanout_window: None,
            scanout_fallback: None,
            scanout_sync: None,
            presentation: None,
            presentation_generation: None,
            color_transaction: None,
            companion: Some(
                crate::backend::compositor_common::companion_scene::FrameEvidence::capture(None),
            ),
            color_delivery: Some(plan.clone()),
        };
        let time = Some(std::time::Duration::from_nanos(123));
        // An invalid submission with a good timestamp, or missing userdata
        // after a cancellation, cannot confirm the lock or companion.
        assert!(submitted_frame_observation(None, true, Some(7), time).is_none());
        let first = submitted_frame_observation(Some(queued()), false, Some(7), time);
        assert!(first.is_none());
        assert!(!tracker.present(
            first.and_then(|s| s.color_delivery),
            &mut generation,
            None,
            now
        ));

        let second = submitted_frame_observation(Some(queued()), true, Some(8), time).unwrap();
        assert_eq!(second.lock_epoch, Some(8));
        assert_eq!(second.companion.unwrap().1, 123);
        assert!(tracker.present(second.color_delivery, &mut generation, None, now));

        let realtime = submitted_frame_observation(Some(queued()), true, Some(9), None).unwrap();
        assert_eq!(realtime.lock_epoch, Some(9));
        assert!(realtime.companion.is_none());
        assert_eq!(generation, 1);
        assert_eq!(
            tracker.last_success.unwrap().presentation.policy_sequence,
            14
        );
    }

    #[test]
    fn gamma_override_identity_detection_matches_protocol_reset_ramp() {
        let size = 4_u32;
        let channel = [0_u16, 21_845, 43_690, 65_535];
        let ramp = channel.repeat(3);
        assert!(gamma_ramp_is_identity(size, &ramp));

        let mut tinted = ramp;
        tinted[5] = tinted[5].saturating_sub(1);
        assert!(!gamma_ramp_is_identity(size, &tinted));
        assert!(!gamma_ramp_is_identity(size, &tinted[..8]));
    }

    #[test]
    fn crtc_color_reset_contract_covers_only_blob_valued_color_stages() {
        assert_eq!(
            crtc_color_property("DEGAMMA_LUT"),
            Some(CrtcColorProperty::DegammaLut)
        );
        assert_eq!(crtc_color_property("CTM"), Some(CrtcColorProperty::Ctm));
        assert_eq!(
            crtc_color_property("GAMMA_LUT"),
            Some(CrtcColorProperty::GammaLut)
        );

        // Size/capability metadata and unrelated CRTC properties must never be
        // written to zero by the reset transaction.
        for name in [
            "DEGAMMA_LUT_SIZE",
            "GAMMA_LUT_SIZE",
            "ACTIVE",
            "MODE_ID",
            "VRR_ENABLED",
        ] {
            assert_eq!(
                crtc_color_property(name),
                None,
                "unexpected reset for {name}"
            );
        }
        assert_eq!(
            connector_color_property_neutral_value("HDR_OUTPUT_METADATA"),
            Some(0)
        );
        assert_eq!(
            connector_color_property_neutral_value("Colorspace"),
            Some(0)
        );
        assert_eq!(connector_color_property_neutral_value("EDID"), None);
    }

    #[test]
    fn wl_transform_conversion_round_trips_every_protocol_value() {
        for value in 0..=7 {
            assert_eq!(
                smithay_transform_to_wl(wl_transform_to_smithay(value)),
                value
            );
        }
        assert_eq!(wl_transform_to_smithay(-1), Transform::Normal);
        assert_eq!(wl_transform_to_smithay(8), Transform::Normal);
    }

    #[test]
    fn output_configuration_rollback_plan_is_reverse_and_unique() {
        let snapshot_names = vec!["DP-1".into(), "HDMI-A-1".into(), "eDP-1".into()];
        let touched = vec![
            "DP-1".into(),
            "HDMI-A-1".into(),
            "DP-1".into(),
            "eDP-1".into(),
        ];
        assert_eq!(
            plan_output_configuration_rollback(&snapshot_names, &touched).unwrap(),
            vec![2, 0, 1]
        );

        let missing = vec!["DP-1".into(), "UNKNOWN".into()];
        assert!(plan_output_configuration_rollback(&snapshot_names, &missing).is_err());

        let expected_mode = (1920, 1080, 60_000);
        assert!(!rollback_mode_requires_restore(
            Some(expected_mode),
            expected_mode,
            false
        ));
        assert!(rollback_mode_requires_restore(
            Some(expected_mode),
            expected_mode,
            true
        ));
    }

    #[test]
    fn software_color_regions_accept_supported_mixed_output_layout() {
        let candidates = [
            color_region_candidate((0, 0), TransferKind::Gamma22),
            color_region_candidate((1920, 0), TransferKind::St2084Pq),
        ];
        let regions = plan_software_color_regions(&candidates).expect("supported layout");
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].rect, [0, 0, 1920, 1080]);
        assert_eq!(regions[1].rect, [1920, 0, 1920, 1080]);
        assert_eq!(regions[1].output_tf, TransferKind::St2084Pq);
    }

    #[test]
    fn scaled_sdr_neighbor_blocks_hdr_until_layout_is_corrected() {
        use super::HdrEnableRefusal as R;
        use super::HdrSignallingAction as A;
        use super::hdr_signalling_action as action;

        let mut hdr = color_region_candidate((0, 0), TransferKind::St2084Pq);
        let mut sdr = color_region_candidate((1920, 0), TransferKind::Srgb);
        let verdict = |candidates: &[OutputColorRegionCandidate]| {
            let mut evidence = hdr_ready();
            evidence.region_topology_supported = candidates
                .iter()
                .filter(|candidate| candidate.participating)
                .all(|candidate| {
                    super::software_region_topology_supported(
                        candidate.origin,
                        candidate.mode_size,
                        candidate.scale,
                        candidate.transform,
                    )
                });
            evidence.software_region_planned = plan_software_color_regions(candidates).is_some();
            hdr_enable_refusal(&evidence)
        };

        assert_eq!(verdict(&[hdr, sdr]), None);
        sdr.scale = 1.25;
        assert!(plan_software_color_regions(&[hdr, sdr]).is_none());
        let refusal = verdict(&[hdr, sdr]).expect("scaled SDR neighbor must block HDR");
        assert_eq!(refusal, R::SoftwareRegionTopologyUnsupported);
        assert_eq!(refusal.wire_name(), "software_region_topology_unsupported");
        assert!(super::hdr_enable_refusal_is_permanent(refusal));
        let message = refusal.enable_command_message();
        assert!(message.contains("every participating output, including SDR outputs"));
        assert!(message.contains("request HDR again"));
        assert_eq!(
            R::EdidLacksHdrProfile.enable_command_message(),
            "HDR signalling is unavailable on this output: edid_lacks_hdr_profile"
        );

        // The restriction is scale 1.0 on every participating output, not
        // merely matching scales. An output that isn't participating is skipped.
        hdr.scale = sdr.scale;
        assert_eq!(verdict(&[hdr, sdr]), Some(refusal));
        hdr.scale = 1.0;
        sdr.participating = false;
        assert_eq!(verdict(&[hdr, sdr]), None);

        // Fixing topology takes away the refusal but does not re-arm intent
        // already dropped by reconciliation. The next explicit request can assert.
        sdr.participating = true;
        sdr.scale = 1.0;
        assert_eq!(verdict(&[hdr, sdr]), None);
        assert_eq!(action(false, false, false, false), A::Hold);
        assert_eq!(action(true, false, false, false), A::Assert);
    }

    #[test]
    fn software_color_regions_reject_ambiguous_or_unmappable_geometry() {
        let base = color_region_candidate((0, 0), TransferKind::Gamma22);

        let mut negative_origin = base;
        negative_origin.origin = (-1, 0);
        let mut empty_mode = base;
        empty_mode.mode_size = (0, 1080);
        let mut scaled = base;
        scaled.scale = 2.0;
        let mut rotated = base;
        rotated.transform = Transform::_90;
        for invalid in [negative_origin, empty_mode, scaled, rotated] {
            assert!(plan_software_color_regions(&[invalid]).is_none());
        }

        let same_profile_mirror = [base, base];
        assert!(plan_software_color_regions(&same_profile_mirror).is_some());

        let different_tf_mirror = [base, color_region_candidate((0, 0), TransferKind::Hlg)];
        assert!(plan_software_color_regions(&different_tf_mirror).is_none());

        let mut different_gamut = base;
        different_gamut.working_to_output_row_major[0] = 0.9;
        assert!(plan_software_color_regions(&[base, different_gamut]).is_none());

        let mut inactive_invalid = negative_origin;
        inactive_invalid.participating = false;
        assert_eq!(
            plan_software_color_regions(&[base, inactive_invalid])
                .expect("inactive output does not constrain the plan")
                .len(),
            1
        );
    }

    #[test]
    fn software_color_regions_carry_the_delivery_tone_map_plan() {
        use crate::backend::wayland_udev::color_pipeline::{
            OutputToneMapPlan, ToneMapPolicy, working_space_scale,
        };

        // Default (all-SDR) candidates select the pass-through policy on both
        // SDR and HDR output transfers — the SDR pixel-identity baseline.
        let regions = plan_software_color_regions(&[
            color_region_candidate((0, 0), TransferKind::Srgb),
            color_region_candidate((1920, 0), TransferKind::St2084Pq),
        ])
        .expect("supported layout");
        assert_eq!(regions[0].tone_map, OutputToneMapPlan::IDENTITY);
        assert_eq!(
            regions[1].tone_map,
            OutputToneMapPlan {
                policy: ToneMapPolicy::ReferenceWhite,
                source_peak_working: 1.0,
                target_peak_working: working_space_scale(TransferKind::St2084Pq),
                transfer_scale_working: working_space_scale(TransferKind::St2084Pq),
            }
        );

        // HDR content visible on an SDR output selects Clip at reference white.
        let mut hdr_on_sdr = color_region_candidate((0, 0), TransferKind::Srgb);
        hdr_on_sdr.source_peak_working = working_space_scale(TransferKind::St2084Pq);
        let regions = plan_software_color_regions(&[hdr_on_sdr]).expect("single supported output");
        assert_eq!(
            regions[0].tone_map,
            OutputToneMapPlan {
                policy: ToneMapPolicy::Clip,
                source_peak_working: working_space_scale(TransferKind::St2084Pq),
                target_peak_working: 1.0,
                transfer_scale_working: 1.0,
            }
        );
    }

    #[test]
    fn software_color_regions_keep_each_staged_hdr_peak_with_its_own_frame() {
        use crate::backend::wayland_udev::color_pipeline::working_space_scale;

        let mut dim = color_region_candidate((0, 0), TransferKind::St2084Pq);
        dim.source_peak_working = working_space_scale(dim.output_tf);
        dim.staged_hdr_peak_nits = Some(600.0);
        let mut bright = dim;
        bright.origin = (1920, 0);
        bright.staged_hdr_peak_nits = Some(1600.0);
        let regions = plan_software_color_regions(&[dim, bright]).unwrap();
        let left = regions[0].tone_map;
        let right = regions[1].tone_map;
        assert_eq!(
            left.map_to_output_scale(1.0),
            right.map_to_output_scale(1.0)
        );
        assert!(left.map_to_output_scale(10.0) < right.map_to_output_scale(10.0));

        // A metadata-only reprobe must invalidate the cached output region.
        dim.staged_hdr_peak_nits = Some(800.0);
        let changed = plan_software_color_regions(&[dim, bright]).unwrap();
        assert_ne!(regions[0], changed[0]);
        assert_eq!(regions[1], changed[1]);
        bright.origin = dim.origin;
        assert!(plan_software_color_regions(&[dim, bright]).is_none());
    }

    #[test]
    fn software_color_regions_reject_overlapping_regions_with_different_peaks() {
        // Mirrored outputs share one framebuffer area: one scissor rectangle
        // can carry only one tone-map plan, so conflicting plans must reject
        // the whole plan rather than pick one silently.
        let base = color_region_candidate((0, 0), TransferKind::Srgb);
        let mut hdr_content = base;
        hdr_content.source_peak_working = 4.0;
        assert!(plan_software_color_regions(&[base, hdr_content]).is_none());

        // Identical peaks (true mirror of the same content) still pass.
        assert!(plan_software_color_regions(&[base, base]).is_some());
    }

    #[test]
    fn an_idle_hdr_request_rechecks_once_after_leaving_the_hardware_pair() {
        use super::{HdrEnableRefusal, HdrRouteAction, hdr_route_action};

        let mut head = hdr_ready();
        head.hardware_pair_active = true;
        head.software_region_planned = false;
        assert_eq!(
            hdr_enable_refusal(&head),
            Some(HdrEnableRefusal::HardwareLutRouteClipsHdrHeadroom)
        );
        // The request first removes the CRTC pair. Its SDR replacement
        // needs a follow-up even when a client never submits another frame.
        assert_eq!(
            hdr_route_action(true, false, false, true),
            HdrRouteAction::RecheckAfterSdr
        );
        head.hardware_pair_active = false;
        head.software_region_planned = true;
        assert_eq!(hdr_enable_refusal(&head), None);
        for staged in [false, true] {
            assert_eq!(
                hdr_route_action(true, staged, true, true),
                HdrRouteAction::Keep
            );
        }
        // Neither an SDR-only head nor a missing region can spin a redraw.
        assert_eq!(
            hdr_route_action(false, false, false, true),
            HdrRouteAction::Keep
        );
        assert_eq!(
            hdr_route_action(true, false, false, false),
            HdrRouteAction::Keep
        );
    }

    #[test]
    fn a_conflict_between_sdr_heads_cannot_send_srgb_under_a_third_heads_hdr_signal() {
        use super::{HdrEnableRefusal, HdrRouteAction, hdr_route_action};

        let left = color_region_candidate((0, 0), TransferKind::Srgb);
        let mut middle = color_region_candidate((960, 0), TransferKind::Srgb);
        let mut right = color_region_candidate((2880, 0), TransferKind::St2084Pq);
        right.staged_hdr_peak_nits = Some(600.0);
        let covered = |middle| plan_software_color_regions(&[left, middle, right]).is_some();
        assert!(covered(middle));
        // The HDR display itself has no overlap. Content entering only
        // the middle display changes the shared SDR pixels' tone map.
        middle.source_peak_working = 4.0;
        assert!(!covered(middle));
        assert_eq!(
            hdr_route_action(true, true, true, covered(middle)),
            HdrRouteAction::HoldUntilWithdrawal
        );
        let mut head = hdr_ready();
        head.software_region_planned = false;
        head.delivery_blocked = true;
        assert_eq!(
            hdr_enable_refusal(&head),
            Some(HdrEnableRefusal::DeliveryBlocked)
        );
        // The next reconciliation clears the metadata and allows SDR.
        assert_eq!(
            hdr_route_action(true, false, false, covered(middle)),
            HdrRouteAction::Keep
        );
        middle.source_peak_working = 1.0;
        assert_eq!(
            hdr_route_action(true, false, false, covered(middle)),
            HdrRouteAction::RecheckAfterSdr
        );
    }

    #[test]
    fn output_color_target_maps_linear_srgb_to_advertised_profile() {
        let hdr = ParametricParams {
            primaries_named: Some(6),
            tf_named: Some(11),
            ..Default::default()
        };
        let (hdr_tf, hdr_matrix) = output_color_target(&hdr);
        assert_eq!(hdr_tf, TransferKind::St2084Pq);
        assert_ne!(hdr_matrix, IDENTITY_CTM);

        let srgb = crate::backend::wayland_udev::color_management::srgb_params();
        let (srgb_tf, srgb_matrix) = output_color_target(&srgb);
        assert_eq!(srgb_tf, TransferKind::Srgb);
        assert!(
            srgb_matrix
                .iter()
                .zip(IDENTITY_CTM)
                .all(|(actual, expected)| (*actual - expected).abs() < 1e-5)
        );
    }

    // ---- HDR P1-6: controlled atomic color delivery + 10-bit chain ----

    use smithay::backend::allocator::Fourcc;

    fn full_chain_handles() -> ScanoutColorPropertyHandles {
        ScanoutColorPropertyHandles {
            degamma_lut: Some(10),
            ctm: Some(11),
            gamma_lut: Some(12),
            colorspace: Some(20),
            colorspace_bt2020_rgb: Some(1),
            hdr_output_metadata: Some(21),
        }
    }

    #[test]
    fn atomic_color_request_covers_the_whole_chain_in_stable_order() {
        let plan = AtomicColorOutputPlan {
            crtc: 100,
            connector: 200,
            handles: full_chain_handles(),
            target: ScanoutColorTarget {
                degamma_lut: Some(0),
                ctm: Some(501),
                gamma_lut: Some(502),
                colorspace: Some(1),
                hdr_output_metadata: Some(503),
            },
        };
        let assignments = build_atomic_color_request(&[plan]).expect("complete chain builds");
        assert_eq!(
            assignments,
            vec![
                // CRTC stages first: DEGAMMA stays pinned neutral, then the
                // paired CTM + OETF LUT, then the connector signalling.
                AtomicColorAssignment {
                    object: 100,
                    property: 10,
                    value: 0
                },
                AtomicColorAssignment {
                    object: 100,
                    property: 11,
                    value: 501
                },
                AtomicColorAssignment {
                    object: 100,
                    property: 12,
                    value: 502
                },
                AtomicColorAssignment {
                    object: 200,
                    property: 20,
                    value: 1
                },
                AtomicColorAssignment {
                    object: 200,
                    property: 21,
                    value: 503
                },
            ]
        );
    }

    #[test]
    fn atomic_color_request_spans_every_output_in_one_request() {
        let handles = full_chain_handles();
        let target = ScanoutColorTarget {
            degamma_lut: Some(0),
            ctm: Some(0),
            gamma_lut: Some(601),
            colorspace: None,
            hdr_output_metadata: None,
        };
        let plans = [
            AtomicColorOutputPlan {
                crtc: 100,
                connector: 200,
                handles,
                target,
            },
            AtomicColorOutputPlan {
                crtc: 101,
                connector: 201,
                handles,
                target: ScanoutColorTarget {
                    gamma_lut: Some(602),
                    ..target
                },
            },
        ];
        let assignments = build_atomic_color_request(&plans).expect("multi-output request builds");
        // One request object carries both CRTCs' stage transitions; the kernel
        // applies all of them or none.
        let objects: Vec<u32> = assignments.iter().map(|a| a.object).collect();
        assert_eq!(objects, vec![100, 100, 100, 101, 101, 101]);
        assert_eq!(assignments[2].value, 601);
        assert_eq!(assignments[5].value, 602);
    }

    #[test]
    fn atomic_color_request_refuses_to_install_a_stage_the_hardware_lacks() {
        let plan = AtomicColorOutputPlan {
            crtc: 100,
            connector: 200,
            handles: ScanoutColorPropertyHandles {
                gamma_lut: Some(12),
                ..ScanoutColorPropertyHandles::default()
            },
            target: ScanoutColorTarget {
                ctm: Some(42),
                ..ScanoutColorTarget::default()
            },
        };
        let error = build_atomic_color_request(&[plan]).expect_err("install without property");
        assert!(error.contains("CTM"), "unexpected error: {error}");
    }

    #[test]
    fn atomic_color_request_treats_clearing_an_absent_stage_as_neutral_noop() {
        let plan = AtomicColorOutputPlan {
            crtc: 100,
            connector: 200,
            handles: ScanoutColorPropertyHandles::default(),
            target: ScanoutColorTarget {
                degamma_lut: Some(0),
                ctm: Some(0),
                gamma_lut: Some(0),
                colorspace: Some(0),
                hdr_output_metadata: Some(0),
            },
        };
        assert!(
            build_atomic_color_request(&[plan])
                .expect("clears never fail")
                .is_empty(),
            "clearing an unexposed stage must not emit an assignment"
        );
    }

    #[test]
    fn atomic_color_request_leaves_untouched_stages_out() {
        let plan = AtomicColorOutputPlan {
            crtc: 100,
            connector: 200,
            handles: full_chain_handles(),
            target: ScanoutColorTarget {
                hdr_output_metadata: Some(77),
                ..ScanoutColorTarget::default()
            },
        };
        let assignments = build_atomic_color_request(&[plan]).expect("signalling-only request");
        assert_eq!(
            assignments,
            vec![AtomicColorAssignment {
                object: 200,
                property: 21,
                value: 77
            }]
        );
    }

    #[test]
    fn pq_sources_require_the_xr30_channel_order_and_depth() {
        for code in [Fourcc::Argb2101010, Fourcc::Xrgb2101010] {
            assert!(super::pq_primary_source_format(code));
        }
        for code in [
            Fourcc::Argb8888,
            Fourcc::Xrgb8888,
            Fourcc::Abgr2101010,
            Fourcc::Xbgr2101010,
            Fourcc::Xbgr16161616f,
            Fourcc::Nv12,
        ] {
            assert!(!super::pq_primary_source_format(code));
        }
    }

    #[test]
    fn scanout_format_bit_depth_classifies_known_layouts() {
        assert_eq!(scanout_format_channel_bits(Fourcc::Argb8888), Some(8));
        assert_eq!(scanout_format_channel_bits(Fourcc::Xbgr8888), Some(8));
        assert_eq!(scanout_format_channel_bits(Fourcc::Argb2101010), Some(10));
        assert_eq!(scanout_format_channel_bits(Fourcc::Xrgb2101010), Some(10));
        assert_eq!(scanout_format_channel_bits(Fourcc::Xbgr16161616f), Some(16));
        // YUV and unknown layouts carry no usable per-channel RGB depth and
        // fail HDR validation closed.
        assert_eq!(scanout_format_channel_bits(Fourcc::Nv12), None);
    }

    #[test]
    fn hdr_scanout_chain_accepts_only_a_complete_10bit_path() {
        let formats = [Fourcc::Xrgb2101010 as u32, Fourcc::Xrgb8888 as u32];
        assert_eq!(
            hdr_scanout_chain_gap(true, Fourcc::Xrgb2101010, &formats, &full_chain_handles()),
            None,
            "10-bit framebuffer + plane + CRTC stages + connector signalling"
        );
        assert_eq!(
            hdr_scanout_chain_gap(
                true,
                Fourcc::Xrgb16161616f,
                &[Fourcc::Xrgb16161616f as u32],
                &full_chain_handles()
            ),
            None,
            "16-bit float scanout also satisfies the bit-depth gate"
        );
    }

    #[test]
    fn a_cleared_secondary_head_waits_for_a_new_10bit_frame_without_asserting_hdr() {
        use super::{HdrStorage, hdr_storage, kms_scanout::Storage};
        use crate::backend::api::ScanoutBufferPath;
        use smithay::backend::allocator::{Format, Modifier};

        let allocated = Fourcc::Argb2101010;
        let opaque = Fourcc::Xrgb2101010;
        let fb = |path, code| {
            Some(Storage {
                path,
                copy_complete: false,
                format: Format {
                    code,
                    modifier: Modifier::Linear,
                },
            })
        };
        let prime = fb(ScanoutBufferPath::Prime, opaque);
        let before = hdr_storage(true, allocated, prime);
        let cleared = hdr_storage(true, allocated, None);
        let resumed = hdr_storage(true, allocated, prime);
        assert_eq!(before, HdrStorage::Verified);
        assert_eq!(cleared, HdrStorage::AwaitingFrame);
        assert_eq!(resumed, HdrStorage::Verified);
        let check = |state| {
            hdr_scanout_chain_gap(
                state == HdrStorage::Verified,
                opaque,
                &[opaque as u32],
                &full_chain_handles(),
            )
        };
        assert_eq!(check(cleared), Some(HdrScanoutChainGap::CrossDevice));
        assert_eq!(check(resumed), None);

        // A changed mode may need a local copy instead of the previous
        // PRIME import. No metadata until this frame was copied intact.
        let copy = |code, modifier| {
            Some(Storage {
                path: ScanoutBufferPath::CpuCopy,
                copy_complete: true,
                format: Format { code, modifier },
            })
        };
        for modifier in [Modifier::Linear, Modifier::Invalid] {
            let copied = hdr_storage(true, allocated, copy(opaque, modifier));
            assert_eq!(copied, HdrStorage::Verified);
            assert_eq!(check(copied), None);
        }

        // Neither an 8-bit swapchain nor a known incompatible framebuffer
        // can hold an intent while waiting for the next flip.
        assert_eq!(
            hdr_storage(true, Fourcc::Xrgb8888, None),
            HdrStorage::Unsupported
        );
        for incompatible in [
            fb(ScanoutBufferPath::Prime, Fourcc::Xrgb8888),
            fb(ScanoutBufferPath::CpuCopy, opaque),
            fb(ScanoutBufferPath::Local, opaque),
            copy(opaque, Modifier::Generic_16_16_tile),
            copy(Fourcc::Xrgb8888, Modifier::Linear),
            copy(Fourcc::Xbgr2101010, Modifier::Linear),
        ] {
            assert_eq!(
                hdr_storage(true, allocated, incompatible),
                HdrStorage::Unsupported
            );
        }
    }

    #[test]
    fn hdr_requires_proven_storage_on_each_head_even_with_identical_10bit_planes() {
        use super::HdrEnableRefusal;

        let code = Fourcc::Xrgb2101010;
        let handles = full_chain_handles();
        let check = |verified, framebuffer, handles: &ScanoutColorPropertyHandles| {
            let chain_gap = hdr_scanout_chain_gap(verified, framebuffer, &[code as u32], handles);
            hdr_enable_refusal(&HdrEnableEvidence {
                chain_gap,
                ..hdr_ready()
            })
        };

        // A successful 10-bit import on the first CRTC proves nothing about a
        // second one on the same card, or a replacement after hotplug.
        assert_eq!(check(true, code, &handles), None);
        for framebuffer in [code, Fourcc::Xrgb8888] {
            let refusal = check(false, framebuffer, &handles).unwrap();
            assert_eq!(refusal.wire_name(), "scanout_chain_cross_device");
            assert!(super::hdr_enable_refusal_is_permanent(refusal));
        }
        // Re-proving storage still leaves the actual FB and connector gates.
        assert_eq!(
            check(true, Fourcc::Xrgb8888, &handles),
            Some(HdrEnableRefusal::ScanoutChain(
                HdrScanoutChainGap::FramebufferBitDepth
            ))
        );
        let missing = ScanoutColorPropertyHandles {
            hdr_output_metadata: None,
            ..handles
        };
        assert_eq!(
            check(true, code, &missing),
            Some(HdrEnableRefusal::ScanoutChain(
                HdrScanoutChainGap::ConnectorHdrMetadataMissing
            ))
        );
    }

    #[test]
    fn hdr_scanout_chain_reports_each_gap_fail_closed() {
        let formats = [Fourcc::Xrgb2101010 as u32];
        let handles = full_chain_handles();
        let gap = |storage_verified,
                   fourcc: Fourcc,
                   formats: &[u32],
                   handles: &ScanoutColorPropertyHandles| {
            hdr_scanout_chain_gap(storage_verified, fourcc, formats, handles)
        };

        assert_eq!(
            gap(false, Fourcc::Xrgb2101010, &formats, &handles),
            Some(HdrScanoutChainGap::CrossDevice)
        );
        assert_eq!(
            gap(true, Fourcc::Argb8888, &formats, &handles),
            Some(HdrScanoutChainGap::FramebufferBitDepth)
        );
        assert_eq!(
            gap(true, Fourcc::Nv12, &formats, &handles),
            Some(HdrScanoutChainGap::FramebufferBitDepth),
            "unknown depth must not pass the 10-bit gate"
        );
        assert_eq!(
            gap(true, Fourcc::Abgr2101010, &formats, &handles),
            Some(HdrScanoutChainGap::PlaneFormatUnsupported),
            "the actual framebuffer format must be scanout-capable"
        );
        assert_eq!(
            gap(
                true,
                Fourcc::Xrgb2101010,
                &formats,
                &ScanoutColorPropertyHandles {
                    gamma_lut: None,
                    ..handles
                }
            ),
            Some(HdrScanoutChainGap::CrtcColorStagesMissing)
        );
        assert_eq!(
            gap(
                true,
                Fourcc::Xrgb2101010,
                &formats,
                &ScanoutColorPropertyHandles {
                    ctm: None,
                    ..handles
                }
            ),
            Some(HdrScanoutChainGap::CrtcColorStagesMissing)
        );
        assert_eq!(
            gap(
                true,
                Fourcc::Xrgb2101010,
                &formats,
                &ScanoutColorPropertyHandles {
                    colorspace_bt2020_rgb: None,
                    ..handles
                }
            ),
            Some(HdrScanoutChainGap::ConnectorColorspaceMissing),
            "a Colorspace property without BT2020_RGB cannot signal HDR primaries"
        );
        assert_eq!(
            gap(
                true,
                Fourcc::Xrgb2101010,
                &formats,
                &ScanoutColorPropertyHandles {
                    hdr_output_metadata: None,
                    ..handles
                }
            ),
            Some(HdrScanoutChainGap::ConnectorHdrMetadataMissing)
        );
    }

    #[test]
    fn hdr_scanout_chain_gap_precedence_is_stable() {
        let handles = ScanoutColorPropertyHandles::default();
        // Everything broken: the cross-device gap dominates.
        assert_eq!(
            hdr_scanout_chain_gap(false, Fourcc::Argb8888, &[], &handles),
            Some(HdrScanoutChainGap::CrossDevice)
        );
        // Only the connector side broken: Colorspace before HDR metadata.
        assert_eq!(
            hdr_scanout_chain_gap(
                true,
                Fourcc::Xrgb2101010,
                &[Fourcc::Xrgb2101010 as u32],
                &handles
            ),
            Some(HdrScanoutChainGap::CrtcColorStagesMissing)
        );
    }

    #[test]
    fn scanout_color_goal_matches_only_identical_tracked_state() {
        let goal = OutputScanoutColorGoal {
            gamma_lut: Some(TransferKind::St2084Pq),
            ctm: Some(IDENTITY_CTM),
        };
        assert!(scanout_color_goal_matches(
            Some((9, TransferKind::St2084Pq)),
            Some(10),
            &goal
        ));
        assert!(
            !scanout_color_goal_matches(Some((9, TransferKind::Hlg)), Some(10), &goal),
            "a different installed TF must re-enter the atomic request"
        );
        assert!(!scanout_color_goal_matches(None, Some(10), &goal));
        assert!(!scanout_color_goal_matches(
            Some((9, TransferKind::St2084Pq)),
            None,
            &goal
        ));

        let clear = OutputScanoutColorGoal::CLEAR;
        assert!(scanout_color_goal_matches(None, None, &clear));
        assert!(!scanout_color_goal_matches(
            Some((9, TransferKind::Srgb)),
            None,
            &clear
        ));
        assert!(!scanout_color_goal_matches(None, Some(10), &clear));
    }
}

/// Render an owned solid output through the same grant, DMA-BUF and SHM paths
/// as the physical backend, without acquiring a real display or seat.
#[cfg(all(test, feature = "remote-wayland", feature = "remote-h264"))]
pub(crate) fn fulfill_test_desktop_capture(
    renderer: &mut GlesRenderer,
    output: &Output,
    pending: &crate::backend::wayland_udev::image_copy_capture::PendingImageCaptureQueue,
    blue: bool,
) -> bool {
    use smithay::backend::renderer::{
        Color32F,
        element::{Id, Kind},
    };
    let size = output
        .current_transform()
        .transform_size(output.current_mode().unwrap().size);
    let color = if blue {
        Color32F::new(0., 0., 1., 1.)
    } else {
        Color32F::new(1., 0., 0., 1.)
    };
    let solid = KmsRenderElement::Solid(SolidColorRenderElement::new(
        Id::new(),
        Rectangle::from_size((size.w, size.h).into()),
        0,
        color,
        Kind::Unspecified,
    ));
    KmsState::fulfill_image_capture_frames(
        renderer,
        &mut None,
        output,
        size.w,
        size.h,
        &[solid],
        0,
        pending,
        None,
    )
}

/// Test hook for the headless GL suite (`compositor::headless_render`), whose
/// lock serializes every GL context in the test process. Stages one opaque red
/// buffer of `logical_size`, drawn by its client at `buffer_scale`, through
/// [`KmsState::composite_elements_to_texture`] at output `scale`, into a
/// texture sized the way `stage_surface_tree` sizes a tree, and reads the
/// texture back as top-down RGBA rows. A memory buffer stands in for a client
/// surface: Smithay derives both elements' drawn size from the tracker scale
/// alike.
#[cfg(test)]
pub(in crate::backend::wayland_udev) fn composite_scaled_buffer_for_tests(
    renderer: &mut GlesRenderer,
    logical_size: (i32, i32),
    buffer_scale: i32,
    scale: f64,
) -> Option<((i32, i32), Vec<u8>)> {
    use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
    let buffer_size = (logical_size.0 * buffer_scale, logical_size.1 * buffer_scale);
    let pixels = [255u8, 0, 0, 255].repeat((buffer_size.0 * buffer_size.1) as usize);
    let buffer = MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Abgr8888,
        buffer_size,
        buffer_scale,
        Transform::Normal,
        None,
    );
    let element = MemoryRenderBufferRenderElement::from_buffer(
        renderer,
        Point::<f64, Physical>::from((0.0, 0.0)),
        &buffer,
        None,
        None,
        None,
        Kind::Unspecified,
    )
    .ok()?;
    let size = (
        (f64::from(logical_size.0) * scale).ceil() as i32,
        (f64::from(logical_size.1) * scale).ceil() as i32,
    );
    let texture = KmsState::composite_elements_to_texture(
        renderer,
        &[KmsRenderElement::Memory(element)],
        size,
        scale,
    )?;
    let mapping = renderer
        .copy_texture(
            &texture,
            Rectangle::from_size(size.into()),
            Fourcc::Abgr8888,
        )
        .ok()?;
    let rgba = renderer.map_texture(&mapping).ok()?.to_vec();
    Some((size, rgba))
}

#[cfg(test)]
mod external_element_content_key_tests {
    use super::{
        KmsRenderElement, RemoteSlice, cursor_bitmap_content_key, procedural_cursor_content_key,
        scene_content_key, surface_tree_content_key,
    };
    use crate::backend::common_define::StdCursorKind;
    use smithay::backend::renderer::Color32F;
    use smithay::backend::renderer::element::solid::SolidColorRenderElement;
    use smithay::backend::renderer::element::{Id, Kind};
    use smithay::utils::Rectangle;

    fn element(id: &Id, commit: usize, x: i32) -> KmsRenderElement {
        KmsRenderElement::Solid(SolidColorRenderElement::new(
            id.clone(),
            Rectangle::new((x, 0).into(), (8, 8).into()),
            commit,
            Color32F::new(1.0, 0.0, 0.0, 1.0),
            Kind::Unspecified,
        ))
    }

    #[test]
    fn remote_slice_keeps_intervening_damage_and_only_replaces_the_desktop_identity() {
        let mut slice = RemoteSlice::default();
        slice.observe(Some(12));
        let first = slice.revision;
        slice.observe(Some(12));
        assert_eq!(slice.revision, first);
        // A slower head can skip several draws, even one whose new
        // content returns to the same value before that head is polled.
        slice.observe(Some(13));
        slice.observe(Some(12));
        assert_ne!(slice.revision, first);
        let after = slice.revision;
        slice.observe(None);
        slice.observe(Some(12));
        assert_ne!(slice.revision, after);

        let overlay = Id::new();
        let key = |revision, generation, commit, x| {
            let items = [element(&overlay, commit, 0), element(&Id::new(), 0, x)];
            scene_content_key(&items, (8, 8), 1.0, Some((1, generation, revision)))
        };
        let base = key(1, 3, 0, 0);
        assert_eq!(key(1, 3, 0, 0), base);
        assert_ne!(key(2, 3, 0, 0), base);
        assert_ne!(key(1, 4, 0, 0), base);
        assert_ne!(key(1, 3, 1, 0), base);
        assert_ne!(key(1, 3, 0, 1), base);
    }

    #[test]
    fn a_surface_tree_key_follows_what_the_damage_tracker_compares() {
        let id = Id::new();
        let key =
            |elements: &[KmsRenderElement], size| surface_tree_content_key(elements, size, 1.0);
        let base = key(&[element(&id, 3, 0)], (8, 8));

        // Staging the same tree again, with freshly built elements, keeps
        // the key: nothing the composite draws has changed.
        assert_eq!(key(&[element(&id, 3, 0)], (8, 8)), base);
        // A commit, a subsurface move, another surface, another offscreen
        // size or an extra surface each change the pixels, so the key.
        assert_ne!(key(&[element(&id, 4, 0)], (8, 8)), base);
        assert_ne!(key(&[element(&id, 3, 2)], (8, 8)), base);
        assert_ne!(key(&[element(&Id::new(), 3, 0)], (8, 8)), base);
        assert_ne!(key(&[element(&id, 3, 0)], (10, 8)), base);
        let other = Id::new();
        assert_ne!(
            key(&[element(&id, 3, 0), element(&other, 0, 0)], (8, 8)),
            base
        );
        // The same tree composited for another output scale draws its
        // surfaces at another size.
        assert_ne!(
            surface_tree_content_key(&[element(&id, 3, 0)], (8, 8), 2.0),
            base
        );
    }

    #[test]
    fn a_staged_surface_tree_is_composited_at_the_scale_it_was_built_for() {
        // Smithay sizes a surface element from its damage tracker's scale.
        // A tree built at the output scale into a texture of its physical
        // size must go through a tracker at that scale too, and its content
        // key must hash the geometry that tracker draws. The headless GL
        // suite checks the drawn coverage
        // (`wayland_kms_staged_buffer_covers_its_texture_at_every_scale`).
        const SOURCE: &str = include_str!("udev_kms.rs");
        let stage = SOURCE
            .split_once("fn stage_surface_tree(")
            .expect("stage_surface_tree exists")
            .1
            .split_once("\n    fn ")
            .expect("stage_surface_tree ends")
            .0;
        let compact: String = stage.split_whitespace().collect();
        for call in [
            format!(
                "{}(renderer,&elements,size,scale)",
                "composite_elements_to_texture"
            ),
            format!("{}(&elements,size,scale)", "surface_tree_content_key"),
        ] {
            assert!(
                compact.contains(&call),
                "stage_surface_tree must call {call}"
            );
        }
        let composite = SOURCE
            .split_once("fn composite_elements_to_texture(")
            .expect("composite_elements_to_texture exists")
            .1
            .split_once("\n    fn ")
            .expect("composite_elements_to_texture ends")
            .0;
        assert!(composite.contains(&format!(
            "{}::new(phys, Scale::from(scale), Transform::Normal)",
            "OutputDamageTracker"
        )));
    }

    #[test]
    fn a_cursor_key_changes_with_its_image_and_only_with_it() {
        let arrow = cursor_bitmap_content_key(StdCursorKind::LeftPtr, 1, 0);
        assert_eq!(
            cursor_bitmap_content_key(StdCursorKind::LeftPtr, 1, 0),
            arrow
        );
        // Another shape, another scale, or a theme/size reload (the cache
        // generation) each mean another bitmap.
        assert_ne!(cursor_bitmap_content_key(StdCursorKind::Hand, 1, 0), arrow);
        assert_ne!(
            cursor_bitmap_content_key(StdCursorKind::LeftPtr, 2, 0),
            arrow
        );
        assert_ne!(
            cursor_bitmap_content_key(StdCursorKind::LeftPtr, 1, 1),
            arrow
        );
        // The procedural arrow is constant, and never mistaken for a bitmap.
        assert_eq!(
            procedural_cursor_content_key(),
            procedural_cursor_content_key()
        );
        assert_ne!(procedural_cursor_content_key(), arrow);
    }
}

#[cfg(test)]
mod seat_device_release_tests {
    use super::release_sole_device;
    use nix::sys::memfd::{MFdFlags, memfd_create};
    use smithay::utils::DeviceFd;

    #[test]
    fn a_device_is_returned_to_the_seat_only_once_nothing_holds_it() {
        let fd = memfd_create("jwm-seat-device-test", MFdFlags::MFD_CLOEXEC)
            .expect("create a stand-in device fd");
        let device = DeviceFd::from(fd);
        let still_held = device.clone();
        let mut closed = 0;
        assert!(
            !release_sole_device(device, |_| closed += 1),
            "a device something still holds must not be closed under it"
        );
        assert_eq!(closed, 0);
        assert!(release_sole_device(still_held, |_| closed += 1));
        assert_eq!(closed, 1);
    }

    #[test]
    fn a_failed_kms_build_hands_its_device_back_to_the_seat() {
        let source = include_str!("udev_kms.rs");
        let production = source
            .split_once("#[cfg(test)]")
            .map_or(source, |(code, _)| code);
        let new = production
            .split_once("pub(super) fn new(")
            .expect("KmsState::new")
            .1;
        let new = new
            .split_once("fn on_device(")
            .expect("KmsState::on_device follows new")
            .0;
        let open_at = new.find(".open(").expect("the device is opened");
        let close_at = new
            .find("return_device_to_seat(session, device)")
            .expect("a failed build returns the device");
        assert!(open_at < close_at);
        assert!(new.contains("if result.is_err()"));
    }
}

#[cfg(test)]
mod frame_color_transaction_tests {
    use super::*;

    fn pq_caps() -> EdidHdrCapabilities {
        EdidHdrCapabilities {
            supports_pq: true,
            supports_hlg: true,
            supports_bt2020: true,
            max_luminance_nits: 1000.0,
            min_luminance_nits: 0.005,
            max_frame_average_nits: 400.0,
        }
    }

    #[test]
    fn hdr_profiles_reassert_only_when_effective_connector_metadata_changes() {
        use HdrSignallingAction::{Assert, Hold, Withdraw};

        let initial = HdrOutputProfile::from_edid(pq_caps(), 700.0).unwrap();
        let staged = Some(&initial);
        assert_eq!(hdr_profile_action(None, None), Hold);
        assert_eq!(hdr_profile_action(None, staged), Assert);
        assert_eq!(hdr_profile_action(staged, None), Withdraw);
        let mut caps = pq_caps();
        caps.max_luminance_nits += 0.1; // Same CTA field, still overrides config.
        let same = HdrOutputProfile::from_edid(caps.clone(), 600.0);
        assert_eq!(hdr_profile_action(staged, same.as_ref()), Hold);

        caps.max_frame_average_nits += 1.0;
        let average = HdrOutputProfile::from_edid(caps.clone(), 600.0);
        assert_eq!(hdr_profile_action(staged, average.as_ref()), Assert);
        caps.supports_pq = false;
        let hlg = HdrOutputProfile::from_edid(caps.clone(), 600.0);
        assert_eq!(hdr_profile_action(average.as_ref(), hlg.as_ref()), Assert);
        assert_eq!(hdr_profile_action(hlg.as_ref(), hlg.as_ref()), Hold);
        caps.supports_hlg = false;
        let sdr = HdrOutputProfile::from_edid(caps, 600.0);
        assert_eq!(hdr_profile_action(hlg.as_ref(), sdr.as_ref()), Withdraw);
    }

    #[test]
    fn missing_edid_peak_uses_the_same_configured_peak_for_connector_and_clients() {
        let mut caps = pq_caps();
        caps.max_luminance_nits = 0.0;
        caps.max_frame_average_nits = 800.0;
        let old = HdrOutputProfile::from_edid(caps.clone(), 500.0).unwrap();
        let new = HdrOutputProfile::from_edid(caps, 612.8).unwrap();
        assert_eq!(
            hdr_profile_action(Some(&old), Some(&new)),
            HdrSignallingAction::Assert
        );
        let params = crate::backend::color_policy::params_from_edid(&new.caps);
        assert_eq!(params.max_lum, Some(613));
        assert_eq!(params.max_fall, Some(613));
        assert_eq!(&new.blob[22..24], &613u16.to_ne_bytes());
        assert_eq!(&new.blob[28..30], &613u16.to_ne_bytes());
    }

    #[test]
    fn pq_mastering_peak_never_exceeds_the_absolute_transfer_range() {
        let mut caps = pq_caps();
        caps.max_luminance_nits = 12_500.0;
        let profile = HdrOutputProfile::from_edid(caps, 600.0).unwrap();
        assert_eq!(profile.caps.max_luminance_nits, 10_000.0);
        assert_eq!(&profile.blob[22..24], &10_000_u16.to_ne_bytes());
    }

    #[test]
    fn reliable_queued_frame_is_observed_even_after_a_newer_desire_is_staged() {
        let hdr = FrameColorTransaction {
            generation: 2,
            hdr: Some(pq_caps()),
        };
        assert!(hdr.is_reliable_observation(false, true));
        assert!(!hdr.fulfills_desired(3));
        assert!(
            !hdr.is_reliable_observation(true, true),
            "watchdog/DPMS ambiguity remains fail-closed"
        );
        assert!(
            !hdr.is_reliable_observation(false, false),
            "missing queue timestamp is not evidence"
        );
    }

    #[test]
    fn sdr_hdr_sdr_interleaving_tracks_each_presented_frame_without_losing_new_desire() {
        let mut desired = 1;
        let mut applied = 1;
        let mut public_hdr = false;
        let mut retired = vec![101u64];
        let mut tracker = OutputColorDeliveryTracker::default();
        let mut status_generation = 0;
        let now = std::time::Instant::now();
        let plan = |hdr| ColorDeliveryPlan {
            policy_sequence: if hdr { 2 } else { 3 },
            route: "software_output_regions".into(),
            working_space: "linear_srgb".into(),
            target_transfer_function: if hdr { "st2084_pq" } else { "srgb" }.into(),
            target_primaries: if hdr { "bt2020" } else { "srgb" }.into(),
            hdr_metadata_active: hdr,
            colorspace_signal: if hdr { "bt2020_rgb" } else { "default_sdr" }.into(),
            fallback_reason: None,
        };
        tracker.present(Some(plan(false)), &mut status_generation, None, now);
        desired += 1;
        let queued_hdr = FrameColorTransaction {
            generation: desired,
            hdr: Some(pq_caps()),
        };
        desired += 1; // New SDR desired while the HDR FB is already queued.
        assert_eq!((applied, public_hdr, desired), (1, false, 3));
        assert!(
            !tracker
                .last_success_status(now)
                .unwrap()
                .hdr_metadata_active,
            "staging preserves the previously confirmed SDR observation"
        );
        // Exact accepted gen2 vblank describes actual HDR scanout, even though
        // the latest target is already SDR/gen3. No desired state is rolled back.
        assert!(queued_hdr.is_reliable_observation(false, true));
        applied = queued_hdr.generation;
        public_hdr = queued_hdr.hdr.is_some();
        tracker.present(Some(plan(public_hdr)), &mut status_generation, None, now);
        if queued_hdr.fulfills_desired(desired) {
            retired.clear();
        }
        assert_eq!((applied, public_hdr, desired), (2, true, 3));
        assert!(
            tracker
                .last_success_status(now)
                .unwrap()
                .hdr_metadata_active
        );
        assert_eq!(
            retired,
            [101],
            "gen2 must not release ids needed by the newer pending transition"
        );
        assert!(applied != desired, "gen3 retry/full repaint remains armed");
        let queued_sdr = FrameColorTransaction {
            generation: desired,
            hdr: None,
        };
        assert!(queued_sdr.is_reliable_observation(false, true));
        applied = queued_sdr.generation;
        public_hdr = queued_sdr.hdr.is_some();
        tracker.present(Some(plan(public_hdr)), &mut status_generation, None, now);
        if queued_sdr.fulfills_desired(desired) {
            retired.clear();
        }
        assert_eq!((applied, public_hdr, desired), (3, false, 3));
        assert!(
            !tracker
                .last_success_status(now)
                .unwrap()
                .hdr_metadata_active
        );
        assert!(retired.is_empty());
        assert_eq!(
            applied, desired,
            "only latest target confirmation permits clearing its retry"
        );
    }

    #[test]
    fn desired_staging_preserves_pending_queue_identity_and_last_success() {
        let source = include_str!("udev_kms.rs");
        let desired = source
            .split_once("fn request_color_delivery_after_desired_change(")
            .unwrap()
            .1
            .split_once("fn invalidate_color_delivery_after_hardware_change(")
            .unwrap()
            .0;
        assert!(!desired.contains(".invalidate()"));
        assert!(!desired.contains("observation_uncertain"));
        assert!(desired.contains("color_delivery_retry_required = true"));
        let hardware = source
            .split_once("fn invalidate_color_delivery_after_hardware_change(")
            .unwrap()
            .1
            .split_once("pub(super) fn any_frame_pending(")
            .unwrap()
            .0;
        assert!(hardware.contains("out.color_delivery.invalidate()"));
        assert!(hardware.contains("out.color_delivery_observation_uncertain = true"));
        for (start, end) in [
            (
                "pub(super) fn set_hdr_metadata_for_output(",
                "fn drop_hdr_claim(",
            ),
            (
                "fn apply_scanout_color_goals(",
                "pub(super) fn uninstall_gamma_lut(",
            ),
        ] {
            let stage = source
                .split_once(start)
                .unwrap()
                .1
                .split_once(end)
                .unwrap()
                .0;
            assert!(stage.contains("self.request_color_delivery_after_desired_change("));
            assert!(!stage.contains("self.invalidate_color_delivery_after_hardware_change("));
        }
    }

    #[test]
    fn stalled_presentations_have_a_bounded_color_blob_budget_and_can_clear() {
        let mut retired = 0;
        let mut current = 0;
        let mut accepted = 0;
        // Repeated configuration updates while page flips/driver submission
        // fail may retain old references, but can never allocate unbounded ids.
        while color_blob_budget_allows(retired, current, 3) {
            retired += current;
            current = 3;
            accepted += 1;
        }
        assert!(accepted > 1 && accepted < 64);
        assert!(retired + current <= MAX_OWNED_COLOR_BLOBS);
        assert!(!color_blob_budget_allows(retired, current, 3));
        assert!(
            color_blob_budget_allows(retired, current, 0),
            "terminal SDR neutralization never needs a new blob"
        );
        retired += current;
        current = 0;
        assert!(retired + current <= MAX_OWNED_COLOR_BLOBS);
        assert!(
            color_blob_budget_allows(0, 0, 3),
            "matching frame retirement releases the budget"
        );
    }

    #[test]
    fn staging_never_commits_or_publishes_a_new_output_description() {
        let source = include_str!("udev_kms.rs");
        let metadata = source
            .split_once("pub(super) fn set_hdr_metadata_for_output(")
            .unwrap()
            .1
            .split_once("fn drop_hdr_claim(")
            .unwrap()
            .0;
        assert!(!metadata.contains(".atomic_commit("));
        assert!(!metadata.contains("publish_output_hdr_profile("));
        assert!(metadata.contains("retired_color_blobs.push(previous)"));
        let stages = source
            .split_once("fn apply_scanout_color_goals(")
            .unwrap()
            .1
            .split_once("pub(super) fn uninstall_gamma_lut(")
            .unwrap()
            .0;
        assert!(!stages.contains(".atomic_commit("));
        assert!(stages.contains("retired_color_blobs.push(id)"));
        let queue = source
            .split_once("// Re-borrow for render_frame + queue_frame.")
            .unwrap()
            .1
            .split_once("pub(super) fn on_vblank(")
            .unwrap()
            .0;
        assert!(
            queue.find("prepare_color_transition()").unwrap()
                < queue.find(".render_frame(").unwrap()
        );
        assert!(queue.contains(".queue_frame_with_properties(frame_data, properties)"));
    }
}

#[cfg(test)]
mod presentation_output_tests {
    use super::{OutputRoute, crosses_presentation_outputs, unique_presentation_output};

    const LEFT: OutputRoute = OutputRoute {
        generation: 7,
        transform: smithay::utils::Transform::Normal,
        desktop_rect: (0, 0, 800, 600),
    };
    const RIGHT: OutputRoute = OutputRoute {
        generation: 8,
        transform: smithay::utils::Transform::Normal,
        desktop_rect: (800, 100, 800, 600),
    };

    #[test]
    fn contained_surface_routes_to_its_exact_output() {
        let outputs = [Some(LEFT), Some(RIGHT)];
        assert_eq!(
            unique_presentation_output((5, 20, 795, 70), outputs),
            Some(LEFT)
        );
        assert_eq!(
            unique_presentation_output((800, 100, 100, 60), outputs),
            Some(RIGHT)
        );
        assert_eq!(
            RIGHT.local_rect((850, 120, 100, 20)),
            Some((50, 20, 100, 20))
        );
    }

    #[test]
    fn straddling_mirrored_or_partially_overlapping_routes_are_rejected() {
        let outputs = [Some(LEFT), Some(RIGHT)];
        assert_eq!(
            unique_presentation_output((780, 100, 40, 100), outputs),
            None
        );
        assert_eq!(unique_presentation_output((780, 0, 40, 100), outputs), None);
        let matching = OutputRoute {
            generation: 8,
            ..LEFT
        };
        assert_eq!(
            unique_presentation_output((20, 100, 100, 100), [Some(LEFT), Some(matching)]),
            None
        );
        let overlapping = OutputRoute {
            generation: 8,
            transform: smithay::utils::Transform::Normal,
            desktop_rect: (50, 40, 100, 50),
        };
        assert_eq!(
            unique_presentation_output((20, 50, 40, 30), [Some(LEFT), Some(overlapping)]),
            None
        );
    }

    #[test]
    fn unsupported_geometry_and_overflow_fail_closed() {
        assert_eq!(
            unique_presentation_output((20, 100, 100, 100), [Some(LEFT), None]),
            None
        );
        assert_eq!(
            unique_presentation_output((20, 100, 0, 100), [Some(LEFT)]),
            None
        );
        assert_eq!(
            unique_presentation_output((i32::MAX, 100, 1, 100), [Some(LEFT)]),
            None
        );
        let overflow = OutputRoute {
            generation: 8,
            transform: smithay::utils::Transform::Normal,
            desktop_rect: (i32::MAX, 0, 800, 600),
        };
        assert_eq!(
            unique_presentation_output((20, 100, 100, 100), [Some(LEFT), Some(overflow)]),
            None
        );
    }

    #[test]
    fn crossing_retry_requires_two_disjoint_outputs_and_a_possible_fit() {
        let outputs = [Some(LEFT), Some(RIGHT)];
        assert!(crosses_presentation_outputs((780, 110, 40, 30), outputs));
        assert!(!crosses_presentation_outputs((780, 0, 40, 100), outputs));
        assert!(!crosses_presentation_outputs((5, 110, 1000, 30), outputs));
        assert!(!crosses_presentation_outputs((800, 110, 40, 30), outputs));
        assert!(!crosses_presentation_outputs(
            (20, 100, 100, 100),
            [Some(LEFT), Some(LEFT)]
        ));
        assert!(!crosses_presentation_outputs(
            (780, 110, 40, 30),
            [Some(LEFT), Some(RIGHT), None]
        ));
    }
}

#[cfg(test)]
mod fbo_cursor_rect_tests {
    use super::{Physical, Rectangle, scanout_preserves_visible_area};
    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }
    const TARGET: (i32, i32, u32, u32) = (20, 20, 40, 30);
    #[test]
    fn cursor_outside_and_exact_edge_preserve_the_target() {
        for r in [
            rect(0, 0, 8, 8),
            rect(0, 20, 20, 10),
            rect(60, 20, 10, 10),
            rect(20, 50, 10, 10),
            rect(-8, 20, 8, 12),
        ] {
            assert!(scanout_preserves_visible_area(TARGET, [r]));
        }
    }
    #[test]
    fn cursor_preserves_presentation_only_with_uncovered_pixels() {
        assert!(scanout_preserves_visible_area(
            TARGET,
            [rect(19, 20, 10, 30), rect(50, 20, 9, 30)]
        ));
        assert!(scanout_preserves_visible_area(
            TARGET,
            [rect(20, 20, 39, 30)]
        ));
        assert!(!scanout_preserves_visible_area(
            TARGET,
            [rect(20, 20, 40, 30)]
        ));
        assert!(!scanout_preserves_visible_area(
            TARGET,
            [rect(10, 10, 32, 50), rect(41, 20, 19, 30)]
        ));
        assert!(!scanout_preserves_visible_area(
            (0, 0, 5, 5),
            [
                rect(2, 3, 1, 1),
                rect(1, 1, 1, 1),
                rect(0, 4, 4, 1),
                rect(0, 3, 5, 2),
                rect(0, 0, 3, 5),
                rect(1, 0, 4, 4),
            ]
        ));
    }
    #[test]
    fn malformed_or_overflowing_rectangles_fail_closed() {
        // Smithay's safe constructor rejects negative dimensions first. Model
        // malformed stored geometry explicitly so the production gate is tested.
        let mut negative_width = rect(0, 0, 1, 4);
        negative_width.size.w = -1;
        for r in [
            rect(0, 0, 0, 4),
            negative_width,
            rect(i32::MAX, 0, 1, 4),
            rect(0, i32::MAX, 4, 1),
        ] {
            assert!(!scanout_preserves_visible_area(TARGET, [r]));
        }
        for t in [(0, 0, 0, 1), (0, 0, u32::MAX, 1), (-1, 0, 1, 1)] {
            assert!(!scanout_preserves_visible_area(t, []));
        }
    }
}

#[cfg(test)]
pub(crate) fn compositor_frame_element_for_test(
    renderer: &GlesRenderer,
    texture: GlesTexture,
    origin: (i32, i32),
) -> KmsRenderElement {
    KmsState::compositor_frame_element(renderer, texture, origin, Id::new())
}

#[cfg(test)]
pub(crate) fn composite_fbo_elements_for_test(
    renderer: &mut GlesRenderer,
    elements: &[KmsRenderElement],
    size: (i32, i32),
    scale: f64,
) -> Option<Vec<u8>> {
    let texture = KmsState::composite_elements_to_texture(renderer, elements, size, scale)?;
    let mapping = renderer
        .copy_texture(
            &texture,
            Rectangle::from_size(size.into()),
            Fourcc::Abgr8888,
        )
        .ok()?;
    Some(renderer.map_texture(&mapping).ok()?.to_vec())
}

#[cfg(test)]
mod desktop_damage_tests {
    use super::*;
    use crate::backend::wayland_udev::compositor::headless_render::HeadlessSmithayGles;
    use smithay::backend::renderer::{Color32F, ImportMem};

    #[test]
    fn desktop_identity_never_survives_a_redraw_or_recycled_gl_name() {
        let mut desktop = DesktopDamage::default();
        let (initial, reused) = desktop.for_frame(7, 11, true, true);
        assert!(!reused);
        assert_eq!(
            desktop.for_frame(7, 11, true, true),
            (initial.clone(), true)
        );
        let (redraw, reused) = desktop.for_frame(7, 11, false, true);
        assert!(!reused);
        assert_ne!(redraw, initial);
        let (resized, reused) = desktop.for_frame(7, 12, true, true);
        assert!(!reused);
        assert_ne!(resized, redraw);
        let (different, reused) = desktop.for_frame(8, 12, true, true);
        assert!(!reused);
        assert_ne!(different, resized);
    }

    #[test]
    fn cursor_motion_skips_the_other_head_but_repairs_a_departure_once() {
        let mut left = DesktopDamage::default();
        let mut right = DesktopDamage::default();
        assert!(right.cursor_damage(false));
        left.for_frame(7, 11, false, true);
        right.for_frame(7, 11, false, false);
        assert!(left.cursor_damage(true));
        assert!(!right.cursor_damage(false));
        assert!(left.cursor_damage(false));
        assert!(right.cursor_damage(true));
        left.for_frame(7, 11, true, false);
        right.for_frame(7, 11, true, true);
        assert!(!left.cursor_damage(false));
        assert!(right.cursor_damage(false));
        left.invalidate();
        assert!(left.cursor_damage(false));
    }

    #[test]
    fn deferred_heads_keep_independent_damage_until_a_scene_redraw() {
        let mut fast = DesktopDamage::default();
        let mut slow = DesktopDamage::default();
        let mut redraw = kms_pacing::Redraw::default();
        let (first, _) = fast.for_frame(7, 11, false, true);
        let (second, _) = slow.for_frame(7, 11, false, true);
        assert_ne!(first, second);

        assert!(!redraw.take(true, true));
        assert_eq!(fast.for_frame(7, 11, true, true), (first.clone(), true));
        assert!(redraw.take(false, false));
        assert_eq!(slow.for_frame(7, 11, true, true), (second.clone(), true));

        fast.invalidate();
        slow.invalidate();
        assert!(!redraw.take(true, true));
        let (updated, _) = fast.for_frame(7, 11, false, true);
        assert_ne!(updated, first);
        assert!(!slow.matches(7, 11));
        assert!(redraw.take(false, false));
        let (resumed, reused) = slow.for_frame(7, 11, true, true);
        assert!(!reused);
        assert_ne!(resumed, second);
        assert_ne!(resumed, updated);
    }

    #[test]
    fn hdr_desktop_slice_preserves_all_1024_codes_on_the_second_head() {
        use smithay::backend::renderer::gles::Capability;

        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let renderer = &mut gl.renderer;
        if !renderer.capabilities().contains(&Capability::_10Bit) {
            return;
        }

        // Exercise the actual Smithay draw between JWM's RGB10_A2 output FBO
        // and the scanout image. The left head is black. Each channel on the
        // right traverses all ten bits in a different order. With GL's packed
        // 2_10_10_10_REV layout red occupies the least significant ten bits.
        let size = (1024, 1);
        let codes = (0..1024u32)
            .flat_map(|r| {
                let g = 1023 - r;
                let b = (r * 511) & 1023;
                (r | (g << 10) | (b << 20) | (3 << 30)).to_ne_bytes()
            })
            .collect::<Vec<_>>();
        let mut desktop = (3u32 << 30).to_ne_bytes().repeat(1024);
        desktop.extend_from_slice(&codes);
        let format = Fourcc::Abgr2101010;
        let texture = renderer
            .import_memory(&desktop, format, (2048, 1).into(), false)
            .unwrap();
        let element = KmsState::compositor_frame_element(renderer, texture, (1024, 0), Id::new());
        let mut buffer: GlesRenderbuffer =
            Offscreen::create_buffer(renderer, format, size.into()).unwrap();
        let mut target = renderer.bind(&mut buffer).unwrap();
        OutputDamageTracker::new(size, 1.0, Transform::Normal)
            .render_output(renderer, &mut target, 0, &[element], Color32F::BLACK)
            .unwrap();
        let map = renderer
            .copy_framebuffer(&target, Rectangle::from_size(size.into()), format)
            .unwrap();
        let pixels = renderer.map_texture(&map).unwrap();
        assert_eq!(pixels.len(), codes.len());
        for (x, (pixel, code)) in pixels
            .chunks_exact(4)
            .zip(codes.chunks_exact(4))
            .enumerate()
        {
            assert_eq!(pixel, code, "second head pixel {x}");
        }
    }

    #[test]
    fn cursor_only_motion_repairs_both_rectangles_without_redrawing_the_desktop() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let renderer = &mut gl.renderer;
        let size = (128, 80);
        let pixels = 128 * 80;
        let texture = renderer
            .import_memory(
                &[0, 0, 255, 255].repeat(pixels),
                Fourcc::Abgr8888,
                size.into(),
                false,
            )
            .unwrap();
        let mut buffer: GlesRenderbuffer =
            Offscreen::create_buffer(renderer, Fourcc::Abgr8888, size.into()).unwrap();
        let mut target = renderer.bind(&mut buffer).unwrap();
        let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
        let mut desktop = DesktopDamage::default();
        let cursor = Id::new();
        let full = Rectangle::from_size(size.into());
        // Keep the same real framebuffer (age 1) so stale pixels are visible.
        for (frame, (x, cursor_only)) in [(10, false), (95, true), (95, true), (95, false)]
            .into_iter()
            .enumerate()
        {
            let (id, reused) = desktop.for_frame(texture.tex_id(), 1, cursor_only, true);
            assert_eq!(reused, cursor_only);
            if frame == 3 {
                renderer
                    .update_memory(&texture, &[0, 255, 0, 255].repeat(pixels), full)
                    .unwrap();
            }
            let elements = [
                KmsRenderElement::Solid(SolidColorRenderElement::new(
                    cursor.clone(),
                    Rectangle::new((x, 30).into(), (6, 4).into()),
                    0usize,
                    Color32F::new(1.0, 0.0, 0.0, 1.0),
                    Kind::Cursor,
                )),
                KmsState::compositor_frame_element(renderer, texture.clone(), (0, 0), id),
            ];
            let result = tracker
                .render_output(
                    renderer,
                    &mut target,
                    usize::from(frame > 0),
                    &elements,
                    Color32F::BLACK,
                )
                .unwrap();
            let area: i32 = result
                .damage
                .into_iter()
                .flatten()
                .map(|r| r.size.w * r.size.h)
                .sum();
            match frame {
                1 => assert!((48..1024).contains(&area), "cursor damage {area}"),
                2 => assert_eq!(area, 0, "stationary pointer"),
                _ => assert_eq!(area, pixels as i32),
            }
            let map = renderer
                .copy_framebuffer(&target, full, Fourcc::Abgr8888)
                .unwrap();
            let rgba = renderer.map_texture(&map).unwrap();
            let base = if frame == 3 {
                [0, 255, 0, 255]
            } else {
                [0, 0, 255, 255]
            };
            let mut red = 0;
            for (index, color) in rgba.chunks_exact(4).enumerate() {
                if color == [255, 0, 0, 255] {
                    assert!((x..x + 6).contains(&((index % 128) as i32)));
                    red += 1;
                } else {
                    assert_eq!(color, base, "frame {frame}, pixel {index}");
                }
            }
            assert_eq!(red, 24);
        }
    }
}

#[cfg(test)]
mod fbo_cursor_frame_flag_tests {
    use super::{FrameFlags, presentation_proof_frame_flags};
    #[test]
    fn proof_forces_cursor_and_overlay_software_without_changing_other_flags() {
        let input = FrameFlags::all();
        let actual = presentation_proof_frame_flags(input, true);
        assert!(!actual.intersects(
            FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT | FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT
        ));
        assert_eq!(
            actual,
            input
                & !(FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
                    | FrameFlags::ALLOW_OVERLAY_PLANE_SCANOUT)
        );
        assert_eq!(
            presentation_proof_frame_flags(FrameFlags::empty(), true),
            FrameFlags::empty()
        );
    }
    #[test]
    fn ordinary_frames_retain_original_plane_policy() {
        for flags in [FrameFlags::empty(), FrameFlags::DEFAULT, FrameFlags::all()] {
            assert_eq!(presentation_proof_frame_flags(flags, false), flags);
        }
    }
}

#[cfg(test)]
pub(crate) fn fbo_cursor_composition_for_test(
    elements: &[KmsRenderElement],
    cursor_prefix_len: usize,
    compositor_index: Option<usize>,
    target: (i32, i32, u32, u32),
    scale: f64,
) -> bool {
    fbo_cursor_composition_is_safe(
        elements,
        cursor_prefix_len,
        compositor_index,
        target,
        Scale::from(scale),
    )
}

#[cfg(test)]
pub(crate) fn physical_cursor_element_for_test(
    element: MemoryRenderBufferRenderElement<GlesRenderer>,
) -> KmsRenderElement {
    KmsRenderElement::PhysicalMemory(PhysicalRenderElement(element))
}

#[cfg(test)]
mod frame_callback_cutoff_tests {
    use super::{FrameCallbackCutoff, WlSurface};
    use crate::backend::wayland_udev::image_copy_capture::{
        authority_tests::App,
        wire_test_client::{Server, test_output},
    };
    use smithay::reexports::wayland_server::Resource;
    use std::time::{Duration, Instant};

    struct Scene {
        server: Server,
        app: App,
        root: WlSurface,
        requested: Vec<u32>,
    }

    impl Scene {
        fn new() -> Self {
            let mut server = Server::new();
            server.state.idle_frame_callbacks.enabled = true;
            let app = App::new(&mut server);
            let root = server.state.surface_for_window(app.window).unwrap();
            Self {
                server,
                app,
                root,
                requested: Vec::new(),
            }
        }

        fn request(&mut self) -> u32 {
            let id = self.app.client.new_id();
            self.request_id(id);
            id
        }

        fn request_id(&mut self, id: u32) {
            self.requested.push(id);
            self.app.client.request(self.app.surface, 3, &[id]); // frame
            self.app.client.request(self.app.surface, 6, &[]); // commit without new damage
            self.server.roundtrip();
        }

        fn sample(&self) -> FrameCallbackCutoff {
            let mut cutoff = FrameCallbackCutoff::default();
            cutoff.capture(std::slice::from_ref(&self.root));
            cutoff
        }

        fn since(&self) -> Instant {
            self.server.state.idle_frame_callbacks.pending[&self.root.id()].since
        }

        fn empty(&mut self, now: Instant, period: Duration) -> FrameCallbackCutoff {
            let mut cutoff = FrameCallbackCutoff::default();
            cutoff.capture_empty(
                std::slice::from_ref(&self.root),
                &mut self.server.state.idle_frame_callbacks,
                now,
                period,
            );
            cutoff
        }

        fn deliver(&mut self, cutoff: &FrameCallbackCutoff, millis: u64) -> Vec<(u32, u32)> {
            cutoff.send(
                &self.root,
                &test_output("WIRE"),
                Duration::from_millis(millis),
                None,
                |_| true,
            );
            self.server.roundtrip();
            self.app
                .client
                .events()
                .into_iter()
                .filter_map(|event| {
                    assert_ne!((event.sender, event.opcode), (1, 0), "wl_display.error");
                    (self.requested.contains(&event.sender) && event.opcode == 0)
                        .then(|| (event.sender, event.args[0]))
                })
                .collect()
        }
    }

    #[test]
    fn a_late_callback_only_commit_arms_a_single_wakeup_on_a_static_surface() {
        let mut scene = Scene::new();
        let queued = scene.sample();
        scene.server.state.needs_redraw = false;
        assert!(scene.server.state.idle_frame_callbacks.pending.is_empty());
        let first = scene.request();
        let armed = scene.since();
        let second = scene.request();
        assert_eq!(scene.since(), armed);
        assert!(!scene.server.state.needs_redraw);
        assert!(scene.deliver(&queued, 4).is_empty());
        let period = Duration::from_millis(8);
        let early = scene.empty(armed + period - Duration::from_nanos(1), period);
        assert!(scene.deliver(&early, 7).is_empty());
        assert_eq!(scene.since(), armed);
        let replay = scene.empty(armed + period, period);
        assert_eq!(scene.deliver(&replay, 8), [(first, 8), (second, 8)]);
        assert!(scene.server.state.idle_frame_callbacks.pending.is_empty());
    }

    #[test]
    fn empty_frame_only_retires_due_clients_even_with_matching_wire_ids() {
        let mut scene = Scene::new();
        let mut other = App::new(&mut scene.server);
        let other_root = scene.server.state.surface_for_window(other.window).unwrap();
        let first = scene.request();
        let second = other.client.new_id();
        assert_eq!(first, second, "independent clients reuse protocol numbers");
        other.client.request(other.surface, 3, &[second]);
        other.client.request(other.surface, 6, &[]);
        scene.server.roundtrip();

        let start = scene.since();
        let period = Duration::from_nanos(16_666_666);
        let later = start + Duration::from_millis(4);
        let idle = &mut scene.server.state.idle_frame_callbacks;
        assert_eq!(idle.pending.len(), 2);
        idle.pending.get_mut(&other_root.id()).unwrap().since = later;
        let mut cutoff = FrameCallbackCutoff::default();
        let roots = [scene.root.clone(), other_root.clone()];
        cutoff.capture_empty(&roots, idle, start + period, period);
        assert!(cutoff.last.contains_key(&scene.root.id()));
        assert!(!cutoff.last.contains_key(&other_root.id()));
        assert_eq!(idle.pending.len(), 1);
        assert_eq!(idle.pending[&other_root.id()].since, later);
        assert_eq!(scene.deliver(&cutoff, 17), [(first, 17)]);
        let idle = &mut scene.server.state.idle_frame_callbacks;
        cutoff.capture_empty(&roots, idle, later + period, period);
        assert!(idle.pending.is_empty());
        cutoff.send(
            &other_root,
            &test_output("SLOW"),
            Duration::from_millis(21),
            None,
            |_| true,
        );
        scene.server.roundtrip();
        let done: Vec<_> = other
            .client
            .events()
            .into_iter()
            .filter(|event| event.sender == second && event.opcode == 0)
            .map(|event| event.args[0])
            .collect();
        assert_eq!(done, [21]);
    }

    #[test]
    fn an_older_snapshot_cannot_cancel_a_late_idle_request() {
        let mut scene = Scene::new();
        let first = scene.request();
        let queued = scene.sample();
        queued.retire_idle(&mut scene.server.state.idle_frame_callbacks);
        assert!(scene.server.state.idle_frame_callbacks.pending.is_empty());
        let second = scene.request();
        let armed = scene.since();
        queued.retire_idle(&mut scene.server.state.idle_frame_callbacks);
        assert_eq!(scene.since(), armed);
        assert_eq!(scene.deliver(&queued, 4), [(first, 4)]);
        let period = Duration::from_millis(16);
        let retry = scene.empty(armed + period, period);
        assert_eq!(scene.deliver(&retry, 20), [(second, 20)]);
    }

    #[test]
    fn slow_flip_cannot_consume_a_fast_heads_recycled_callback_id() {
        let mut scene = Scene::new();
        let first = scene.request();
        let slow = scene.sample();
        let fast = scene.sample();
        assert_eq!(scene.deliver(&fast, 4), [(first, 4)]);

        // The wire id is reusable once the fast output has sent done and
        // wl_display.delete_id. It now names a different callback.
        scene.request_id(first);
        let next = scene.sample();
        assert!(scene.deliver(&slow, 16).is_empty());
        assert_eq!(scene.deliver(&next, 20), [(first, 20)]);
    }

    #[test]
    fn overlapping_submissions_send_only_their_remaining_prefix() {
        let mut scene = Scene::new();
        let empty = scene.sample();
        let first = scene.request();
        let fast = scene.sample();
        let second = scene.request();
        let slow = scene.sample();
        let third = scene.request();
        assert!(scene.deliver(&empty, 2).is_empty());
        assert_eq!(scene.deliver(&fast, 4), [(first, 4)]);
        assert_eq!(scene.deliver(&slow, 16), [(second, 16)]);
        let next = scene.sample();
        assert_eq!(scene.deliver(&next, 20), [(third, 20)]);
    }

    #[test]
    fn cancelled_frame_leaves_requests_for_an_undamaged_retry() {
        let mut scene = Scene::new();
        let first = scene.request();
        drop(scene.sample());
        let second = scene.request();
        let retry = scene.sample();
        assert_eq!(scene.deliver(&retry, 32), [(first, 32), (second, 32)]);
        assert!(scene.deliver(&retry, 48).is_empty());
    }

    #[test]
    fn destroyed_surface_ignores_pending_flip() {
        let mut scene = Scene::new();
        scene.request();
        let queued = scene.sample();
        for object in [scene.app.toplevel, scene.app.xdg, scene.app.surface] {
            scene.app.client.request(object, 0, &[]);
        }
        scene.server.roundtrip();
        assert!(scene.server.state.idle_frame_callbacks.pending.is_empty());
        assert!(scene.deliver(&queued, 16).is_empty());
    }
}
