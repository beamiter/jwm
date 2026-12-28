//! A single outstanding cursor request on the authorized capture connection.
//! The local grant can cover more than the current network source. Translate
//! into that source and assign a wire identity only after checking the crop.
use super::{PROTOCOL_TIMEOUT, Wire};
use crate::{
    remote::{
        RemoteResult,
        cursor::CursorShape,
        wayland_desktop::{Desktop, layout::Plan},
        x11_capture::{ActiveMonitor, CursorSample},
    },
    remote_desktop_protocol::{CURSOR_SIDE, CURSOR_VERSION},
};
use std::{fs::File, os::unix::fs::FileExt, time::Instant};
use wayland_client::Proxy;

#[derive(Default)]
pub(super) struct Cursor {
    pub(super) mode: Option<bool>,
    waiting: bool,
    incoming: Option<CursorShape>,
    shape: Option<CursorShape>,
    position: Option<(i32, i32)>,
    received: bool,
    last: Option<CursorSample>,
    next_id: u64,
}

impl Cursor {
    pub(super) fn shape(&mut self, file: File, w: u32, h: u32, x: u32, y: u32) -> RemoteResult<()> {
        let valid = 1..=u32::from(CURSOR_SIDE);
        if !self.waiting
            || self.incoming.is_some()
            || !valid.contains(&w)
            || !valid.contains(&h)
            || x >= w
            || y >= h
        {
            return Err("invalid desktop cursor bounds or ordering".into());
        }
        let len = u64::from(w) * u64::from(h) * 4;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() != len {
            return Err("invalid desktop cursor image".into());
        }
        let mut rgba = vec![0; len as usize];
        file.read_exact_at(&mut rgba, 0)?;
        let mut shape = CursorShape {
            id: 1,
            width: w as u16,
            height: h as u16,
            hotspot_x: x as u16,
            hotspot_y: y as u16,
            rgba,
        };
        shape.validate()?;
        // An image observed only over a different display or outside the
        // shared rectangle must not even advance the exported shape ID.
        shape.id = 0;
        self.incoming = Some(shape);
        Ok(())
    }

    pub(super) fn position(&mut self, visible: u32, x: i32, y: i32) -> bool {
        if !self.waiting {
            return false;
        }
        match visible {
            1 if self.incoming.is_some() || self.shape.is_some() => {
                if let Some(shape) = self.incoming.take() {
                    self.shape = Some(shape);
                }
                self.position = Some((x, y));
            }
            0 if x == 0 && y == 0 && self.incoming.is_none() => {
                self.position = None;
                self.shape = None;
            }
            _ => return false,
        }
        self.received = true;
        self.waiting = false;
        true
    }

    fn sample(
        &mut self,
        plan: &Plan,
        monitors: &[ActiveMonitor],
        epoch: u64,
    ) -> RemoteResult<Option<CursorSample>> {
        if !self.received {
            return Ok(None);
        }
        let (source_width, source_height) = plan.rect.size();
        let local = self.position.and_then(|p| plan.local_cursor(monitors, p));
        let sprite = self.shape.as_mut().filter(|_| local.is_some());
        let shape_id = if let Some(shape) = sprite.as_deref() {
            if shape.id == 0 {
                self.next_id = self
                    .next_id
                    .checked_add(1)
                    .filter(|id| *id != u64::MAX)
                    .ok_or("Wayland cursor shape IDs exhausted")?;
                self.next_id
            } else {
                shape.id
            }
        } else {
            u64::MAX
        };
        let (x, y) = local.unwrap_or_default();
        let mut sample = CursorSample {
            geometry_epoch: epoch,
            source_width,
            source_height,
            shape_id,
            shape: None,
            x,
            y,
            visible: sprite.is_some(),
        };
        if self.last.as_ref() == Some(&sample) {
            return Ok(None);
        }
        self.last = Some(sample.clone());
        sample.shape = Some(if let Some(shape) = sprite {
            shape.id = shape_id;
            shape.clone()
        } else {
            CursorShape::hidden()
        });
        Ok(Some(sample))
    }
}

impl Wire {
    fn negotiate_cursor(&mut self) -> RemoteResult<bool> {
        let owner = self
            .state
            .desktop
            .as_ref()
            .ok_or("missing Wayland desktop grant")?;
        if owner.version() < CURSOR_VERSION {
            return Ok(false);
        }
        owner.separate_cursor();
        self.wait(Instant::now() + PROTOCOL_TIMEOUT, |s| {
            s.cursor.mode.is_some()
        })?;
        Ok(self.state.cursor.mode == Some(true))
    }
}

impl Desktop {
    pub(in crate::remote) fn enable_cursor_plane(&mut self) -> RemoteResult<bool> {
        self.wire.negotiate_cursor()
    }

    pub(in crate::remote) fn cursor_plane_enabled(&self) -> bool {
        self.wire.state.cursor.mode == Some(true)
    }

    pub(in crate::remote) fn poll_cursor_plane(&mut self) -> RemoteResult<Option<CursorSample>> {
        if !self.cursor_plane_enabled() {
            return Ok(None);
        }
        let wire = &mut self.wire;
        wire.state.check()?;
        if !wire.state.cursor.waiting {
            wire.state.desktop.as_ref().unwrap().next_cursor();
            wire.state.cursor.waiting = true;
        }
        // Dispatch buffered messages and flush the new request. Capture
        // waits also service this queue, independently of the video rate.
        wire.pump(Instant::now(), None)?;
        wire.state
            .cursor
            .sample(&self.plans[self.selected], &wire.state.monitors, self.epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::x11_capture::{CaptureArea, CaptureRegion};
    use std::io::Write;

    fn pixels(p: &[u8]) -> File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(p).unwrap();
        f
    }

    fn outputs() -> [ActiveMonitor; 2] {
        [
            ActiveMonitor {
                name: "left".into(),
                origin: (-120, -10),
                size: (100, 80),
                primary: true,
            },
            ActiveMonitor {
                name: "right".into(),
                origin: (5, 10),
                size: (100, 80),
                primary: false,
            },
        ]
    }

    #[test]
    fn bounds_order_and_premultiplied_alpha_are_enforced_before_sampling() {
        let mut cursor = Cursor::default();
        let p = [21, 35, 15, 74];
        assert!(cursor.shape(pixels(&p), 1, 1, 0, 0).is_err());
        assert!(!cursor.position(0, 0, 0));
        cursor.waiting = true;
        assert!(!cursor.position(1, 0, 0));
        assert!(!cursor.position(0, -1, 0));
        assert!(!cursor.position(2, 0, 0));
        for (w, h, x, y) in [
            (0, 1, 0, 0),
            (257, 1, 0, 0),
            (1, 1, 1, 0),
            (1, 1, 0, 1),
            (1, 2, 0, 0),
        ] {
            assert!(cursor.shape(pixels(&p), w, h, x, y).is_err());
        }
        assert!(cursor.shape(pixels(&[5, 0, 0, 4]), 1, 1, 0, 0).is_err());
        cursor.shape(pixels(&p), 1, 1, 0, 0).unwrap();
        assert!(cursor.shape(pixels(&p), 1, 1, 0, 0).is_err());
        assert!(!cursor.position(0, 0, 0));
        assert!(cursor.position(1, -30, 0));
        assert!(!cursor.position(1, -31, 0));
        cursor.waiting = true;
        assert!(cursor.position(0, 0, 0));
        cursor.waiting = true;
        assert!(!cursor.position(1, -30, 0));
    }

    #[test]
    fn selected_monitor_crop_and_gaps_never_export_private_shapes_or_positions() {
        let outputs = outputs();
        let root = Plan::new(CaptureArea::Root, &outputs).unwrap();
        let left = Plan::new(CaptureArea::Monitor("left".into()), &outputs).unwrap();
        let crop = Plan::new(
            CaptureArea::Region(CaptureRegion {
                x: -80,
                y: 20,
                width: 50,
                height: 30,
            }),
            &outputs,
        )
        .unwrap();
        let mut cursor = Cursor::default();
        assert_eq!(cursor.sample(&left, &outputs, 1).unwrap(), None);
        for (i, (x, y)) in [
            (10, 22),
            (-10, 25),
            (i32::MAX, i32::MIN),
            (-30, 25),
            (-40, 50),
        ]
        .into_iter()
        .enumerate()
        {
            cursor.waiting = true;
            cursor
                .shape(pixels(&[0, 0, i as u8, 255]), 1, 1, 0, 0)
                .unwrap();
            assert!(cursor.position(1, x, y));
            let sample = cursor.sample(&crop, &outputs, 1).unwrap();
            if i == 0 {
                let hidden = sample.unwrap();
                assert!(!hidden.visible);
                assert_eq!(
                    (hidden.x, hidden.y, hidden.shape),
                    (0, 0, Some(CursorShape::hidden()))
                );
            } else {
                assert!(sample.is_none());
            }
        }
        assert_eq!(cursor.next_id, 0);
        cursor.waiting = true;
        assert!(cursor.position(1, -80, 20));
        let first = cursor.sample(&crop, &outputs, 1).unwrap().unwrap();
        assert_eq!(
            (first.x, first.y, first.shape_id, first.visible),
            (0, 0, 1, true)
        );
        assert!(cursor.sample(&crop, &outputs, 1).unwrap().is_none());
        let switched = cursor.sample(&left, &outputs, 2).unwrap().unwrap();
        assert_eq!(
            (
                switched.x,
                switched.y,
                switched.shape_id,
                switched.geometry_epoch
            ),
            (40, 30, 1, 2)
        );
        cursor.waiting = true;
        assert!(cursor.position(1, -10, 10));
        let gap = cursor.sample(&root, &outputs, 3).unwrap().unwrap();
        assert_eq!((gap.x, gap.y, gap.visible), (0, 0, false));
        cursor.waiting = true;
        assert!(cursor.position(1, 10, 10));
        assert!(!cursor.sample(&left, &outputs, 4).unwrap().unwrap().visible);
        let right = cursor.sample(&root, &outputs, 5).unwrap().unwrap();
        assert_eq!((right.x, right.y, right.visible), (130, 20, true));
    }
}
