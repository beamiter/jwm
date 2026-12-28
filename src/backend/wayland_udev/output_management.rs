use std::collections::HashSet;
/// wlr-output-management-unstable-v1 protocol implementation for JWM.
///
/// Allows clients like wlr-randr and kanshi to enumerate outputs (modes, position,
/// scale, transform, adaptive sync) and apply configuration changes.
///
/// Enumeration is sent on manager bind: for each live output we create a head and
/// one mode object per supported mode, then report current mode/position/scale/
/// transform. [`OutputManagementState::refresh`] keeps every bound manager in
/// step with later output changes (hotplug, a finished Apply) and bumps the
/// configuration serial. Apply/Test cancel a configuration built against an
/// older serial, otherwise validate it against the live outputs and (for Apply)
/// route an `OutputConfigure` backend event that performs the real DRM
/// modeset / layout change on the compositor thread.
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use log::{debug, info, warn};

use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::Transform;

use crate::backend::api::OutputConfigChange;
#[cfg(any(test, feature = "backend-wayland-udev"))]
use crate::backend::api::OutputPlacement;
#[cfg(any(test, feature = "backend-wayland-udev"))]
use crate::backend::error::BackendError;
use crate::backend::wayland::state::JwmWaylandState;
use crate::sync_ext::MutexExt;

static SERIAL_COUNTER: AtomicU32 = AtomicU32::new(1);

/// Keep the driver's capability probe separate from the enabled bit. A
/// missing or failed probe must never be treated as proof of a fixed rate.
/// The data belongs to this Smithay Output and expires on a KMS rebuild.
struct OutputAdaptiveSync {
    fixed_rate: AtomicBool,
    enabled: AtomicBool,
    override_confirmed: AtomicBool,
}

#[cfg(any(test, feature = "backend-wayland-udev"))]
pub(crate) fn init_adaptive_sync(output: &Output, fixed_rate: bool, enabled: bool) {
    output
        .user_data()
        .insert_if_missing_threadsafe(|| OutputAdaptiveSync {
            fixed_rate: AtomicBool::new(fixed_rate),
            enabled: AtomicBool::new(enabled),
            override_confirmed: AtomicBool::new(false),
        });
}

/// A new probe changes Test/Apply eligibility, never the published value.
/// The latter still belongs to the matching flip and CRTC readback.
#[cfg(any(test, feature = "backend-wayland-udev"))]
pub(crate) fn update_fixed_rate_probe(output: &Output, fixed_rate: bool) {
    if let Some(sync) = output.user_data().get::<OutputAdaptiveSync>() {
        sync.fixed_rate.store(fixed_rate, Ordering::Release);
        sync.override_confirmed.store(false, Ordering::Release);
    }
}

#[cfg(any(test, feature = "backend-wayland-udev"))]
pub(crate) fn update_adaptive_sync(
    output: &Output,
    enabled: bool,
    override_confirmed: bool,
) -> bool {
    output
        .user_data()
        .get::<OutputAdaptiveSync>()
        .is_some_and(|sync| {
            // Eligibility can change without any change to the wire value.
            sync.override_confirmed
                .store(override_confirmed, Ordering::Release);
            sync.enabled.load(Ordering::Acquire) != enabled
                && sync.enabled.swap(enabled, Ordering::AcqRel) != enabled
        })
}

fn send_adaptive_sync(head: &ZwlrOutputHeadV1, enabled: bool) {
    use zwlr_output_head_v1::AdaptiveSyncState;
    if head.version() >= 4 {
        head.adaptive_sync(if enabled {
            AdaptiveSyncState::Enabled
        } else {
            AdaptiveSyncState::Disabled
        });
    }
}

fn next_serial() -> u32 {
    SERIAL_COUNTER.fetch_add(1, Ordering::Relaxed)
}

// --- Data types ---

/// User data of one bound `zwlr_output_manager_v1`.
pub struct OutputManagerData {
    /// The registry this manager is tracked in, for its configurations.
    pub management: OutputManagementState,
}
unsafe impl Send for OutputManagerData {}

pub struct OutputHeadData {
    pub output_name: String,
}
unsafe impl Send for OutputHeadData {}

pub struct OutputModeData {
    pub output_name: String,
    pub width: i32,
    pub height: i32,
    pub refresh: i32,
}
unsafe impl Send for OutputModeData {}

pub struct OutputConfigData {
    /// The `done` serial the client built this configuration against.
    pub serial: u32,
    /// Registry holding the current serial; a configuration whose `serial`
    /// is older is cancelled instead of applied or tested.
    pub management: OutputManagementState,
    /// `test` and `apply` consume a configuration even when validation fails.
    /// Every later request except `destroy` is a protocol error.
    pub consumed: AtomicBool,
    /// Config-head objects created via `enable_head`.
    pub enabled_heads: Mutex<Vec<ZwlrOutputConfigurationHeadV1>>,
    /// Output names targeted by `disable_head`.
    pub disabled_heads: Mutex<Vec<String>>,
}
unsafe impl Send for OutputConfigData {}

fn admit_configuration_request(consumed: &AtomicBool, consumes: bool) -> bool {
    if consumes {
        consumed
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    } else {
        !consumed.load(Ordering::Relaxed)
    }
}

#[derive(Default, Clone)]
pub struct PendingHeadConfig {
    /// Mode chosen via `set_mode`, resolved to `(w, h, refresh_mhz)`.
    pub mode: Option<(i32, i32, i32)>,
    /// Mode chosen via `set_custom_mode`, as `(w, h, refresh_mhz)`.
    pub custom_mode: Option<(i32, i32, i32)>,
    pub position: Option<(i32, i32)>,
    /// wl_output transform numeric value (0..=7).
    pub transform: Option<i32>,
    pub scale: Option<f64>,
    pub adaptive_sync: Option<bool>,
}

pub struct OutputConfigHeadData {
    pub output_name: String,
    pub pending: Mutex<PendingHeadConfig>,
}
unsafe impl Send for OutputConfigHeadData {}

#[derive(Debug, Clone)]
struct OutputConfigValidationError {
    reason: String,
    output_name: Option<String>,
    field: Option<&'static str>,
    drm_property: Option<&'static str>,
    requested_value: Option<String>,
}

impl OutputConfigValidationError {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            output_name: None,
            field: None,
            drm_property: None,
            requested_value: None,
        }
    }

    fn for_output(output_name: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            output_name: Some(output_name.into()),
            field: None,
            drm_property: None,
            requested_value: None,
        }
    }

    fn field(
        output_name: impl Into<String>,
        field: &'static str,
        drm_property: Option<&'static str>,
        requested_value: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            reason: reason.into(),
            output_name: Some(output_name.into()),
            field: Some(field),
            drm_property,
            requested_value: Some(requested_value.into()),
        }
    }

    fn into_rejection(
        self,
        serial: u32,
        action: &'static str,
    ) -> crate::backend::api::OutputManagementRejectedConfig {
        crate::backend::api::OutputManagementRejectedConfig {
            attempted_at_unix_ms: now_unix_ms(),
            serial,
            action: action.to_string(),
            reason: self.reason,
            output_name: self.output_name,
            field: self.field.map(str::to_string),
            drm_property: self.drm_property.map(str::to_string),
            requested_value: self.requested_value,
        }
    }
}

impl std::fmt::Display for OutputConfigValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn mode_value(w: i32, h: i32, refresh: i32) -> String {
    format!("{w}x{h}@{refresh}")
}

// --- Head registry ---

/// One mode of a head as published: `(width, height, refresh_mhz, preferred)`.
type ModeSnapshot = (i32, i32, i32, bool);

/// Everything a head reports about one output, captured by value so a later
/// refresh can tell what changed. Two outputs with equal snapshots look the
/// same to a client, so a KMS rebuild that recreates identical `Output`s
/// sends nothing.
#[derive(Clone, Debug, PartialEq)]
struct HeadSnapshot {
    name: String,
    description: String,
    physical_size: (i32, i32),
    make: String,
    model: String,
    serial_number: String,
    modes: Vec<ModeSnapshot>,
    /// Index into `modes`.
    current_mode: Option<usize>,
    enabled: bool,
    adaptive_sync: bool,
    position: (i32, i32),
    transform: Transform,
    scale: f64,
}

impl HeadSnapshot {
    fn capture(output: &Output, soft_disabled: bool) -> Self {
        let props = output.physical_properties();
        let current = output.current_mode();
        let preferred = output.preferred_mode();
        let all_modes = output.modes();
        let modes = all_modes
            .iter()
            .map(|mode| {
                (
                    mode.size.w,
                    mode.size.h,
                    mode.refresh,
                    Some(*mode) == preferred,
                )
            })
            .collect();
        let location = output.current_location();
        Self {
            name: output.name(),
            description: output.description(),
            physical_size: (props.size.w, props.size.h),
            make: props.make,
            model: props.model,
            serial_number: props.serial_number,
            modes,
            current_mode: current.and_then(|mode| all_modes.iter().position(|m| *m == mode)),
            // A head is enabled when it is actively driving a CRTC. Outputs
            // soft-disabled by an earlier `disable_head` Apply are reported
            // as disabled.
            enabled: !soft_disabled,
            adaptive_sync: !soft_disabled
                && output
                    .user_data()
                    .get::<OutputAdaptiveSync>()
                    .is_some_and(|sync| sync.enabled.load(Ordering::Acquire)),
            position: (location.x, location.y),
            transform: output.current_transform(),
            scale: output.current_scale().fractional_scale(),
        }
    }

    /// Whether `other` describes the same head with the same mode list, so
    /// the difference can be sent as property events on the existing head.
    /// Heads cannot rename themselves or drop modes in place.
    fn same_identity(&self, other: &Self) -> bool {
        self.name == other.name
            && self.description == other.description
            && self.physical_size == other.physical_size
            && self.make == other.make
            && self.model == other.model
            && self.serial_number == other.serial_number
            && self.modes == other.modes
    }
}

/// How one refresh moves every manager's heads from the published snapshot
/// to the current one.
#[derive(Debug, Default, PartialEq)]
struct HeadRefreshPlan {
    /// Heads to finish, by output name: the output is gone, or changed in a
    /// way a head cannot describe in place.
    remove: Vec<String>,
    /// Indices into the current snapshot of heads to introduce.
    add: Vec<usize>,
    /// `(published, current)` index pairs of heads whose properties changed.
    update: Vec<(usize, usize)>,
}

impl HeadRefreshPlan {
    fn is_empty(&self) -> bool {
        self.remove.is_empty() && self.add.is_empty() && self.update.is_empty()
    }
}

fn plan_head_refresh(published: &[HeadSnapshot], current: &[HeadSnapshot]) -> HeadRefreshPlan {
    let mut plan = HeadRefreshPlan::default();
    for (old_index, old) in published.iter().enumerate() {
        match current.iter().position(|new| new.name == old.name) {
            Some(new_index) if current[new_index].same_identity(old) => {
                if current[new_index] != *old {
                    plan.update.push((old_index, new_index));
                }
            }
            _ => plan.remove.push(old.name.clone()),
        }
    }
    for (new_index, new) in current.iter().enumerate() {
        let kept = published
            .iter()
            .any(|old| old.name == new.name && old.same_identity(new));
        if !kept {
            plan.add.push(new_index);
        }
    }
    plan
}

/// A head one manager was sent, with its mode objects in snapshot order.
struct SentHead {
    output_name: String,
    head: ZwlrOutputHeadV1,
    modes: Vec<ZwlrOutputModeV1>,
}

impl SentHead {
    /// Tell the client the head and its modes are gone; both become inert.
    fn finish(&self) {
        for mode in &self.modes {
            mode.finished();
        }
        self.head.finished();
    }

    /// Send the properties that differ between `old` and `new`, which share
    /// an identity (see [`HeadSnapshot::same_identity`]).
    fn send_changes(&self, old: &HeadSnapshot, new: &HeadSnapshot) {
        if old.enabled != new.enabled {
            self.head.enabled(i32::from(new.enabled));
        }
        if old.current_mode != new.current_mode
            && let Some(mode) = new.current_mode.and_then(|index| self.modes.get(index))
        {
            self.head.current_mode(mode);
        }
        if old.position != new.position {
            self.head.position(new.position.0, new.position.1);
        }
        if old.transform != new.transform {
            self.head.transform(new.transform.into());
        }
        if old.scale != new.scale {
            self.head.scale(new.scale);
        }
        if old.adaptive_sync != new.adaptive_sync {
            send_adaptive_sync(&self.head, new.adaptive_sync);
        }
    }
}

struct ManagerHeads {
    manager: ZwlrOutputManagerV1,
    heads: Vec<SentHead>,
}

struct OutputManagementInner {
    /// Serial of the latest `done`. A configuration created with any other
    /// serial was built against outdated heads and is cancelled.
    serial: u32,
    /// The head state `serial` describes, one entry per output.
    published: Vec<HeadSnapshot>,
    managers: Vec<ManagerHeads>,
}

/// Every bound output manager with the heads it was sent, and the serial of
/// the latest `done`. Shared by the global, each manager and each
/// configuration, so an Apply or Test can tell whether the client saw the
/// current output layout.
#[derive(Clone)]
pub struct OutputManagementState {
    inner: Arc<Mutex<OutputManagementInner>>,
}

impl OutputManagementState {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(OutputManagementInner {
                serial: next_serial(),
                published: Vec::new(),
                managers: Vec::new(),
            })),
        }
    }

    /// Serial of the latest `done` sent to the managers.
    pub fn serial(&self) -> u32 {
        self.inner.lock_safe().serial
    }

    /// Bring every bound manager in line with `outputs`: finish the heads of
    /// outputs that are gone, introduce heads for new ones, send changed
    /// properties (mode, position, transform, scale, enabled) on the rest,
    /// then `done` with a new serial. Call it after anything that can change
    /// the outputs: hotplug, a KMS rebuild, the end of an `OutputConfigure`.
    ///
    /// Cheap when nothing changed, which sends nothing and keeps the serial.
    /// Returns whether events were queued, so the caller can flush clients.
    pub fn refresh(
        &self,
        dh: &DisplayHandle,
        outputs: &[Output],
        soft_disabled: &HashSet<String>,
    ) -> bool {
        let current: Vec<HeadSnapshot> = outputs
            .iter()
            .map(|output| HeadSnapshot::capture(output, soft_disabled.contains(&output.name())))
            .collect();
        let mut inner = self.inner.lock_safe();
        inner.managers.retain(|entry| entry.manager.is_alive());
        let plan = plan_head_refresh(&inner.published, &current);
        if plan.is_empty() {
            return false;
        }
        let serial = next_serial();
        let inner = &mut *inner;
        for entry in &mut inner.managers {
            entry.apply(dh, &plan, &inner.published, &current);
            entry.manager.done(serial);
        }
        inner.serial = serial;
        inner.published = current;
        !inner.managers.is_empty()
    }

    /// Start tracking `manager` and send it every published head followed by
    /// `done` with the current serial. The caller refreshes first, so the
    /// published heads are the live outputs.
    fn add_manager(&self, dh: &DisplayHandle, client: &Client, manager: ZwlrOutputManagerV1) {
        let mut inner = self.inner.lock_safe();
        let heads = inner
            .published
            .iter()
            .filter_map(|snapshot| send_head(dh, client, &manager, snapshot))
            .collect();
        manager.done(inner.serial);
        inner.managers.push(ManagerHeads { manager, heads });
    }

    /// Stop tracking `manager` (after `stop`, or once it is destroyed).
    fn remove_manager(&self, manager: &ZwlrOutputManagerV1) {
        self.inner
            .lock_safe()
            .managers
            .retain(|entry| entry.manager != *manager && entry.manager.is_alive());
    }

    #[cfg(test)]
    fn manager_count(&self) -> usize {
        self.inner.lock_safe().managers.len()
    }
}

impl ManagerHeads {
    fn apply(
        &mut self,
        dh: &DisplayHandle,
        plan: &HeadRefreshPlan,
        published: &[HeadSnapshot],
        current: &[HeadSnapshot],
    ) {
        // A head the client already released needs no further events.
        self.heads.retain(|sent| sent.head.is_alive());
        for name in &plan.remove {
            if let Some(index) = self.heads.iter().position(|sent| sent.output_name == *name) {
                self.heads.remove(index).finish();
            }
        }
        for &(old_index, new_index) in &plan.update {
            let (old, new) = (&published[old_index], &current[new_index]);
            if let Some(sent) = self.heads.iter().find(|sent| sent.output_name == new.name) {
                sent.send_changes(old, new);
            }
        }
        let Some(client) = self.manager.client() else {
            return;
        };
        for &new_index in &plan.add {
            if let Some(sent) = send_head(dh, &client, &self.manager, &current[new_index]) {
                self.heads.push(sent);
            }
        }
    }
}

/// Initialize the wlr-output-management global. The returned registry is the
/// one [`OutputManagementState::refresh`] must be called on when outputs
/// change; the global, its managers and their configurations share it.
pub fn init_output_management(dh: &DisplayHandle) -> OutputManagementState {
    let management = OutputManagementState::new();
    dh.create_global::<JwmWaylandState, ZwlrOutputManagerV1, _>(4, management.clone());
    info!("[udev/wayland] zwlr-output-management-unstable-v1 global registered");
    management
}

// --- GlobalDispatch for the manager ---

impl GlobalDispatch<ZwlrOutputManagerV1, OutputManagementState> for JwmWaylandState {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        global_data: &OutputManagementState,
        data_init: &mut DataInit<'_, Self>,
    ) {
        state.record_protocol_bind("zwlr_output_manager_v1");
        // Announce any output change the managers already bound have not
        // seen yet, so the new manager and the old ones share one serial.
        global_data.refresh(dh, &state.outputs, &state.soft_disabled_outputs);
        let manager = data_init.init(
            resource,
            OutputManagerData {
                management: global_data.clone(),
            },
        );
        global_data.add_manager(dh, client, manager);
    }

    /// Output configuration is privileged: a sandboxed (wp_security_context)
    /// client must not reconfigure the displays.
    fn can_view(client: Client, _global_data: &OutputManagementState) -> bool {
        !crate::backend::wayland::state::client_is_sandboxed(&client)
    }
}

/// Create a head (and its mode objects) for `snapshot` on `manager` and
/// report its current state. `None` when the client is gone.
fn send_head(
    dh: &DisplayHandle,
    client: &Client,
    manager: &ZwlrOutputManagerV1,
    snapshot: &HeadSnapshot,
) -> Option<SentHead> {
    let version = manager.version();
    let name = snapshot.name.clone();

    let Ok(head) = client.create_resource::<ZwlrOutputHeadV1, _, JwmWaylandState>(
        dh,
        version,
        OutputHeadData {
            output_name: name.clone(),
        },
    ) else {
        warn!("[output-mgmt] failed to create head resource for {name}");
        return None;
    };

    manager.head(&head);
    head.name(name.clone());
    head.description(snapshot.description.clone());
    head.physical_size(snapshot.physical_size.0, snapshot.physical_size.1);

    let mut modes = Vec::with_capacity(snapshot.modes.len());
    for &(width, height, refresh, preferred) in &snapshot.modes {
        let Ok(mode) = client.create_resource::<ZwlrOutputModeV1, _, JwmWaylandState>(
            dh,
            version,
            OutputModeData {
                output_name: name.clone(),
                width,
                height,
                refresh,
            },
        ) else {
            // Only a dead client refuses a resource; it needs no more events.
            return None;
        };
        head.mode(&mode);
        mode.size(width, height);
        mode.refresh(refresh);
        if preferred {
            mode.preferred();
        }
        modes.push(mode);
    }

    head.enabled(i32::from(snapshot.enabled));
    if let Some(mode) = snapshot.current_mode.and_then(|index| modes.get(index)) {
        head.current_mode(mode);
    }
    head.position(snapshot.position.0, snapshot.position.1);
    head.transform(snapshot.transform.into());
    head.scale(snapshot.scale);

    if version >= 2 {
        head.make(snapshot.make.clone());
        head.model(snapshot.model.clone());
        head.serial_number(snapshot.serial_number.clone());
    }

    send_adaptive_sync(&head, snapshot.adaptive_sync);

    Some(SentHead {
        output_name: name,
        head,
        modes,
    })
}

// --- Dispatch for the manager ---

impl Dispatch<ZwlrOutputManagerV1, OutputManagerData> for JwmWaylandState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        data: &OutputManagerData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwlr_output_manager_v1::Request::CreateConfiguration { id, serial } => {
                data_init.init(
                    id,
                    OutputConfigData {
                        serial,
                        management: data.management.clone(),
                        consumed: AtomicBool::new(false),
                        enabled_heads: Mutex::new(Vec::new()),
                        disabled_heads: Mutex::new(Vec::new()),
                    },
                );
            }
            zwlr_output_manager_v1::Request::Stop => {
                // The protocol answers `stop` with the `finished` destructor
                // event, and clients such as nwg-displays or way-displays wait
                // for it before tearing down. Nothing else is queued for this
                // manager once it leaves the registry, so it can finish at once.
                data.management.remove_manager(resource);
                resource.finished();
            }
            _ => {}
        }
    }

    fn destroyed(
        _state: &mut Self,
        _client: ClientId,
        resource: &ZwlrOutputManagerV1,
        data: &OutputManagerData,
    ) {
        data.management.remove_manager(resource);
    }
}

/// Preserve the configuration's own registry and serial across the gap
/// between protocol dispatch and the backend applying this request.
pub struct PendingOutputAck {
    resource: ZwlrOutputConfigurationV1,
    management: OutputManagementState,
    serial: u32,
}

impl PendingOutputAck {
    /// Announce any changes first so the client gets the serial to retry
    /// with. A cancelled request never receives a second terminal event.
    pub(super) fn cancel_if_outdated(
        &self,
        state: &mut JwmWaylandState,
        action: &'static str,
    ) -> bool {
        self.management.refresh(
            &state.display_handle,
            &state.outputs,
            &state.soft_disabled_outputs,
        );
        let current = self.management.serial();
        if self.serial == current {
            return false;
        }
        let error = OutputConfigValidationError::new(format!(
            "configuration serial {} is outdated (current serial {current}); the outputs changed",
            self.serial
        ));
        debug!("[output-mgmt] {action} cancelled: {error}");
        state.last_output_management_rejection = Some(error.into_rejection(self.serial, action));
        self.resource.cancelled();
        true
    }

    pub(super) fn complete(self, ok: bool) {
        if ok {
            self.resource.succeeded();
        } else {
            self.resource.failed();
        }
    }
}

// --- Dispatch for configuration ---

impl Dispatch<ZwlrOutputConfigurationV1, OutputConfigData> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        data: &OutputConfigData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let consumes = matches!(
            &request,
            zwlr_output_configuration_v1::Request::Apply
                | zwlr_output_configuration_v1::Request::Test
        );
        let destroys = matches!(&request, zwlr_output_configuration_v1::Request::Destroy);
        if !destroys && !admit_configuration_request(&data.consumed, consumes) {
            resource.post_error(
                zwlr_output_configuration_v1::Error::AlreadyUsed,
                "output configuration was already applied or tested",
            );
            return;
        }

        match request {
            zwlr_output_configuration_v1::Request::EnableHead { id, head } => {
                let output_name = head
                    .data::<OutputHeadData>()
                    .map(|d| d.output_name.clone())
                    .unwrap_or_default();
                let config_head = data_init.init(
                    id,
                    OutputConfigHeadData {
                        output_name,
                        pending: Mutex::new(PendingHeadConfig::default()),
                    },
                );
                data.enabled_heads.lock_safe().push(config_head);
            }
            zwlr_output_configuration_v1::Request::DisableHead { head } => {
                if let Some(d) = head.data::<OutputHeadData>() {
                    data.disabled_heads.lock_safe().push(d.output_name.clone());
                }
            }
            zwlr_output_configuration_v1::Request::Apply
            | zwlr_output_configuration_v1::Request::Test => {
                let apply = matches!(request, zwlr_output_configuration_v1::Request::Apply);
                let action = if apply { "apply" } else { "test" };
                let reply = PendingOutputAck {
                    resource: resource.clone(),
                    management: data.management.clone(),
                    serial: data.serial,
                };
                if reply.cancel_if_outdated(state, action) {
                    return;
                }
                match build_changes(state, data) {
                    Ok(changes) if apply => {
                        debug!("[output-mgmt] apply: {} change(s)", changes.len());
                        // Keep the reply FIFO-matched to the backend event.
                        // Only KMS can report the result of an actual Apply.
                        state.pending_output_acks.push_back(reply);
                        state.push_event(crate::backend::api::BackendEvent::OutputConfigure {
                            changes,
                        });
                    }
                    Ok(_) => reply.complete(true),
                    Err(e) => {
                        if apply {
                            warn!("[output-mgmt] apply rejected: {e}");
                        } else {
                            debug!("[output-mgmt] test rejected: {e}");
                        }
                        state.last_output_management_rejection =
                            Some(e.into_rejection(data.serial, action));
                        reply.complete(false);
                    }
                }
            }
            zwlr_output_configuration_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

/// Compare a `(width, height, refresh_mhz)` request to a smithay current mode.
/// Returns true when the request would actually change the mode (so a real
/// DRM modeset would be needed). A `refresh` of 0 means "any refresh" — i.e.
/// only width/height must match.
fn mode_is_change(current: Option<smithay::output::Mode>, requested: (i32, i32, i32)) -> bool {
    let (w, h, refresh) = requested;
    match current {
        None => true,
        Some(cur) => {
            !(cur.size.w == w
                && cur.size.h == h
                && (refresh == 0 || (i64::from(cur.refresh) - i64::from(refresh)).abs() <= 200))
        }
    }
}

pub(crate) fn output_extent_is_supported(position: (i32, i32), mode_size: (i32, i32)) -> bool {
    const MAX_FRAMEBUFFER_EXTENT: i32 = 32_768;
    let (x, y) = position;
    let (width, height) = mode_size;
    x >= 0
        && y >= 0
        && width > 0
        && height > 0
        && x.checked_add(width)
            .is_some_and(|right| right <= MAX_FRAMEBUFFER_EXTENT)
        && y.checked_add(height)
            .is_some_and(|bottom| bottom <= MAX_FRAMEBUFFER_EXTENT)
}

/// Position edits never implicitly enable a soft-disabled output or change
/// a mode, DPMS, scale, transform or adaptive sync preference.
#[cfg(any(test, feature = "backend-wayland-udev"))]
pub(super) fn position_changes(
    layout: &[OutputPlacement],
    active: &[OutputPlacement],
) -> Result<Vec<OutputConfigChange>, BackendError> {
    OutputPlacement::validate(layout, active)?;
    let mut changes = Vec::new();
    for entry in layout {
        let position = (entry.x, entry.y);
        if !output_extent_is_supported(position, (entry.width, entry.height)) {
            return Err(BackendError::Message(format!(
                "Position of {} exceeds the compositor framebuffer limit",
                entry.name
            )));
        }
        if !active.contains(entry) {
            changes.push(OutputConfigChange {
                name: entry.name.clone(),
                enabled: true,
                position: Some(position),
                mode: None,
                transform: None,
                scale: None,
                adaptive_sync: None,
            });
        }
    }
    Ok(changes)
}

/// Convert a wl_output transform numeric value (0..=7) into a smithay `Transform`.
pub(super) fn wl_transform_to_smithay(value: i32) -> Transform {
    match value {
        1 => Transform::_90,
        2 => Transform::_180,
        3 => Transform::_270,
        4 => Transform::Flipped,
        5 => Transform::Flipped90,
        6 => Transform::Flipped180,
        7 => Transform::Flipped270,
        _ => Transform::Normal,
    }
}

/// Physical pixels in the desktop axes, before scanout rotates them into
/// the connector's native mode. The Wayland client scale does not apply.
pub(super) fn desktop_pixel_size(mode: (i32, i32), transform: Transform) -> (i32, i32) {
    let size: smithay::utils::Size<i32, smithay::utils::Physical> = mode.into();
    let desktop = transform.transform_size(size);
    (desktop.w, desktop.h)
}

#[derive(Clone)]
pub(super) struct FramebufferHead {
    name: String,
    origin: (i32, i32),
    mode: (i32, i32),
    transform: Transform,
}

impl FramebufferHead {
    pub(super) fn of(output: &Output) -> Option<Self> {
        let location = output.current_location();
        let mode = output.current_mode()?;
        Some(Self {
            name: output.name(),
            origin: (location.x, location.y),
            mode: (mode.size.w, mode.size.h),
            transform: output.current_transform(),
        })
    }

    #[cfg(test)]
    pub(super) fn normal(name: &str, origin: (i32, i32), mode: (i32, i32)) -> Self {
        Self {
            name: name.into(),
            origin,
            mode,
            transform: Transform::Normal,
        }
    }
}

/// Project the physical framebuffer envelope after a configuration without
/// mutating KMS. Soft-disable retains geometry, matching `KmsState`.
pub(super) fn proposed_output_framebuffer_size(
    current_outputs: &[FramebufferHead],
    changes: &[OutputConfigChange],
) -> Result<(u32, u32), String> {
    let mut layout = current_outputs.to_vec();
    for change in changes {
        let Some(head) = layout.iter_mut().find(|head| head.name == change.name) else {
            return Err(format!("unknown output '{}'", change.name));
        };
        if !change.enabled {
            continue;
        }
        if let Some(position) = change.position {
            head.origin = position;
        }
        if let Some((width, height, _)) = change.mode {
            if width <= 0 || height <= 0 {
                return Err(format!(
                    "invalid mode {width}x{height} for output '{}'",
                    change.name
                ));
            }
            head.mode = (width, height);
        }
        if let Some(transform) = change.transform {
            head.transform = wl_transform_to_smithay(transform);
        }
    }
    if layout.is_empty() {
        return Ok((1920, 1080));
    }
    let bounded_extent = |origin: i32, size: i32| {
        (i64::from(origin) + i64::from(size)).clamp(0, i64::from(i32::MAX)) as u32
    };
    Ok(layout.iter().fold((1, 1), |(w, h), head| {
        let size = desktop_pixel_size(head.mode, head.transform);
        (
            w.max(bounded_extent(head.origin.0, size.0)),
            h.max(bounded_extent(head.origin.1, size.1)),
        )
    }))
}

/// A fixed-rate head can echo disabled without an explicit override.
fn adaptive_sync_request_supported(output: &Output, request: Option<bool>) -> bool {
    match request {
        None => true,
        Some(true) => false,
        Some(false) => output
            .user_data()
            .get::<OutputAdaptiveSync>()
            .is_some_and(|sync| {
                sync.fixed_rate.load(Ordering::Acquire) && !sync.enabled.load(Ordering::Acquire)
            }),
    }
}

/// wlr-randr v4 sends adaptive sync even on a position-only edit. A
/// switchable panel may echo an explicit and confirmed setting while keeping
/// its current mode. An automatic fullscreen decision cannot be pinned here.
fn echoes_vrr_override(output: &Output, requested: bool, mode: Option<(i32, i32, i32)>) -> bool {
    output.current_mode().is_some_and(|current| {
        mode.is_none_or(|(w, h, refresh)| {
            current.size.w == w
                && current.size.h == h
                && (refresh == 0 || current.refresh == refresh)
        })
    }) && output
        .user_data()
        .get::<OutputAdaptiveSync>()
        .is_some_and(|sync| {
            sync.override_confirmed.load(Ordering::Acquire)
                && sync.enabled.load(Ordering::Acquire) == requested
        })
}

/// Validate the pending configuration against live outputs and lower it into a
/// list of `OutputConfigChange`. Returns `Err` with a reason if invalid.
fn build_changes(
    state: &JwmWaylandState,
    data: &OutputConfigData,
) -> Result<Vec<OutputConfigChange>, OutputConfigValidationError> {
    let mut changes = Vec::new();
    let allow_modeset = crate::config::CONFIG
        .load()
        .behavior()
        .wlr_output_mgmt_allow_modeset;

    for config_head in data.enabled_heads.lock_safe().iter() {
        let Some(head_data) = config_head.data::<OutputConfigHeadData>() else {
            continue;
        };
        let name = head_data.output_name.clone();

        let output = state
            .outputs
            .iter()
            .find(|o| o.name() == name)
            .ok_or_else(|| {
                OutputConfigValidationError::for_output(&name, format!("unknown output '{name}'"))
            })?;

        let pending = head_data.pending.lock_safe().clone();

        // set_mode takes precedence over set_custom_mode; both express (w, h, refresh).
        let requested_mode = pending.mode.or(pending.custom_mode);
        if let Some((w, h, refresh)) = requested_mode {
            if w <= 0 || h <= 0 || refresh < 0 {
                return Err(OutputConfigValidationError::field(
                    &name,
                    "mode",
                    Some("MODE_ID"),
                    mode_value(w, h, refresh),
                    format!("invalid mode {w}x{h}@{refresh} for '{name}'"),
                ));
            }
            // For modes selected via set_mode, ensure they belong to the output.
            if pending.mode.is_some() {
                let known = output.modes().iter().any(|m| {
                    m.size.w == w
                        && m.size.h == h
                        && (refresh == 0
                            || (i64::from(m.refresh) - i64::from(refresh)).abs() <= 200)
                });
                if !known {
                    return Err(OutputConfigValidationError::field(
                        &name,
                        "mode",
                        Some("MODE_ID"),
                        mode_value(w, h, refresh),
                        format!("mode {w}x{h}@{refresh} not on '{name}'"),
                    ));
                }
            }
            // Reject up-front when a real modeset is requested but the safety
            // gate is closed. Without this, Apply would silently drop the mode
            // change at the KMS layer and still report succeeded() to the
            // client — lying about which fields were applied.
            if !allow_modeset && mode_is_change(output.current_mode(), (w, h, refresh)) {
                return Err(OutputConfigValidationError::field(
                    &name,
                    "mode",
                    Some("MODE_ID"),
                    mode_value(w, h, refresh),
                    format!(
                        "mode change to {w}x{h}@{refresh} for '{name}' rejected: \
                         behavior.wlr_output_mgmt_allow_modeset = false"
                    ),
                ));
            }
        }

        if let Some(t) = pending.transform {
            if !(0..=7).contains(&t) {
                return Err(OutputConfigValidationError::field(
                    &name,
                    "transform",
                    Some("rotation/reflection"),
                    t.to_string(),
                    format!("invalid transform {t} for '{name}'"),
                ));
            }
        }

        if let Some(s) = pending.scale {
            if s <= 0.0 {
                return Err(OutputConfigValidationError::field(
                    &name,
                    "scale",
                    None,
                    s.to_string(),
                    format!("invalid scale {s} for '{name}'"),
                ));
            }
        }

        let override_echo = pending
            .adaptive_sync
            .filter(|&value| !adaptive_sync_request_supported(output, Some(value)));
        if let Some(value) = override_echo
            && (state.soft_disabled_outputs.contains(&name)
                || !echoes_vrr_override(output, value, requested_mode))
        {
            let requested = if value { "enabled" } else { "disabled" };
            return Err(OutputConfigValidationError::field(
                &name,
                "adaptive_sync",
                Some("VRR_ENABLED"),
                requested,
                format!(
                    "adaptive sync request '{requested}' for '{name}' is not transactionally supported"
                ),
            ));
        }

        if pending.position.is_some() || requested_mode.is_some() || pending.transform.is_some() {
            let position = pending.position.unwrap_or_else(|| {
                let current = output.current_location();
                (current.x, current.y)
            });
            let mode_size = requested_mode
                .map(|(width, height, _)| (width, height))
                .or_else(|| output.current_mode().map(|mode| (mode.size.w, mode.size.h)))
                .ok_or_else(|| {
                    OutputConfigValidationError::field(
                        &name,
                        "layout_extent",
                        None,
                        format!("{},{}", position.0, position.1),
                        format!("cannot validate position for '{name}' without an active mode"),
                    )
                })?;
            let transform = pending
                .transform
                .map(wl_transform_to_smithay)
                .unwrap_or_else(|| output.current_transform());
            let size = desktop_pixel_size(mode_size, transform);
            if !output_extent_is_supported(position, size) {
                return Err(OutputConfigValidationError::field(
                    &name,
                    "layout_extent",
                    None,
                    format!("{},{}", position.0, position.1),
                    format!(
                        "position ({},{}) with extent {}x{} for '{name}' is outside the compositor framebuffer domain",
                        position.0, position.1, size.0, size.1
                    ),
                ));
            }
        }

        changes.push(OutputConfigChange {
            name,
            enabled: true,
            // With the gate closed, the only accepted mode is an echo
            // of the current one. KMS treats every Some as a modeset
            // request, so leave the hardware mode untouched on Apply.
            mode: requested_mode.filter(|_| allow_modeset && override_echo.is_none()),
            position: pending.position,
            transform: pending.transform,
            scale: pending.scale,
            // A reprobe or policy change can invalidate the no-op before
            // Apply even if it did not change the manager's wire serial.
            adaptive_sync: pending.adaptive_sync,
        });
    }

    for name in data.disabled_heads.lock_safe().iter() {
        if !state.outputs.iter().any(|output| output.name() == *name) {
            return Err(OutputConfigValidationError::for_output(
                name,
                format!("unknown output '{name}'"),
            ));
        }
        changes.push(OutputConfigChange {
            name: name.clone(),
            enabled: false,
            mode: None,
            position: None,
            transform: None,
            scale: None,
            adaptive_sync: None,
        });
    }

    // A second entry for the same head must not smuggle in a modeset or
    // disable after the first entry passed as an adaptive-sync echo.
    for echo in changes.iter().filter(|c| c.adaptive_sync.is_some()) {
        if changes.iter().filter(|c| c.name == echo.name).count() != 1 {
            return Err(OutputConfigValidationError::for_output(
                &echo.name,
                "duplicate head in adaptive sync configuration",
            ));
        }
    }

    if !output_config_leaves_enabled_output(
        state.outputs.iter().map(|output| output.name()),
        &state.soft_disabled_outputs,
        &changes,
    ) {
        return Err(OutputConfigValidationError::new(
            "configuration would leave no enabled outputs",
        ));
    }

    // Keep protocol Test and Apply under the same opt-in. Apply preallocates
    // the complete replacement GL chain before mutating any output; physical
    // envelope changes share the existing explicit modeset policy gate.
    let current_layout = state
        .outputs
        .iter()
        .map(|output| {
            FramebufferHead::of(output).ok_or_else(|| {
                OutputConfigValidationError::field(
                    output.name(),
                    "layout_extent",
                    None,
                    "missing-current-mode",
                    format!(
                        "cannot validate framebuffer envelope: output '{}' has no current mode",
                        output.name()
                    ),
                )
            })
        })
        .collect::<Result<Vec<_>, OutputConfigValidationError>>()?;
    let current_size = proposed_output_framebuffer_size(&current_layout, &[])
        .map_err(OutputConfigValidationError::new)?;
    let proposed_size = proposed_output_framebuffer_size(&current_layout, &changes)
        .map_err(OutputConfigValidationError::new)?;
    if proposed_size != current_size && !allow_modeset {
        return Err(OutputConfigValidationError::field(
            "*",
            "layout_extent",
            None,
            format!("{}x{}", proposed_size.0, proposed_size.1),
            format!(
                "runtime framebuffer envelope change from {}x{} to {}x{} requires behavior.wlr_output_mgmt_allow_modeset=true",
                current_size.0, current_size.1, proposed_size.0, proposed_size.1
            ),
        ));
    }

    Ok(changes)
}

fn output_config_leaves_enabled_output(
    outputs: impl IntoIterator<Item = String>,
    soft_disabled_outputs: &std::collections::HashSet<String>,
    changes: &[OutputConfigChange],
) -> bool {
    let mut enabled_outputs: std::collections::HashSet<String> = outputs
        .into_iter()
        .filter(|name| !soft_disabled_outputs.contains(name))
        .collect();

    for change in changes {
        if change.enabled {
            enabled_outputs.insert(change.name.clone());
        } else {
            enabled_outputs.remove(&change.name);
        }
    }

    !enabled_outputs.is_empty()
}

// --- Dispatch for configuration head ---

impl Dispatch<ZwlrOutputConfigurationHeadV1, OutputConfigHeadData> for JwmWaylandState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        data: &OutputConfigHeadData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mut pending = data.pending.lock_safe();
        match request {
            zwlr_output_configuration_head_v1::Request::SetMode { mode } => {
                if let Some(m) = mode.data::<OutputModeData>() {
                    pending.mode = Some((m.width, m.height, m.refresh));
                }
            }
            zwlr_output_configuration_head_v1::Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                pending.custom_mode = Some((width, height, refresh));
            }
            zwlr_output_configuration_head_v1::Request::SetPosition { x, y } => {
                pending.position = Some((x, y));
            }
            zwlr_output_configuration_head_v1::Request::SetTransform { transform } => {
                if let Ok(t) = transform.into_result() {
                    pending.transform = Some(t as i32);
                }
            }
            zwlr_output_configuration_head_v1::Request::SetScale { scale } => {
                pending.scale = Some(scale);
            }
            zwlr_output_configuration_head_v1::Request::SetAdaptiveSync { state } => {
                if let Ok(s) = state.into_result() {
                    pending.adaptive_sync =
                        Some(s == zwlr_output_head_v1::AdaptiveSyncState::Enabled);
                }
            }
            _ => {}
        }
    }
}

// --- Dispatch for head (events only; release in v4) ---

impl Dispatch<ZwlrOutputHeadV1, OutputHeadData> for JwmWaylandState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ZwlrOutputHeadV1,
        _request: zwlr_output_head_v1::Request,
        _data: &OutputHeadData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

// --- Dispatch for mode (events only; release in v4) ---

impl Dispatch<ZwlrOutputModeV1, OutputModeData> for JwmWaylandState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ZwlrOutputModeV1,
        _request: zwlr_output_mode_v1::Request,
        _data: &OutputModeData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

/// Raw Wayland wire client for the protocol tests in this directory. It
/// drives a real `Display<JwmWaylandState>` over a socket pair without a
/// client library, the way `lifecycle_tests` does, so a test can bind a
/// global, send requests and assert on the exact events the server wrote.
#[cfg(test)]
pub(crate) mod wire_test_support {
    use crate::backend::wayland::state::{JwmClientState, JwmWaylandState};
    use smithay::output::{Mode, Output, PhysicalProperties, Subpixel};
    use smithay::reexports::calloop::{EventLoop, channel};
    use smithay::reexports::wayland_server::{Display, DisplayHandle};
    use smithay::wayland::security_context::SecurityContext;
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    const DISPLAY_ID: u32 = 1;
    const REGISTRY_ID: u32 = 2;

    /// One server-to-client message.
    #[derive(Debug)]
    pub(crate) struct WireEvent {
        pub(crate) sender: u32,
        pub(crate) opcode: u16,
        pub(crate) payload: Vec<u8>,
    }

    impl WireEvent {
        /// The `index`th 32-bit argument word (an object id, uint or int).
        pub(crate) fn word(&self, index: usize) -> u32 {
            read_u32(&self.payload, index * 4)
        }

        /// Every argument as 32-bit words.
        pub(crate) fn words(&self) -> Vec<u32> {
            (0..self.payload.len() / 4)
                .map(|index| self.word(index))
                .collect()
        }
    }

    pub(crate) struct WireClient {
        pub(crate) state: JwmWaylandState,
        display: Display<JwmWaylandState>,
        peer: UnixStream,
        inbox: Vec<u8>,
        next_id: u32,
        globals: Vec<(u32, String, u32)>,
        _event_loop: EventLoop<'static, JwmWaylandState>,
    }

    impl WireClient {
        /// Build a headless server, let `setup` register globals or seed
        /// state, then connect a client and read the registry.
        pub(crate) fn new(setup: impl FnOnce(&DisplayHandle, &mut JwmWaylandState)) -> Self {
            Self::connect(setup, false)
        }

        /// Like [`WireClient::new`], but the client is sandboxed: it connected
        /// through a wp_security_context listener, the way a Flatpak app does.
        pub(crate) fn new_sandboxed(
            setup: impl FnOnce(&DisplayHandle, &mut JwmWaylandState),
        ) -> Self {
            Self::connect(setup, true)
        }

        fn connect(
            setup: impl FnOnce(&DisplayHandle, &mut JwmWaylandState),
            sandboxed: bool,
        ) -> Self {
            let event_loop: EventLoop<'static, JwmWaylandState> =
                EventLoop::try_new().expect("create test event loop");
            let display = Display::<JwmWaylandState>::new().expect("create test display");
            let mut display_handle = display.handle();
            let (flush_tx, _flush_rx) = channel::channel();
            let (mut state, socket_name) = JwmWaylandState::init(
                &display_handle,
                event_loop.handle(),
                Arc::new(Mutex::new(VecDeque::new())),
                flush_tx,
                Arc::new(AtomicBool::new(false)),
                "wire-test-seat".to_owned(),
                false,
                false,
            )
            .expect("initialize headless Wayland state");
            assert!(socket_name.is_none());
            setup(&display_handle, &mut state);

            let (server, peer) = UnixStream::pair().expect("create Wayland socket pair");
            peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .expect("set wire read timeout");
            let client_state = if sandboxed {
                // The context names the client that created it; any live
                // client id will do.
                let (creator, _creator_peer) =
                    UnixStream::pair().expect("create creator socket pair");
                let creator = display_handle
                    .insert_client(creator, Arc::new(JwmClientState::default()))
                    .expect("insert security-context creator");
                JwmClientState {
                    security_context: Some(SecurityContext {
                        sandbox_engine: Some("org.flatpak".to_owned()),
                        app_id: Some("org.example.Sandboxed".to_owned()),
                        instance_id: None,
                        creator_client_id: creator.id(),
                    }),
                    ..JwmClientState::default()
                }
            } else {
                JwmClientState::default()
            };
            display_handle
                .insert_client(server, Arc::new(client_state))
                .expect("insert raw Wayland client");

            let mut client = Self {
                state,
                display,
                peer,
                inbox: Vec::new(),
                next_id: REGISTRY_ID + 1,
                globals: Vec::new(),
                _event_loop: event_loop,
            };
            // wl_display.get_registry(new_id)
            client.request(DISPLAY_ID, 1, &REGISTRY_ID.to_ne_bytes());
            let mut globals = Vec::new();
            client.roundtrip_with(|event| {
                if event.sender == REGISTRY_ID && event.opcode == 0 {
                    globals.push(parse_global(&event.payload));
                }
            });
            client.globals = globals;
            client
        }

        /// Handle of the server's display, for driving server-side updates.
        pub(crate) fn display_handle(&self) -> DisplayHandle {
            self.display.handle()
        }

        /// Whether the registry advertised a global named `interface`.
        pub(crate) fn advertises(&self, interface: &str) -> bool {
            self.globals
                .iter()
                .any(|(_, advertised, _)| advertised == interface)
        }

        /// Bind the most recently advertised global named `interface`, so a
        /// test's own registration wins over one `JwmWaylandState::init`
        /// may already have made from the default config.
        pub(crate) fn bind(&mut self, interface: &str, version: u32) -> u32 {
            let (name, advertised) = self
                .globals
                .iter()
                .rev()
                .find_map(|(name, advertised_interface, advertised)| {
                    (advertised_interface == interface).then_some((*name, *advertised))
                })
                .unwrap_or_else(|| panic!("{interface} global is advertised"));
            let id = self.new_id();
            let mut payload = name.to_ne_bytes().to_vec();
            payload.extend_from_slice(&wire_string(interface));
            payload.extend_from_slice(&version.min(advertised).to_ne_bytes());
            payload.extend_from_slice(&id.to_ne_bytes());
            self.request(REGISTRY_ID, 0, &payload);
            id
        }

        pub(crate) fn request(&mut self, object: u32, opcode: u16, payload: &[u8]) {
            let size = 8 + payload.len();
            assert_eq!(size % 4, 0, "wire payloads are 32-bit aligned");
            let mut message = Vec::with_capacity(size);
            message.extend_from_slice(&object.to_ne_bytes());
            message.extend_from_slice(&(((size as u32) << 16) | u32::from(opcode)).to_ne_bytes());
            message.extend_from_slice(payload);
            self.peer
                .write_all(&message)
                .expect("write Wayland request");
        }

        /// Dispatch everything sent so far and return the events the server
        /// wrote in reply, up to the `wl_display.sync` callback marking the
        /// end. Panics on a `wl_display.error`.
        pub(crate) fn roundtrip(&mut self) -> Vec<WireEvent> {
            let mut events = Vec::new();
            self.roundtrip_with(|event| events.push(event));
            events
        }

        fn roundtrip_with(&mut self, mut on_event: impl FnMut(WireEvent)) {
            let callback = self.new_id();
            // wl_display.sync(new_id)
            self.request(DISPLAY_ID, 0, &callback.to_ne_bytes());
            self.display
                .dispatch_clients(&mut self.state)
                .expect("dispatch Wayland requests");
            self.display.flush_clients().expect("flush Wayland events");
            loop {
                let event = self.next_event();
                assert!(
                    !(event.sender == DISPLAY_ID && event.opcode == 0),
                    "server raised a protocol error: {event:?}"
                );
                if event.sender == callback && event.opcode == 0 {
                    return;
                }
                on_event(event);
            }
        }

        fn next_event(&mut self) -> WireEvent {
            loop {
                if self.inbox.len() >= 8 {
                    let size = (read_u32(&self.inbox, 4) >> 16) as usize;
                    assert!(size >= 8, "malformed Wayland event header");
                    if self.inbox.len() >= size {
                        let event = WireEvent {
                            sender: read_u32(&self.inbox, 0),
                            opcode: read_u32(&self.inbox, 4) as u16,
                            payload: self.inbox[8..size].to_vec(),
                        };
                        self.inbox.drain(..size);
                        return event;
                    }
                }
                let mut chunk = [0u8; 8192];
                let read = self.peer.read(&mut chunk).expect("read Wayland events");
                assert!(read > 0, "Wayland server closed the connection");
                self.inbox.extend_from_slice(&chunk[..read]);
            }
        }

        /// Allocate the next client-side object id.
        pub(crate) fn new_id(&mut self) -> u32 {
            let id = self.next_id;
            self.next_id += 1;
            id
        }
    }

    /// A 1920x1080@60 output with no `wl_output` global, enough for
    /// protocols that describe outputs by name and mode.
    pub(crate) fn test_output(name: &str) -> Output {
        let output = Output::new(
            name.to_owned(),
            PhysicalProperties {
                size: (300, 200).into(),
                subpixel: Subpixel::Unknown,
                make: "JWM".into(),
                model: "wire-test".into(),
                serial_number: "0".into(),
            },
        );
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
        output.set_preferred(mode);
        output
    }

    fn read_u32(bytes: &[u8], offset: usize) -> u32 {
        let mut word = [0u8; 4];
        word.copy_from_slice(&bytes[offset..offset + 4]);
        u32::from_ne_bytes(word)
    }

    fn wire_string(value: &str) -> Vec<u8> {
        let len = value.len() + 1;
        let mut encoded = (len as u32).to_ne_bytes().to_vec();
        encoded.extend_from_slice(value.as_bytes());
        encoded.push(0);
        encoded.resize((encoded.len() + 3) & !3, 0);
        encoded
    }

    /// Decode a `wl_registry.global(name, interface, version)` payload.
    fn parse_global(payload: &[u8]) -> (u32, String, u32) {
        let name = read_u32(payload, 0);
        let len = read_u32(payload, 4) as usize;
        let interface = std::str::from_utf8(&payload[8..8 + len.saturating_sub(1)])
            .expect("registry interface is UTF-8")
            .to_owned();
        let version = read_u32(payload, 8 + ((len + 3) & !3));
        (name, interface, version)
    }
}

#[cfg(test)]
mod tests {
    use super::wire_test_support::{WireClient, WireEvent, test_output};
    use super::{
        FramebufferHead, HeadRefreshPlan, HeadSnapshot, OutputConfigValidationError,
        OutputManagementState, adaptive_sync_request_supported, admit_configuration_request,
        init_output_management, mode_is_change, output_config_leaves_enabled_output,
        output_extent_is_supported, plan_head_refresh, proposed_output_framebuffer_size,
    };
    use crate::backend::api::{BackendEvent, OutputConfigChange};
    use crate::backend::wayland::state::JwmWaylandState;
    use crate::backend::wayland_udev::{
        foreign_toplevel_management, image_copy_capture, output_power, screencopy, virtual_pointer,
    };
    use smithay::output::Mode as SmithayMode;
    use smithay::reexports::wayland_server::DisplayHandle;
    use smithay::utils::{Size, Transform};
    use std::collections::HashSet;
    use std::sync::atomic::AtomicBool;

    // zwlr_output_manager_v1 requests and events.
    const MANAGER_CREATE_CONFIGURATION: u16 = 0;
    const MANAGER_STOP: u16 = 1;
    const MANAGER_HEAD: u16 = 0;
    const MANAGER_DONE: u16 = 1;
    const MANAGER_FINISHED: u16 = 2;
    // zwlr_output_head_v1 events.
    const HEAD_MODE: u16 = 3;
    const HEAD_ENABLED: u16 = 4;
    const HEAD_POSITION: u16 = 6;
    const HEAD_FINISHED: u16 = 9;
    const HEAD_ADAPTIVE_SYNC: u16 = 13;
    // zwlr_output_mode_v1.finished
    const MODE_FINISHED: u16 = 3;
    // zwlr_output_configuration_v1 requests and events.
    const CONFIGURATION_APPLY: u16 = 2;
    const CONFIGURATION_TEST: u16 = 3;
    const CONFIGURATION_SUCCEEDED: u16 = 0;
    const CONFIGURATION_FAILED: u16 = 1;
    const CONFIGURATION_CANCELLED: u16 = 2;
    const CONFIGURATION_ENABLE_HEAD: u16 = 0;
    const CONFIGURATION_DISABLE_HEAD: u16 = 1;
    const CONFIG_HEAD_SET_MODE: u16 = 0;
    const CONFIG_HEAD_SET_CUSTOM_MODE: u16 = 1;
    const CONFIG_HEAD_SET_SCALE: u16 = 4;
    const CONFIG_HEAD_SET_ADAPTIVE_SYNC: u16 = 5;

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect()
    }

    /// A client bound to a test-registered output manager, with the
    /// registry the test drives refreshes through.
    fn bound_manager(outputs: &[&str]) -> (WireClient, OutputManagementState, u32) {
        let mut management = None;
        let mut client = WireClient::new(|display, state| {
            management = Some(init_output_management(display));
            state.outputs = outputs.iter().map(|name| test_output(name)).collect();
        });
        let management = management.expect("output management is registered");
        let manager = client.bind("zwlr_output_manager_v1", 4);
        (client, management, manager)
    }

    fn refresh(client: &WireClient, management: &OutputManagementState) -> bool {
        management.refresh(
            &client.display_handle(),
            &client.state.outputs,
            &client.state.soft_disabled_outputs,
        )
    }

    /// Heads `manager` introduced, in order.
    fn announced_heads(events: &[WireEvent], manager: u32) -> Vec<u32> {
        events
            .iter()
            .filter(|event| event.sender == manager && event.opcode == MANAGER_HEAD)
            .map(|event| event.word(0))
            .collect()
    }

    fn done_serial(events: &[WireEvent], manager: u32) -> Option<u32> {
        events
            .iter()
            .rev()
            .find(|event| event.sender == manager && event.opcode == MANAGER_DONE)
            .map(|event| event.word(0))
    }

    fn opcodes(events: &[WireEvent], object: u32) -> Vec<u16> {
        events
            .iter()
            .filter(|event| event.sender == object)
            .map(|event| event.opcode)
            .collect()
    }

    /// Create a configuration against `serial`, send `request` (test or
    /// apply) on it with no heads changed, and return its events.
    fn submit_configuration(
        client: &mut WireClient,
        manager: u32,
        serial: u32,
        request: u16,
    ) -> (u32, Vec<WireEvent>) {
        let configuration = client.new_id();
        client.request(
            manager,
            MANAGER_CREATE_CONFIGURATION,
            &words(&[configuration, serial]),
        );
        client.request(configuration, request, &[]);
        (configuration, client.roundtrip())
    }

    #[test]
    fn hotplug_and_unplug_reach_bound_managers_and_stale_configurations_are_cancelled() {
        let (mut client, management, manager) = bound_manager(&["WIRE-1"]);
        let initial = client.roundtrip();
        let [first_head] = announced_heads(&initial, manager)[..] else {
            panic!("one head per output: {initial:?}");
        };
        let first_mode = initial
            .iter()
            .find(|event| event.sender == first_head && event.opcode == HEAD_MODE)
            .map(|event| event.word(0))
            .expect("the head announces its mode");
        let first_serial = done_serial(&initial, manager).expect("bind ends with done");
        assert_eq!(management.manager_count(), 1);

        // Regression: a hotplugged output never reached a bound manager, so
        // kanshi never saw the new head.
        let second = test_output("WIRE-2");
        second.change_current_state(None, None, None, Some((1920, 0).into()));
        client.state.outputs.push(second);
        assert!(refresh(&client, &management));
        let events = client.roundtrip();
        assert_eq!(announced_heads(&events, manager).len(), 1);
        assert!(
            opcodes(&events, first_head).is_empty(),
            "an unchanged head is not re-sent"
        );
        let second_serial = done_serial(&events, manager).expect("the change ends with done");
        assert_ne!(second_serial, first_serial);
        assert_eq!(management.serial(), second_serial);

        // A configuration built before the hotplug is cancelled, not tested
        // or applied against heads the client has not seen.
        let (stale, events) =
            submit_configuration(&mut client, manager, first_serial, CONFIGURATION_TEST);
        assert_eq!(opcodes(&events, stale), [CONFIGURATION_CANCELLED]);
        let (current, events) =
            submit_configuration(&mut client, manager, second_serial, CONFIGURATION_TEST);
        assert_eq!(opcodes(&events, current), [CONFIGURATION_SUCCEEDED]);

        // Unplug: the head and its mode are finished, then done.
        client.state.outputs.remove(0);
        assert!(refresh(&client, &management));
        let events = client.roundtrip();
        assert_eq!(opcodes(&events, first_mode), [MODE_FINISHED]);
        assert_eq!(opcodes(&events, first_head), [HEAD_FINISHED]);
        let third_serial = done_serial(&events, manager).expect("the unplug ends with done");
        assert_ne!(third_serial, second_serial);

        // Nothing changed since: nothing is sent and the serial holds.
        assert!(!refresh(&client, &management));
        let events = client.roundtrip();
        assert!(opcodes(&events, manager).is_empty());
        assert_eq!(management.serial(), third_serial);
    }

    #[test]
    fn changed_properties_are_sent_on_the_existing_head() {
        let (mut client, management, manager) = bound_manager(&["WIRE-1", "WIRE-2"]);
        let initial = client.roundtrip();
        let heads = announced_heads(&initial, manager);
        assert_eq!(heads.len(), 2);

        client.state.outputs[1].change_current_state(None, None, None, Some((1920, 0).into()));
        client
            .state
            .soft_disabled_outputs
            .insert("WIRE-2".to_owned());
        assert!(refresh(&client, &management));
        let events = client.roundtrip();
        assert!(announced_heads(&events, manager).is_empty());
        assert!(opcodes(&events, heads[0]).is_empty());
        let changed: Vec<(u16, Vec<u32>)> = events
            .iter()
            .filter(|event| event.sender == heads[1])
            .map(|event| (event.opcode, event.words()))
            .collect();
        assert_eq!(
            changed,
            [(HEAD_ENABLED, vec![0]), (HEAD_POSITION, vec![1920, 0])]
        );
        assert!(done_serial(&events, manager).is_some());
    }

    #[test]
    fn apply_after_an_unannounced_change_announces_it_and_is_cancelled() {
        let (mut client, _management, manager) = bound_manager(&["WIRE-1"]);
        let initial = client.roundtrip();
        let [head] = announced_heads(&initial, manager)[..] else {
            panic!("one head per output: {initial:?}");
        };
        let serial = done_serial(&initial, manager).expect("bind ends with done");

        // The output moved and nothing refreshed the managers yet.
        client.state.outputs[0].change_current_state(None, None, None, Some((0, 1080).into()));
        let (configuration, events) =
            submit_configuration(&mut client, manager, serial, CONFIGURATION_APPLY);
        assert_eq!(opcodes(&events, configuration), [CONFIGURATION_CANCELLED]);
        assert_eq!(opcodes(&events, head), [HEAD_POSITION]);
        let fresh = done_serial(&events, manager).expect("the change is announced");
        assert_ne!(fresh, serial);
        assert!(client.state.pending_output_acks.is_empty());
        assert!(
            client
                .state
                .last_output_management_rejection
                .as_ref()
                .is_some_and(|rejection| rejection.action == "apply" && rejection.serial == serial)
        );
        let queued_configures = |client: &WireClient| {
            client
                .state
                .pending_events
                .lock()
                .expect("backend event queue")
                .iter()
                .filter(|event| matches!(event, BackendEvent::OutputConfigure { .. }))
                .count()
        };
        assert_eq!(queued_configures(&client), 0);

        // Retrying with the announced serial reaches the backend.
        submit_configuration(&mut client, manager, fresh, CONFIGURATION_APPLY);
        assert_eq!(client.state.pending_output_acks.len(), 1);
        assert_eq!(queued_configures(&client), 1);
    }

    #[test]
    fn queued_applies_recheck_the_serial_before_blanking_another_head() {
        let (mut client, _management, manager) = bound_manager(&["WIRE-1", "WIRE-2"]);
        let initial = client.roundtrip();
        let serial = done_serial(&initial, manager).unwrap();
        let heads = announced_heads(&initial, manager);
        let configs = [client.new_id(), client.new_id()];
        // Both partial configurations pass validation against the same
        // two lit heads. Combined they would leave no enabled output.
        for (&config, head) in configs.iter().zip(heads) {
            client.request(
                manager,
                MANAGER_CREATE_CONFIGURATION,
                &words(&[config, serial]),
            );
            client.request(config, CONFIGURATION_DISABLE_HEAD, &words(&[head]));
            client.request(config, CONFIGURATION_APPLY, &[]);
        }
        let queued = client.roundtrip();
        assert!(configs.iter().all(|id| opcodes(&queued, *id).is_empty()));
        assert_eq!(client.state.pending_output_acks.len(), 2);
        let mut applied = Vec::new();
        while let Some(reply) = client.state.pending_output_acks.pop_front() {
            let event = client.state.pending_events.lock().unwrap().pop_front();
            let Some(BackendEvent::OutputConfigure { changes }) = event else {
                panic!("expected matching OutputConfigure");
            };
            if !reply.cancel_if_outdated(&mut client.state, "apply") {
                let name = changes[0].name.clone();
                client.state.soft_disabled_outputs.insert(name.clone());
                applied.push(name);
                reply.complete(true);
            }
        }
        assert_eq!(applied, ["WIRE-1"]);
        let replies = client.roundtrip();
        assert_eq!(opcodes(&replies, configs[0]), [CONFIGURATION_SUCCEEDED]);
        assert_eq!(opcodes(&replies, configs[1]), [CONFIGURATION_CANCELLED]);
        let fresh = done_serial(&replies, manager).unwrap();
        assert_ne!(fresh, serial);
        let (retry, events) = submit_configuration(&mut client, manager, fresh, CONFIGURATION_TEST);
        assert_eq!(opcodes(&events, retry), [CONFIGURATION_SUCCEEDED]);
    }

    #[test]
    fn test_and_apply_keep_the_current_mode_with_modesets_disabled() {
        let (mut client, _management, manager) = bound_manager(&["WIRE-1"]);
        let initial = client.roundtrip();
        let head = announced_heads(&initial, manager)[0];
        let serial = done_serial(&initial, manager).unwrap();
        let mode = initial
            .iter()
            .find(|event| event.sender == head && event.opcode == HEAD_MODE)
            .unwrap()
            .word(0);
        for (setter, payload, valid) in [
            (CONFIG_HEAD_SET_MODE, words(&[mode]), true),
            (CONFIG_HEAD_SET_CUSTOM_MODE, words(&[1920, 1080, 0]), true),
            (
                CONFIG_HEAD_SET_CUSTOM_MODE,
                words(&[1920, 1080, 59_940]),
                true,
            ),
            (
                CONFIG_HEAD_SET_CUSTOM_MODE,
                words(&[1920, 1080, 75_000]),
                false,
            ),
        ] {
            for action in [CONFIGURATION_TEST, CONFIGURATION_APPLY] {
                let config = client.new_id();
                let pending = client.new_id();
                client.request(
                    manager,
                    MANAGER_CREATE_CONFIGURATION,
                    &words(&[config, serial]),
                );
                client.request(config, CONFIGURATION_ENABLE_HEAD, &words(&[pending, head]));
                client.request(pending, setter, &payload);
                client.request(pending, CONFIG_HEAD_SET_SCALE, &words(&[320])); // 1.25
                client.request(config, action, &[]);
                let reply = client.roundtrip();
                if valid && action == CONFIGURATION_APPLY {
                    assert!(opcodes(&reply, config).is_empty());
                    let event = client.state.pending_events.lock().unwrap().pop_front();
                    let Some(BackendEvent::OutputConfigure { changes }) = event else {
                        panic!("an echo must reach Apply");
                    };
                    assert_eq!(changes[0].mode, None, "KMS would reject a modeset");
                    assert_eq!(changes[0].scale, Some(1.25));
                    let ack = client.state.pending_output_acks.pop_front().unwrap();
                    assert!(!ack.cancel_if_outdated(&mut client.state, "apply"));
                    ack.complete(true);
                    assert_eq!(
                        opcodes(&client.roundtrip(), config),
                        [CONFIGURATION_SUCCEEDED]
                    );
                } else {
                    let expected = if valid {
                        CONFIGURATION_SUCCEEDED
                    } else {
                        CONFIGURATION_FAILED
                    };
                    assert_eq!(opcodes(&reply, config), [expected]);
                }
                assert!(client.state.pending_events.lock().unwrap().is_empty());
                assert!(client.state.pending_output_acks.is_empty());
            }
        }
    }

    #[test]
    fn sandboxed_clients_are_not_offered_capture_or_output_control_globals() {
        const PRIVILEGED: [&str; 8] = [
            "zwlr_output_manager_v1",
            "zwlr_output_power_manager_v1",
            "zwlr_screencopy_manager_v1",
            "ext_output_image_capture_source_manager_v1",
            "ext_foreign_toplevel_image_capture_source_manager_v1",
            "ext_image_copy_capture_manager_v1",
            "zwlr_virtual_pointer_manager_v1",
            "zwlr_foreign_toplevel_manager_v1",
        ];
        let register = |display: &DisplayHandle, _: &mut JwmWaylandState| {
            init_output_management(display);
            output_power::init_output_power_management(display);
            screencopy::init_screencopy_manager(display);
            image_copy_capture::init_image_copy_capture(display);
            virtual_pointer::init_virtual_pointer_manager(display);
            foreign_toplevel_management::init_foreign_toplevel_management(display);
        };
        let trusted = WireClient::new(register);
        let sandboxed = WireClient::new_sandboxed(register);
        for interface in PRIVILEGED {
            assert!(
                trusted.advertises(interface),
                "{interface} must stay available to ordinary clients"
            );
            assert!(
                !sandboxed.advertises(interface),
                "{interface} was offered to a sandboxed client"
            );
        }
        assert!(sandboxed.advertises("wl_compositor"));
    }

    fn snapshot(name: &str, position: (i32, i32)) -> HeadSnapshot {
        HeadSnapshot {
            name: name.to_owned(),
            description: format!("JWM {name}"),
            physical_size: (300, 200),
            make: "JWM".to_owned(),
            model: "plan".to_owned(),
            serial_number: "0".to_owned(),
            modes: vec![(1920, 1080, 60_000, true), (1280, 720, 60_000, false)],
            current_mode: Some(0),
            enabled: true,
            adaptive_sync: false,
            position,
            transform: Transform::Normal,
            scale: 1.0,
        }
    }

    #[test]
    fn head_refresh_plan_updates_in_place_only_when_the_identity_holds() {
        let published = vec![snapshot("A", (0, 0)), snapshot("B", (1920, 0))];
        assert!(plan_head_refresh(&published, &published).is_empty());

        // Properties change in place; a new output is added; a gone one removed.
        let mut moved = snapshot("B", (0, 1080));
        moved.current_mode = Some(1);
        moved.scale = 1.5;
        let current = vec![moved.clone(), snapshot("C", (1920, 0))];
        assert_eq!(
            plan_head_refresh(&published, &current),
            HeadRefreshPlan {
                remove: vec!["A".to_owned()],
                add: vec![1],
                update: vec![(1, 0)],
            }
        );

        // A new mode list cannot be described on the old head: recreate it.
        let mut remoded = snapshot("A", (0, 0));
        remoded.modes.push((3840, 2160, 30_000, false));
        let current = vec![remoded, snapshot("B", (1920, 0))];
        assert_eq!(
            plan_head_refresh(&published, &current),
            HeadRefreshPlan {
                remove: vec!["A".to_owned()],
                add: vec![0],
                update: vec![],
            }
        );
    }

    #[test]
    fn stop_is_answered_with_finished() {
        let (mut client, management, manager) = bound_manager(&["WIRE-1"]);
        let initial = client.roundtrip();
        let manager_events: Vec<u16> = initial
            .iter()
            .filter(|event| event.sender == manager)
            .map(|event| event.opcode)
            .collect();
        assert_eq!(manager_events, [MANAGER_HEAD, MANAGER_DONE]);

        // Regression: `stop` used to be ignored, so a client waiting for the
        // `finished` handshake before tearing down blocked forever.
        client.request(manager, MANAGER_STOP, &[]);
        let events = client.roundtrip();
        assert!(
            events
                .iter()
                .any(|event| event.sender == manager && event.opcode == MANAGER_FINISHED),
            "stop must be answered with zwlr_output_manager_v1.finished: {events:?}"
        );
        // A finished manager gets no later head updates.
        assert_eq!(management.manager_count(), 0);
        client.state.outputs.push(test_output("WIRE-2"));
        assert!(!refresh(&client, &management));
    }

    #[test]
    fn test_or_apply_consumes_the_configuration_exactly_once() {
        let consumed = AtomicBool::new(false);

        // Mutating requests remain valid until test/apply claims the object.
        assert!(admit_configuration_request(&consumed, false));
        assert!(admit_configuration_request(&consumed, true));

        for _ in 0..10_000 {
            assert!(!admit_configuration_request(&consumed, false));
            assert!(!admit_configuration_request(&consumed, true));
        }
    }

    fn mode(w: i32, h: i32, refresh: i32) -> SmithayMode {
        SmithayMode {
            size: Size::from((w, h)),
            refresh,
        }
    }

    #[test]
    fn no_current_mode_is_always_a_change() {
        assert!(mode_is_change(None, (1920, 1080, 60_000)));
    }

    #[test]
    fn exact_match_is_not_a_change() {
        let cur = mode(1920, 1080, 60_000);
        assert!(!mode_is_change(Some(cur), (1920, 1080, 60_000)));
    }

    #[test]
    fn refresh_zero_matches_any_refresh_at_same_size() {
        let cur = mode(2560, 1440, 144_000);
        assert!(!mode_is_change(Some(cur), (2560, 1440, 0)));
    }

    #[test]
    fn refresh_within_0_2hz_tolerance_is_not_a_change() {
        let cur = mode(1920, 1080, 60_000);
        // wlr-randr often quantizes to mHz; tolerate ±200 mHz.
        assert!(!mode_is_change(Some(cur), (1920, 1080, 59_950)));
        assert!(!mode_is_change(Some(cur), (1920, 1080, 60_200)));
    }

    #[test]
    fn refresh_outside_tolerance_is_a_change() {
        let cur = mode(1920, 1080, 60_000);
        assert!(mode_is_change(Some(cur), (1920, 1080, 59_000)));
    }

    #[test]
    fn different_size_is_a_change_regardless_of_refresh() {
        let cur = mode(1920, 1080, 60_000);
        assert!(mode_is_change(Some(cur), (2560, 1440, 60_000)));
        assert!(mode_is_change(Some(cur), (2560, 1440, 0)));
    }

    #[test]
    fn local_layout_moves_only_changed_enabled_outputs_and_preserves_their_modes() {
        use super::{OutputPlacement, position_changes};
        let active = [
            OutputPlacement {
                name: "DP-1".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            OutputPlacement {
                name: "DP-2".into(),
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
            },
        ];
        let mut requested = active.clone();
        assert!(position_changes(&requested, &active).unwrap().is_empty());
        requested[0].y = 180;
        let changes = position_changes(&requested, &active).unwrap();
        assert_eq!(changes.len(), 1);
        let change = &changes[0];
        assert_eq!(change.name, "DP-1");
        assert_eq!(change.position, Some((0, 180)));
        assert!(change.enabled);
        assert!(
            change.mode.is_none()
                && change.scale.is_none()
                && change.transform.is_none()
                && change.adaptive_sync.is_none()
        );
        let topology = [
            FramebufferHead::normal("DP-1", (0, 0), (1920, 1080)),
            FramebufferHead::normal("DP-2", (1920, 0), (2560, 1440)),
        ];
        assert_eq!(
            proposed_output_framebuffer_size(&topology, &changes).unwrap(),
            (4480, 1440)
        );

        requested[0].x = 2560;
        requested[1].x = 0;
        let changes = position_changes(&requested, &active).unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!(
            proposed_output_framebuffer_size(&topology, &changes).unwrap(),
            (4480, 1440)
        );

        // The panel may stay open across removal or disabling of DP-2.
        assert!(position_changes(&requested, &active[..1]).is_err());
        requested[0].x = 32768;
        assert!(position_changes(&requested, &active).is_err());
    }

    #[test]
    fn output_extent_rejects_negative_or_overflowing_framebuffer_coordinates() {
        assert!(output_extent_is_supported((0, 0), (1920, 1080)));
        assert!(output_extent_is_supported((1920, 0), (2560, 1440)));
        assert!(!output_extent_is_supported((-1, 0), (1920, 1080)));
        assert!(!output_extent_is_supported((0, -1), (1920, 1080)));
        assert!(!output_extent_is_supported(
            (i32::MAX - 10, 0),
            (1920, 1080)
        ));
        assert!(!output_extent_is_supported((0, 0), (0, 1080)));
    }

    #[test]
    fn adaptive_sync_is_published_on_bind_and_each_applied_change() {
        let (mut client, management, manager) = bound_manager(&["WIRE-1"]);
        super::init_adaptive_sync(&client.state.outputs[0], false, true);
        let initial = client.roundtrip();
        let head = announced_heads(&initial, manager)[0];
        let sync_values = |events: &[WireEvent]| {
            events
                .iter()
                .filter(|e| e.sender == head && e.opcode == HEAD_ADAPTIVE_SYNC)
                .map(|e| e.word(0))
                .collect::<Vec<_>>()
        };
        assert_eq!(sync_values(&initial), vec![1]);
        assert!(!super::update_adaptive_sync(
            &client.state.outputs[0],
            true,
            false
        ));
        assert!(!refresh(&client, &management));
        assert!(super::update_adaptive_sync(
            &client.state.outputs[0],
            false,
            false
        ));
        assert!(refresh(&client, &management));
        let changed = client.roundtrip();
        assert_eq!(sync_values(&changed), vec![0]);
        assert_eq!(opcodes(&changed, head), vec![HEAD_ADAPTIVE_SYNC]);
        assert_ne!(
            done_serial(&changed, manager),
            done_serial(&initial, manager)
        );
    }

    #[test]
    fn wlr_randr_v4_requires_fixed_rate_for_disabled_echo_without_override() {
        for (fixed_rate, requested, response) in [
            (true, 0, CONFIGURATION_SUCCEEDED),
            (true, 1, CONFIGURATION_FAILED),
            (false, 0, CONFIGURATION_FAILED),
        ] {
            let (mut client, _management, manager) = bound_manager(&["WIRE-1"]);
            super::init_adaptive_sync(&client.state.outputs[0], fixed_rate, false);
            let initial = client.roundtrip();
            let head = announced_heads(&initial, manager)[0];
            let serial = done_serial(&initial, manager).unwrap();
            let configuration = client.new_id();
            let pending = client.new_id();
            client.request(
                manager,
                MANAGER_CREATE_CONFIGURATION,
                &words(&[configuration, serial]),
            );
            client.request(
                configuration,
                CONFIGURATION_ENABLE_HEAD,
                &words(&[pending, head]),
            );
            client.request(pending, CONFIG_HEAD_SET_ADAPTIVE_SYNC, &words(&[requested]));
            client.request(configuration, CONFIGURATION_TEST, &[]);
            let reply = client.roundtrip();
            assert_eq!(opcodes(&reply, configuration), vec![response]);
        }
    }

    #[test]
    fn fixed_rate_apply_retains_its_echo_across_a_reprobe_with_the_same_wire_serial() {
        let (mut client, management, manager) = bound_manager(&["WIRE-1"]);
        let output = client.state.outputs[0].clone();
        super::init_adaptive_sync(&output, true, false);
        let initial = client.roundtrip();
        let head = announced_heads(&initial, manager)[0];
        let serial = done_serial(&initial, manager).unwrap();
        let config = client.new_id();
        let pending = client.new_id();
        client.request(
            manager,
            MANAGER_CREATE_CONFIGURATION,
            &words(&[config, serial]),
        );
        client.request(config, CONFIGURATION_ENABLE_HEAD, &words(&[pending, head]));
        client.request(pending, CONFIG_HEAD_SET_ADAPTIVE_SYNC, &words(&[0]));
        client.request(config, CONFIGURATION_APPLY, &[]);
        assert!(opcodes(&client.roundtrip(), config).is_empty());
        super::update_fixed_rate_probe(&output, false);
        assert!(!refresh(&client, &management));
        let reply = client.state.pending_output_acks.pop_front().unwrap();
        assert!(!reply.cancel_if_outdated(&mut client.state, "apply"));
        let event = client.state.pending_events.lock().unwrap().pop_front();
        let Some(BackendEvent::OutputConfigure { changes }) = event else {
            panic!("the queued Apply must reach the backend");
        };
        assert_eq!(changes[0].adaptive_sync, Some(false));
        assert!(!adaptive_sync_request_supported(
            &output,
            changes[0].adaptive_sync
        ));
        reply.complete(false);
        assert_eq!(opcodes(&client.roundtrip(), config), [CONFIGURATION_FAILED]);
    }

    #[test]
    fn confirmed_override_echo_is_checked_in_test_and_carried_to_apply() {
        for enabled in [false, true] {
            let (mut client, _management, manager) = bound_manager(&["WIRE-1"]);
            let output = client.state.outputs[0].clone();
            super::init_adaptive_sync(&output, false, enabled);
            let initial = client.roundtrip();
            let head = announced_heads(&initial, manager)[0];
            let serial = done_serial(&initial, manager).unwrap();
            assert!(!super::update_adaptive_sync(&output, enabled, true));
            for (value, refresh, valid) in [
                (enabled, 60_000, true),
                (!enabled, 60_000, false),
                (enabled, 59_940, false),
            ] {
                for action in [CONFIGURATION_TEST, CONFIGURATION_APPLY] {
                    let config = client.new_id();
                    let pending = client.new_id();
                    client.request(
                        manager,
                        MANAGER_CREATE_CONFIGURATION,
                        &words(&[config, serial]),
                    );
                    client.request(config, CONFIGURATION_ENABLE_HEAD, &words(&[pending, head]));
                    client.request(
                        pending,
                        CONFIG_HEAD_SET_CUSTOM_MODE,
                        &words(&[1920, 1080, refresh]),
                    );
                    client.request(pending, CONFIG_HEAD_SET_SCALE, &words(&[320]));
                    client.request(
                        pending,
                        CONFIG_HEAD_SET_ADAPTIVE_SYNC,
                        &words(&[value as u32]),
                    );
                    client.request(config, action, &[]);
                    let reply = client.roundtrip();
                    if valid && action == CONFIGURATION_APPLY {
                        assert!(opcodes(&reply, config).is_empty());
                        let event = client.state.pending_events.lock().unwrap().pop_front();
                        let Some(BackendEvent::OutputConfigure { changes }) = event else {
                            panic!("missing checked override");
                        };
                        assert_eq!(changes[0].adaptive_sync, Some(value));
                        assert_eq!(changes[0].mode, None);
                        assert_eq!(changes[0].scale, Some(1.25));
                        client
                            .state
                            .pending_output_acks
                            .pop_front()
                            .unwrap()
                            .complete(true);
                        assert_eq!(
                            opcodes(&client.roundtrip(), config),
                            [CONFIGURATION_SUCCEEDED]
                        );
                    } else {
                        let expected = if valid {
                            CONFIGURATION_SUCCEEDED
                        } else {
                            CONFIGURATION_FAILED
                        };
                        assert_eq!(opcodes(&reply, config), [expected]);
                    }
                    assert!(client.state.pending_events.lock().unwrap().is_empty());
                    assert!(client.state.pending_output_acks.is_empty());
                }
            }
            // Auto can inherit the same value without a wire event.
            assert!(!super::update_adaptive_sync(&output, enabled, false));
            assert!(!super::echoes_vrr_override(&output, enabled, None));
        }
    }

    #[test]
    fn a_retained_head_rechecks_fixed_rate_without_fabricating_a_flip() {
        let output = test_output("DP-1");
        super::init_adaptive_sync(&output, true, false);
        assert!(adaptive_sync_request_supported(&output, Some(false)));
        super::update_fixed_rate_probe(&output, false);
        assert!(!adaptive_sync_request_supported(&output, Some(false)));
        assert!(!HeadSnapshot::capture(&output, false).adaptive_sync);
        assert!(super::update_adaptive_sync(&output, true, false));
        super::update_fixed_rate_probe(&output, true);
        assert!(HeadSnapshot::capture(&output, false).adaptive_sync);
        assert!(!adaptive_sync_request_supported(&output, Some(false)));
        assert!(super::update_adaptive_sync(&output, false, false));
        assert!(adaptive_sync_request_supported(&output, Some(false)));
    }

    #[test]
    fn only_fixed_rate_echoes_can_skip_override_validation() {
        for (fixed_rate, enabled) in [(true, false), (true, true), (false, true), (false, false)] {
            let output = test_output("DP-1");
            assert!(adaptive_sync_request_supported(&output, None));
            assert!(!adaptive_sync_request_supported(&output, Some(false)));
            super::init_adaptive_sync(&output, fixed_rate, enabled);
            assert!(!adaptive_sync_request_supported(&output, Some(true)));
            assert_eq!(
                adaptive_sync_request_supported(&output, Some(false)),
                fixed_rate && !enabled
            );
        }
    }

    #[test]
    fn framebuffer_envelope_uses_the_proposed_mode_and_orientation_once() {
        let output = test_output("DP-1");
        output.change_current_state(
            None,
            Some(Transform::_90),
            Some(smithay::output::Scale::Integer(2)),
            Some((40, 12).into()),
        );
        let current = [FramebufferHead::of(&output).unwrap()];
        assert_eq!(
            proposed_output_framebuffer_size(&current, &[]).unwrap(),
            (1120, 1932)
        );
        for rotation in 0..=7 {
            let mut request = change("DP-1", true);
            request.transform = Some(rotation);
            request.mode = Some((1024, 768, 60_000));
            request.scale = Some(1.25);
            request.position = Some((8, 16));
            let expected = if rotation % 2 == 0 {
                (1032, 784)
            } else {
                (776, 1040)
            };
            assert_eq!(
                proposed_output_framebuffer_size(&current, &[request]).unwrap(),
                expected
            );
        }
        let mut disabled = change("DP-1", false);
        disabled.transform = Some(0);
        assert_eq!(
            proposed_output_framebuffer_size(&current, &[disabled]).unwrap(),
            (1120, 1932)
        );
    }

    #[test]
    fn framebuffer_envelope_projection_distinguishes_testable_layouts() {
        let current = vec![
            FramebufferHead::normal("eDP-1", (0, 0), (1920, 1080)),
            FramebufferHead::normal("DP-1", (1920, 0), (1920, 1080)),
        ];
        assert_eq!(
            proposed_output_framebuffer_size(&current, &[]).unwrap(),
            (3840, 1080)
        );

        let mut shrunk = change("DP-1", true);
        shrunk.position = Some((0, 0));
        assert_eq!(
            proposed_output_framebuffer_size(&current, &[shrunk]).unwrap(),
            (1920, 1080)
        );

        let mut expanded = change("DP-1", true);
        expanded.position = Some((2000, 0));
        assert_eq!(
            proposed_output_framebuffer_size(&current, &[expanded]).unwrap(),
            (3920, 1080)
        );
    }

    fn change(name: &str, enabled: bool) -> OutputConfigChange {
        OutputConfigChange {
            name: name.to_string(),
            enabled,
            mode: None,
            position: None,
            transform: None,
            scale: None,
            adaptive_sync: None,
        }
    }

    #[test]
    fn output_config_allows_disabling_one_of_two_outputs() {
        assert!(output_config_leaves_enabled_output(
            ["HDMI-A-1".to_string(), "DP-1".to_string()],
            &HashSet::new(),
            &[change("DP-1", false)],
        ));
    }

    #[test]
    fn output_config_rejects_disabling_last_enabled_output() {
        assert!(!output_config_leaves_enabled_output(
            ["HDMI-A-1".to_string()],
            &HashSet::new(),
            &[change("HDMI-A-1", false)],
        ));
    }

    #[test]
    fn output_config_allows_reenabling_soft_disabled_output() {
        let soft_disabled = HashSet::from(["HDMI-A-1".to_string()]);
        assert!(output_config_leaves_enabled_output(
            ["HDMI-A-1".to_string()],
            &soft_disabled,
            &[change("HDMI-A-1", true)],
        ));
    }

    #[test]
    fn validation_error_preserves_structured_rejection_context() {
        let rejection = OutputConfigValidationError::field(
            "DP-1",
            "mode",
            Some("MODE_ID"),
            "3840x2160@144000",
            "mode change rejected",
        )
        .into_rejection(42, "apply");

        assert_eq!(rejection.serial, 42);
        assert_eq!(rejection.action, "apply");
        assert_eq!(rejection.output_name.as_deref(), Some("DP-1"));
        assert_eq!(rejection.field.as_deref(), Some("mode"));
        assert_eq!(rejection.drm_property.as_deref(), Some("MODE_ID"));
        assert_eq!(
            rejection.requested_value.as_deref(),
            Some("3840x2160@144000")
        );
        assert_eq!(rejection.reason, "mode change rejected");
        assert!(rejection.attempted_at_unix_ms > 0);
    }
    #[test]
    fn hostile_custom_refresh_is_rejected_over_the_wayland_wire() {
        for request in [CONFIGURATION_TEST, CONFIGURATION_APPLY] {
            let (mut client, _management, manager) = bound_manager(&["WIRE-REFRESH"]);
            let initial = client.roundtrip();
            let head = announced_heads(&initial, manager)[0];
            let serial = done_serial(&initial, manager).unwrap();
            let config = client.new_id();
            client.request(
                manager,
                MANAGER_CREATE_CONFIGURATION,
                &words(&[config, serial]),
            );
            let configured_head = client.new_id();
            client.request(config, 0, &words(&[configured_head, head]));
            // set_custom_mode with valid dimensions and attacker-controlled int refresh.
            client.request(configured_head, 1, &words(&[1920, 1080, i32::MIN as u32]));
            client.request(config, request, &[]);
            let events = client.roundtrip();
            assert_eq!(
                opcodes(&events, config),
                [1],
                "invalid refresh must fail without queueing KMS"
            );
            assert!(client.state.pending_events.lock().unwrap().is_empty());
            assert!(client.state.pending_output_acks.is_empty());
        }
    }

    #[test]
    fn extreme_refresh_comparison_is_total_and_zero_remains_a_wildcard() {
        let current = mode(1920, 1080, 60_000);
        for refresh in [i32::MIN, i32::MAX, -1] {
            assert!(mode_is_change(Some(current), (1920, 1080, refresh)));
        }
        assert!(!mode_is_change(Some(current), (1920, 1080, 0)));
    }
}
