//! Cursor images belong to the approved desktop share. Only elements in the
//! output's cursor prefix can enter the transparent, size-limited readback.
//! Never sample the desktop texture or infer provenance from an element kind.
use super::{JwmRemoteDesktopV1, JwmWaylandState, LAYOUT_CHANGED, Screen, stop};
use crate::remote_desktop_protocol::CURSOR_SIDE;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Color32F, ExportMem, Offscreen,
            damage::OutputDamageTracker,
            element::{
                Element, Id, RenderElement,
                utils::{Relocate, RelocateRenderElement},
            },
            gles::{GlesRenderbuffer, GlesRenderer},
            utils::CommitCounter,
        },
    },
    output::Output,
    utils::{Buffer, Physical, Rectangle, SealedFile, Size, Transform},
};
use std::{os::fd::AsFd, sync::atomic::Ordering};

const MAX_SIDE: i32 = CURSOR_SIDE as i32;
const MAX_PARTS: usize = 64;

#[derive(PartialEq)]
struct Part {
    id: Id,
    commit: CommitCounter,
    relative: Rectangle<i32, Physical>,
    src: Rectangle<f64, Buffer>,
    transform: Transform,
    alpha: f32,
}

struct Sprite {
    parts: Vec<Part>,
    size: (u32, u32),
    hotspot: (u32, u32),
    pixels: SealedFile,
}

/// Keep a single latest value even if the helper stops reading. At most one
/// reply, with at most one sealed image, can be outstanding at a time.
#[derive(Default)]
pub(super) struct Channel {
    waiting: bool,
    changed: bool,
    new_shape: bool,
    sprite: Option<Sprite>,
    position: Option<(i32, i32)>,
}

impl Channel {
    fn hide(&mut self) {
        self.changed |= self.position.take().is_some();
        self.sprite = None;
        self.new_shape = false;
    }

    fn emit(&mut self, owner: &JwmRemoteDesktopV1) -> bool {
        if !self.waiting || !self.changed {
            return false;
        }
        if let (Some(sprite), Some((x, y))) = (&self.sprite, self.position) {
            if self.new_shape {
                owner.cursor_shape(
                    sprite.pixels.as_fd(),
                    sprite.size.0,
                    sprite.size.1,
                    sprite.hotspot.0,
                    sprite.hotspot.1,
                );
            }
            owner.cursor_position(1, x, y);
        } else {
            owner.cursor_position(0, 0, 0);
        }
        self.waiting = false;
        self.changed = false;
        self.new_shape = false;
        true
    }
}

pub(super) fn negotiate(state: &mut JwmWaylandState, owner: &JwmRemoteDesktopV1) {
    let available = state.remote_desktop.cursor_available;
    let grant = state
        .remote_desktop
        .share
        .as_mut()
        .filter(|share| &share.owner == owner && share.deadline.is_none());
    let enabled = if let Some(share) = grant {
        if available && share.cursor.is_none() {
            share.cursor = Some(Box::new(Channel {
                changed: true,
                ..Default::default()
            }));
            state.needs_redraw = true;
        }
        share.cursor.is_some()
    } else {
        false
    };
    owner.cursor_mode(u32::from(enabled));
    state.request_client_flush();
}

pub(super) fn request(state: &mut JwmWaylandState, owner: &JwmRemoteDesktopV1) {
    if let Some(share) = state.remote_desktop.share.as_mut()
        && &share.owner == owner
        && share.deadline.is_none()
        && let Some(channel) = &mut share.cursor
    {
        channel.waiting = true;
        flush(state);
    }
}

pub(crate) fn flush(state: &mut JwmWaylandState) {
    if let Some(share) = state.remote_desktop.share.as_mut()
        && share.frame_ready.load(Ordering::Acquire)
        && let Some(channel) = &mut share.cursor
        && channel.emit(&share.owner)
    {
        state.request_client_flush();
    }
}

/// A scene-linear compositor can bake the cursor into the output texture
/// before capture. Keep the ordinary composited stream on those routes.
pub(crate) fn available(state: &mut JwmWaylandState, available: bool) {
    state.remote_desktop.cursor_available = available;
    if !available && enabled(state) {
        stop(state, LAYOUT_CHANGED);
    }
}

pub(crate) fn enabled(state: &JwmWaylandState) -> bool {
    state
        .remote_desktop
        .share
        .as_ref()
        .is_some_and(|s| s.cursor.is_some())
}

pub(crate) fn begin(state: &mut JwmWaylandState, output: Option<&Output>) {
    if let Some(share) = state.remote_desktop.share.as_mut()
        && let Some(channel) = &mut share.cursor
        && !share.screens.iter().any(|s| Some(&s.output) == output)
    {
        channel.hide();
    }
}

pub(crate) fn observe<E: RenderElement<GlesRenderer>>(
    state: &mut JwmWaylandState,
    output: &Output,
    renderer: &mut GlesRenderer,
    local: (i32, i32),
    elements: &[E],
) {
    if let Some(share) = state.remote_desktop.share.as_mut()
        && let Some(channel) = &mut share.cursor
        && let Some(screen) = share.screens.iter().find(|s| &s.output == output)
        && channel.update(screen, renderer, local, elements).is_none()
    {
        channel.hide();
    }
}

fn within(value: i32, physical: i32, logical: i32) -> Option<i32> {
    if !(0..physical).contains(&value) || logical <= 0 {
        return None;
    }
    Some((i64::from(value) * i64::from(logical) / i64::from(physical)) as i32)
}

impl Channel {
    fn update<E: RenderElement<GlesRenderer>>(
        &mut self,
        screen: &Screen,
        renderer: &mut GlesRenderer,
        local: (i32, i32),
        elements: &[E],
    ) -> Option<()> {
        let extent = screen.seat_size();
        let target = screen.rect.size;
        let x = screen
            .rect
            .loc
            .x
            .checked_add(within(local.0, extent.w, target.w)?)?;
        let y = screen
            .rect
            .loc
            .y
            .checked_add(within(local.1, extent.h, target.h)?)?;
        let (parts, bounds) = geometry(elements, local)?;
        let scaled = |n: i32, physical: i32, logical: i32| {
            let n =
                (i64::from(n) * i64::from(logical) + i64::from(physical) / 2) / i64::from(physical);
            (n <= i64::from(MAX_SIDE)).then_some(n.max(1) as u32)
        };
        let size = (
            scaled(bounds.size.w, extent.w, target.w)?,
            scaled(bounds.size.h, extent.h, target.h)?,
        );
        if self
            .sprite
            .as_ref()
            .is_none_or(|s| s.size != size || s.parts != parts)
        {
            let hotspot = (
                within(-bounds.loc.x, bounds.size.w, size.0 as i32)? as u32,
                within(-bounds.loc.y, bounds.size.h, size.1 as i32)? as u32,
            );
            let pixels = raster(renderer, elements, &parts, bounds, size)?;
            self.sprite = Some(Sprite {
                parts,
                size,
                hotspot,
                pixels,
            });
            self.new_shape = true;
        }
        self.changed |= self.new_shape || self.position != Some((x, y));
        self.position = Some((x, y));
        Some(())
    }
}

// Include the actual pointer pixel even for negative or offset client
// hotspots. Bound all arithmetic before merging any client-controlled boxes.
fn geometry<E: Element>(
    elements: &[E],
    point: (i32, i32),
) -> Option<(Vec<Part>, Rectangle<i32, Physical>)> {
    if !(1..=MAX_PARTS).contains(&elements.len()) {
        return None;
    }
    let mut bounds = Rectangle::from_size((1, 1).into());
    let mut parts = Vec::with_capacity(elements.len());
    for e in elements {
        let mut r = e.geometry(1.0.into());
        r.loc.x = r.loc.x.checked_sub(point.0)?;
        r.loc.y = r.loc.y.checked_sub(point.1)?;
        if !(-MAX_SIDE..MAX_SIDE).contains(&r.loc.x)
            || !(-MAX_SIDE..MAX_SIDE).contains(&r.loc.y)
            || !(1..=MAX_SIDE).contains(&r.size.w)
            || !(1..=MAX_SIDE).contains(&r.size.h)
        {
            return None;
        }
        bounds = bounds.merge(r);
        if bounds.size.w > MAX_SIDE || bounds.size.h > MAX_SIDE {
            return None;
        }
        parts.push(Part {
            id: e.id().clone(),
            commit: e.current_commit(),
            relative: r,
            src: e.src(),
            transform: e.transform(),
            alpha: e.alpha(),
        });
    }
    Some((parts, bounds))
}

fn raster<E: RenderElement<GlesRenderer>>(
    renderer: &mut GlesRenderer,
    elements: &[E],
    parts: &[Part],
    bounds: Rectangle<i32, Physical>,
    size: (u32, u32),
) -> Option<SealedFile> {
    let all = elements
        .iter()
        .zip(parts)
        .map(|(e, p)| {
            RelocateRenderElement::from_element(e, p.relative.loc - bounds.loc, Relocate::Absolute)
        })
        .collect::<Vec<_>>();
    let raw: Size<i32, Buffer> = (bounds.size.w, bounds.size.h).into();
    let mut buffer: GlesRenderbuffer =
        Offscreen::create_buffer(renderer, Fourcc::Abgr8888, raw).ok()?;
    let mut target = renderer.bind(&mut buffer).ok()?;
    let mut tracker = OutputDamageTracker::new(bounds.size, 1.0, Transform::Normal);
    tracker
        .render_output(
            renderer,
            &mut target,
            0,
            &all,
            Color32F::new(0., 0., 0., 0.),
        )
        .ok()?;
    let mapping = renderer
        .copy_framebuffer(&target, Rectangle::from_size(raw), Fourcc::Abgr8888)
        .ok()?;
    let rgba = renderer.map_texture(&mapping).ok()?;
    // The view has the same row order as the output capture. Reduce to the
    // logical desktop before the peer applies its own letterbox transform.
    let (w, h) = (raw.w as usize, raw.h as usize);
    let (tw, th) = (size.0 as usize, size.1 as usize);
    if rgba.len() != w * h * 4 {
        return None;
    }
    let mut out = Vec::with_capacity(tw * th * 4);
    for y in 0..th {
        for x in 0..tw {
            let i = ((y * h / th) * w + x * w / tw) * 4;
            let [r, g, b, a] = rgba[i..i + 4].try_into().ok()?;
            out.extend_from_slice(&[r.min(a), g.min(a), b.min(a), a]);
        }
    }
    SealedFile::with_data(c"jwm-desktop-cursor", &out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::wayland_udev::{
        compositor::headless_render::HeadlessSmithayGles,
        image_copy_capture::wire_test_client::{Client, Server, test_output},
        remote_desktop,
    };
    use smithay::backend::renderer::element::{Kind, solid::SolidColorRenderElement as Solid};
    use std::{fs::File, os::unix::fs::FileExt};

    fn block(id: &Id, x: i32, y: i32, w: i32, h: i32, commit: usize) -> Solid {
        Solid::new(
            id.clone(),
            Rectangle::new((x, y).into(), (w, h).into()),
            commit,
            Color32F::new(1., 0., 1., 1.),
            Kind::Cursor,
        )
    }

    #[test]
    fn scaled_desktop_motion_round_trips_through_the_cursor_on_its_own_output() {
        let output = test_output("Left");
        let (left, top) = (-64, 7);
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            output.change_current_state(
                None,
                None,
                Some(smithay::output::Scale::Fractional(scale)),
                Some((left, top).into()),
            );
            let screen = Screen::snapshot(&output).unwrap();
            let size = screen.rect.size;
            let pixels = screen.seat_size();
            for x in 0..size.w {
                for y in 0..size.h {
                    let (px, py) = screen.seat_point(left + x, top + y).unwrap();
                    assert!(screen.contains_seat(px, py));
                    assert_eq!(within(px - left, pixels.w, size.w), Some(x));
                    assert_eq!(within(py - top, pixels.h, size.h), Some(y));
                }
            }
            assert!(screen.contains_seat(-1, top + 47));
            assert!(!screen.contains_seat(0, top));
            assert!(!screen.contains_seat(left, top + 48));
            for (x, y) in [
                (left - 1, top),
                (left, top - 1),
                (left + size.w, top),
                (left, top + size.h),
                (i32::MAX, top),
                (left, i32::MIN),
            ] {
                assert!(screen.seat_point(x, y).is_none());
            }
        }
    }

    #[test]
    fn portrait_input_and_cursor_share_the_bottom_row_at_fractional_scale() {
        let output = test_output("Portrait");
        for transform in [
            Transform::_90,
            Transform::_270,
            Transform::Flipped90,
            Transform::Flipped270,
        ] {
            output.change_current_state(
                None,
                Some(transform),
                Some(smithay::output::Scale::Fractional(1.25)),
                Some((128, 8).into()),
            );
            let screen = Screen::snapshot(&output).unwrap();
            assert_eq!(screen.seat_size(), (48, 64).into());
            assert_eq!(screen.rect.size, (38, 51).into());
            let (x, y) = screen.seat_point(128 + 37, 8 + 50).unwrap();
            assert_eq!((x, y), (128 + 47, 8 + 63));
            assert!(screen.contains_seat(x, y));
            assert!(!screen.contains_seat(x + 1, y));
            assert!(!screen.contains_seat(x, y + 1));
            assert_eq!(
                within(y - 8, screen.seat_size().h, screen.rect.size.h),
                Some(50)
            );
        }
    }

    #[test]
    fn bounded_cursor_tree_preserves_offsets_and_rejects_hostile_geometry() {
        let id = Id::new();
        let (_, box_) = geometry(&[block(&id, 12, 8, 8, 5, 0)], (10, 10)).unwrap();
        assert_eq!(box_.loc, (0, -2).into());
        assert_eq!(box_.size, (10, 5).into());
        let parts = [block(&id, 7, 8, 4, 4, 0), block(&id, 20, 18, 1, 1, 0)];
        let (_, both) = geometry(&parts, (10, 10)).unwrap();
        assert_eq!(both, Rectangle::new((-3, -2).into(), (14, 11).into()));
        for (x, w) in [(i32::MIN, 1), (i32::MAX, 1), (1, 257), (255, 12), (-256, 4)] {
            assert!(geometry(&[block(&id, x, 0, w, 1, 0)], (0, 0)).is_none());
        }
        assert!(geometry(&[block(&id, i32::MIN, 0, 1, 1, 0)], (1, 0)).is_none());
        let many = (0..=MAX_PARTS)
            .map(|_| block(&id, 0, 0, 1, 1, 0))
            .collect::<Vec<_>>();
        assert!(geometry(&many, (0, 0)).is_none());
        assert!(geometry::<Solid>(&[], (0, 0)).is_none());
        assert_eq!(within(1919, 1920, 1280), Some(1279));
        assert_eq!(within(1920, 1920, 1280), None);
    }

    fn events(server: &mut Server, c: &mut Client, id: u32) -> Vec<(u16, Vec<u32>)> {
        server.roundtrip();
        c.events()
            .into_iter()
            .filter(|e| e.sender == id)
            .map(|e| (e.opcode, e.args))
            .collect()
    }

    fn fixture(confirmation: bool) -> (Server, Output, Client, u32) {
        use crate::remote_desktop_protocol::{CONFIRM_VIEW, CURSOR_VERSION};
        let mut server = Server::new();
        remote_desktop::init(&server.display.handle());
        let output = test_output("A");
        server.state.outputs.push(output.clone());
        let mut c = server.connect();
        let id = c.bind("jwm_remote_desktop_v1", CURSOR_VERSION);
        c.request(id, 1, &[2, u32::from_ne_bytes(*b"A\0\0\0")]);
        c.request(id, 2, &[if confirmation { CONFIRM_VIEW } else { 0 }]);
        events(&mut server, &mut c, id);
        assert_eq!(server.state.remote_desktop.pending(), confirmation);
        (server, output, c, id)
    }

    #[test]
    fn cursor_negotiation_is_bound_to_the_ready_grant_and_compatible_capture_route() {
        let (mut server, _output, mut c, id) = fixture(true);
        available(&mut server.state, true);
        c.request(id, 13, &[]);
        c.request(id, 14, &[]);
        assert_eq!(events(&mut server, &mut c, id), vec![(6, vec![0])]);
        assert!(!enabled(&server.state));
        server.state.remote_desktop.notice.take();
        remote_desktop::confirm(&mut server.state);
        assert_eq!(events(&mut server, &mut c, id), vec![(3, vec![])]);
        let mut other = server.connect();
        let second = other.bind("jwm_remote_desktop_v1", 6);
        events(&mut server, &mut other, second);
        other.request(second, 13, &[]);
        assert_eq!(events(&mut server, &mut other, second), vec![(6, vec![0])]);
        assert!(!enabled(&server.state));
        c.request(id, 13, &[]);
        assert_eq!(events(&mut server, &mut c, id), vec![(6, vec![1])]);
        other.request(second, 14, &[]);
        events(&mut server, &mut other, second);
        let share = server.state.remote_desktop.share.as_ref().unwrap();
        assert!(!share.cursor.as_ref().unwrap().waiting);
        c.request(id, 14, &[]);
        assert!(events(&mut server, &mut c, id).is_empty());
        available(&mut server.state, false);
        flush(&mut server.state);
        assert_eq!(
            events(&mut server, &mut c, id),
            vec![(5, vec![LAYOUT_CHANGED])]
        );
        assert!(!enabled(&server.state));
        let (mut server, _, mut c, id) = fixture(false);
        available(&mut server.state, false);
        c.request(id, 13, &[]);
        assert_eq!(events(&mut server, &mut c, id), vec![(6, vec![0])]);
        assert!(server.state.remote_desktop.engaged());
    }

    #[test]
    fn only_changed_sprites_are_read_back_and_revocation_clears_outstanding_requests() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let (mut server, output, mut c, id) = fixture(false);
        available(&mut server.state, true);
        c.request(id, 13, &[]);
        c.request(id, 14, &[]);
        assert_eq!(events(&mut server, &mut c, id), vec![(6, vec![1])]);
        let part = Id::new();
        let show = |s: &mut Server, gl: &mut HeadlessSmithayGles, x, commit| {
            begin(&mut s.state, Some(&output));
            observe(
                &mut s.state,
                &output,
                &mut gl.renderer,
                (x, 12),
                &[block(&part, x + 1, 11, 2, 1, commit)],
            );
            flush(&mut s.state);
        };
        show(&mut server, &mut gl, 4, 0);
        assert!(events(&mut server, &mut c, id).is_empty());
        let share = server.state.remote_desktop.share.as_ref().unwrap();
        let sprite = share.cursor.as_ref().unwrap().sprite.as_ref().unwrap();
        // The buffer contains transparent hotspot padding and the magenta
        // pixels in the top row, never the desktop beneath.
        let mut pixels = [0; 24];
        File::from(sprite.pixels.as_fd().try_clone_to_owned().unwrap())
            .read_exact_at(&mut pixels, 0)
            .unwrap();
        assert_eq!(
            &pixels[..12],
            &[0, 0, 0, 0, 255, 0, 255, 255, 255, 0, 255, 255]
        );
        assert_eq!(&pixels[12..], &[0; 12]);
        share.frame_ready.store(true, Ordering::Release);
        flush(&mut server.state);
        assert_eq!(
            events(&mut server, &mut c, id),
            vec![(7, vec![3, 2, 0, 1]), (8, vec![1, 4, 12])]
        );
        show(&mut server, &mut gl, 7, 0);
        show(&mut server, &mut gl, 12, 0);
        assert!(events(&mut server, &mut c, id).is_empty());
        c.request(id, 14, &[]);
        assert_eq!(events(&mut server, &mut c, id), vec![(8, vec![1, 12, 12])]);
        c.request(id, 14, &[]);
        assert!(events(&mut server, &mut c, id).is_empty());
        show(&mut server, &mut gl, 12, 1);
        assert_eq!(
            events(&mut server, &mut c, id),
            vec![(7, vec![3, 2, 0, 1]), (8, vec![1, 12, 12])]
        );
        begin(&mut server.state, Some(&test_output("B")));
        c.request(id, 14, &[]);
        assert_eq!(events(&mut server, &mut c, id), vec![(8, vec![0, 0, 0])]);
        c.request(id, 14, &[]);
        assert!(events(&mut server, &mut c, id).is_empty());
        remote_desktop::revoke(&mut server.state);
        show(&mut server, &mut gl, 25, 1);
        assert_eq!(events(&mut server, &mut c, id), vec![(5, vec![2])]);
    }
}
