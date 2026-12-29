//! Thin presentation dispatch; authentication, decoding and ACKs stay in client.rs.
use super::{
    RemoteResult,
    client::ClientOptions,
    cursor::{CursorPosition, CursorShape},
    frame::RecyclableDecodedFrame,
    x11_keymap::KeymapTable,
    x11_viewer::{self, ViewerEvent},
};
use std::{
    os::fd::BorrowedFd,
    sync::Arc,
    time::{Duration, Instant},
};

/// A local stop or permission change wins even when it arrives while
/// the old session is joining its workers. Never retry over unread intent.
pub(super) fn local_retry_intent_allows(
    events: &[ViewerEvent],
    closed: bool,
    released: bool,
    restricted: bool,
    backlog: bool,
) -> bool {
    !closed
        && !released
        && !restricted
        && !backlog
        && !events
            .iter()
            .any(|event| matches!(event, ViewerEvent::Close | ViewerEvent::NarrowClipboard))
}

// Distances are in logical viewer pixels. Each backend uses the actual
// content bounds of its renderer and keeps ownership of the local grab.
pub(super) const CLICK_EDGE_MARGIN: i32 = 24 - 1;
const CLICK_EDGE_DWELL: Duration = Duration::from_millis(500);

/// Called only outside the presented image in click-to-control mode.
/// Carry a drag through its final up. Shallow motion must not restart
/// the dwell timer on every event.
pub(super) fn retain_click_at_edge(
    deadline: &mut Option<Instant>,
    dragging: bool,
    near: bool,
    now: Instant,
) -> bool {
    if dragging || !near {
        *deadline = None;
        return dragging;
    }
    deadline.get_or_insert(now + CLICK_EDGE_DWELL);
    true
}
pub(super) fn wayland_initial_size(
    size: Option<super::window_size::WindowSize>,
) -> super::window_size::WindowSize {
    size.unwrap_or(super::window_size::WindowSize {
        width: 800,
        height: 600,
    })
}

/// The desktop has already received its initial xdg_toplevel configure
/// while binding the local seat. Use that box for the first automatic
/// frame. Scoped viewers keep the requested size or the default box
/// regardless of the local shell's configure event.
pub(super) fn wayland_hello_viewport(
    size: Option<super::window_size::WindowSize>,
    desktop: Option<(u16, u16)>,
) -> (u16, u16) {
    size.map(|s| s.dimensions())
        .or(desktop)
        .unwrap_or_else(|| wayland_initial_size(None).dimensions())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewerBackend {
    #[default]
    X11,
    Wayland,
    /// Native viewer for hosts offering desktop permissions. Never enables
    /// ordinary input on a single-window lease.
    WaylandDesktop,
}

/// How a desktop viewer that releases input at the image edge acquires it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SeamlessInput {
    Hover,
    Click,
    /// Use click-to-grab when the peer permits pointer control. The picker
    /// also opens hosts that only permit viewing.
    #[value(skip)]
    ClickIfAvailable,
}

impl SeamlessInput {
    fn resolve(self, pointer: bool, keyboard: bool) -> RemoteResult<Option<Self>> {
        match self {
            Self::Hover if !(pointer && keyboard) => Err(std::io::Error::other(
                "seamless input requires negotiated pointer and keyboard control; check host input permission and keymap compatibility",
            )
            .into()),
            Self::Click if !pointer => Err(std::io::Error::other(
                "click-to-grab with edge release requires negotiated pointer control",
            )
            .into()),
            Self::ClickIfAvailable => Ok(pointer.then_some(Self::Click)),
            mode => Ok(Some(mode)),
        }
    }
}

impl ViewerBackend {
    /// Check the local socket option before either doctor or connect opens a display.
    pub fn validate_wayland_display(self, display: Option<&str>) -> Result<(), &'static str> {
        if self == Self::X11 && display.is_some() {
            return Err(
                "--viewer-wayland-display requires --viewer-backend wayland-desktop for a desktop or --viewer-backend wayland for a scoped session",
            );
        }
        Ok(())
    }

    /// Keep the native one-shot lease fail-closed at both public-client and
    /// concrete-viewer boundaries. A native viewer must never silently ignore
    /// an X11-only input policy, even when a caller skips client preflight.
    pub(super) fn validate_seamless_input(
        self,
        seamless: Option<SeamlessInput>,
        grab: bool,
        view_only: bool,
    ) -> RemoteResult<()> {
        if seamless.is_some() && (!grab || view_only || self == Self::Wayland) {
            return Err(std::io::Error::other(
                "seamless input requires a desktop viewer, --grab-input and input control",
            )
            .into());
        }
        Ok(())
    }
}
impl std::str::FromStr for ViewerBackend {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "x11" => Ok(Self::X11),
            "wayland" => Ok(Self::Wayland),
            "wayland-desktop" => Ok(Self::WaylandDesktop),
            _ => Err("viewer backend must be x11, wayland or wayland-desktop".into()),
        }
    }
}
impl std::fmt::Display for ViewerBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::X11 => "x11",
            Self::Wayland => "wayland",
            Self::WaylandDesktop => "wayland-desktop",
        })
    }
}
pub(super) enum Viewer {
    X11(Box<x11_viewer::Viewer>),
    #[cfg(feature = "remote-wayland")]
    Wayland(Box<super::wayland_viewer::WaylandViewer>),
}
impl Viewer {
    /// Bind the seat before negotiation and retain that exact connection.
    /// It has no image or input grant until admission and presentation.
    pub(super) fn prepare_desktop(options: &ClientOptions) -> RemoteResult<Option<Self>> {
        if options.viewer_backend != ViewerBackend::WaylandDesktop {
            return Ok(None);
        }
        #[cfg(feature = "remote-wayland")]
        {
            let size = wayland_initial_size(options.window_size);
            // SSH identifies native windows via a local control channel.
            // The policy fingerprint is not part of the visible peer name.
            let peer = super::ssh::split_session_label(&options.peer_label)
                .map_or(options.peer_label.as_str(), |(name, _)| name);
            let title = super::usability::viewer_identity(peer);
            let mut viewer = super::wayland_viewer::WaylandViewer::connect(
                options.viewer_wayland_display.as_deref(),
                size.width,
                size.height,
                Some(size),
                &title,
            )?;
            viewer.prepare_desktop(options)?;
            Ok(Some(Self::Wayland(Box::new(viewer))))
        }
        #[cfg(not(feature = "remote-wayland"))]
        Err("native desktop viewer requires remote-wayland".into())
    }

    pub(super) fn desktop_keymap(&self) -> RemoteResult<KeymapTable> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_keymap(),
            _ => Err("not a Wayland desktop".into()),
        }
    }

    pub(super) fn desktop_clipboard(
        &self,
        _display: Option<&str>,
    ) -> RemoteResult<crate::backend::clipboard_x11::ClipboardTarget> {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_clipboard(_display),
            _ => Err("not a Wayland desktop".into()),
        }
    }

    pub(super) fn admit_desktop(
        &mut self,
        options: &ClientOptions,
        pointer: bool,
        keyboard: bool,
        _keymap: &KeymapTable,
    ) -> RemoteResult<()> {
        let _seamless = match options.seamless_input {
            Some(mode) => mode.resolve(pointer, keyboard)?,
            None => None,
        };
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => {
                v.admit_desktop(pointer, keyboard, _keymap, options.grab_input, _seamless)
            }
            _ => Err("not a Wayland desktop".into()),
        }
    }

    pub(super) fn connect(
        options: &ClientOptions,
        width: u16,
        height: u16,
        pointer: bool,
        keyboard: bool,
        keymap: Option<KeymapTable>,
    ) -> RemoteResult<Self> {
        options.viewer_backend.validate_seamless_input(
            options.seamless_input,
            options.grab_input,
            options.view_only,
        )?;
        let seamless = match options.seamless_input {
            Some(mode) => mode.resolve(pointer, keyboard)?,
            None => None,
        };
        match options.viewer_backend {
            ViewerBackend::X11 => {
                let mut viewer = x11_viewer::Viewer::connect_with_window_geometry(
                    options.display.as_deref(),
                    width,
                    height,
                    options.window_size,
                    options.window_position,
                    options.x11_parent_window,
                    options.scaling,
                    pointer,
                    keyboard,
                    keymap,
                    options.grab_input && (pointer || keyboard),
                    &options.escape_key,
                    &options.peer_label,
                )?;
                viewer.set_seamless_input(seamless);
                Ok(Self::X11(Box::new(viewer)))
            }
            ViewerBackend::WaylandDesktop => {
                Err("native desktop viewer must be bound before authentication".into())
            }
            ViewerBackend::Wayland => {
                #[cfg(feature = "remote-wayland")]
                {
                    #[cfg(all(test, feature = "backend-wayland-udev"))]
                    if let Some(stream) = TEST_WAYLAND_STREAM.with(|slot| slot.borrow_mut().take())
                    {
                        let mut viewer = super::wayland_viewer::WaylandViewer::connect_test_stream(
                            stream,
                            width,
                            height,
                            Some(wayland_initial_size(options.window_size)),
                            &options.peer_label,
                        )?;
                        if options.view_only {
                            viewer.enable_view_only_session();
                        }
                        return Ok(Self::Wayland(Box::new(viewer)));
                    }
                    let mut viewer = super::wayland_viewer::WaylandViewer::connect(
                        options.viewer_wayland_display.as_deref(),
                        width,
                        height,
                        Some(wayland_initial_size(options.window_size)),
                        &options.peer_label,
                    )?;
                    if options.view_only {
                        viewer.enable_view_only_session();
                    }
                    Ok(Self::Wayland(Box::new(viewer)))
                }
                #[cfg(not(feature = "remote-wayland"))]
                {
                    Err(std::io::Error::other("Wayland viewer support is not compiled").into())
                }
            }
        }
    }
    pub(super) fn poll_events(&mut self) -> RemoteResult<Vec<ViewerEvent>> {
        match self {
            Self::X11(v) => v.poll_events(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.poll_events(),
        }
    }
    pub(super) fn enable_toggle_shortcut(&mut self) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.enable_toggle_shortcut(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_toggle_shortcut(),
        }
    }
    pub(super) fn request_close(&mut self) {
        match self {
            Self::X11(v) => v.request_close(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.request_close(),
        }
    }
    pub(super) fn viewport(&self) -> (u16, u16) {
        match self {
            Self::X11(v) => v.viewport(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.viewport(),
        }
    }
    pub(super) fn draw_recyclable(&mut self, frame: RecyclableDecodedFrame) -> RemoteResult<bool> {
        match self {
            Self::X11(v) => v.draw_recyclable(frame),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.draw_recyclable(frame),
        }
    }
    pub(super) fn input_waiting_after_ack(&self, _acknowledged: bool) -> bool {
        match self {
            Self::X11(_) => false,
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.input_waiting_after_ack(_acknowledged),
        }
    }
    pub(super) fn can_submit_frame(&self) -> bool {
        match self {
            Self::X11(v) => v.can_submit_frame(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.can_submit_frame(),
        }
    }
    pub(super) fn take_presented_sequences(&mut self) -> RemoteResult<Vec<u64>> {
        match self {
            Self::X11(v) => v.take_presented_sequences(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.take_presented_sequences(),
        }
    }
    pub(super) fn prepare_wait(&mut self) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.prepare_wait(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.prepare_wait(),
        }
    }
    pub(super) fn has_pending_events(&mut self) -> RemoteResult<bool> {
        match self {
            Self::X11(v) => v.has_pending_events(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.has_pending_events(),
        }
    }
    pub(super) fn connection_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::X11(v) => v.connection_fd(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.connection_fd(),
        }
    }
    pub(super) fn next_event_deadline(&self) -> Option<Instant> {
        match self {
            Self::X11(v) => v.next_event_deadline(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.next_event_deadline(),
        }
    }
    pub(super) fn user_close_requested(&self) -> bool {
        match self {
            Self::X11(v) => v.user_close_requested(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.user_close_requested(),
        }
    }
    pub(super) fn is_desktop_viewer(&self) -> bool {
        match self {
            Self::X11(_) => true,
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.is_desktop_viewer(),
        }
    }
    pub(super) fn managed_input_grab(&self) -> Option<bool> {
        match self {
            Self::X11(v) => v.managed_input_grab(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_grab(),
        }
    }
    pub(super) fn release_managed_input(
        &mut self,
        events: &mut Vec<ViewerEvent>,
    ) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.release_managed_input(events),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_release(events),
        }
    }
    pub(super) fn release_managed_wayland_control(&mut self) -> RemoteResult<()> {
        match self {
            Self::X11(_) => Err("managed Wayland release requires a native viewer".into()),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.release_managed_control(),
        }
    }
    pub(super) fn managed_wayland_focus_left(&self) -> bool {
        match self {
            Self::X11(_) => false,
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.managed_control_focus_left(),
        }
    }
    pub(super) fn managed_wayland_layout_generation(&self) -> Option<u64> {
        match self {
            Self::X11(_) => None,
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.managed_layout_generation(),
        }
    }
    pub(super) fn managed_wayland_focus_ready(&self) -> bool {
        match self {
            Self::X11(_) => false,
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.managed_control_focus_ready(),
        }
    }
    pub(super) fn prepare_frame_geometry(&mut self, epoch: u64) -> RemoteResult<bool> {
        match self {
            Self::X11(v) => v.prepare_frame_geometry(epoch),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.prepare_frame_geometry(epoch),
        }
    }
    pub(super) fn refresh_pending_redraw(&mut self) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.refresh_pending_redraw(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.refresh_pending_redraw(),
        }
    }
    pub(super) fn begin_source_change(&mut self, label: String) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.invalidate_source(label),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.begin_source_change(label),
        }
    }
    pub(super) fn confirm_source_change(
        &mut self,
        label: String,
        _explicitly_selected: bool,
    ) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.invalidate_source(label),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.invalidate_source(label, _explicitly_selected),
        }
    }
    pub(super) fn set_source_label(&mut self, label: String) {
        match self {
            Self::X11(v) => v.set_source_label(label),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.set_source_label(label),
        }
    }
    pub(super) fn request_activation(&mut self) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.request_activation(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => {
                viewer.request_activation();
                Ok(())
            }
        }
    }
    pub(super) fn source_presented(&mut self, epoch: u64) {
        match self {
            Self::X11(v) => v.source_presented(epoch),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.source_presented(epoch),
        }
    }
    pub(super) fn user_released_grab(&self) -> bool {
        match self {
            Self::X11(v) => v.user_released_grab(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_user_released(),
        }
    }
    /// End local X11 grabs or explicit native Wayland handoff before worker joins.
    pub(super) fn begin_local_cleanup(&mut self) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.begin_local_cleanup(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.begin_local_cleanup(),
        }
    }
    pub(super) fn reconnect_allowed_after_cleanup(
        &mut self,
        transport_lost: bool,
    ) -> RemoteResult<bool> {
        #[cfg(not(feature = "remote-wayland"))]
        let _ = transport_lost;
        match self {
            Self::X11(v) => v.reconnect_allowed_after_cleanup(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.reconnect_allowed_after_cleanup(transport_lost),
        }
    }

    pub(super) fn keep_window_on_retry(&mut self) {
        match self {
            Self::X11(viewer) => viewer.keep_window_on_retry(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => {}
        }
    }

    pub(super) fn freeze_disconnected_window(&mut self) -> RemoteResult<()> {
        match self {
            Self::X11(viewer) => viewer.freeze_disconnected_window(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.freeze_disconnected_window(),
        }
    }

    pub(super) fn poll_disconnected_window(&mut self) -> RemoteResult<bool> {
        match self {
            Self::X11(viewer) => viewer.poll_disconnected_window(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.poll_disconnected_window(),
        }
    }

    pub(super) fn resume_disconnected_window(&mut self, source: String) -> RemoteResult<bool> {
        match self {
            Self::X11(viewer) => viewer.resume_disconnected_window(source),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.resume_disconnected_window(source),
        }
    }
    pub(super) fn supports_desktop_cursor(&self) -> bool {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.supports_desktop_cursor(),
            Self::X11(_) => false,
        }
    }

    pub(super) fn enable_cursor_plane(&mut self) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.enable_cursor_plane(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.enable_cursor_plane(),
        }
    }
    pub(super) fn set_cursor_update(
        &mut self,
        shape: Arc<CursorShape>,
        position: CursorPosition,
    ) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.set_cursor_update(shape, position),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.set_cursor_update(shape, position),
        }
    }
    pub(super) fn enable_wayland_pointer(
        &mut self,
        scroll_enabled: bool,
        horizontal_enabled: bool,
    ) -> RemoteResult<()> {
        match self {
            Self::X11(v) => {
                let _ = (scroll_enabled, horizontal_enabled);
                v.enable_wayland_pointer()
            }
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.enable_wayland_pointer(scroll_enabled, horizontal_enabled),
        }
    }
    /// Native scroll admission fence; legacy X11 input keeps its existing gate.
    pub(super) fn wayland_pointer_ready(&mut self, sequence: Option<u64>) -> RemoteResult<()> {
        match self {
            Self::X11(_) => {
                let _ = sequence;
                Ok(())
            }
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.wayland_pointer_ready(sequence),
        }
    }
    pub(super) fn update_display_menu(&mut self, catalog: &super::source_wire::SourceCatalog) {
        match self {
            Self::X11(viewer) => viewer.update_display_menu(catalog),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.update_display_menu(catalog),
        }
    }

    pub(super) fn take_display_choice(&mut self) -> Option<super::source_session::SourceId> {
        match self {
            Self::X11(viewer) => viewer.take_display_choice(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => viewer.take_display_choice(),
        }
    }

    pub(super) fn enable_source_cycle(&mut self, enabled: bool) {
        match self {
            Self::X11(v) => v.enable_source_cycle(enabled),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_cycle(enabled),
        }
    }
    pub(super) fn set_clipboard_scope(
        &mut self,
        enabled: bool,
        policy: String,
        notice: Option<&'static str>,
    ) {
        match self {
            Self::X11(v) => v.set_clipboard_scope(enabled, policy, notice),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_clipboard_scope(enabled, policy, notice),
        }
    }
    pub(super) fn set_clipboard_policy(&mut self, policy: String) {
        match self {
            Self::X11(v) => v.set_clipboard_policy(policy),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_clipboard_policy(policy),
        }
    }
    pub(super) fn set_clipboard_activity(&mut self, activity: Option<String>) {
        match self {
            Self::X11(v) => v.set_clipboard_activity(activity),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.desktop_clipboard_activity(activity),
        }
    }
    pub(super) fn set_wayland_pointer_status(&mut self, status: &'static str) {
        match self {
            Self::X11(v) => v.set_wayland_pointer_status(status),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.set_wayland_pointer_status(status),
        }
    }
    #[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
    pub(super) fn wayland_control_clean_for_resume(&self) -> bool {
        match self {
            Self::X11(_) => false,
            Self::Wayland(viewer) => viewer.wayland_control_clean_for_resume(),
        }
    }
    pub(super) fn wayland_control_repair_busy(&self) -> bool {
        match self {
            Self::X11(_) => false,
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.wayland_control_repair_busy(),
        }
    }
    pub(super) fn wayland_pointer_repair_busy(&self) -> bool {
        match self {
            Self::X11(_) => false,
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.wayland_pointer_repair_busy(),
        }
    }
    pub(super) fn wayland_pointer_presented(&mut self, sequence: u64) {
        match self {
            Self::X11(v) => v.wayland_pointer_presented(sequence),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.wayland_pointer_presented(sequence),
        }
    }
    #[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
    pub(super) fn observe_control_state(&self, sequence: Option<u64>) {
        let sequence = match self {
            Self::Wayland(viewer) => sequence.filter(|seq| viewer.local_scroll_ready(*seq)),
            Self::X11(_) => None,
        };
        TEST_WAYLAND_CONTROL_OBSERVER.with(|slot| {
            if let Some(observer) = slot.borrow().as_ref() {
                *observer.lock().unwrap() = sequence;
            }
        });
    }
    pub(super) fn enable_wayland_control(
        &mut self,
        scroll_enabled: bool,
        horizontal_enabled: bool,
        managed_viewport: bool,
        gestures: bool,
    ) -> RemoteResult<[u8; 32]> {
        #[cfg(not(feature = "remote-wayland"))]
        let _ = (
            scroll_enabled,
            horizontal_enabled,
            managed_viewport,
            gestures,
        );
        match self {
            Self::X11(_) => Err("combined control requires native Wayland viewer".into()),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.enable_wayland_control(
                scroll_enabled,
                horizontal_enabled,
                managed_viewport,
                gestures,
            ),
        }
    }
    #[cfg(feature = "remote-wayland")]
    pub(super) fn enable_wayland_seamless_input(
        &mut self,
        deadline: std::time::Instant,
        remaining_ms: u32,
        extended: bool,
    ) -> RemoteResult<()> {
        match self {
            Self::Wayland(v) => v.enable_wayland_seamless_input(deadline, remaining_ms, extended),
            _ => Err("native seamless input requires Wayland".into()),
        }
    }
    #[cfg(feature = "remote-wayland")]
    pub(super) fn drive_wayland_handoff(&mut self, may_enter: bool) -> RemoteResult<bool> {
        match self {
            Self::Wayland(v) => v.drive_wayland_handoff(may_enter),
            _ => Err("native handoff requires Wayland".into()),
        }
    }
    pub(super) fn wayland_handoff_active(&self) -> bool {
        match self {
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.wayland_handoff_active(),
            _ => true,
        }
    }
    #[cfg(feature = "remote-wayland")]
    pub(super) fn check_wayland_control(&mut self, initial: bool) -> RemoteResult<bool> {
        match self {
            Self::X11(_) => Err("combined control requires native Wayland viewer".into()),
            Self::Wayland(v) => v.check_wayland_control(initial),
        }
    }
    #[cfg(feature = "remote-wayland")]
    pub(super) fn disable_wayland_control(&mut self) {
        match self {
            Self::X11(_) => {}
            Self::Wayland(v) => v.disable_wayland_control(),
        }
    }
    #[cfg(feature = "remote-wayland")]
    pub(super) fn enable_wayland_keyboard(
        &mut self,
        display: Option<&str>,
    ) -> RemoteResult<[u8; 32]> {
        match self {
            Self::X11(v) => v.enable_wayland_keyboard(display),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.enable_wayland_keyboard(display),
        }
    }
    #[cfg(feature = "remote-wayland")]
    pub(super) fn check_wayland_keyboard(&mut self, initial: bool) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.check_wayland_keyboard(initial),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.check_wayland_keyboard(initial),
        }
    }
    #[cfg(feature = "remote-wayland")]
    pub(super) fn disable_wayland_keyboard(&mut self) {
        match self {
            Self::X11(v) => v.disable_wayland_keyboard(),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(v) => v.disable_wayland_keyboard(),
        }
    }
    #[cfg(test)]
    pub(super) fn observe_keyboard_state(&self, armed: bool, ended: bool) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.observe_keyboard_state(armed, ended),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => {
                #[cfg(feature = "backend-wayland-udev")]
                TEST_WAYLAND_KEYBOARD_OBSERVER.with(|slot| {
                    if let Some(observer) = slot.borrow().as_ref() {
                        observer.store(
                            if ended { 2 } else { u8::from(armed) },
                            std::sync::atomic::Ordering::Release,
                        );
                    }
                });
                Ok(())
            }
        }
    }
    #[cfg(test)]
    pub(super) fn observe_scroll(&self, count: u64) -> RemoteResult<()> {
        match self {
            Self::X11(viewer) => viewer.observe_scroll(count),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => Ok(()),
        }
    }
    #[cfg(test)]
    pub(super) fn observe_pointer_ready(&self, sequence: Option<u64>) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.observe_pointer_ready(sequence),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(viewer) => {
                let sequence = sequence.filter(|sequence| viewer.local_scroll_ready(*sequence));
                #[cfg(not(feature = "backend-wayland-udev"))]
                let _ = sequence;
                #[cfg(feature = "backend-wayland-udev")]
                TEST_WAYLAND_POINTER_OBSERVER.with(|slot| {
                    if let Some(observer) = slot.borrow().as_ref() {
                        *observer.lock().unwrap() = sequence;
                    }
                });
                Ok(())
            }
        }
    }
    #[cfg(test)]
    pub(super) fn observe_pointer_candidate(
        &self,
        candidate: Option<u64>,
        left_down: bool,
        sequence: u64,
    ) -> RemoteResult<()> {
        match self {
            Self::X11(v) => v.observe_pointer_candidate(candidate, left_down, sequence),
            #[cfg(feature = "remote-wayland")]
            Self::Wayland(_) => {
                #[cfg(feature = "backend-wayland-udev")]
                TEST_WAYLAND_POINTER_CANDIDATE_OBSERVER.with(|slot| {
                    if let Some(observer) = slot.borrow().as_ref() {
                        *observer.lock().unwrap() = (candidate, left_down, sequence);
                    }
                });
                Ok(())
            }
        }
    }
}

#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
thread_local! { static TEST_WAYLAND_STREAM: std::cell::RefCell<Option<std::os::unix::net::UnixStream>> = const { std::cell::RefCell::new(None) }; }
/// A once-only test transport. Never selected from production environment state.
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
pub(crate) fn with_wayland_test_stream<T>(
    stream: std::os::unix::net::UnixStream,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_WAYLAND_STREAM.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    TEST_WAYLAND_STREAM.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(stream);
    });
    let _reset = Reset;
    run()
}

// Test-only observation of real client lease state, never an authorization input.
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
thread_local! { static TEST_WAYLAND_KEYBOARD_OBSERVER: std::cell::RefCell<Option<Arc<std::sync::atomic::AtomicU8>>> = const { std::cell::RefCell::new(None) }; }
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
pub(crate) fn with_wayland_keyboard_observer<T>(
    observer: Arc<std::sync::atomic::AtomicU8>,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_WAYLAND_KEYBOARD_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    TEST_WAYLAND_KEYBOARD_OBSERVER.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(observer);
    });
    let _reset = Reset;
    run()
}

// Read-only test observation: None means not currently Ready; Some is the
// exact actual-presented frame sequence accepted by the client lease state.
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
thread_local! { static TEST_WAYLAND_POINTER_OBSERVER: std::cell::RefCell<Option<Arc<std::sync::Mutex<Option<u64>>>>> = const { std::cell::RefCell::new(None) }; }
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
pub(crate) fn with_wayland_pointer_observer<T>(
    observer: Arc<std::sync::Mutex<Option<u64>>>,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_WAYLAND_POINTER_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    TEST_WAYLAND_POINTER_OBSERVER.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(observer);
    });
    let _reset = Reset;
    run()
}

// Read-only observation of the independent combined lease.
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
thread_local! { static TEST_WAYLAND_CONTROL_OBSERVER: std::cell::RefCell<Option<Arc<std::sync::Mutex<Option<u64>>>>> = const { std::cell::RefCell::new(None) }; }
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
pub(crate) fn with_wayland_control_observer<T>(
    observer: Arc<std::sync::Mutex<Option<u64>>>,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_WAYLAND_CONTROL_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    TEST_WAYLAND_CONTROL_OBSERVER.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(observer);
    });
    let _reset = Reset;
    run()
}

/// Observes only the production client's candidate, local held bit and action
/// sequence. It cannot create a candidate, presentation acknowledgment or grant.
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
type PointerCandidateObservation = Arc<std::sync::Mutex<(Option<u64>, bool, u64)>>;
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
thread_local! { static TEST_WAYLAND_POINTER_CANDIDATE_OBSERVER: std::cell::RefCell<Option<PointerCandidateObservation>> = const { std::cell::RefCell::new(None) }; }
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
pub(crate) fn with_wayland_pointer_candidate_observer<T>(
    observer: PointerCandidateObservation,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_WAYLAND_POINTER_CANDIDATE_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    TEST_WAYLAND_POINTER_CANDIDATE_OBSERVER.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(observer);
    });
    let _reset = Reset;
    run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_edge_holds_the_first_deadline_and_prioritizes_drag_release() {
        let now = Instant::now();
        let mut deadline = None;
        assert!(retain_click_at_edge(&mut deadline, false, true, now));
        let due = now + Duration::from_millis(500);
        assert_eq!(deadline, Some(due));
        assert!(retain_click_at_edge(
            &mut deadline,
            false,
            true,
            now + Duration::from_millis(400)
        ));
        assert_eq!(deadline, Some(due));
        assert!(retain_click_at_edge(&mut deadline, true, false, due));
        assert_eq!(deadline, None);
        assert!(!retain_click_at_edge(&mut deadline, false, false, due));
        assert!(retain_click_at_edge(&mut deadline, false, true, due));
        assert_eq!(deadline, Some(due + Duration::from_millis(500)));
    }

    #[test]
    fn seamless_input_requires_explicit_desktop_control_at_every_entry_point() {
        for backend in [
            ViewerBackend::X11,
            ViewerBackend::Wayland,
            ViewerBackend::WaylandDesktop,
        ] {
            for seamless in [
                None,
                Some(SeamlessInput::Hover),
                Some(SeamlessInput::Click),
                Some(SeamlessInput::ClickIfAvailable),
            ] {
                for grab in [false, true] {
                    for view_only in [false, true] {
                        assert_eq!(
                            backend
                                .validate_seamless_input(seamless, grab, view_only)
                                .is_ok(),
                            seamless.is_none()
                                || (backend != ViewerBackend::Wayland && grab && !view_only),
                            "{backend:?}, seamless={seamless:?}, grab={grab}, view_only={view_only}",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn picker_click_mode_uses_negotiated_pointer_permission() {
        let mode = SeamlessInput::ClickIfAvailable;
        for keyboard in [false, true] {
            assert_eq!(
                mode.resolve(true, keyboard).unwrap(),
                Some(SeamlessInput::Click)
            );
            assert_eq!(mode.resolve(false, keyboard).unwrap(), None);
            assert!(SeamlessInput::Click.resolve(false, keyboard).is_err());
        }
    }

    #[test]
    fn wayland_hello_uses_configured_desktop_except_for_explicit_size() {
        assert_eq!(wayland_initial_size(None).dimensions(), (800, 600));
        let explicit = super::super::window_size::WindowSize {
            width: 640,
            height: 480,
        };
        assert_eq!(wayland_initial_size(Some(explicit)), explicit);
        let tiled = (1008, 752);
        assert_eq!(wayland_hello_viewport(None, None), (800, 600));
        assert_eq!(wayland_hello_viewport(None, Some(tiled)), tiled);
        for desktop in [None, Some(tiled)] {
            assert_eq!(wayland_hello_viewport(Some(explicit), desktop), (640, 480));
        }
    }
}
