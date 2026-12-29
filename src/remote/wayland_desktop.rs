//! Explicit JWM desktop output sharing. Uses the desktop wire contract so
//! existing viewers can select screens, resize and send negotiated input.
//! Window grants, including their proof and revocation rules, stay separate.
mod layout;
mod wire;
pub(super) use wire::file_drop::{DropPipe, DropSender, DropSite, read_available};

use super::{
    RemoteResult,
    messages::FrameLimits,
    triangle_patch::TrianglePatch,
    wayland_capture::{CaptureObservation, PROTOCOL_TIMEOUT},
    wayland_io::{buffer_layout, decode_xrgb},
    x11_capture::{
        ActiveMonitor, CaptureArea, CaptureImageRecycler, CaptureOutcome, CapturedFrame,
        DAMAGE_FORCE_REFRESH, frame_dimensions,
    },
    x11_input::{DesktopInput, InputArea},
};
use image::RgbImage;
pub(super) use layout::project;
use layout::{Plan, Rect};
use std::{
    os::{fd::BorrowedFd, unix::fs::FileExt},
    time::{Duration, Instant},
};
use wire::Wire;

pub(super) fn drag_flags(directions: u8) -> u32 {
    use super::clipboard_policy::ClipboardDirection;
    use crate::remote_desktop_protocol::{FILE_DROP, FILE_SEND};
    u32::from(directions & ClipboardDirection::ToHost.mask() != 0) * FILE_DROP
        | u32::from(directions & ClipboardDirection::FromHost.mask() != 0) * FILE_SEND
}

#[derive(Debug)]
pub(super) struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wayland desktop sharing stopped locally")
    }
}

impl std::error::Error for Stopped {}

/// Whether this session can open a native JWM viewer, independently of
/// permission to share its own desktop.
pub fn viewer_available() -> bool {
    super::wayland_io::local_connection()
        .and_then(Wire::viewer_available)
        .unwrap_or(false)
}

/// Enumerating the local share choices creates no capture or input grant.
pub fn active_monitors(display: Option<&str>) -> RemoteResult<Vec<ActiveMonitor>> {
    Ok(Wire::connect(display)?.monitors().to_vec())
}

pub(super) struct Desktop {
    wire: Wire,
    plans: Vec<Plan>,
    selected: usize,
    epoch: u64,
    /// Partial updates never postpone the next complete refresh.
    last_readback: Option<(u64, Instant)>,
    /// Reuse the pre-resize image of a disjoint desktop. Native-sized
    /// images pass directly to the encoder and never need a private copy.
    combined: Option<RgbImage>,
    limits: FrameLimits,
    host_width: u16,
    bounds: (u16, u16),
    staging: Vec<u8>,
    scaler: TrianglePatch,
    pub(super) recycler: CaptureImageRecycler,
    pub(super) measure: bool,
    pub(super) observation: Option<CaptureObservation>,
}

impl Desktop {
    pub(super) fn connect(
        display: Option<&str>,
        areas: &[CaptureArea],
        max_width: u16,
        flags: u32,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> RemoteResult<Self> {
        let mut wire = Wire::connect(display)?;
        if areas.is_empty() || areas.len() > super::source_session::MAX_GRANTED_SOURCES {
            return Err("invalid Wayland desktop selection".into());
        }
        // Choose one coordinate system before deriving any source, input,
        // cursor or file-drop rectangles. Never change it during a grant.
        wire.prepare_layout(areas);
        let plans = areas
            .iter()
            .map(|area| Plan::new(area.clone(), wire.monitors()))
            .collect::<RemoteResult<Vec<_>>>()?;
        let mut selected = plans
            .iter()
            .flat_map(|p| p.monitors.iter().copied())
            .collect::<Vec<_>>();
        selected.sort_unstable();
        selected.dedup();
        wire.authorize(&selected, flags, cancelled)?;
        Ok(Self {
            wire,
            plans,
            selected: 0,
            epoch: 1,
            last_readback: None,
            combined: None,
            limits: Default::default(),
            host_width: max_width,
            bounds: (max_width, 0),
            staging: Vec::new(),
            scaler: Default::default(),
            recycler: Default::default(),
            measure: false,
            observation: None,
        })
    }

    pub(super) fn monitors(&self) -> &[ActiveMonitor] {
        self.wire.monitors()
    }

    pub(super) fn clipboard_target(
        &self,
        display: Option<&str>,
    ) -> RemoteResult<crate::backend::clipboard_x11::ClipboardTarget> {
        super::wayland_io::clipboard_target(display, self.wire.connection())
    }

    pub(super) fn input(&self) -> RemoteResult<DesktopInput> {
        let (conn, proxy, keymap) = self
            .wire
            .control()
            .ok_or("Wayland desktop input was not authorized")?;
        Ok(DesktopInput::wayland(
            conn,
            proxy,
            keymap,
            self.monitors().to_vec(),
        ))
    }

    pub(super) fn keyboard(&mut self) -> RemoteResult<(&super::x11_keymap::NativeKeymap, bool)> {
        self.wire.keyboard()
    }

    pub(super) fn commit_text(&mut self, text: &str) -> RemoteResult<()> {
        self.wire.commit_text(text)
    }

    pub(super) fn check_live(&mut self) -> RemoteResult<()> {
        self.wire.sync(Instant::now() + PROTOCOL_TIMEOUT)
    }

    pub(super) fn connection(&self) -> &wayland_client::Connection {
        self.wire.connection()
    }

    pub(super) fn monitor_layout(&self) -> Option<(u16, u16, Vec<ActiveMonitor>)> {
        let plan = &self.plans[self.selected];
        if plan.area != CaptureArea::Root {
            return None;
        }
        let origin = self.input_area().origin;
        let mut monitors = self.monitors().to_vec();
        for m in &mut monitors {
            m.origin.0 = m.origin.0.checked_sub(origin.0)?;
            m.origin.1 = m.origin.1.checked_sub(origin.1)?;
        }
        let (width, height) = plan.rect.size();
        Some((width, height, monitors))
    }

    pub(super) fn input_area(&self) -> InputArea {
        self.plans[self.selected].rect.input()
    }

    pub(super) fn file_drops(&self, directions: u8) -> Option<DropSender> {
        if self.plans.len() != 1 || self.plans[0].area != CaptureArea::Root {
            return None;
        }
        DropSender::new(&self.wire, self.input_area(), drag_flags(directions))
    }
    pub(super) fn geometry_epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn switch_area(&mut self, area: CaptureArea) -> RemoteResult<()> {
        let index = self
            .plans
            .iter()
            .position(|p| p.area == area)
            .ok_or("display is outside the approved Wayland catalog")?;
        self.wire.sync(Instant::now() + PROTOCOL_TIMEOUT)?;
        self.combined = None;
        self.selected = index;
        self.epoch += 1;
        Ok(())
    }

    pub(super) fn set_frame_limits(&mut self, limits: FrameLimits) -> bool {
        let limits = self.limits.intersect(limits);
        if limits == self.limits {
            return false;
        }
        self.limits = limits;
        self.epoch += 1;
        true
    }

    pub(super) fn set_encoded_bounds(&mut self, width: u16, height: u16) -> bool {
        let width = match (self.host_width, width) {
            (0, n) | (n, 0) => n,
            (a, b) => a.min(b),
        };
        if self.bounds == (width, height) {
            return false;
        }
        self.bounds = (width, height);
        self.epoch += 1;
        true
    }

    pub(super) fn wait_for_activity_with_wake(
        &mut self,
        timeout: Duration,
        wake: Option<BorrowedFd<'_>>,
    ) -> RemoteResult<bool> {
        self.wire.pump(Instant::now() + timeout, wake)
    }

    pub(super) fn watches_changes(&self) -> bool {
        self.wire.watching()
    }

    fn next_dimensions(&mut self) -> RemoteResult<Option<(u16, u16)>> {
        self.observation = None;
        let plan = &self.plans[self.selected];
        let (width, height) = plan.rect.size();
        let dims = frame_dimensions(width, height, self.bounds.0, self.bounds.1, self.limits);
        self.limits.validate_dimensions(dims.0, dims.1)?;
        if self.wire.watching()
            && can_reuse_capture(self.last_readback, self.epoch, Instant::now())
            && !self.wire.changed(&plan.monitors)?
        {
            return Ok(None);
        }
        Ok(Some(dims))
    }

    pub(super) fn frame(&mut self) -> RemoteResult<CaptureOutcome> {
        let Some(dims) = self.next_dimensions()? else {
            return Ok(CaptureOutcome::NoChange);
        };
        let deadline = Instant::now() + PROTOCOL_TIMEOUT;
        let plan = &self.plans[self.selected];
        let (width, height) = plan.rect.size();
        // A failed readback or final revocation check cannot leave a
        // reusable frame. Single-output capture (including a DMA-BUF
        // fallback) always obtains a fresh image when scheduled.
        let previous = self.last_readback.take();
        let cached = self.combined.take();
        let multi = self.wire.watching() && plan.monitors.len() > 1;
        let updates = (multi && can_reuse_capture(previous, self.epoch, Instant::now()))
            .then(|| self.wire.changed_outputs(&plan.monitors));
        let targets = updates.as_deref().unwrap_or(&plan.monitors);
        self.wire.request_frames(targets, deadline)?;
        let complete = targets.len() == plan.monitors.len();
        let retain = multi && plan.disjoint && dims != (width, height);
        let mut stats = CaptureObservation {
            readback: Duration::ZERO,
            conversion: Duration::ZERO,
            resize: None,
            bytes_read: 0,
            staging_grew: false,
        };
        let mut image = None;
        // The plan (including its gaps) is immutable until switch_area,
        // so a full refresh can repaint into the same allocation too.
        let mut canvas = cached.filter(|_| retain).map(RgbImage::into_raw);
        // With no retained canvas, reassemble every layer from its own
        // SHM buffer. Unchanged buffers still avoid a compositor readback.
        let paint = if canvas.is_some() {
            targets
        } else {
            &plan.monitors
        };
        for &index in paint {
            let monitor = &self.wire.monitors()[index];
            let rect = Rect::monitor(monitor);
            let (file, (w, h)) = self.wire.buffer(index);
            let (_, bytes) = buffer_layout(w.into(), h.into())?;
            stats.staging_grew |= bytes > self.staging.capacity();
            stats.bytes_read += bytes;
            self.staging
                .try_reserve_exact(bytes.saturating_sub(self.staging.len()))?;
            self.staging.resize(bytes, 0);
            let started = self.measure.then(Instant::now);
            file.read_exact_at(&mut self.staging, 0)?;
            if let Some(t) = started {
                stats.readback += t.elapsed();
            }
            let started = self.measure.then(Instant::now);
            let raw = decode_xrgb(&self.staging, w, h, &mut self.recycler)?;
            if let Some(t) = started {
                stats.conversion += t.elapsed();
            }
            if plan.monitors.len() == 1 && rect == plan.rect {
                image = Some(raw);
                break;
            }
            let rgb = resize(
                raw,
                monitor.size,
                &mut self.recycler,
                &mut self.scaler,
                &mut stats,
            )?;
            let pixels = match &mut canvas {
                Some(pixels) => pixels,
                None => {
                    let mut pixels = self.recycler.take(width, height)?;
                    pixels.fill(0);
                    canvas.insert(pixels)
                }
            };
            plan.paint(pixels, monitor, &rgb);
            self.recycler.recycle_image(rgb);
        }
        let rgb = match image {
            Some(image) => image,
            None => RgbImage::from_raw(
                width.into(),
                height.into(),
                canvas.ok_or("empty Wayland capture")?,
            )
            .ok_or("invalid Wayland desktop canvas")?,
        };
        let (image, combined) = if retain {
            let image = scale_image(&rgb, dims, &mut self.recycler, &mut self.scaler, &mut stats)?;
            (image, Some(rgb))
        } else {
            (
                resize(rgb, dims, &mut self.recycler, &mut self.scaler, &mut stats)?,
                None,
            )
        };
        // Detect a lock, output replacement or local stop that raced readback
        // before any pixels from this capture can reach the encoder.
        self.wire.sync(deadline)?;
        self.combined = combined;
        self.last_readback = if complete {
            Some((self.epoch, Instant::now()))
        } else {
            previous
        };
        self.observation = self.measure.then_some(stats);
        Ok(CaptureOutcome::Frame(CapturedFrame {
            geometry_epoch: self.epoch,
            image,
            source_width: width,
            source_height: height,
        }))
    }
}

fn can_reuse_capture(last: Option<(u64, Instant)>, epoch: u64, now: Instant) -> bool {
    last.is_some_and(|(previous, captured)| {
        previous == epoch && now.saturating_duration_since(captured) < DAMAGE_FORCE_REFRESH
    })
}

fn resize(
    source: RgbImage,
    size: (u16, u16),
    recycler: &mut CaptureImageRecycler,
    scaler: &mut TrianglePatch,
    stats: &mut CaptureObservation,
) -> RemoteResult<RgbImage> {
    let (w, h) = (size.0.into(), size.1.into());
    if source.dimensions() == (w, h) {
        return Ok(source);
    }
    let image = scale_image(&source, size, recycler, scaler, stats)?;
    recycler.recycle_image(source);
    Ok(image)
}

fn scale_image(
    source: &RgbImage,
    size: (u16, u16),
    recycler: &mut CaptureImageRecycler,
    scaler: &mut TrianglePatch,
    stats: &mut CaptureObservation,
) -> RemoteResult<RgbImage> {
    let started = Instant::now();
    let mut pixels = recycler.take(size.0, size.1)?;
    scaler.resize_into(source, size, &mut pixels);
    *stats.resize.get_or_insert(Duration::ZERO) += started.elapsed();
    RgbImage::from_raw(size.0.into(), size.1.into(), pixels)
        .ok_or_else(|| "invalid resized Wayland desktop".into())
}

#[cfg(test)]
mod capture_tests {
    use super::*;
    use crate::remote::x11_capture::CaptureMode;

    #[test]
    fn a_new_scope_or_periodic_refresh_never_reuses_the_old_output() {
        let t = Instant::now();
        let last = Some((5, t));
        assert!(!can_reuse_capture(None, 5, t));
        assert!(!can_reuse_capture(last, 6, t));
        assert!(can_reuse_capture(
            last,
            5,
            t + DAMAGE_FORCE_REFRESH - Duration::from_nanos(1)
        ));
        assert!(!can_reuse_capture(last, 5, t + DAMAGE_FORCE_REFRESH));
    }

    #[test]
    fn capture_diagnostics_distinguish_embedded_and_independent_desktops() {
        let base = CaptureMode::DESKTOP_OUTPUT
            | CaptureMode::WAYLAND
            | CaptureMode::SHM
            | CaptureMode::GEOMETRY_EVENTS;
        assert_eq!(
            base.describe(),
            "wayland-desktop/cpu-resize/shm/no-damage/embedded-cursor"
        );
        assert_eq!(
            (base | CaptureMode::DAMAGE | CaptureMode::CURSOR_EVENTS).describe(),
            "wayland-desktop/cpu-resize/shm/damage/cursor-events"
        );
    }
}
