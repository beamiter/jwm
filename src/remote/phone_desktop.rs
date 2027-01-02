//! Desktop capture and bounded touch input for paired browsers.
//!
//! The host chooses the display and area. Phone coordinates are relative
//! to the visible image, never root pixels or X11 keycodes.

use super::RemoteResult;
use super::downscale::CpuScaler;
use super::frame::BoundedPayloadWriter;
use super::host_capture::HostCapture;
use super::protocol::MAX_PAYLOAD_LEN;
use super::x11_capture::{
    ActiveMonitor, CaptureArea, CaptureImageRecycler, CaptureOutcome, CaptureRegion, CaptureSource,
    CapturedFrame, ScalingPolicy, X11Capture, clip_region_to_root, open_display,
    resolve_capture_area, scaled_dimensions,
};
use super::x11_input::{InputArea, InputEvent, InputInjector};
#[cfg(not(feature = "remote-fast-jpeg"))]
use image::codecs::jpeg::JpegEncoder;
use serde::Deserialize;
use std::sync::Arc;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, GetKeyboardMappingReply, KeyButMask, Window};
use x11rb::rust_connection::RustConnection;
use xkbcommon::xkb::keysyms;

mod clipboard;
mod unicode;
mod video;
pub use clipboard::PhoneClipboard;
pub use video::{PhoneVideo, VideoCrop, VideoPreset};

const MAX_WIDTH: u16 = 1280;
const MAX_HEIGHT: u16 = 960;
// Only a zoomed phone needs the larger readback. Bound both axes, including
// for portrait or stacked desktops, and never upscale a small source.
const DETAIL_WIDTH: u16 = 2560;
const DETAIL_HEIGHT: u16 = 1920;
const MAX_BASELINE_BYTES: usize = DETAIL_WIDTH as usize * DETAIL_HEIGHT as usize * 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PhoneQuality {
    DataSaver,
    Standard,
    Detail,
}

/// Generate at most two renditions from one authorized capture. The smaller
/// rendition can stay compressed when all its viewers requested data saving.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PhoneViews {
    Overview { save_data: bool },
    Detail,
    Both { save_data: bool },
}

impl PhoneViews {
    pub fn requested_by(clients: impl Iterator<Item = PhoneQuality>) -> Self {
        let mut detail = false;
        let mut overview = false;
        let mut save_data = true;
        for quality in clients {
            match quality {
                PhoneQuality::Detail => detail = true,
                PhoneQuality::Standard => {
                    overview = true;
                    save_data = false;
                }
                PhoneQuality::DataSaver => overview = true,
            }
        }
        match (detail, overview) {
            (true, true) => Self::Both { save_data },
            (true, false) => Self::Detail,
            (false, _) => Self::Overview { save_data },
        }
    }

    fn has_detail(self) -> bool {
        !matches!(self, Self::Overview { .. })
    }

    fn overview(self) -> Option<PhoneQuality> {
        match self {
            Self::Detail => None,
            Self::Overview { save_data } | Self::Both { save_data } => Some(if save_data {
                PhoneQuality::DataSaver
            } else {
                PhoneQuality::Standard
            }),
        }
    }

    fn needs_refresh(self, old: Self) -> bool {
        (self.has_detail() && !old.has_detail())
            || (self.overview().is_some() && old.overview().is_none())
            || (old.overview() == Some(PhoneQuality::DataSaver)
                && self.overview() == Some(PhoneQuality::Standard))
    }
}

#[derive(Default)]
pub struct PhoneFrames {
    pub overview: Option<Vec<u8>>,
    pub detail: Option<Vec<u8>>,
}

/// Limit in Unicode scalar values. Even four-byte characters fit the HTTP body.
pub const MAX_PHONE_TEXT_CHARS: usize = 128;
/// Bounded maximum events per batched `/input` request.
pub const MAX_PHONE_BATCH_EVENTS: usize = 16;

/// Optional local crops of a whole-desktop JPEG or H.264 stream. This is output
/// only. The browser can never select an X11 source or replace the input area.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PhoneLayout {
    schema_version: u8,
    width: u16,
    height: u16,
    monitors: Vec<ActiveMonitor>,
}

impl PhoneLayout {
    fn new(width: u16, height: u16, mut monitors: Vec<ActiveMonitor>) -> Option<Self> {
        if width < 2 || height < 2 || !(2..=16).contains(&monitors.len()) {
            return None;
        }
        monitors.retain_mut(|monitor| {
            let region = CaptureRegion {
                x: monitor.origin.0,
                y: monitor.origin.1,
                width: monitor.size.0,
                height: monitor.size.1,
            };
            let Some(rect) = clip_region_to_root(region, width, height) else {
                return false;
            };
            monitor.origin = (rect.x, rect.y);
            monitor.size = (rect.width, rect.height);
            rect.width > 1 && rect.height > 1
        });
        // Stable labels and indices even if RandR enumerates outputs in a
        // different order. Mirrored outputs offer only one distinct crop.
        monitors.sort_by(|a, b| {
            (a.origin, a.size, !a.primary, &a.name).cmp(&(b.origin, b.size, !b.primary, &b.name))
        });
        monitors.dedup_by_key(|m| (m.origin, m.size));
        (monitors.len() > 1).then_some(Self {
            schema_version: 1,
            width,
            height,
            monitors,
        })
    }

    /// Resolve a 0-based monitor index into an output-only `VideoCrop` strictly
    /// within the layout dimensions. Returns `None` if out of bounds.
    pub fn monitor_crop(&self, index: usize) -> Option<VideoCrop> {
        let monitor = self.monitors.get(index)?;
        let x = u16::try_from(monitor.origin.0).ok()?;
        let y = u16::try_from(monitor.origin.1).ok()?;
        let width = monitor.size.0;
        let height = monitor.size.1;
        if width < 2 || height < 2 || self.width < 2 || self.height < 2 {
            return None;
        }
        if u32::from(x) + u32::from(width) > u32::from(self.width)
            || u32::from(y) + u32::from(height) > u32::from(self.height)
        {
            return None;
        }
        Some(VideoCrop {
            layout_width: self.width,
            layout_height: self.height,
            x,
            y,
            width,
            height,
        })
    }
}

/// A single gesture, keystroke, short run of text, or bounded non-text batch.
/// Only a drag can span requests.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum PhoneInput {
    Tap {
        x: f64,
        y: f64,
    },
    Double {
        x: f64,
        y: f64,
    },
    Right {
        x: f64,
        y: f64,
    },
    Middle {
        x: f64,
        y: f64,
    },
    Move {
        x: f64,
        y: f64,
    },
    Down {
        x: f64,
        y: f64,
    },
    Up {
        x: f64,
        y: f64,
    },
    Scroll {
        x: f64,
        y: f64,
        #[serde(default)]
        dx: i8,
        #[serde(default)]
        dy: i8,
    },
    Key {
        key: String,
    },
    Text {
        text: String,
    },
    Release {},
    Batch {
        events: Vec<PhoneInput>,
    },
}

impl PhoneInput {
    /// Enforce closed-grammar batch constraints fail-closed: 1..=16 items,
    /// no nested batches, and no text commits inside a batch.
    pub fn validate_batch(&self) -> bool {
        let Self::Batch { events } = self else {
            return true;
        };
        (1..=MAX_PHONE_BATCH_EVENTS).contains(&events.len())
            && events
                .iter()
                .all(|item| !matches!(item, Self::Batch { .. } | Self::Text { .. }))
    }
}

/// Owned by the foreground sharing session. View-only sessions never open
/// an injector or need XTEST support.
pub struct PhoneDesktop {
    capture: HostCapture,
    control: Option<PhoneControl>,
    source: Option<(u16, u16)>,
    last_geometry_epoch: Option<u64>,
    source_generation: u64,
    captured_detail: bool,
    previous: Option<CapturedFrame>,
    views: PhoneViews,
    jpeg_dirty: bool,
    revision: u64,
    video: Option<Arc<image::RgbImage>>,
    scaler: CpuScaler,
}

enum PhoneControl {
    X11(Box<Control>),
    #[cfg(feature = "remote-wayland")]
    Wayland(super::x11_input::DesktopInput),
}

#[derive(Default)]
struct KeymapCache<K, M> {
    keyboard: Option<K>,
    modifiers: Option<M>,
}

impl<K, M> KeymapCache<K, M> {
    fn invalidate(&mut self) {
        self.keyboard = None;
        self.modifiers = None;
    }

    fn keyboard_or_try_init<E>(&mut self, fetch: impl FnOnce() -> Result<K, E>) -> Result<&K, E> {
        if self.keyboard.is_none() {
            self.keyboard = Some(fetch()?);
        }
        Ok(self.keyboard.as_ref().unwrap())
    }

    fn modifiers_or_try_init<E>(&mut self, fetch: impl FnOnce() -> Result<M, E>) -> Result<&M, E> {
        if self.modifiers.is_none() {
            self.modifiers = Some(fetch()?);
        }
        Ok(self.modifiers.as_ref().unwrap())
    }
}

struct Control {
    injector: InputInjector,
    metadata: RustConnection,
    root: Window,
    area: CaptureArea,
    keymap: KeymapCache<(u8, GetKeyboardMappingReply), Vec<u8>>,
}

impl PhoneDesktop {
    pub fn connect(
        display: Option<&str>,
        monitor: Option<&str>,
        allow_input: bool,
    ) -> RemoteResult<Self> {
        let area = monitor.map_or(CaptureArea::Root, |name| CaptureArea::Monitor(name.into()));
        let mut capture = X11Capture::connect(
            display,
            CaptureSource::Auto,
            MAX_WIDTH,
            area.clone(),
            ScalingPolicy::Auto,
        )?;
        capture.set_encoded_bounds(MAX_WIDTH, MAX_HEIGHT);
        let control = if allow_input {
            let (metadata, screen) = open_display(display)?;
            let root = metadata.setup().roots[screen].root;
            Some(Control {
                injector: InputInjector::connect(display)?,
                metadata,
                root,
                area,
                keymap: KeymapCache::default(),
            })
        } else {
            None
        };
        Ok(Self::new(
            HostCapture::Desktop(Box::new(capture)),
            control.map(|c| PhoneControl::X11(Box::new(c))),
        ))
    }

    /// A foreground phone share is bound to the same approved compositor,
    /// monitor selection and lock/VT lifecycle as desktop-to-desktop sharing.
    #[cfg(feature = "remote-wayland")]
    pub fn connect_wayland(
        monitor: Option<&str>,
        allow_input: bool,
        clipboard: bool,
        audio: bool,
    ) -> RemoteResult<Self> {
        use crate::remote_desktop_protocol::{AUDIO, CLIPBOARD, INPUT};
        let area = monitor.map_or(CaptureArea::Root, |name| CaptureArea::Monitor(name.into()));
        let flags = u32::from(allow_input) * INPUT
            | u32::from(clipboard) * CLIPBOARD
            | u32::from(audio) * AUDIO;
        let capture =
            super::wayland_desktop::Desktop::connect(None, &[area], DETAIL_WIDTH, flags, None)?;
        let control = allow_input
            .then(|| capture.input().map(PhoneControl::Wayland))
            .transpose()?;
        Ok(Self::new(
            HostCapture::WaylandDesktop(Box::new(capture)),
            control,
        ))
    }

    fn new(capture: HostCapture, control: Option<PhoneControl>) -> Self {
        Self {
            capture,
            control,
            source: None,
            last_geometry_epoch: None,
            source_generation: 0,
            captured_detail: false,
            previous: None,
            views: PhoneViews::Overview { save_data: false },
            jpeg_dirty: false,
            revision: 0,
            video: None,
            scaler: CpuScaler::default(),
        }
    }

    /// Monotonically incremented whenever the captured desktop dimensions or
    /// geometry epoch change after initial capture.
    pub fn source_generation(&self) -> u64 {
        self.source_generation
    }

    /// Whether the latest cached RGB snapshot was captured at Detail bounds.
    pub fn captured_detail(&self) -> bool {
        self.captured_detail
    }

    /// Keep local revocation responsive while a QR code is displayed and no
    /// browser is asking for frames.
    pub fn check_live(&mut self) -> RemoteResult<()> {
        #[cfg(feature = "remote-wayland")]
        if let HostCapture::WaylandDesktop(c) = &mut self.capture {
            c.check_live()?;
        }
        Ok(())
    }

    pub fn clipboard(&self) -> PhoneClipboard {
        #[cfg(feature = "remote-wayland")]
        if let HostCapture::WaylandDesktop(c) = &self.capture {
            return PhoneClipboard::wayland(c.connection().clone());
        }
        PhoneClipboard::default()
    }

    pub fn wayland_peer(&self) -> Option<u32> {
        #[cfg(feature = "remote-wayland")]
        if let HostCapture::WaylandDesktop(c) = &self.capture {
            use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
            return u32::try_from(
                getsockopt(&c.connection().backend().poll_fd(), PeerCredentials)
                    .ok()?
                    .pid(),
            )
            .ok();
        }
        None
    }

    /// X11 composites the sprite after readback. Other capture backends
    /// may already have the pointer in the supplied pixels.
    pub fn cursorless_reading(&self) -> bool {
        matches!(self.capture, HostCapture::Desktop(_))
    }

    pub fn set_cursor_overlay(&mut self, visible: bool) {
        if let HostCapture::Desktop(capture) = &mut self.capture {
            capture.set_cursor_overlay(visible);
        }
    }

    /// Omit the selector on scoped shares, single screens and X servers
    /// without usable RandR monitor metadata.
    pub fn layout(&self) -> Option<PhoneLayout> {
        let (width, height, monitors) = match &self.capture {
            HostCapture::Desktop(c) => c.monitor_layout().ok()?,
            #[cfg(feature = "remote-wayland")]
            HostCapture::WaylandDesktop(c) => c.monitor_layout()?,
            _ => return None,
        };
        PhoneLayout::new(width, height, monitors)
    }

    /// Return a standalone JPEG, or no body when the previous image is
    /// still current. End the session on a capture error.
    pub fn frame(&mut self) -> RemoteResult<Option<Vec<u8>>> {
        self.frame_with_data_saver(false)
    }

    /// Compress subsequent changes more aggressively on a metered connection.
    /// Keep the image dimensions and pointer mapping identical in both modes.
    pub fn frame_with_data_saver(&mut self, save_data: bool) -> RemoteResult<Option<Vec<u8>>> {
        Ok(self.frames(PhoneViews::Overview { save_data })?.overview)
    }

    // Both encoders use the same XDamage gate, cursor, capture area and
    // geometry check. No browser-supplied rectangle reaches X11.
    fn capture(&mut self, views: PhoneViews) -> RemoteResult<Option<CapturedFrame>> {
        let bounds = if views.has_detail() {
            (DETAIL_WIDTH, DETAIL_HEIGHT)
        } else {
            (MAX_WIDTH, MAX_HEIGHT)
        };
        let bounds_changed = self.capture.set_encoded_bounds(bounds.0, bounds.1);
        if bounds_changed && self.last_geometry_epoch.is_some() {
            // WaylandDesktop::set_encoded_bounds bumps geometry_epoch to
            // recycle its buffer pool. Absorb that bounds-only bump so zooming
            // Overview <-> Detail is not mistaken for a desktop resize/re-layout.
            self.last_geometry_epoch = Some(self.capture.geometry_epoch());
        }
        let CaptureOutcome::Frame(frame) = self.capture.frame()? else {
            if !bounds_changed && (self.previous.is_some() || self.video.is_some()) {
                self.captured_detail = views.has_detail();
            }
            return Ok(None);
        };
        let size = (frame.source_width, frame.source_height);
        let epoch = frame.geometry_epoch;
        if transition_source_geometry(
            &mut self.source,
            &mut self.last_geometry_epoch,
            &mut self.source_generation,
            size,
            epoch,
        ) {
            // Release held buttons and clear cached baselines so in-flight
            // gestures or stale frames never cross a desktop resize/re-layout.
            self.release()?;
            if let Some(old) = self.previous.take() {
                self.capture.image_recycler().recycle_image(old.image);
            }
            self.video = None;
            self.jpeg_dirty = true;
            self.captured_detail = false;
        }
        self.captured_detail = views.has_detail();
        Ok(Some(frame))
    }

    /// Capture (if `sample` is true) and return the latest immutable RGB
    /// snapshot and revision so JPEG or H.264 compression runs off the session
    /// owner thread without stalling input, lock checks, or feedback.
    pub fn snapshot(
        &mut self,
        views: PhoneViews,
        sample: bool,
    ) -> RemoteResult<Option<(u64, Arc<image::RgbImage>)>> {
        if sample && let Some(frame) = self.capture(views)? {
            let recycler = self.capture.image_recycler();
            if changed_frame(&mut self.previous, frame, &recycler, |image| {
                update_video_snapshot(&mut self.video, image);
                Ok(())
            })?
            .is_some()
            {
                self.jpeg_dirty = true;
                self.revision += 1;
            }
        }
        if self.video.is_none()
            && let Some(previous) = &self.previous
        {
            self.video = Some(Arc::new(previous.image.clone()));
        }
        Ok(self.video.clone().map(|frame| (self.revision, frame)))
    }

    /// Hand off a bounded RGB snapshot to the client's encoder thread. Never
    /// leave an X11 handle or capture allocation owned by a slow connection.
    pub fn video_frame(
        &mut self,
        views: PhoneViews,
        since: u64,
        sample: bool,
    ) -> RemoteResult<Option<(u64, Arc<image::RgbImage>)>> {
        let latest = self.snapshot(views, sample)?;
        Ok(latest.filter(|(rev, _)| *rev != since))
    }

    /// Changing bounds invalidates the XDamage gate even on a still desktop.
    pub fn frames(&mut self, views: PhoneViews) -> RemoteResult<PhoneFrames> {
        let fresh = self.capture(views)?;
        let recycler = self.capture.image_recycler();
        let refresh = self.jpeg_dirty || views.needs_refresh(self.views);
        let Some(frame) = fresh else {
            // A second browser can join a static high-detail stream. Encode
            // its overview without another readback or a desktop change.
            if refresh
                && let Some(image) = self
                    .video
                    .as_deref()
                    .or_else(|| self.previous.as_ref().map(|p| &p.image))
            {
                let frames = encode_views(image, views, &mut self.scaler)?;
                self.views = views;
                self.jpeg_dirty = false;
                return Ok(frames);
            }
            return Ok(PhoneFrames::default());
        };
        if refresh && let Some(old) = self.previous.take() {
            recycler.recycle_image(old.image);
        }
        let frames = changed_frame(&mut self.previous, frame, &recycler, |image| {
            encode_views(image, views, &mut self.scaler)
        })?;
        if frames.is_some() {
            self.views = views;
            self.jpeg_dirty = false;
            self.revision += 1;
            self.video = None;
        }
        Ok(frames.unwrap_or_default())
    }

    /// Recheck the session before continuing a multi-batch text operation.
    pub fn input(&mut self, input: PhoneInput, recheck: impl FnMut() -> bool) -> RemoteResult<()> {
        let control = self.control.as_mut().ok_or("phone sharing is view-only")?;
        if !input.validate_batch() {
            self.release()?;
            return Err("invalid phone input batch".into());
        }
        if matches!(input, PhoneInput::Release {}) {
            return self.release();
        }
        let size = self
            .source
            .ok_or("wait for a desktop frame before sending input")?;
        let area = self.capture.input_area();
        let result = match control {
            PhoneControl::X11(c) => c.send(input, size, area, recheck),
            #[cfg(feature = "remote-wayland")]
            PhoneControl::Wayland(injector) => {
                send_wayland(&mut self.capture, injector, input, size, area, recheck)
            }
        };
        if result.is_err() {
            // A rejected motion or a failed XTEST flush must not leave the
            // previous drag active. InputInjector also unwinds on drop.
            self.release()?;
        }
        result
    }

    /// Apply the same input safeguards to a native window-manager action
    /// as to a keystroke. Never carry a drag across a focus or tag change.
    pub fn prepare_shortcut(&mut self) -> RemoteResult<()> {
        self.release()?;
        let control = self.control.as_ref().ok_or("phone sharing is view-only")?;
        let size = self
            .source
            .ok_or("wait for a desktop frame before sending input")?;
        match control {
            PhoneControl::X11(c) => {
                c.check_modifiers()?;
                c.check_area(size, self.capture.input_area())
            }
            #[cfg(feature = "remote-wayland")]
            PhoneControl::Wayland(_) => {
                let HostCapture::WaylandDesktop(c) = &mut self.capture else {
                    return Err("invalid desktop grant".into());
                };
                c.keyboard()?;
                Ok(())
            }
        }
    }

    /// Call when the browser disconnects, is suspended or its input lease expires.
    pub fn release(&mut self) -> RemoteResult<()> {
        match &mut self.control {
            Some(PhoneControl::X11(c)) if c.injector.has_pressed() => c.injector.release_all()?,
            #[cfg(feature = "remote-wayland")]
            Some(PhoneControl::Wayland(injector)) => injector.release_all()?,
            _ => {}
        }
        Ok(())
    }
}

fn transition_source_geometry(
    source: &mut Option<(u16, u16)>,
    last_epoch: &mut Option<u64>,
    generation: &mut u64,
    size: (u16, u16),
    epoch: u64,
) -> bool {
    let changed =
        source.is_some_and(|prev| prev != size) || last_epoch.is_some_and(|prev| prev != epoch);
    if changed {
        *generation = generation.wrapping_add(1);
    }
    *source = Some(size);
    *last_epoch = Some(epoch);
    changed
}

#[cfg(feature = "remote-wayland")]
fn send_wayland(
    capture: &mut HostCapture,
    injector: &mut super::x11_input::DesktopInput,
    input: PhoneInput,
    size: (u16, u16),
    area: InputArea,
    mut recheck: impl FnMut() -> bool,
) -> RemoteResult<()> {
    let HostCapture::WaylandDesktop(c) = capture else {
        return Err("invalid desktop grant".into());
    };
    if area.size != Some(size) {
        return Err("Wayland desktop size changed".into());
    }
    let resolve_wayland_key =
        |c: &mut super::wayland_desktop::Desktop, key: &str| -> RemoteResult<Vec<InputEvent>> {
            let (map, caps) = c.keyboard()?;
            if let Some(shortcut) = shortcut(key) {
                shortcut_events(shortcut, 8, 4, &map.symbols, &map.modifiers)
            } else {
                key_events(
                    keysym(key).ok_or("unsupported phone key")?,
                    8,
                    4,
                    &map.symbols,
                    caps,
                )
            }
            .ok_or_else(|| "key unavailable in the host keyboard map".into())
        };
    let events = match input {
        PhoneInput::Text { text } if !text.is_ascii() => {
            if !recheck() {
                return Err("phone input interrupted".into());
            }
            return c.commit_text(&text);
        }
        PhoneInput::Key { key } => resolve_wayland_key(c, &key)?,
        PhoneInput::Text { text } => {
            let (map, caps) = c.keyboard()?;
            text_events(&text, 8, 4, &map.symbols, caps).ok_or("unsupported phone text")?
        }
        PhoneInput::Batch { events } => {
            expand_batch_events(events, size, injector.has_pressed(), |key| {
                resolve_wayland_key(c, key)
            })?
        }
        other => pointer_events(other, size)?,
    };
    injector.inject_batch(&events, area)?;
    Ok(())
}

// The encoder can keep reading an older revision. Reuse the session's private
// copy only when no reader holds it, and avoid geometric Vec growth when a
// higher-detail capture exceeds its capacity. The capture recycler stays separate.
fn update_video_snapshot(slot: &mut Option<Arc<image::RgbImage>>, image: &image::RgbImage) {
    if let Some(previous) = slot.as_mut().and_then(Arc::get_mut)
        && previous.as_raw().capacity() >= image.as_raw().len()
    {
        previous.clone_from(image);
    } else {
        *slot = Some(Arc::new(image.clone()));
    }
}

/// Encode a single rendition from an immutable RGB snapshot. Safe to run on a
/// worker thread off the session owner thread.
pub fn encode_phone_jpeg(image: &image::RgbImage, profile: PhoneQuality) -> RemoteResult<Vec<u8>> {
    if profile == PhoneQuality::Detail {
        return encode_jpeg(image, PhoneQuality::Detail);
    }
    let (w, h) = scaled_dimensions(
        image.width() as u16,
        image.height() as u16,
        MAX_WIDTH,
        MAX_HEIGHT,
    );
    let (w, h) = (u32::from(w), u32::from(h));
    if (w, h) == image.dimensions() {
        encode_jpeg(image, profile)
    } else {
        let mut scaler = CpuScaler::default();
        let small = scaler.scale_into(image, w, h, vec![0; (w * h * 3) as usize]);
        encode_jpeg(&small, profile)
    }
}

fn encode_jpeg(image: &image::RgbImage, profile: PhoneQuality) -> RemoteResult<Vec<u8>> {
    let mut jpeg = Vec::new();
    let quality = match profile {
        PhoneQuality::DataSaver => 48,
        PhoneQuality::Standard => 75,
        PhoneQuality::Detail => 92,
    };
    let writer = BoundedPayloadWriter::new(&mut jpeg, MAX_PAYLOAD_LEN);
    #[cfg(feature = "remote-fast-jpeg")]
    {
        let mut encoder = jpeg_encoder::Encoder::new(writer, quality);
        if profile == PhoneQuality::Detail {
            // Keep full chroma resolution when zoomed in on small text.
            encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_1_1);
        }
        let width = u16::try_from(image.width())?;
        let height = u16::try_from(image.height())?;
        encoder.encode(image.as_raw(), width, height, jpeg_encoder::ColorType::Rgb)?;
    }
    #[cfg(not(feature = "remote-fast-jpeg"))]
    JpegEncoder::new_with_quality(writer, quality).encode_image(image)?;
    Ok(jpeg)
}

fn encode_views(
    image: &image::RgbImage,
    views: PhoneViews,
    scaler: &mut CpuScaler,
) -> RemoteResult<PhoneFrames> {
    let mut frames = PhoneFrames::default();
    if let Some(quality) = views.overview() {
        let (w, h) = scaled_dimensions(
            image.width() as u16,
            image.height() as u16,
            MAX_WIDTH,
            MAX_HEIGHT,
        );
        let (w, h) = (u32::from(w), u32::from(h));
        frames.overview = Some(if (w, h) == image.dimensions() {
            encode_jpeg(image, quality)?
        } else {
            let small = scaler.scale_into(image, w, h, vec![0; (w * h * 3) as usize]);
            encode_jpeg(&small, quality)?
        });
    }
    if views.has_detail() {
        frames.detail = Some(encode_jpeg(image, PhoneQuality::Detail)?);
    }
    Ok(frames)
}

// A forced XDamage refresh or a display without damage tracking can yield
// the same pixels again. Compare the final, cursor-composited RGB image
// before JPEG compression. The session still handles delivery and retries.
fn changed_frame<T>(
    previous: &mut Option<CapturedFrame>,
    frame: CapturedFrame,
    recycler: &CaptureImageRecycler,
    render: impl FnOnce(&image::RgbImage) -> RemoteResult<T>,
) -> RemoteResult<Option<T>> {
    if previous
        .as_ref()
        .is_some_and(|old| old.geometry_epoch == frame.geometry_epoch && old.image == frame.image)
    {
        recycler.recycle_image(frame.image);
        return Ok(None);
    }
    let frames = render(&frame.image)?;
    // Move the new baseline into place, returning the previous allocation
    // to capture. A scaled image may still own a full-size staging buffer.
    // In that case forget the old baseline too, so A → B → A sends both changes.
    if let Some(old) = previous.take() {
        recycler.recycle_image(old.image);
    }
    if frame.image.as_raw().capacity() <= MAX_BASELINE_BYTES {
        *previous = Some(frame);
    } else {
        recycler.recycle_image(frame.image);
    }
    Ok(Some(frames))
}

impl Control {
    fn send(
        &mut self,
        input: PhoneInput,
        size: (u16, u16),
        area: InputArea,
        recheck: impl FnMut() -> bool,
    ) -> RemoteResult<()> {
        if self.injector.take_keymap_change()? {
            self.keymap.invalidate();
        }
        let events = match input {
            PhoneInput::Key { key } => {
                let caps = self.check_modifiers()?;
                self.keystroke_with_caps(&key, caps)?
            }
            PhoneInput::Text { text } if !text.is_ascii() => {
                // Temporary Unicode slots emit MappingNotify; drop the cache
                // so the next keystroke re-reads the settled server mapping.
                self.keymap.invalidate();
                let result = unicode::send(self, &text, size, area, recheck);
                self.keymap.invalidate();
                return result;
            }
            PhoneInput::Text { text } => {
                let caps = self.check_modifiers()?;
                let (min, map) = self.cached_keyboard_mapping()?;
                text_events(&text, *min, map.keysyms_per_keycode, &map.keysyms, caps)
                    .ok_or("unsupported phone text")?
            }
            PhoneInput::Batch { events } => {
                let caps = if events
                    .iter()
                    .any(|item| matches!(item, PhoneInput::Key { .. }))
                {
                    Some(self.check_modifiers()?)
                } else {
                    None
                };
                let initially_dragging = self.injector.has_pressed();
                expand_batch_events(events, size, initially_dragging, |key| {
                    self.keystroke_with_caps(key, caps.unwrap_or(false))
                })?
            }
            other => pointer_events(other, size)?,
        };
        self.check_area(size, area)?;
        self.injector.inject_batch(&events, area)?;
        Ok(())
    }

    fn check_area(&self, size: (u16, u16), area: InputArea) -> RemoteResult<()> {
        // Recheck immediately before input, even when no frame is due. A
        // monitor may have moved without changing the root's overall size.
        let geometry = self.metadata.get_geometry(self.root)?.reply()?;
        let current = resolve_capture_area(
            &self.metadata,
            self.root,
            &self.area,
            geometry.width,
            geometry.height,
        )?
        .unwrap_or(CaptureRegion {
            x: 0,
            y: 0,
            width: geometry.width,
            height: geometry.height,
        });
        if (current.x, current.y) != area.origin || (current.width, current.height) != size {
            return Err("shared display changed, refresh desktop frame".into());
        }
        Ok(())
    }

    fn keyboard_mapping(&self) -> RemoteResult<(u8, GetKeyboardMappingReply)> {
        let setup = self.metadata.setup();
        let min = setup.min_keycode;
        let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
        Ok((
            min,
            self.metadata.get_keyboard_mapping(min, count)?.reply()?,
        ))
    }

    fn cached_keyboard_mapping(&mut self) -> RemoteResult<&(u8, GetKeyboardMappingReply)> {
        let metadata = &self.metadata;
        self.keymap.keyboard_or_try_init(|| {
            let setup = metadata.setup();
            let min = setup.min_keycode;
            let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
            Ok((min, metadata.get_keyboard_mapping(min, count)?.reply()?))
        })
    }

    // Never combine phone keys with a chord held at the desktop. Return
    // the lock bit from the same snapshot for printable letter mapping.
    fn check_modifiers(&self) -> RemoteResult<bool> {
        let held = self.metadata.query_pointer(self.root)?.reply()?.mask;
        if held.intersects(
            KeyButMask::SHIFT
                | KeyButMask::CONTROL
                | KeyButMask::MOD1
                | KeyButMask::MOD3
                | KeyButMask::MOD4
                | KeyButMask::MOD5,
        ) {
            return Err("host keyboard modifiers are active".into());
        }
        Ok(held.contains(KeyButMask::LOCK))
    }

    fn keystroke_with_caps(&mut self, key: &str, caps: bool) -> RemoteResult<Vec<InputEvent>> {
        let shortcut = shortcut(key);
        let metadata = &self.metadata;
        self.keymap.keyboard_or_try_init(|| {
            let setup = metadata.setup();
            let min = setup.min_keycode;
            let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
                min,
                metadata.get_keyboard_mapping(min, count)?.reply()?,
            ))
        })?;
        if shortcut.is_some() {
            self.keymap.modifiers_or_try_init(|| {
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                    metadata.get_modifier_mapping()?.reply()?.keycodes,
                )
            })?;
        }
        let (min, mapping) = self.keymap.keyboard.as_ref().unwrap();
        let width = mapping.keysyms_per_keycode;
        let symbols = &mapping.keysyms;
        let events = if let Some(shortcut) = shortcut {
            let modifiers = self.keymap.modifiers.as_ref().unwrap();
            shortcut_events(shortcut, *min, width, symbols, modifiers)
        } else {
            key_events(
                keysym(key).ok_or("unsupported phone key")?,
                *min,
                width,
                symbols,
                caps,
            )
        };
        events.ok_or_else(|| "key unavailable in the host keyboard map".into())
    }
}

/// Expand and fully validate a bounded non-text batch before injecting any item.
/// Never leaves a drag held across a non-drag event or repeated Down inside or
/// across requests.
fn expand_batch_events<F>(
    events: Vec<PhoneInput>,
    size: (u16, u16),
    initially_dragging: bool,
    mut resolve_key: F,
) -> RemoteResult<Vec<InputEvent>>
where
    F: FnMut(&str) -> RemoteResult<Vec<InputEvent>>,
{
    if !(1..=MAX_PHONE_BATCH_EVENTS).contains(&events.len()) {
        return Err("invalid phone input batch".into());
    }
    let mut out = Vec::with_capacity(events.len() * 4);
    let mut dragging = initially_dragging;
    for item in events {
        match item {
            PhoneInput::Batch { .. } | PhoneInput::Text { .. } => {
                return Err("invalid phone input batch".into());
            }
            PhoneInput::Release {} => {
                out.push(InputEvent::ReleaseAll);
                dragging = false;
            }
            PhoneInput::Key { key } => {
                if dragging {
                    out.push(InputEvent::ReleaseAll);
                    dragging = false;
                }
                out.extend(resolve_key(&key)?);
            }
            other => {
                let is_down = matches!(other, PhoneInput::Down { .. });
                let is_move = matches!(other, PhoneInput::Move { .. });
                let is_up = matches!(other, PhoneInput::Up { .. });
                if dragging && !is_move && !is_up {
                    out.push(InputEvent::ReleaseAll);
                    dragging = false;
                }
                out.extend(pointer_events(other, size)?);
                if is_down {
                    dragging = true;
                } else if is_up {
                    dragging = false;
                }
            }
        }
    }
    Ok(out)
}

// Resolve the complete run against one map before sending any events. Each
// character needs at most four events, including a balanced Shift chord.
fn text_events(
    text: &str,
    min: u8,
    width: u8,
    symbols: &[u32],
    caps: bool,
) -> Option<Vec<InputEvent>> {
    if !(1..=MAX_PHONE_TEXT_CHARS).contains(&text.len())
        || !text.bytes().all(|c| matches!(c, b' '..=b'~'))
    {
        return None;
    }
    let mut events = Vec::with_capacity(text.len() * 4);
    for byte in text.bytes() {
        events.extend(key_events(u32::from(byte), min, width, symbols, caps)?);
    }
    Some(events)
}

fn pixel(value: f64, extent: u16) -> RemoteResult<u16> {
    if extent == 0 || !(0.0..=1.0).contains(&value) {
        return Err("invalid phone pointer coordinate".into());
    }
    Ok((value * f64::from(extent - 1)).round() as u16)
}

fn pointer_events(input: PhoneInput, (width, height): (u16, u16)) -> RemoteResult<Vec<InputEvent>> {
    use PhoneInput::*;
    let (x, y) = match input {
        Tap { x, y }
        | Double { x, y }
        | Right { x, y }
        | Middle { x, y }
        | Down { x, y }
        | Up { x, y }
        | Move { x, y }
        | Scroll { x, y, .. } => (x, y),
        _ => return Err("expected a pointer gesture".into()),
    };
    let mut events = vec![InputEvent::Pointer {
        x: pixel(x, width)?,
        y: pixel(y, height)?,
    }];
    let click = |button| [true, false].map(|pressed| InputEvent::Button { button, pressed });
    match input {
        Tap { .. } => events.extend(click(1)),
        // Keep both clicks in one input batch, independent of relay latency.
        Double { .. } => {
            events.extend(click(1));
            events.extend(click(1));
        }
        Middle { .. } => events.extend(click(2)),
        Right { .. } => events.extend(click(3)),
        Down { .. } => events.push(InputEvent::Button {
            button: 1,
            pressed: true,
        }),
        // Release only a press made by this injector, even after a remap.
        Up { .. } => events.push(InputEvent::ReleaseAll),
        Scroll { dx, dy, .. } => {
            // Both desktop injectors use logical wheel buttons 4–7.
            // A phone gesture locks to one axis and at most five detents.
            let (button, ticks) = match (dx, dy) {
                (0, -5..=-1) => (4, -dy),
                (0, 1..=5) => (5, dy),
                (-5..=-1, 0) => (6, -dx),
                (1..=5, 0) => (7, dx),
                _ => return Err("invalid phone scroll distance".into()),
            };
            for _ in 0..ticks {
                events.extend(click(button));
            }
        }
        Move { .. } => {}
        _ => unreachable!(),
    }
    Ok(events)
}

fn keysym(key: &str) -> Option<u32> {
    use keysyms::*;
    Some(match key {
        "Enter" => KEY_Return,
        "Escape" => KEY_Escape,
        "Backspace" => KEY_BackSpace,
        "Tab" => KEY_Tab,
        "Delete" => KEY_Delete,
        "ArrowUp" => KEY_Up,
        "ArrowDown" => KEY_Down,
        "ArrowLeft" => KEY_Left,
        "ArrowRight" => KEY_Right,
        "Space" => KEY_space,
        "Home" => KEY_Home,
        "End" => KEY_End,
        "PageUp" => KEY_Page_Up,
        "PageDown" => KEY_Page_Down,
        "F1" => KEY_F1,
        "F2" => KEY_F2,
        "F3" => KEY_F3,
        "F4" => KEY_F4,
        "F5" => KEY_F5,
        "F6" => KEY_F6,
        "F7" => KEY_F7,
        "F8" => KEY_F8,
        "F9" => KEY_F9,
        "F10" => KEY_F10,
        "F11" => KEY_F11,
        "F12" => KEY_F12,
        _ => match key.as_bytes() {
            [byte @ b' '..=b'~'] => u32::from(*byte),
            _ => return None,
        },
    })
}

// Only these complete shortcuts are accepted. Control and Alt are never exposed
// as separate held keys and the desktop keeps its own clipboard.
#[derive(Clone, Copy)]
enum Shortcut {
    Control(u32),
    ControlShift(u32),
    Alt(u32),
    Shift(u32),
    ShiftTap,
}

fn shortcut(key: &str) -> Option<Shortcut> {
    let sym = match key {
        "Shift" => return Some(Shortcut::ShiftTap),
        "Shift+ArrowLeft" | "Shift+ArrowRight" | "Shift+ArrowUp" | "Shift+ArrowDown"
        | "Shift+Home" | "Shift+End" | "Shift+Enter" | "Shift+Tab" | "Shift+Space" => {
            return Some(Shortcut::Shift(keysym(&key[6..])?));
        }
        "Ctrl+A" => keysyms::KEY_a,
        "Ctrl+C" => keysyms::KEY_c,
        "Ctrl+V" => keysyms::KEY_v,
        "Ctrl+X" => keysyms::KEY_x,
        "Ctrl+Y" => keysyms::KEY_y,
        "Ctrl+Z" => keysyms::KEY_z,
        "Ctrl+F" => keysyms::KEY_f,
        "Ctrl+Space" => keysyms::KEY_space,
        "Ctrl+S" => keysyms::KEY_s,
        "Ctrl+W" => keysyms::KEY_w,
        "Ctrl+T" => keysyms::KEY_t,
        "Ctrl+D" => keysyms::KEY_d,
        "Ctrl+K" => keysyms::KEY_k,
        "Ctrl+P" => keysyms::KEY_p,
        "Ctrl+Tab" => keysyms::KEY_Tab,
        "Ctrl+ArrowLeft" => keysyms::KEY_Left,
        "Ctrl+ArrowRight" => keysyms::KEY_Right,
        "Ctrl+Backspace" => keysyms::KEY_BackSpace,
        "Ctrl+L" => keysyms::KEY_l,
        "Ctrl+R" => keysyms::KEY_r,
        "Ctrl+E" => keysyms::KEY_e,
        "Ctrl+U" => keysyms::KEY_u,
        "Ctrl+Shift+C" => return Some(Shortcut::ControlShift(keysyms::KEY_c)),
        "Ctrl+Shift+V" => return Some(Shortcut::ControlShift(keysyms::KEY_v)),
        "Ctrl+Shift+Z" => return Some(Shortcut::ControlShift(keysyms::KEY_z)),
        "Ctrl+Shift+Tab" => return Some(Shortcut::ControlShift(keysyms::KEY_Tab)),
        "Alt+Left" | "Alt+ArrowLeft" => return Some(Shortcut::Alt(keysyms::KEY_Left)),
        "Alt+Right" | "Alt+ArrowRight" => return Some(Shortcut::Alt(keysyms::KEY_Right)),
        _ => return None,
    };
    Some(Shortcut::Control(sym))
}

fn chord(modifier: u8, code: u8) -> Vec<InputEvent> {
    let key = |keycode, pressed| InputEvent::Key { keycode, pressed };
    vec![
        key(modifier, true),
        key(code, true),
        key(code, false),
        key(modifier, false),
    ]
}

fn shortcut_events(
    shortcut: Shortcut,
    min: u8,
    width: u8,
    symbols: &[u32],
    modifiers: &[u8],
) -> Option<Vec<InputEvent>> {
    // Core modifier mapping has eight equal rows. Only accept a base-level
    // key assigned to its own modifier row and a non-modifier target.
    let per = modifiers.len() / 8;
    if width == 0 || per == 0 || per * 8 != modifiers.len() {
        return None;
    }
    let assigned_only = |code, row: usize| {
        modifiers[row * per..(row + 1) * per].contains(&code)
            && !modifiers[..row * per].contains(&code)
            && !modifiers[(row + 1) * per..].contains(&code)
    };
    let mut control = None;
    let mut alt = None;
    let mut shift = None;
    let mut target = None;
    for (index, row) in symbols.chunks_exact(usize::from(width)).enumerate() {
        let code = min.checked_add(u8::try_from(index).ok()?)?;
        let shifted = row.get(1).copied().unwrap_or_default();
        let matches_key = match shortcut {
            Shortcut::Control(sym) | Shortcut::Alt(sym) => row[0] == sym,
            Shortcut::ControlShift(sym) => {
                row[0] == sym
                    && if sym == keysyms::KEY_Tab {
                        shifted == 0 || shifted == sym || shifted == keysyms::KEY_ISO_Left_Tab
                    } else {
                        shifted == sym - keysyms::KEY_a + keysyms::KEY_A
                    }
            }
            Shortcut::Shift(sym) => {
                row[0] == sym
                    && (shifted == 0
                        || shifted == sym
                        || (sym == keysyms::KEY_Tab && shifted == keysyms::KEY_ISO_Left_Tab))
            }
            Shortcut::ShiftTap => false,
        };
        if matches_key && !modifiers.contains(&code) {
            target.get_or_insert(code);
        } else if matches!(row[0], keysyms::KEY_Control_L | keysyms::KEY_Control_R)
            && assigned_only(code, 2)
        {
            control.get_or_insert(code);
        } else if matches!(row[0], keysyms::KEY_Alt_L | keysyms::KEY_Alt_R)
            && assigned_only(code, 3)
        {
            alt.get_or_insert(code);
        } else if matches!(row[0], keysyms::KEY_Shift_L | keysyms::KEY_Shift_R)
            && assigned_only(code, 0)
        {
            shift.get_or_insert(code);
        }
    }
    // Even a standalone Shift is a complete press and release in the
    // same input batch. Never leave a modifier held for another client.
    match shortcut {
        Shortcut::ShiftTap => {
            let keycode = shift?;
            return Some(vec![
                InputEvent::Key {
                    keycode,
                    pressed: true,
                },
                InputEvent::Key {
                    keycode,
                    pressed: false,
                },
            ]);
        }
        Shortcut::Shift(_) => return Some(chord(shift?, target?)),
        Shortcut::Control(_) => return Some(chord(control?, target?)),
        Shortcut::Alt(_) => return Some(chord(alt?, target?)),
        Shortcut::ControlShift(_) => {}
    }
    let control = control?;
    let mut events = chord(shift?, target?);
    events.insert(
        0,
        InputEvent::Key {
            keycode: control,
            pressed: true,
        },
    );
    events.push(InputEvent::Key {
        keycode: control,
        pressed: false,
    });
    Some(events)
}

/// Only use the base and Shift levels of the first core group. Never replace
/// a host keymap entry to synthesize unsupported text.
fn key_events(
    sym: u32,
    min: u8,
    width: u8,
    symbols: &[u32],
    caps: bool,
) -> Option<Vec<InputEvent>> {
    if width == 0 {
        return None;
    }
    let find = |symbol, level: usize| {
        let index = symbols
            .chunks_exact(usize::from(width))
            .position(|row| row.get(level) == Some(&symbol))?;
        min.checked_add(u8::try_from(index).ok()?)
    };
    let key = |keycode, pressed| InputEvent::Key { keycode, pressed };
    let base = find(sym, 0);
    let code = base.or_else(|| find(sym, 1))?;
    // Invert Shift only on conventional letter pairs. Do not toggle a
    // desktop lock or change how punctuation and navigation keys behave.
    let row = &symbols[usize::from(code - min) * usize::from(width)..];
    let caps_pair = caps
        && width >= 2
        && (keysyms::KEY_a..=keysyms::KEY_z).contains(&row[0])
        && row[1] == row[0] - keysyms::KEY_a + keysyms::KEY_A;
    if base.is_some() != caps_pair {
        return Some(vec![key(code, true), key(code, false)]);
    }
    let shift = find(keysyms::KEY_Shift_L, 0).or_else(|| find(keysyms::KEY_Shift_R, 0))?;
    Some(chord(shift, code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use InputEvent::{Button, Key, Pointer, ReleaseAll};

    fn captured(image: image::RgbImage) -> CapturedFrame {
        CapturedFrame {
            geometry_epoch: 1,
            source_width: 1920,
            source_height: 1080,
            image,
        }
    }

    #[test]
    fn phone_layout_clips_monitors_to_the_root_and_skips_mirrors() {
        let monitor = |name: &str, x, y| ActiveMonitor {
            name: name.into(),
            origin: (x, y),
            size: (100, 100),
            primary: name == "left",
        };
        let left = monitor("left", -20, -10);
        let mut monitors = vec![monitor("clone", -20, -10), left, monitor("outside", 200, 0)];
        assert!(PhoneLayout::new(160, 100, monitors.clone()).is_none());
        monitors.push(monitor("right", 80, 10));
        let layout = PhoneLayout::new(160, 100, monitors).unwrap();
        assert_eq!(layout.schema_version, 1);
        assert_eq!(layout.monitors.len(), 2);
        let left = &layout.monitors[0];
        assert_eq!(left.name, "left");
        assert_eq!((left.origin, left.size), ((0, 0), (80, 90)));
        let right = &layout.monitors[1];
        assert_eq!((right.origin, right.size), ((80, 10), (80, 90)));
    }

    #[test]
    fn data_saver_reduces_jpeg_size_without_changing_coordinates() {
        let desktop = image::RgbImage::from_fn(320, 180, |x, y| {
            image::Rgb([(x * y) as u8, (x ^ y) as u8, (x * 29 + y * 31) as u8])
        });
        let normal = encode_jpeg(&desktop, PhoneQuality::Standard).unwrap();
        let compact = encode_jpeg(&desktop, PhoneQuality::DataSaver).unwrap();
        assert!(compact.len() * 5 < normal.len() * 4);
        for jpeg in [normal, compact] {
            let decoded = image::load_from_memory(&jpeg).unwrap();
            assert_eq!((decoded.width(), decoded.height()), desktop.dimensions());
        }
    }

    fn changed_overview(
        previous: &mut Option<CapturedFrame>,
        frame: CapturedFrame,
        recycler: &CaptureImageRecycler,
        save_data: bool,
    ) -> RemoteResult<Option<Vec<u8>>> {
        changed_frame(previous, frame, recycler, |image| {
            encode_jpeg(
                image,
                if save_data {
                    PhoneQuality::DataSaver
                } else {
                    PhoneQuality::Standard
                },
            )
        })
    }

    #[test]
    fn video_snapshot_reuses_exclusive_pixels_and_preserves_busy_encoders() {
        let mut slot = None;
        let first = image::RgbImage::from_pixel(80, 60, image::Rgb([1, 2, 3]));
        update_video_snapshot(&mut slot, &first);
        let allocation = slot.as_ref().unwrap().as_raw().as_ptr();
        let next = image::RgbImage::from_pixel(80, 60, image::Rgb([3, 4, 5]));
        update_video_snapshot(&mut slot, &next);
        assert_eq!(slot.as_ref().unwrap().as_raw().as_ptr(), allocation);
        assert_eq!(slot.as_deref(), Some(&next));

        let busy = Arc::clone(slot.as_ref().unwrap());
        update_video_snapshot(&mut slot, &first);
        assert_eq!(*busy, next);
        assert_eq!(slot.as_deref(), Some(&first));
        let larger = image::RgbImage::new(100, 60);
        update_video_snapshot(&mut slot, &larger);
        assert_eq!(slot.as_deref(), Some(&larger));
        assert_eq!(
            slot.as_ref().unwrap().as_raw().capacity(),
            larger.as_raw().len()
        );
        let smaller = image::RgbImage::new(40, 30);
        update_video_snapshot(&mut slot, &smaller);
        assert_eq!(slot.as_deref(), Some(&smaller));
        assert_eq!(*busy, next);
    }

    #[test]
    fn static_phone_readbacks_reuse_both_allocations_and_skip_jpeg() {
        let mut previous = None;
        let mut recycler = CaptureImageRecycler::default();
        let image = image::RgbImage::new(32, 16);
        let baseline = image.as_raw().as_ptr();
        let jpeg = changed_overview(&mut previous, captured(image), &recycler, false)
            .unwrap()
            .unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert_eq!(previous.as_ref().unwrap().image.as_raw().as_ptr(), baseline);
        let mut next = recycler.take(32, 16).unwrap();
        let spare = next.as_ptr();
        for _ in 0..100 {
            let frame = captured(image::RgbImage::from_raw(32, 16, next).unwrap());
            assert!(
                changed_overview(&mut previous, frame, &recycler, true)
                    .unwrap()
                    .is_none()
            );
            next = recycler.take(32, 16).unwrap();
            assert_eq!(next.as_ptr(), spare);
        }
        // Even a one-channel change at the far edge must reach the encoder.
        *next.last_mut().unwrap() = 255;
        let frame = captured(image::RgbImage::from_raw(32, 16, next).unwrap());
        assert!(
            changed_overview(&mut previous, frame, &recycler, false)
                .unwrap()
                .is_some()
        );
        let retired = recycler.take(32, 16).unwrap();
        assert_eq!(retired.as_ptr(), baseline);
        assert_eq!(previous.as_ref().unwrap().image.as_raw().as_ptr(), spare);
    }

    #[test]
    fn phone_baseline_cannot_hide_geometry_changes_or_outlive_a_skipped_allocation() {
        let mut previous = None;
        let recycler = CaptureImageRecycler::default();
        let mut encoded = |frame| {
            changed_overview(&mut previous, frame, &recycler, false)
                .unwrap()
                .is_some()
        };
        assert!(encoded(captured(image::RgbImage::new(8, 4))));
        assert!(encoded(captured(image::RgbImage::new(4, 8))));
        let resized = |image| CapturedFrame {
            geometry_epoch: 2,
            ..captured(image)
        };
        assert!(encoded(resized(image::RgbImage::new(4, 8))));
        assert!(!encoded(resized(image::RgbImage::new(4, 8))));
        let mut bytes = Vec::with_capacity(MAX_BASELINE_BYTES + 1);
        bytes.resize(4 * 8 * 3, 255);
        assert!(encoded(resized(
            image::RgbImage::from_raw(4, 8, bytes).unwrap()
        )));
        assert!(previous.is_none());
        assert!(
            changed_overview(
                &mut previous,
                resized(image::RgbImage::new(4, 8)),
                &recycler,
                false,
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn phone_requests_reject_extra_fields_and_untyped_input() {
        for json in [
            r#"{"type":"release","x":0}"#,
            r#"{"type":"tap","x":0.1,"y":0.7,"button":9}"#,
            r#"{"type":"move","x":0}"#,
            r#"{"type":"key","keycode":5}"#,
            r#"{"type":"scroll","x":0,"y":1,"dy":1.5}"#,
            r#"{"type":"unknown"}"#,
        ] {
            assert!(serde_json::from_str::<PhoneInput>(json).is_err(), "{json}");
        }
        assert!(matches!(
            serde_json::from_str::<PhoneInput>(r#"{"type":"release"}"#).unwrap(),
            PhoneInput::Release {}
        ));
    }

    #[test]
    fn coordinates_use_unscaled_source_pixels_and_preserve_edges() {
        for (extent, point, expected) in [
            (3840, 0., 0),
            (2160, 0.5, 1080),
            (3840, 1., 3839),
            (1, 1., 0),
        ] {
            assert_eq!(pixel(point, extent).unwrap(), expected);
        }
        for point in [-1., 1.01, f64::NAN, f64::INFINITY] {
            assert!(pixel(point, 100).is_err());
        }
        assert!(pixel(0.5, 0).is_err());
        let tap = serde_json::from_str(r#"{"type":"tap","x":0.5,"y":1}"#).unwrap();
        assert_eq!(
            pointer_events(tap, (1920, 1080)).unwrap(),
            [
                Pointer { x: 960, y: 1079 },
                Button {
                    button: 1,
                    pressed: true
                },
                Button {
                    button: 1,
                    pressed: false
                },
            ]
        );
    }

    #[test]
    fn gestures_end_with_release_and_scroll_is_bounded() {
        for (kind, edges) in [
            ("move", vec![]),
            (
                "double",
                [true, false, true, false]
                    .map(|pressed| Button { button: 1, pressed })
                    .to_vec(),
            ),
            (
                "down",
                vec![Button {
                    button: 1,
                    pressed: true,
                }],
            ),
            ("up", vec![ReleaseAll]),
            (
                "right",
                vec![
                    Button {
                        button: 3,
                        pressed: true,
                    },
                    Button {
                        button: 3,
                        pressed: false,
                    },
                ],
            ),
        ] {
            let input =
                serde_json::from_value(serde_json::json!({"type":kind,"x":0,"y":0})).unwrap();
            let events = pointer_events(input, (2, 2)).unwrap();
            assert_eq!(events[0], Pointer { x: 0, y: 0 });
            assert_eq!(&events[1..], edges);
        }
        let scroll = |dx, dy| {
            pointer_events(
                PhoneInput::Scroll {
                    x: 1.,
                    y: 0.,
                    dx,
                    dy,
                },
                (8, 4),
            )
        };
        for (dx, dy, button) in [(0, -5, 4), (0, 2, 5), (-2, 0, 6), (5, 0, 7)] {
            let batch = scroll(dx, dy).unwrap();
            assert_eq!(batch[0], Pointer { x: 7, y: 0 });
            assert_eq!(
                batch.len(),
                1 + usize::from(dx.unsigned_abs() + dy.unsigned_abs()) * 2
            );
            for pair in batch[1..].chunks_exact(2) {
                assert_eq!(
                    pair,
                    [
                        Button {
                            button,
                            pressed: true
                        },
                        Button {
                            button,
                            pressed: false
                        }
                    ]
                );
            }
        }
        for ticks in [i8::MIN, -6, 0, 6, i8::MAX] {
            assert!(scroll(0, ticks).is_err());
            assert!(scroll(ticks, 0).is_err());
        }
        assert!(scroll(1, -1).is_err());
    }

    #[test]
    fn phone_shortcuts_are_one_balanced_chord_or_nothing() {
        use keysyms::*;
        let key = |keycode, pressed| Key { keycode, pressed };
        let mods = [0, 0, 25, 0, 0, 0, 0, 0];
        let map = [
            KEY_a,
            KEY_A,
            KEY_Control_R,
            0,
            KEY_c,
            KEY_C,
            KEY_v,
            KEY_V,
            KEY_z,
            KEY_Z,
            KEY_f,
            KEY_F,
            KEY_space,
            0,
            KEY_s,
            KEY_S,
            KEY_Left,
            0,
            KEY_Right,
            0,
            KEY_BackSpace,
            0,
        ];
        for (name, code) in [
            ("Ctrl+A", 24),
            ("Ctrl+C", 26),
            ("Ctrl+V", 27),
            ("Ctrl+Z", 28),
            ("Ctrl+F", 29),
            ("Ctrl+Space", 30),
            ("Ctrl+S", 31),
            ("Ctrl+ArrowLeft", 32),
            ("Ctrl+ArrowRight", 33),
            ("Ctrl+Backspace", 34),
        ] {
            let sym = shortcut(name).unwrap();
            assert_eq!(
                shortcut_events(sym, 24, 2, &map, &mods).unwrap(),
                [
                    key(25, true),
                    key(code, true),
                    key(code, false),
                    key(25, false)
                ]
            );
        }
        for invalid in [
            "Ctrl",
            "Control_L",
            "Ctrl+Q",
            "Ctrl+c",
            "Ctrl+Shift+X",
            "Ctrl+C ",
            "Ctrl+V\n",
            "Alt",
            "Alt_L",
            "Alt+F4",
            "Alt+Tab",
            "Super",
            "F0",
            "F13",
        ] {
            assert!(
                shortcut(invalid).is_none() && keysym(invalid).is_none(),
                "{invalid}"
            );
        }
        for unavailable in [
            [0; 8],
            [0, 0, 25, 24, 0, 0, 0, 0],
            [0, 0, 25, 25, 0, 0, 0, 0],
        ] {
            assert!(shortcut_events(Shortcut::Control(KEY_a), 24, 2, &map, &unavailable).is_none());
        }
        assert!(shortcut_events(Shortcut::Control(KEY_A), 24, 2, &map, &mods).is_none());
        assert!(shortcut_events(Shortcut::Control(KEY_a), 24, 0, &map, &mods).is_none());
    }

    #[test]
    fn expanded_shortcuts_and_function_keys_resolve_cleanly_and_fail_closed() {
        use keysyms::*;
        let key = |keycode, pressed| Key { keycode, pressed };
        // Row 0 = Shift (24), Row 2 = Control (25), Row 3 = Mod1/Alt (26).
        let mods = [24, 0, 25, 26, 0, 0, 0, 0];
        let map = [
            KEY_Shift_L,
            0,
            KEY_Control_L,
            0,
            KEY_Alt_L,
            0,
            KEY_x,
            KEY_X,
            KEY_y,
            KEY_Y,
            KEY_z,
            KEY_Z,
            KEY_w,
            KEY_W,
            KEY_t,
            KEY_T,
            KEY_d,
            KEY_D,
            KEY_k,
            KEY_K,
            KEY_p,
            KEY_P,
            KEY_Tab,
            KEY_ISO_Left_Tab,
            KEY_Left,
            0,
            KEY_Right,
            0,
        ];
        for (name, code) in [
            ("Ctrl+X", 27),
            ("Ctrl+Y", 28),
            ("Ctrl+W", 30),
            ("Ctrl+T", 31),
            ("Ctrl+D", 32),
            ("Ctrl+K", 33),
            ("Ctrl+P", 34),
            ("Ctrl+Tab", 35),
        ] {
            assert_eq!(
                shortcut_events(shortcut(name).unwrap(), 24, 2, &map, &mods).unwrap(),
                chord(25, code),
                "{name}"
            );
        }
        for (name, code) in [("Ctrl+Shift+Z", 29), ("Ctrl+Shift+Tab", 35)] {
            assert_eq!(
                shortcut_events(shortcut(name).unwrap(), 24, 2, &map, &mods).unwrap(),
                [
                    key(25, true),
                    key(24, true),
                    key(code, true),
                    key(code, false),
                    key(24, false),
                    key(25, false),
                ],
                "{name}"
            );
        }
        for (name, code) in [
            ("Alt+Left", 36),
            ("Alt+ArrowLeft", 36),
            ("Alt+Right", 37),
            ("Alt+ArrowRight", 37),
        ] {
            let sc = shortcut(name).unwrap();
            assert_eq!(
                shortcut_events(sc, 24, 2, &map, &mods).unwrap(),
                chord(26, code),
                "{name}"
            );
            // Missing or ambiguous Mod1 row must fail closed.
            assert!(shortcut_events(sc, 24, 2, &map, &[24, 0, 25, 0, 0, 0, 0, 0]).is_none());
            assert!(shortcut_events(sc, 24, 2, &map, &[24, 0, 25, 26, 26, 0, 0, 0]).is_none());
        }
        // F1..F12 map to standard XKB keysyms and produce single press/release pairs.
        let f_syms = [
            ("F1", KEY_F1),
            ("F2", KEY_F2),
            ("F3", KEY_F3),
            ("F4", KEY_F4),
            ("F5", KEY_F5),
            ("F6", KEY_F6),
            ("F7", KEY_F7),
            ("F8", KEY_F8),
            ("F9", KEY_F9),
            ("F10", KEY_F10),
            ("F11", KEY_F11),
            ("F12", KEY_F12),
        ];
        let mut f_map = Vec::new();
        for &(_, sym) in &f_syms {
            f_map.extend_from_slice(&[sym, 0]);
        }
        for (idx, &(name, sym)) in f_syms.iter().enumerate() {
            assert_eq!(keysym(name), Some(sym));
            let code = 67 + idx as u8;
            assert_eq!(
                key_events(sym, 67, 2, &f_map, false).unwrap(),
                [key(code, true), key(code, false)]
            );
        }
    }

    #[test]
    fn keymap_cache_reuses_entries_until_invalidated() {
        let mut cache = KeymapCache::<u32, Vec<u8>>::default();
        let mut kb_fetches = 0;
        let mut mod_fetches = 0;

        let kb = *cache
            .keyboard_or_try_init(|| -> Result<u32, ()> {
                kb_fetches += 1;
                Ok(10)
            })
            .unwrap();
        assert_eq!((kb, kb_fetches), (10, 1));
        let kb2 = *cache
            .keyboard_or_try_init(|| -> Result<u32, ()> {
                kb_fetches += 1;
                Ok(20)
            })
            .unwrap();
        assert_eq!((kb2, kb_fetches), (10, 1));

        let m = cache
            .modifiers_or_try_init(|| -> Result<Vec<u8>, ()> {
                mod_fetches += 1;
                Ok(vec![1, 2])
            })
            .unwrap()
            .clone();
        assert_eq!((m, mod_fetches), (vec![1, 2], 1));
        let m2 = cache
            .modifiers_or_try_init(|| -> Result<Vec<u8>, ()> {
                mod_fetches += 1;
                Ok(vec![3, 4])
            })
            .unwrap()
            .clone();
        assert_eq!((m2, mod_fetches), (vec![1, 2], 1));

        // MappingNotify invalidates both cached tables.
        cache.invalidate();
        let kb3 = *cache
            .keyboard_or_try_init(|| -> Result<u32, ()> {
                kb_fetches += 1;
                Ok(30)
            })
            .unwrap();
        let m3 = cache
            .modifiers_or_try_init(|| -> Result<Vec<u8>, ()> {
                mod_fetches += 1;
                Ok(vec![5, 6])
            })
            .unwrap()
            .clone();
        assert_eq!((kb3, kb_fetches), (30, 2));
        assert_eq!((m3, mod_fetches), (vec![5, 6], 2));
    }

    #[test]
    fn shift_and_navigation_require_an_unambiguous_modifier_and_release_it() {
        use keysyms::*;
        let map = [
            KEY_Shift_R,
            0,
            KEY_Left,
            0,
            KEY_Tab,
            KEY_ISO_Left_Tab,
            KEY_End,
            KEY_Delete,
        ];
        let mods = [24, 0, 0, 0, 0, 0, 0, 0];
        let events =
            |name, modifiers: &[u8]| shortcut_events(shortcut(name)?, 24, 2, &map, modifiers);
        assert_eq!(
            events("Shift", &mods).unwrap(),
            [
                Key {
                    keycode: 24,
                    pressed: true
                },
                Key {
                    keycode: 24,
                    pressed: false
                },
            ]
        );
        assert_eq!(events("Shift+ArrowLeft", &mods).unwrap(), chord(24, 25));
        assert_eq!(events("Shift+Tab", &mods).unwrap(), chord(24, 26));
        assert!(events("Shift+End", &mods).is_none());
        assert!(events("Shift+Tab", &[24, 0, 24, 0, 0, 0, 0, 0]).is_none());
        assert!(events("Shift", &[0; 8]).is_none());
        for invalid in ["Shift_L", "Shift+Delete", "Shift+Shift", "Shift+Ctrl+C"] {
            assert!(events(invalid, &mods).is_none());
        }
    }

    #[test]
    fn terminal_copy_paste_require_both_modifiers_and_unwind_in_reverse() {
        use keysyms::*;
        let map = [KEY_Shift_L, 0, KEY_Control_L, 0, KEY_c, KEY_C, KEY_v, KEY_V];
        let key = |keycode, pressed| Key { keycode, pressed };
        let mods = [24, 0, 25, 0, 0, 0, 0, 0];
        for (name, code) in [("Ctrl+Shift+C", 26), ("Ctrl+Shift+V", 27)] {
            let shortcut = shortcut(name).unwrap();
            let events = |modifiers: &[u8]| shortcut_events(shortcut, 24, 2, &map, modifiers);
            assert_eq!(
                events(&mods).unwrap(),
                [
                    key(25, true),
                    key(24, true),
                    key(code, true),
                    key(code, false),
                    key(24, false),
                    key(25, false)
                ]
            );
            assert!(events(&[0, 0, 25, 0, 0, 0, 0, 0]).is_none());
            assert!(events(&[24, 0, 25, 24, 0, 0, 0, 0]).is_none());
            let mut custom = map;
            custom[usize::from(code - 24) * 2 + 1] = KEY_X;
            assert!(shortcut_events(shortcut, 24, 2, &custom, &mods).is_none());
        }
    }

    #[test]
    fn text_is_bounded_and_fully_mapped_before_injection() {
        use keysyms::{KEY_A, KEY_Shift_L, KEY_a, KEY_space};
        let symbols = [KEY_a, KEY_A, KEY_Shift_L, 0, KEY_space, 0];
        let text = |s: &str| text_events(s, 8, 2, &symbols, false);
        assert_eq!(text("a A").unwrap().len(), 8);
        assert_eq!(text(&"A".repeat(128)).unwrap().len(), 512);
        for invalid in ["", "aa\r", "a\t", "a\n", "a中", "a!", &"a".repeat(129)] {
            assert!(text(invalid).is_none());
        }
    }

    #[test]
    fn keys_are_named_or_printable_and_shift_is_balanced() {
        use keysyms::*;
        for key in ["Control_L", "Meta", "Escape ", "abc", "\n", "中", ""] {
            assert!(keysym(key).is_none(), "{key}");
        }
        for byte in b' '..=b'~' {
            assert_eq!(keysym(&char::from(byte).to_string()), Some(u32::from(byte)));
        }
        let map = [KEY_a, KEY_A, KEY_Shift_L, 0, KEY_Return, 0];
        let events = |name| key_events(keysym(name).unwrap(), 24, 2, &map, false);
        let key = |keycode, pressed| Key { keycode, pressed };
        assert_eq!(events("Enter").unwrap(), [key(26, true), key(26, false)]);
        assert_eq!(
            events("A").unwrap(),
            [key(25, true), key(24, true), key(24, false), key(25, false)]
        );
        assert!(events("z").is_none());
        assert!(key_events(KEY_A, 24, 2, &map[..2], false).is_none());
        assert!(key_events(KEY_A, 24, 0, &map, false).is_none());
    }

    #[test]
    fn caps_lock_only_inverts_shift_for_matching_letter_pairs() {
        use keysyms::*;
        let map = [
            KEY_a,
            KEY_A,
            KEY_Shift_L,
            0,
            KEY_1,
            KEY_exclam,
            KEY_Return,
            0,
        ];
        let events = |sym, caps| key_events(sym, 24, 2, &map, caps).unwrap();
        assert_eq!(events(KEY_A, true), events(KEY_a, false));
        assert_eq!(events(KEY_a, true), events(KEY_A, false));
        for sym in [KEY_1, KEY_exclam, KEY_Return] {
            assert_eq!(events(sym, true), events(sym, false));
        }
        assert!(key_events(KEY_a, 24, 2, &[KEY_a, KEY_A], true).is_none());
    }

    #[test]
    fn middle_click_emits_balanced_button_two_press_and_release() {
        let input: PhoneInput =
            serde_json::from_str(r#"{"type":"middle","x":0.5,"y":0.25}"#).unwrap();
        assert_eq!(
            pointer_events(input, (1000, 400)).unwrap(),
            [
                Pointer { x: 500, y: 100 },
                Button {
                    button: 2,
                    pressed: true
                },
                Button {
                    button: 2,
                    pressed: false
                },
            ]
        );
        assert!(
            serde_json::from_str::<PhoneInput>(r#"{"type":"middle","x":0.5,"y":0.5,"button":2}"#)
                .is_err()
        );
    }

    #[test]
    fn batch_input_validates_bounds_rejects_nested_or_text_and_unwinds_drag() {
        let empty: PhoneInput = serde_json::from_str(r#"{"type":"batch","events":[]}"#).unwrap();
        assert!(!empty.validate_batch());

        let nested: PhoneInput = serde_json::from_str(
            r#"{"type":"batch","events":[{"type":"batch","events":[{"type":"release"}]}]}"#,
        )
        .unwrap();
        assert!(!nested.validate_batch());

        let with_text: PhoneInput =
            serde_json::from_str(r#"{"type":"batch","events":[{"type":"text","text":"hi"}]}"#)
                .unwrap();
        assert!(!with_text.validate_batch());

        let too_many = PhoneInput::Batch {
            events: (0..=MAX_PHONE_BATCH_EVENTS)
                .map(|_| PhoneInput::Release {})
                .collect(),
        };
        assert!(!too_many.validate_batch());
        assert!(
            expand_batch_events(
                (0..=MAX_PHONE_BATCH_EVENTS)
                    .map(|_| PhoneInput::Release {})
                    .collect(),
                (100, 100),
                false,
                |_| Ok(vec![]),
            )
            .is_err()
        );

        // Atomic validation: an invalid item at the end rejects the entire batch.
        assert!(
            expand_batch_events(
                vec![
                    PhoneInput::Move { x: 0.1, y: 0.1 },
                    PhoneInput::Tap { x: 2.0, y: 0.1 },
                ],
                (100, 100),
                false,
                |_| Ok(vec![]),
            )
            .is_err()
        );

        // Valid mixed batch: Down -> Move -> Key unwinds drag before Key, then Middle.
        let batch = vec![
            PhoneInput::Down { x: 0.0, y: 0.0 },
            PhoneInput::Move { x: 0.5, y: 0.5 },
            PhoneInput::Key {
                key: "Enter".into(),
            },
            PhoneInput::Middle { x: 1.0, y: 1.0 },
        ];
        let expanded = expand_batch_events(batch, (101, 101), false, |key| {
            assert_eq!(key, "Enter");
            Ok(vec![
                Key {
                    keycode: 36,
                    pressed: true,
                },
                Key {
                    keycode: 36,
                    pressed: false,
                },
            ])
        })
        .unwrap();
        assert_eq!(
            expanded,
            [
                Pointer { x: 0, y: 0 },
                Button {
                    button: 1,
                    pressed: true
                },
                Pointer { x: 50, y: 50 },
                ReleaseAll,
                Key {
                    keycode: 36,
                    pressed: true
                },
                Key {
                    keycode: 36,
                    pressed: false
                },
                Pointer { x: 100, y: 100 },
                Button {
                    button: 2,
                    pressed: true
                },
                Button {
                    button: 2,
                    pressed: false
                },
            ]
        );

        // Cross-request active drag (`initially_dragging = true`): [Move, Key]
        // and [Move, Middle] must emit ReleaseAll before Key/Middle so button 1
        // is never left stuck held across requests.
        let cross_key = expand_batch_events(
            vec![
                PhoneInput::Move { x: 0.5, y: 0.5 },
                PhoneInput::Key {
                    key: "Enter".into(),
                },
            ],
            (101, 101),
            true,
            |_| {
                Ok(vec![
                    Key {
                        keycode: 36,
                        pressed: true,
                    },
                    Key {
                        keycode: 36,
                        pressed: false,
                    },
                ])
            },
        )
        .unwrap();
        assert_eq!(
            cross_key,
            [
                Pointer { x: 50, y: 50 },
                ReleaseAll,
                Key {
                    keycode: 36,
                    pressed: true
                },
                Key {
                    keycode: 36,
                    pressed: false
                },
            ]
        );

        let cross_middle = expand_batch_events(
            vec![
                PhoneInput::Move { x: 0.5, y: 0.5 },
                PhoneInput::Middle { x: 1.0, y: 1.0 },
            ],
            (101, 101),
            true,
            |_| Ok(vec![]),
        )
        .unwrap();
        assert_eq!(
            cross_middle,
            [
                Pointer { x: 50, y: 50 },
                ReleaseAll,
                Pointer { x: 100, y: 100 },
                Button {
                    button: 2,
                    pressed: true
                },
                Button {
                    button: 2,
                    pressed: false
                },
            ]
        );

        // Repeated Down inside a batch releases the previous drag before pressing again.
        let double_down = expand_batch_events(
            vec![
                PhoneInput::Down { x: 0.0, y: 0.0 },
                PhoneInput::Move { x: 0.5, y: 0.5 },
                PhoneInput::Down { x: 1.0, y: 1.0 },
            ],
            (101, 101),
            false,
            |_| Ok(vec![]),
        )
        .unwrap();
        assert_eq!(
            double_down,
            [
                Pointer { x: 0, y: 0 },
                Button {
                    button: 1,
                    pressed: true
                },
                Pointer { x: 50, y: 50 },
                ReleaseAll,
                Pointer { x: 100, y: 100 },
                Button {
                    button: 1,
                    pressed: true
                },
            ]
        );
    }

    #[test]
    fn phone_layout_monitor_crop_resolves_valid_indices_and_rejects_oob() {
        let layout = PhoneLayout::new(
            3840,
            1080,
            vec![
                ActiveMonitor {
                    name: "DP-1".into(),
                    origin: (0, 0),
                    size: (1920, 1080),
                    primary: true,
                },
                ActiveMonitor {
                    name: "HDMI-1".into(),
                    origin: (1920, 0),
                    size: (1920, 1080),
                    primary: false,
                },
            ],
        )
        .unwrap();
        assert_eq!(
            layout.monitor_crop(0),
            Some(VideoCrop {
                layout_width: 3840,
                layout_height: 1080,
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            })
        );
        assert_eq!(
            layout.monitor_crop(1),
            Some(VideoCrop {
                layout_width: 3840,
                layout_height: 1080,
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            })
        );
        assert_eq!(layout.monitor_crop(2), None);
    }

    #[test]
    fn off_thread_jpeg_helper_downscales_overview_and_preserves_detail() {
        let high = image::RgbImage::from_fn(1920, 1080, |x, y| {
            image::Rgb([(x & 0xff) as u8, (y & 0xff) as u8, ((x + y) & 0xff) as u8])
        });
        let detail = encode_phone_jpeg(&high, PhoneQuality::Detail).unwrap();
        let overview = encode_phone_jpeg(&high, PhoneQuality::Standard).unwrap();
        let saver = encode_phone_jpeg(&high, PhoneQuality::DataSaver).unwrap();
        let d = image::load_from_memory(&detail).unwrap();
        assert_eq!((d.width(), d.height()), (1920, 1080));
        let o = image::load_from_memory(&overview).unwrap();
        assert_eq!((o.width(), o.height()), (1280, 720));
        let s = image::load_from_memory(&saver).unwrap();
        assert_eq!((s.width(), s.height()), (1280, 720));
        assert!(saver.len() < overview.len());
    }

    #[test]
    fn source_geometry_transition_tracks_resizes_and_topology_epochs_without_aborting() {
        let mut source = None;
        let mut epoch = None;
        let mut generation = 0;
        // Initial capture establishes geometry without counting as a change.
        assert!(!transition_source_geometry(
            &mut source,
            &mut epoch,
            &mut generation,
            (1920, 1080),
            1,
        ));
        assert_eq!(
            (source, epoch, generation),
            (Some((1920, 1080)), Some(1), 0)
        );
        // Repeated same geometry is a no-op.
        assert!(!transition_source_geometry(
            &mut source,
            &mut epoch,
            &mut generation,
            (1920, 1080),
            1,
        ));
        assert_eq!(generation, 0);
        // Resolution change bumps generation and updates stored size cleanly.
        assert!(transition_source_geometry(
            &mut source,
            &mut epoch,
            &mut generation,
            (2560, 1440),
            1,
        ));
        assert_eq!((source, generation), (Some((2560, 1440)), 1));
        // Same total size with a new RandR geometry epoch still triggers refresh.
        assert!(transition_source_geometry(
            &mut source,
            &mut epoch,
            &mut generation,
            (2560, 1440),
            2,
        ));
        assert_eq!((epoch, generation), (Some(2), 2));
    }
}
