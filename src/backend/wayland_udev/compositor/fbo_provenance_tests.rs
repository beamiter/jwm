//! Actual production FBO rendering and native import/feedback ownership.
//! Offscreen GL is not a DRM pageflip or physical-presentation assertion.
use super::super::{CompositorOutputTextureOwnership, FboPresentationCandidate, WaylandCompositor};
use super::*;
use smithay::backend::renderer::gles::ffi;

fn plain(comp: &mut WaylandCompositor) {
    comp.border_enabled = false;
    comp.shadow_enabled = false;
    comp.blur_enabled = false;
    comp.temporal_blur_enabled = false;
    comp.window_tilt_enabled = false;
    comp.inactive_dim = 1.0;
    comp.inactive_desaturate = 0.0;
    comp.edge_glow_enabled = false;
    comp.motion_trail_enabled = false;
    comp.partial_damage_enabled = false;
}
fn candidate(texture: u32, token: u64) -> FboPresentationCandidate {
    FboPresentationCandidate {
        token,
        window: 7,
        texture,
        texture_size: (16, 12),
        content_uv: [0.0, 0.0, 1.0, 1.0],
        rect: (8, 6, 16, 12),
    }
}
fn draw(
    comp: &mut WaylandCompositor,
    gl: &ffi::Gles2,
    scene: &[(u64, i32, i32, u32, u32)],
) -> bool {
    comp.render_frame(gl, scene, Some(7), false, false, false, None, false)
}

#[test]
fn rendered_metrics_follow_mode_changes_without_overwriting_the_slower_primary() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        comp.apply_per_monitor_refresh_rates(&[(0, 60), (3, 240)]);
        assert_eq!(comp.get_metrics().current_refresh_rate, 240);
        assert_eq!(comp.get_blur_status().per_monitor_hz, [(0, 60), (3, 240)]);
        let texture = create_element_texture(&gl, 16, 12, &[255, 0, 0, 255].repeat(16 * 12));
        insert_opaque_test_window(&mut comp, 7, texture, 16, 12);
        let scene = [(7, 8, 6, 16, 12)];
        assert!(draw(&mut comp, &gl, &scene));
        let first = comp.get_metrics();
        assert_eq!(first.frame_count, 1);
        assert_eq!((first.fps, first.avg_frame_time_ms), (0.0, 0.0));
        for ms in [4, 12, 8] {
            comp.last_frame_time = std::time::Instant::now() - std::time::Duration::from_millis(ms);
            comp.force_full_redraw();
            assert!(draw(&mut comp, &gl, &scene));
        }
        let m = comp.get_metrics();
        assert_eq!(m.frame_count, 4);
        assert!(m.fps > 0.0 && (m.fps * m.avg_frame_time_ms - 1000.0).abs() < 0.1);
        comp.apply_per_monitor_refresh_rates(&[(0, 144)]);
        assert_eq!(comp.get_metrics().current_refresh_rate, 144);
        assert_eq!(comp.get_blur_status().per_monitor_hz, [(0, 144)]);
        comp.apply_per_monitor_refresh_rates(&[]);
        assert_eq!(comp.get_metrics().current_refresh_rate, 60);
        assert!(comp.get_blur_status().per_monitor_hz.is_empty());
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &texture);
    }
}

#[test]
fn fbo_provenance_actual_red_blue_same_allocation_has_distinct_content_receipts() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        let texture = create_element_texture(&gl, 16, 12, &[255, 0, 0, 255].repeat(16 * 12));
        insert_opaque_test_window(&mut comp, 7, texture, 16, 12);
        comp.set_presentation_candidate(Some(candidate(texture, 1)));
        assert!(draw(&mut comp, &gl, &[(7, 8, 6, 16, 12)]));
        let first = comp
            .take_presentation_receipt()
            .expect("actual plain opaque quad must produce receipt");
        assert!(
            comp.take_presentation_receipt().is_none(),
            "receipt is taken only once"
        );
        let red = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(frame_pixel(&red, 64, 48, 16, 12), [255, 0, 0, 255]);
        gl.BindTexture(ffi::TEXTURE_2D, texture);
        gl.TexSubImage2D(
            ffi::TEXTURE_2D,
            0,
            0,
            0,
            16,
            12,
            ffi::RGBA,
            ffi::UNSIGNED_BYTE,
            [0u8, 0, 255, 255].repeat(16 * 12).as_ptr().cast(),
        );
        gl.BindTexture(ffi::TEXTURE_2D, 0);
        comp.set_presentation_candidate(Some(candidate(texture, 2)));
        assert!(draw(&mut comp, &gl, &[(7, 8, 6, 16, 12)]));
        let second = comp.take_presentation_receipt().unwrap();
        let blue = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(frame_pixel(&blue, 64, 48, 16, 12), [0, 0, 255, 255]);
        assert_eq!(first.output_texture, second.output_texture);
        assert_eq!(first.allocation_generation, second.allocation_generation);
        assert!(second.content_serial > first.content_serial);
        assert_eq!(comp.output_content_serial(), Some(second.content_serial));
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &texture);
    }
}

#[test]
fn remote_slice_tracks_both_heads_of_a_spanning_client_and_keeps_receipts() {
    use crate::backend::api::CompositorRect;
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        comp.partial_damage_enabled = true;
        comp.focus_highlight_enabled = false;
        let red = create_element_texture(&gl, 16, 12, &[255, 0, 0, 255].repeat(16 * 12));
        let blue = create_element_texture(&gl, 16, 12, &[0, 0, 255, 255].repeat(16 * 12));
        for (id, texture) in [(7, red), (8, blue)] {
            insert_opaque_test_window(&mut comp, id, texture, 16, 12);
            comp.set_window_fullscreen(id, true);
        }
        let left = CompositorRect::new(0., 0., 32., 48.);
        let right = CompositorRect::new(32., 0., 32., 48.);
        let key = |comp: &WaylandCompositor, output, a, b| {
            comp.remote_slice_key(output, |id| Some(if id == 7 { a } else { b }))
        };
        let mut scene = [(7, 8, 6, 16, 12), (8, 40, 6, 16, 12)];
        for n in 1..=4 {
            comp.set_presentation_candidate(Some(candidate(red, n)));
            assert!(draw(&mut comp, &gl, &scene));
            assert!(comp.take_presentation_receipt().is_some());
        }
        let a = key(&comp, left, 1, 1).unwrap();
        let b = key(&comp, right, 1, 1).unwrap();
        assert_ne!(key(&comp, left, 2, 1), Some(a));
        assert_eq!(key(&comp, right, 2, 1), Some(b));
        assert_eq!(key(&comp, left, 1, 2), Some(a));
        assert_ne!(key(&comp, right, 1, 2), Some(b));
        assert!(comp.remote_slice_key(right, |_| None).is_none());

        // The second window now straddles the seam. Geometry and any
        // untracked full redraw invalidate both previous slices.
        scene[1].1 = 25;
        comp.set_presentation_candidate(Some(candidate(red, 5)));
        assert!(draw(&mut comp, &gl, &scene));
        assert_eq!(key(&comp, left, 1, 1), None);
        for n in 6..=7 {
            comp.set_presentation_candidate(Some(candidate(red, n)));
            assert!(draw(&mut comp, &gl, &scene));
        }
        for rect in [left, right] {
            assert_ne!(
                key(&comp, rect, 1, 1).unwrap(),
                key(&comp, rect, 1, 2).unwrap()
            );
        }
        comp.force_full_damage_next = true;
        comp.set_presentation_candidate(Some(candidate(red, 8)));
        assert!(draw(&mut comp, &gl, &scene));
        assert_eq!(key(&comp, right, 1, 2), None);
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(2, [red, blue].as_ptr());
    }
}

#[test]
fn fbo_provenance_decoration_preserves_only_the_sampled_interior() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        comp.apply_config();
        comp.set_wallpaper("", "fill");
        let texture = create_element_texture(&gl, 40, 32, &[255, 0, 0, 255].repeat(40 * 32));
        insert_opaque_test_window(&mut comp, 7, texture, 40, 32);
        comp.windows.get_mut(&7).unwrap().corner_radius_override = None;
        let candidate = FboPresentationCandidate {
            texture_size: (40, 32),
            rect: (8, 6, 40, 32),
            ..candidate(texture, 1)
        };
        let scene = [(7, 8, 6, 40, 32)];
        assert!(draw(&mut comp, &gl, &scene));
        // Settle the default one-shot focus pulse without sleeping in the test.
        comp.focus_highlight_start = None;
        assert!(!comp.has_active_animations());
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
        comp.set_presentation_candidate(Some(candidate));
        assert!(draw(&mut comp, &gl, &scene));
        let receipt = comp
            .take_presentation_receipt()
            .expect("settled decorated window");
        let (x, y, w, h) = receipt.visible_rect;
        assert!(x > 8 && y > 6 && w > 0 && h > 0);
        let frame = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_ne!(frame_pixel(&frame, 64, 48, 8, 6), [255, 0, 0, 255]);
        assert!((y as usize..y as usize + h as usize).all(|y| {
            (x as usize..x as usize + w as usize)
                .all(|x| frame_pixel(&frame, 64, 48, x, y) == [255, 0, 0, 255])
        }));

        let window = comp.windows.get_mut(&7).unwrap();
        window.fade_opacity = 0.5;
        window.anim_scale = 0.85;
        comp.set_presentation_candidate(Some(FboPresentationCandidate {
            token: 2,
            ..candidate
        }));
        assert!(draw(&mut comp, &gl, &scene));
        assert!(comp.take_presentation_receipt().is_none());
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &texture);
    }
}

#[test]
fn fbo_provenance_accepts_sampled_inactive_quad_until_a_later_draw_obscures_it() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        comp.inactive_opacity = 0.98;
        comp.inactive_desaturate = 0.25;
        let red = create_element_texture(&gl, 16, 12, &[255, 0, 0, 255].repeat(16 * 12));
        let blue = create_element_texture(&gl, 16, 12, &[0, 0, 255, 255].repeat(16 * 12));
        insert_opaque_test_window(&mut comp, 7, red, 16, 12);
        insert_opaque_test_window(&mut comp, 8, blue, 16, 12);
        let source = candidate(red, 1);
        let disjoint = [(7, 8, 6, 16, 12), (8, 28, 6, 16, 12)];
        let overlap = [(7, 8, 6, 16, 12), (8, 8, 6, 16, 12)];

        comp.set_presentation_candidate(Some(source));
        assert!(comp.render_frame(&gl, &disjoint, Some(8), false, false, false, None, false));
        assert_eq!(comp.take_presentation_receipt().unwrap().window, 7);
        let frame = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        let pixel = frame_pixel(&frame, 64, 48, 16, 12);
        assert!(
            pixel[0] > pixel[2],
            "inactive root contributed its red texture"
        );

        comp.inactive_opacity = 1.0 / 1024.0;
        comp.set_presentation_candidate(Some(source));
        assert!(comp.render_frame(&gl, &disjoint, Some(8), false, false, false, None, false));
        assert!(
            comp.take_presentation_receipt().is_none(),
            "an effectively invisible layer cannot certify presentation"
        );
        comp.inactive_opacity = 0.98;
        comp.set_presentation_candidate(Some(source));
        assert!(comp.render_frame(&gl, &overlap, Some(8), false, false, false, None, false));
        let frame = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(frame_pixel(&frame, 64, 48, 16, 12), [0, 0, 255, 255]);
        assert!(comp.take_presentation_receipt().is_none());

        comp.set_presentation_candidate(Some(FboPresentationCandidate {
            window: 8,
            ..candidate(blue, 2)
        }));
        assert!(comp.render_frame(&gl, &overlap, Some(8), false, false, false, None, false));
        assert_eq!(comp.take_presentation_receipt().unwrap().window, 8);

        comp.set_bounding_shape(8, Some(&crate::backend::wayland::shape::Mask::new(vec![])));
        comp.set_presentation_candidate(Some(source));
        assert!(comp.render_frame(&gl, &disjoint, Some(8), false, false, false, None, false));
        assert!(
            comp.take_presentation_receipt().is_none(),
            "a later draw without supported geometry cannot certify the older draw"
        );
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &red);
        gl.DeleteTextures(1, &blue);
    }
}

#[test]
fn fbo_provenance_keeps_only_video_rows_outside_the_display_picker() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        let red = create_element_texture(&gl, 16, 12, &[255, 0, 0, 255].repeat(16 * 12));
        let blue = create_element_texture(&gl, 16, 12, &[0, 0, 255, 255].repeat(16 * 12));
        let menu = crate::backend::wayland_udev::compositor::XDG_POPUP_WINDOW_ID_PREFIX | 41;
        insert_opaque_test_window(&mut comp, 7, red, 16, 12);
        insert_opaque_test_window(&mut comp, menu, blue, 16, 12);
        let partial = [(7, 8, 6, 16, 12), (menu, 8, 0, 16, 12)];
        comp.set_presentation_candidate(Some(candidate(red, 1)));
        assert!(comp.render_frame(&gl, &partial, Some(7), false, false, false, None, false));
        let receipt = comp.take_presentation_receipt().unwrap();
        assert_eq!(receipt.visible_rect, (8, 13, 16, 5));
        let frame = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        let top = frame_pixel(&frame, 64, 48, 16, 9);
        assert!(top[2] > top[0], "menu covers the top of the root");
        assert_eq!(frame_pixel(&frame, 64, 48, 16, 14), [255, 0, 0, 255]);
        let covered = [(7, 8, 6, 16, 12), (menu, 8, 6, 16, 12)];
        comp.set_presentation_candidate(Some(candidate(red, 2)));
        assert!(comp.render_frame(&gl, &covered, Some(7), false, false, false, None, false));
        assert!(comp.take_presentation_receipt().is_none());
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &red);
        gl.DeleteTextures(1, &blue);
    }
}

#[test]
fn fbo_provenance_certifies_only_pixels_outside_a_sharing_notification() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 640, 480, false).unwrap();
        plain(&mut comp);
        let texture = create_element_texture(&gl, 640, 480, &[255, 0, 0, 255].repeat(640 * 480));
        insert_opaque_test_window(&mut comp, 7, texture, 640, 480);
        let scene = [(7, 0, 0, 640, 480)];
        assert!(draw(&mut comp, &gl, &scene));
        comp.focus_highlight_start = None;
        let removed = comp.toast_stack.push(
            crate::backend::api::ToastNotification {
                title: "Desktop sharing".into(),
                body: "Keys + mouse".into(),
                timeout_ms: 60_000,
                ..Default::default()
            },
            std::time::Instant::now() - std::time::Duration::from_secs(1),
        );
        assert!(removed.is_empty());
        // The first layout normally starts the card at zero width. Seed
        // the open spring independently of the notification's fade clock.
        let id = comp.toast_stack.iter().next().unwrap().id;
        comp.toast_stack
            .advance_motion(id, std::time::Instant::now(), 224., 84., false);
        comp.set_presentation_candidate(Some(FboPresentationCandidate {
            rect: (0, 0, 640, 480),
            texture_size: (640, 480),
            ..candidate(texture, 1)
        }));
        assert!(draw(&mut comp, &gl, &scene));
        let [left, top, width, height] = comp.toast_hit_rects()[0].card;
        let (x, y, w, h) = comp.take_presentation_receipt().unwrap().visible_rect;
        assert!(w > 0 && h > 0);
        assert!(y as f32 >= top + height || y as f32 + h as f32 <= top);
        let frame = read_fbo_frame(&gl, comp.output_fbo, 640, 480);
        let pixel = |x, y| frame_pixel(&frame, 640, 480, x, y);
        assert_ne!(
            pixel((left + width / 2.) as usize, (top + height / 2.) as usize),
            [255, 0, 0, 255],
        );
        assert!((y as usize..y as usize + h as usize).all(|y| {
            (x as usize..x as usize + w as usize).all(|x| pixel(x, y) == [255, 0, 0, 255])
        }));
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &texture);
    }
}

#[test]
fn fbo_provenance_certifies_only_interiors_outside_actual_tab_draws() {
    use crate::backend::compositor_common::window_tabs::{Tab, TabGroup};
    use std::time::Instant;

    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        let texture = create_element_texture(&gl, 16, 12, &[255, 0, 0, 255].repeat(16 * 12));
        insert_opaque_test_window(&mut comp, 7, texture, 16, 12);
        let sample = FboPresentationCandidate {
            rect: (8, 18, 16, 12),
            ..candidate(texture, 1)
        };
        let scene = [(7, 8, 18, 16, 12)];

        comp.set_presentation_candidate(Some(sample));
        assert!(draw(&mut comp, &gl, &scene));
        assert!(comp.take_presentation_receipt().is_some());
        let baseline = read_fbo_frame(&gl, comp.output_fbo, 64, 48);

        comp.window_tabs_enabled = true;
        comp.window_groups = vec![TabGroup {
            bar: [0.0, 0.0, 64.0, 14.0],
            tabs: vec![
                Tab {
                    window: 7,
                    title: "Aether".into(),
                    active: true,
                },
                Tab {
                    window: 8,
                    title: "Forge".into(),
                    active: false,
                },
            ],
        }];
        comp.tab_appears
            .advance(Instant::now(), &comp.window_groups, false);
        comp.set_presentation_candidate(Some(sample));
        assert!(draw(&mut comp, &gl, &scene));
        assert!(comp.take_presentation_receipt().is_some());
        let disjoint = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_ne!(disjoint, baseline, "the real tab strip drew pixels");
        assert_eq!(frame_pixel(&disjoint, 64, 48, 16, 22), [255, 0, 0, 255]);

        comp.window_groups[0].bar[1] = 16.0;
        comp.tab_appears
            .advance(Instant::now(), &comp.window_groups, false);
        comp.set_presentation_candidate(Some(FboPresentationCandidate { token: 2, ..sample }));
        assert!(draw(&mut comp, &gl, &scene));
        let covered = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_ne!(frame_pixel(&covered, 64, 48, 16, 22), [255, 0, 0, 255]);
        assert!(comp.take_presentation_receipt().is_none());

        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &texture);
    }
}

#[test]
fn fbo_provenance_hidden_clipped_overlay_and_cached_redraw_never_certify_old_candidate() {
    use crate::backend::api::CompositorRect;

    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        let texture = create_element_texture(&gl, 16, 12, &[255, 0, 0, 255].repeat(16 * 12));
        insert_opaque_test_window(&mut comp, 7, texture, 16, 12);
        comp.set_presentation_candidate(Some(candidate(texture, 1)));
        assert!(draw(&mut comp, &gl, &[(7, 8, 6, 16, 12)]));
        assert!(comp.take_presentation_receipt().is_some());
        let left = CompositorRect::new(0.0, 0.0, 24.0, 48.0);
        let right = CompositorRect::new(24.0, 0.0, 40.0, 48.0);
        assert!(comp.composited_window_overlaps_output(7, left));
        assert!(!comp.composited_window_overlaps_output(7, right));
        comp.force_full_redraw();
        assert!(draw(&mut comp, &gl, &[(7, 9, 6, 16, 12)]));
        assert!(comp.composited_window_overlaps_output(7, left));
        assert!(comp.composited_window_overlaps_output(7, right));
        insert_opaque_test_window(&mut comp, 8, texture, 16, 12);
        comp.set_presentation_candidate(Some(candidate(texture, 10)));
        assert!(draw(
            &mut comp,
            &gl,
            &[(7, 8, 6, 16, 12), (8, 63, 6, 16, 12)]
        ));
        let frame = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(frame_pixel(&frame, 64, 48, 63, 12), [255, 0, 0, 255]);
        assert!(
            comp.take_presentation_receipt().is_none(),
            "a partially visible second window still prevents a receipt"
        );
        comp.windows.remove(&8);
        comp.set_presentation_candidate(Some(candidate(texture, 2)));
        draw(&mut comp, &gl, &[]);
        assert!(!comp.composited_window_overlaps_output(7, left));
        assert!(!comp.composited_window_overlaps_output(7, right));
        assert!(
            comp.take_presentation_receipt().is_none(),
            "hidden candidate has no quad"
        );
        let clipped = FboPresentationCandidate {
            rect: (-1, 6, 16, 12),
            ..candidate(texture, 3)
        };
        comp.set_presentation_candidate(Some(clipped));
        draw(&mut comp, &gl, &[(7, -1, 6, 16, 12)]);
        assert!(
            comp.take_presentation_receipt().is_none(),
            "partial visibility is not admitted"
        );
        comp.peek_active = true;
        comp.peek_opacity = 0.5;
        comp.set_presentation_candidate(Some(candidate(texture, 4)));
        draw(&mut comp, &gl, &[(7, 8, 6, 16, 12)]);
        assert!(
            comp.take_presentation_receipt().is_none(),
            "overlay cannot inherit proof"
        );
        comp.peek_active = false;
        comp.peek_opacity = 0.0;
        comp.companion_node = Some(std::sync::Arc::new(
            crate::backend::compositor_common::companion_scene::RasterNode {
                revision: 1,
                pixels: [0u8, 0, 255, 255].repeat(16 * 12),
                width: 16,
                height: 12,
                rect: [8.0, 6.0, 16.0, 12.0],
                accessible_label: "owned opaque proof negative control".into(),
                token: companion_protocol::Token {
                    companion_id: "test".into(),
                    host_id: "owned-test-host".into(),
                    incarnation: 1,
                    boot_id: "test-boot".into(),
                    epoch: 1,
                    surface_id: "opaque-node".into(),
                },
                target: "owned-test-window".into(),
            },
        ));
        comp.set_presentation_candidate(Some(candidate(texture, 5)));
        assert!(draw(&mut comp, &gl, &[(7, 8, 6, 16, 12)]));
        assert!(
            comp.companion_drawn_this_frame,
            "actual production companion draw must execute"
        );
        let covered = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(
            frame_pixel(&covered, 64, 48, 16, 12),
            [0, 0, 255, 255],
            "opaque companion really covers red window"
        );
        assert!(
            comp.take_presentation_receipt().is_none(),
            "covered source has no proof via calm-frame guard"
        );
        comp.companion_node = None;
        comp.set_presentation_candidate(None);
        comp.force_full_redraw();
        draw(&mut comp, &gl, &[(7, 8, 6, 16, 12)]);
        assert!(
            comp.take_presentation_receipt().is_none(),
            "cached texture alone is not current import evidence"
        );
        comp.needs_render = false;
        assert!(!draw(&mut comp, &gl, &[(7, 8, 6, 16, 12)]));
        assert!(
            comp.take_presentation_receipt().is_none(),
            "skip clears receipt"
        );
        assert!(comp.output_content_serial().is_none());
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &texture);
    }
}

#[cfg(feature = "backend-wayland-udev")]
mod native {
    use super::*;
    use crate::backend::wayland_udev::backend::fbo_presentation::{self, OutputRoute, Prepared};
    use crate::backend::wayland_udev::image_copy_capture::{
        authority_tests::App, wire_test_client::Server,
    };
    use crate::sync_ext::MutexExt;
    use smithay::backend::renderer::buffer_has_alpha;
    use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
    use smithay::wayland::{
        compositor::with_states,
        presentation::{PresentationFeedbackCachedState, PresentationState},
    };
    use std::io::Write;
    use std::os::fd::AsRawFd;

    fn commit(server: &mut Server, app: &mut App, color: [u8; 4], format: u32) -> u32 {
        commit_at_scale(server, app, color, format, 1)
    }

    fn commit_at_scale(
        server: &mut Server,
        app: &mut App,
        color: [u8; 4],
        format: u32,
        scale: u32,
    ) -> u32 {
        let before_epoch = server
            .state
            .surface_commit_epoch(app.window)
            .expect("mapped native commit epoch");
        let presentation = app.client.bind("wp_presentation", 1);
        let shm = app.client.bind("wl_shm", 1);
        let fd = nix::sys::memfd::memfd_create(
            c"fbo-proof-test",
            nix::sys::memfd::MFdFlags::MFD_CLOEXEC,
        )
        .unwrap();
        let (width, height) = (16 * scale, 12 * scale);
        let pixels = (width * height) as usize;
        let bytes = width * height * 4;
        nix::unistd::ftruncate(&fd, bytes.into()).unwrap();
        let mut file = std::fs::File::from(fd);
        file.write_all(&color.repeat(pixels)).unwrap();
        let pool = app.client.new_id();
        app.client
            .request_with_fd_args(shm, 0, &[pool, bytes], file.as_raw_fd());
        let buffer = app.client.new_id();
        app.client
            .request(pool, 0, &[buffer, 0, width, height, width * 4, format]);
        let feedback = app.client.new_id();
        app.client
            .request(presentation, 1, &[app.surface, feedback]);
        app.client.request(app.surface, 8, &[scale]);
        app.client.request(app.surface, 1, &[buffer, 0, 0]);
        app.client.request(app.surface, 2, &[0, 0, 16, 12]);
        app.client.request(app.surface, 6, &[]);
        // Receiving SCM_RIGHTS can end one dispatch before the later buffer,
        // feedback and attach/commit requests. A real sync after the commit is
        // the fence; neither one dispatch nor a fixed sleep proves it applied.
        let sync = app.client.new_id();
        app.client.request(1, 0, &[sync]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            server.roundtrip();
            let events = app.client.events();
            assert!(
                events
                    .iter()
                    .all(|event| !(event.sender == 1 && event.opcode == 0)),
                "native commit protocol error before sync"
            );
            if events
                .iter()
                .any(|event| event.sender == sync && event.opcode == 0)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "native commit wl_display.sync not completed"
            );
            std::thread::yield_now();
        }
        assert!(
            server
                .state
                .surface_commit_epoch(app.window)
                .is_some_and(|epoch| epoch > before_epoch),
            "sync must fence a new actual commit"
        );
        let surface = server.state.toplevels[&app.window].wl_surface();
        with_states(surface, |states| {
            assert_eq!(
                states
                    .cached_state
                    .get::<PresentationFeedbackCachedState>()
                    .current()
                    .callbacks
                    .len(),
                1,
                "new feedback must be committed before prepare"
            );
            let data = states
                .data_map
                .get::<RendererSurfaceStateUserData>()
                .expect("real on_commit buffer data")
                .lock_safe();
            assert_eq!(
                buffer_has_alpha(&**data.buffer().expect("new committed SHM buffer")),
                Some(format == 0),
                "prepare must inspect the new buffer format, not cached initial ARGB"
            );
        });
        feedback
    }
    fn setup() -> (Server, App) {
        let mut server = Server::new();
        server.state.presentation_state = PresentationState::new::<
            crate::backend::wayland::state::JwmWaylandState,
        >(
            &server.display.handle(), libc::CLOCK_MONOTONIC as u32
        );
        let app = App::with_size_color(&mut server, [0, 0, 255, 255], 16, 12);
        (server, app)
    }

    #[test]
    fn fbo_provenance_destroy_discards_unclaimed_feedback_with_retained_surfaces() {
        use smithay::wayland::compositor::get_children;
        let (mut server, mut app) = setup();
        let root = server.state.toplevels[&app.window].wl_surface().clone();
        let committed = commit(&mut server, &mut app, [0, 0, 255, 255], 1);
        let c = &mut app.client;
        let presentation = c.bind("wp_presentation", 1);
        let compositor = c.bind("wl_compositor", 6);
        let subcompositor = c.bind("wl_subcompositor", 1);
        let child = c.new_id();
        c.request(compositor, 0, &[child]);
        let sub = c.new_id();
        c.request(subcompositor, 1, &[sub, child, app.surface]);
        // Leave the synchronized child waiting for a parent commit. Request
        // another callback on the root without committing it.
        let cached = c.new_id();
        c.request(presentation, 1, &[child, cached]);
        c.request(child, 6, &[]);
        let pending = c.new_id();
        c.request(presentation, 1, &[app.surface, pending]);
        server.roundtrip();
        let retained_child = get_children(&root).pop().unwrap();
        let callbacks = [committed, cached, pending];
        assert!(c.events().iter().all(|e| !callbacks.contains(&e.sender)));

        c.request(sub, 0, &[]);
        c.request(child, 0, &[]);
        c.request(app.toplevel, 0, &[]);
        c.request(app.xdg, 0, &[]);
        c.request(app.surface, 0, &[]);
        server.roundtrip();
        let events = c.events();
        assert!(!events.iter().any(|e| e.sender == 1 && e.opcode == 0));
        for id in callbacks {
            assert_eq!(
                events
                    .iter()
                    .filter(|e| e.sender == id)
                    .map(|e| e.opcode)
                    .collect::<Vec<_>>(),
                [2],
                "discard callback {id} exactly once at protocol destruction"
            );
        }
        drop((root, retained_child));
        server.roundtrip();
        assert!(c.events().iter().all(|e| !callbacks.contains(&e.sender)));
    }

    #[test]
    fn scanout_root_damage_never_consumes_other_scene_damage() {
        let (mut server, mut app) = setup();
        server.state.needs_redraw = false;
        commit(&mut server, &mut app, [0, 0, 255, 255], 1);
        assert!(server.state.needs_redraw);
        assert!(server.state.scanout_repaint.is_none());

        // The commit hook records a hint only. The KMS planner also checks
        // for an actual imported DMA-BUF, excluding this test's wl_shm data.
        server.state.scanout_hint = Some(app.window.raw());
        server.state.needs_redraw = false;
        commit(&mut server, &mut app, [0, 255, 0, 255], 1);
        assert_eq!(server.state.scanout_repaint, Some(app.window));
        assert!(!server.state.needs_redraw);
        server.state.needs_redraw = true;
        commit(&mut server, &mut app, [255, 0, 0, 255], 1);
        assert!(server.state.needs_redraw);
        assert_eq!(server.state.scanout_repaint, Some(app.window));

        // A generation change converts even a parked replacement to an
        // ordinary redraw, and cannot rearm a retired primary.
        server.state.needs_redraw = false;
        server.state.invalidate_presentation_generation();
        assert!(server.state.needs_redraw);
        assert!(server.state.scanout_repaint.is_none());
        assert!(server.state.scanout_hint.is_none());
    }

    #[test]
    fn fbo_provenance_deferred_feedback_stays_with_its_imported_commit() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let (mut server, mut app) = setup();
        let first = commit(&mut server, &mut app, [0, 0, 255, 255], 1);
        let scene = [(app.window.raw(), 8, 6, 16, 12)];
        let prepared = fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap();
        let candidate = prepared.candidate();
        let route = OutputRoute {
            generation: 41,
            transform: smithay::utils::Transform::Normal,
            desktop_rect: candidate.rect,
        };
        let mut deferred = prepared.defer(&server.state, Some(route)).unwrap();
        // A cold first pass took longer than the retry budget on another
        // GPU. The first retry is already due, and still has its full budget.
        let pass_end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        deferred.finish_pass(pass_end);
        let deadline = deferred.next_wakeup(false);
        assert!(deferred.next_wakeup(true) <= pass_end);
        assert!(deferred.may_retry(&server.state, pass_end));
        assert!(deferred.may_retry(&server.state, deferred.next_wakeup(true)));
        assert!(!deferred.may_retry(&server.state, deferred.next_wakeup(false)));
        let resumed = deferred
            .resume(&server.state, &mut gl.renderer, &scene)
            .unwrap();
        assert_eq!(resumed.candidate(), candidate);
        server.roundtrip();
        assert!(
            app.client
                .events()
                .iter()
                .all(|event| event.sender != first)
        );

        let mut deferred = resumed.defer(&server.state, None).unwrap();
        deferred.finish_pass(pass_end + std::time::Duration::from_secs(1));
        assert_eq!(
            deferred.next_wakeup(false),
            deadline,
            "never renew the budget"
        );
        assert_eq!(deferred.next_wakeup(true), deferred.next_wakeup(false));
        let second = commit(&mut server, &mut app, [255, 0, 0, 255], 1);
        assert!(
            deferred
                .resume(&server.state, &mut gl.renderer, &scene)
                .is_none()
        );
        server.roundtrip();
        let events = app.client.events();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.sender == first && event.opcode == 2)
                .count(),
            1,
        );
        assert!(events.iter().all(|event| event.sender != second));
        drop(fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap());
        server.roundtrip();
        assert_eq!(
            app.client
                .events()
                .iter()
                .filter(|event| event.sender == second && event.opcode == 2)
                .count(),
            1,
        );
    }

    #[test]
    fn fbo_provenance_slow_routed_redraw_spends_part_of_the_original_retry_budget() {
        use std::time::{Duration, Instant};

        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let (mut server, mut app) = setup();
        commit(&mut server, &mut app, [0, 0, 255, 255], 1);
        let scene = [(app.window.raw(), 8, 6, 16, 12)];
        let prepared = fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap();
        let route = OutputRoute {
            generation: 41,
            transform: smithay::utils::Transform::Normal,
            desktop_rect: prepared.candidate().rect,
        };
        let mut deferred = prepared.defer(&server.state, Some(route)).unwrap();
        let start = Instant::now();
        deferred.finish_pass(start);
        let budget = deferred.next_wakeup(false).duration_since(start);
        let resumed = deferred
            .resume(&server.state, &mut gl.renderer, &scene)
            .unwrap();
        let mut deferred = resumed.defer(&server.state, Some(route)).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        deferred.finish_pass(end);
        let deadline = deferred.next_wakeup(false);
        assert!(deferred.may_retry(&server.state, end));
        assert!(deadline.duration_since(end) <= budget - Duration::from_millis(32));
        // A blocked pass cannot charge the same render work again.
        deferred.finish_pass(end + Duration::from_secs(5));
        assert_eq!(deferred.next_wakeup(false), deadline);
        assert!(!deferred.may_retry(&server.state, deadline));
    }

    #[test]
    fn fbo_provenance_first_draw_without_receipt_transfers_only_matching_direct_feedback() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        for mode in [
            "match",
            "parked",
            "parked-moved",
            "parked-replaced",
            "parked-rotated",
            "parked-dark",
            "expired-at-start",
            "new-generation",
            "unrouted",
            "wrong-output",
            "wrong-surface",
            "partial",
            "late-commit",
        ] {
            let (mut server, mut app) = setup();
            let other = (mode == "wrong-surface")
                .then(|| App::with_size_color(&mut server, [0, 255, 0, 255], 16, 12));
            let feedback = commit(&mut server, &mut app, [0, 0, 255, 255], 1);
            let scene = [(app.window.raw(), 16, 0, 16, 12)];
            let prepared =
                fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap();
            // The first import owns the feedback, but no FBO draw has issued a receipt.
            let route = OutputRoute {
                generation: 41,
                transform: smithay::utils::Transform::Normal,
                desktop_rect: if mode == "partial" {
                    (16, 0, 32, 12)
                } else {
                    prepared.candidate().rect
                },
            };
            let mut pending = prepared.defer(&server.state, (mode != "unrouted").then_some(route));
            pending
                .as_mut()
                .unwrap()
                .finish_pass(std::time::Instant::now());
            if mode.starts_with("parked") {
                let original = pending.take().unwrap();
                let old_deadline = original.next_wakeup(false);
                let mut rect = original.candidate().rect;
                if mode == "parked-moved" {
                    rect.0 += 1;
                }
                let output = match mode {
                    "parked-replaced" => Some(OutputRoute {
                        generation: 42,
                        ..route
                    }),
                    "parked-rotated" => Some(OutputRoute {
                        transform: smithay::utils::Transform::_180,
                        ..route
                    }),
                    "parked-dark" => None,
                    _ => Some(route),
                };
                let mut parked = original.park(&server.state, rect, output).unwrap();
                let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
                parked.finish_pass(end);
                assert_eq!(
                    parked.next_wakeup(true),
                    parked.next_wakeup(false),
                    "{mode}"
                );
                if mode == "parked" {
                    assert!(parked.may_retry(&server.state, end));
                } else {
                    assert_eq!(parked.next_wakeup(false), old_deadline, "{mode}");
                }
                pending = Some(parked);
            }
            let deadline = pending.as_ref().unwrap().next_wakeup(false);
            // An admitted pass can finish after the retry deadline. No new
            // pass is admitted at the deadline, even for the same buffer.
            let frame_started = if mode == "expired-at-start" {
                deadline
            } else {
                deadline - std::time::Duration::from_nanos(1)
            };
            if mode == "new-generation" {
                server.state.invalidate_presentation_generation();
            }
            let target = if mode == "wrong-output" {
                OutputRoute {
                    generation: 42,
                    ..route
                }
            } else {
                route
            };
            let window = other.as_ref().map_or(app.window, |other| other.window);
            let surface = server.state.surface_for_window(window).unwrap();
            let next =
                (mode == "late-commit").then(|| commit(&mut server, &mut app, [0, 255, 0, 255], 1));
            let callbacks = Prepared::take_direct_callbacks(
                &mut pending,
                &server.state,
                &surface,
                target,
                frame_started,
            );
            let claimed = matches!(mode, "match" | "parked");
            assert_eq!(callbacks.len(), usize::from(claimed), "{mode}");
            assert_eq!(pending.is_none(), claimed, "{mode}");
            assert!(
                Prepared::take_direct_callbacks(
                    &mut pending,
                    &server.state,
                    &surface,
                    target,
                    frame_started
                )
                .is_empty(),
                "{mode}"
            );
            assert_eq!(pending.is_none(), claimed, "{mode}");

            // This is an ownership check without a real page flip.
            for callback in callbacks {
                callback.discarded();
            }
            drop(pending);
            server.roundtrip();
            let events = app.client.events();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.sender == feedback && event.opcode == 2)
                    .count(),
                1,
                "{mode}"
            );
            if let Some(next) = next {
                assert!(events.iter().all(|event| event.sender != next));
                drop(fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap());
                server.roundtrip();
                assert_eq!(
                    app.client
                        .events()
                        .iter()
                        .filter(|event| event.sender == next && event.opcode == 2)
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn fbo_provenance_real_import_late_commit_discards_a_without_taking_b() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let (mut server, mut app) = setup();
        let a = commit(&mut server, &mut app, [0, 0, 255, 255], 1); // XRGB red
        let scene = [(app.window.raw(), 8, 6, 16, 12)];
        let prepared = fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene)
            .expect("real opaque native import");
        let c = prepared.candidate();
        let (mut comp, receipt) = gl
            .renderer
            .with_context(|raw| {
                let mut comp = unsafe { WaylandCompositor::new(raw, 64, 48, false) }.unwrap();
                plain(&mut comp);
                insert_opaque_test_window(&mut comp, c.window, c.texture, 16, 12);
                comp.set_presentation_candidate(Some(c));
                assert!(comp.render_frame(
                    raw,
                    &scene,
                    Some(c.window),
                    false,
                    false,
                    false,
                    None,
                    false
                ));
                let pixels = unsafe { read_fbo_frame(raw, comp.output_fbo, 64, 48) };
                assert_eq!(frame_pixel(&pixels, 64, 48, 16, 12), [255, 0, 0, 255]);
                let receipt = comp.take_presentation_receipt().unwrap();
                (comp, receipt)
            })
            .unwrap();
        let b = commit(&mut server, &mut app, [255, 0, 0, 255], 1); // late blue
        assert!(prepared.finish(receipt, &server.state).is_none());
        server.roundtrip();
        let events = app.client.events();
        assert!(
            events
                .iter()
                .any(|event| event.sender == a && event.opcode == 2),
            "late commit must conservatively discard A"
        );
        assert!(
            events.iter().all(|event| event.sender != b),
            "A receipt must neither present nor consume B feedback"
        );
        let surface = server.state.toplevels[&app.window].wl_surface();
        assert_eq!(
            with_states(surface, |states| states
                .cached_state
                .get::<PresentationFeedbackCachedState>()
                .current()
                .callbacks
                .len()),
            1
        );
        let b_prepared =
            fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap();
        drop(b_prepared);
        server.roundtrip();
        assert!(
            app.client
                .events()
                .iter()
                .any(|event| event.sender == b && event.opcode == 2),
            "unused prepared ownership drops to discard"
        );
        gl.renderer
            .with_context(|raw| unsafe {
                comp.release_gpu_resources(raw, CompositorOutputTextureOwnership::RawCompositor)
            })
            .unwrap();
    }
    #[test]
    fn scaled_shm_receipt_requires_the_committed_crop_and_current_attachment() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let (mut server, mut app) = setup();
        let manager = app.client.bind("wp_viewporter", 1);
        let viewport = app.client.new_id();
        app.client.request(manager, 1, &[viewport, app.surface]);
        app.client
            .request(viewport, 1, &[128, 0, 15 * 256, 12 * 256]);
        app.client.request(viewport, 2, &[32, 24]);
        let first = commit(&mut server, &mut app, [0, 0, 255, 255], 1);
        let scene = [(app.window.raw(), 8, 6, 32, 24)];
        let prepared = fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap();
        let c = prepared.candidate();
        assert_eq!(c.texture_size, (16, 12));
        assert_eq!(c.rect, (8, 6, 32, 24));
        assert_eq!(c.content_uv, [0.5 / 16., 0., 15. / 16., 1.]);
        let receipt = gl
            .renderer
            .with_context(|raw| {
                let mut comp = unsafe { WaylandCompositor::new(raw, 64, 48, false) }.unwrap();
                plain(&mut comp);
                insert_opaque_test_window(&mut comp, c.window, c.texture, 16, 12);
                // A draw with the right texture ID but the old full UVs cannot
                // complete the viewport commit, even though the pixels are red.
                comp.set_presentation_candidate(Some(c));
                assert!(draw(&mut comp, raw, &scene));
                assert!(comp.take_presentation_receipt().is_none());
                comp.windows.get_mut(&c.window).unwrap().content_uv = c.content_uv;
                comp.set_presentation_candidate(Some(c));
                assert!(draw(&mut comp, raw, &scene));
                let pixels = unsafe { read_fbo_frame(raw, comp.output_fbo, 64, 48) };
                assert_eq!(frame_pixel(&pixels, 64, 48, 32, 18), [255, 0, 0, 255]);
                let receipt = comp.take_presentation_receipt().unwrap();
                unsafe {
                    comp.release_gpu_resources(raw, CompositorOutputTextureOwnership::RawCompositor)
                };
                receipt
            })
            .unwrap();
        app.client.request(viewport, 1, &[0, 0, 16 * 256, 12 * 256]);
        commit(&mut server, &mut app, [255, 0, 0, 255], 1);
        assert!(prepared.finish(receipt, &server.state).is_none());
        server.roundtrip();
        assert!(
            app.client
                .events()
                .iter()
                .any(|e| e.sender == first && e.opcode == 2)
        );
        let next = fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap();
        assert_eq!(next.candidate().content_uv, [0., 0., 1., 1.]);
        drop(next);
        // Only opaque SHM enlargements can use this direct import.
        commit(&mut server, &mut app, [0, 0, 255, 255], 0);
        assert!(fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).is_none());
        app.client.request(viewport, 2, &[8, 6]);
        commit(&mut server, &mut app, [0, 0, 255, 255], 1);
        assert!(fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).is_none());
    }

    #[test]
    fn fbo_provenance_unsupported_alpha_does_not_reuse_previous_import_as_proof() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let (mut server, mut app) = setup();
        commit(&mut server, &mut app, [0, 0, 255, 255], 1);
        let scene = [(app.window.raw(), 8, 6, 16, 12)];
        drop(fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap());
        let rejected = commit(&mut server, &mut app, [255, 0, 0, 255], 0); // ARGB, even if pixels opaque
        assert!(fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).is_none());
        server.roundtrip();
        assert!(
            app.client
                .events()
                .iter()
                .all(|event| event.sender != rejected),
            "unsupported cached path cannot claim presentation"
        );
    }
    #[test]
    fn fbo_provenance_argb_requires_a_complete_committed_opaque_region() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        for width in [None, Some(15), Some(16)] {
            let (mut server, mut app) = setup();
            if let Some(width) = width {
                let compositor = app.client.bind("wl_compositor", 1);
                let region = app.client.new_id();
                app.client.request(compositor, 1, &[region]); // create_region
                app.client.request(region, 1, &[0, 0, width, 12]); // add
                app.client.request(app.surface, 4, &[region]); // set_opaque_region
                app.client.request(region, 0, &[]); // destroy
            }
            commit(&mut server, &mut app, [0, 0, 255, 255], 0); // ARGB
            let scene = [(app.window.raw(), 8, 6, 16, 12)];
            let prepared = fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene);
            if width == Some(16) {
                assert_eq!(
                    prepared
                        .expect("fully opaque native ARGB attachment")
                        .candidate()
                        .rect,
                    (8, 6, 16, 12)
                );
            } else {
                assert!(
                    prepared.is_none(),
                    "partial or absent opacity is not sufficient"
                );
            }
        }
    }
    #[test]
    fn fbo_provenance_real_feedback_proof_consumes_once_or_discards_on_stale_content_and_drop() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        for mode in [
            "consume",
            "stale-content",
            "drop",
            "manager-aba",
            "lock-aba",
            "primary",
            "primary-wrong-output",
            "primary-partial",
            "primary-wrong-surface",
            "primary-late-commit",
        ] {
            let (mut server, mut app) = setup();
            let other = (mode == "primary-wrong-surface")
                .then(|| App::with_size_color(&mut server, [0, 255, 0, 255], 16, 12));
            let feedback = commit(&mut server, &mut app, [0, 0, 255, 255], 1);
            let scene = [(app.window.raw(), 8, 6, 16, 12)];
            let prepared =
                fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene).unwrap();
            let c = prepared.candidate();
            let (mut comp, receipt) = gl
                .renderer
                .with_context(|raw| {
                    let mut comp = unsafe { WaylandCompositor::new(raw, 64, 48, false) }.unwrap();
                    plain(&mut comp);
                    insert_opaque_test_window(&mut comp, c.window, c.texture, 16, 12);
                    comp.set_presentation_candidate(Some(c));
                    assert!(comp.render_frame(
                        raw,
                        &scene,
                        Some(c.window),
                        false,
                        false,
                        false,
                        None,
                        false
                    ));
                    let pixels = unsafe { read_fbo_frame(raw, comp.output_fbo, 64, 48) };
                    assert_eq!(frame_pixel(&pixels, 64, 48, 16, 12), [255, 0, 0, 255]);
                    let receipt = comp.take_presentation_receipt().unwrap();
                    assert!(comp.take_presentation_receipt().is_none());
                    (comp, receipt)
                })
                .unwrap();
            let proof = prepared.finish(receipt, &server.state).unwrap();
            let epoch = server.state.surface_commit_epoch(app.window);
            let generation = server.state.presentation_generation;
            if mode == "manager-aba" {
                server.state.set_manager_window_mapped(app.window, false);
                server.state.set_manager_window_mapped(app.window, true);
                assert!(server.state.mapped_windows.contains(&app.window));
                assert_eq!(server.state.surface_commit_epoch(app.window), epoch);
                assert_ne!(server.state.presentation_generation, generation);
            }
            if mode == "lock-aba" {
                server.state.session_lock_supported = true;
                let mut locker = server.connect();
                let manager = locker.bind("ext_session_lock_manager_v1", 1);
                let lock = locker.new_id();
                locker.request(manager, 1, &[lock]);
                server.roundtrip();
                server.roundtrip();
                assert!(server.state.session_locked);
                assert!(
                    locker
                        .events()
                        .iter()
                        .any(|event| event.sender == lock && event.opcode == 0)
                );
                locker.request(lock, 2, &[]);
                server.roundtrip();
                assert!(!server.state.session_locked);
                assert_eq!(server.state.surface_commit_epoch(app.window), epoch);
                assert_ne!(server.state.presentation_generation, generation);
            }
            if mode == "drop" {
                drop(proof);
            } else {
                if mode == "stale-content" {
                    gl.renderer
                        .with_context(|raw| {
                            comp.set_presentation_candidate(None);
                            comp.force_full_redraw();
                            assert!(comp.render_frame(
                                raw,
                                &scene,
                                Some(c.window),
                                false,
                                false,
                                false,
                                None,
                                false
                            ));
                        })
                        .unwrap();
                }
                let callbacks = if mode.starts_with("primary") {
                    let route = fbo_presentation::OutputRoute {
                        generation: 41,
                        transform: smithay::utils::Transform::Normal,
                        desktop_rect: if mode == "primary-partial" {
                            (8, 6, 32, 24)
                        } else {
                            proof.source_rect()
                        },
                    };
                    let proof = proof.bind_output(route).unwrap();
                    let window = other.as_ref().map_or(app.window, |other| other.window);
                    let surface = server.state.surface_for_window(window).unwrap();
                    if mode == "primary-late-commit" {
                        commit(&mut server, &mut app, [0, 255, 0, 255], 1);
                    }
                    proof.into_rendered_root_callbacks(
                        &server.state,
                        &surface,
                        if mode == "primary-wrong-output" {
                            42
                        } else {
                            41
                        },
                    )
                } else {
                    proof.consume(
                        &server.state,
                        comp.output_texture,
                        comp.output_texture_generation(),
                        comp.output_content_serial(),
                    )
                };
                assert_eq!(
                    callbacks.len(),
                    usize::from(matches!(mode, "consume" | "primary")),
                    "{mode}"
                );
                // A sampling proof is not a KMS completion. The owned test
                // discards transferred feedback instead of inventing presented.
                for callback in callbacks {
                    callback.discarded();
                }
            }
            server.roundtrip();
            let events = app.client.events();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.sender == feedback && event.opcode == 2)
                    .count(),
                1
            );
            assert!(
                events
                    .iter()
                    .all(|event| !(event.sender == feedback && event.opcode == 1)),
                "no fake physical-presentation event"
            );
            gl.renderer
                .with_context(|raw| unsafe {
                    comp.release_gpu_resources(raw, CompositorOutputTextureOwnership::RawCompositor)
                })
                .unwrap();
        }
    }
    #[test]
    fn fbo_provenance_actual_software_cursor_geometry_preserves_or_denies_source_proof() {
        use crate::backend::wayland_udev::backend::{
            KmsRenderElement, composite_fbo_elements_for_test, compositor_frame_element_for_test,
            fbo_cursor_composition_for_test, physical_cursor_element_for_test,
        };
        use smithay::backend::allocator::Fourcc;
        use smithay::backend::renderer::Color32F;
        use smithay::backend::renderer::element::memory::{
            MemoryRenderBuffer, MemoryRenderBufferRenderElement,
        };
        use smithay::backend::renderer::element::solid::SolidColorRenderElement;
        use smithay::backend::renderer::element::{Id, Kind};
        use smithay::backend::renderer::gles::GlesTexture;
        use smithay::utils::{Physical, Point, Rectangle, Transform};
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let output_origin = (32, 24);
        let output_scale = 1.5;
        let output = fbo_presentation::OutputRoute {
            generation: 11,
            transform: smithay::utils::Transform::Normal,
            desktop_rect: (output_origin.0, output_origin.1, 64, 48),
        };
        for case in [
            "memory-outside",
            "solid-outside",
            "memory-inside",
            "hotspot-overlap",
            "shadow-overlap",
            "fully-covered",
            "unknown-kind",
            "untrusted-extra",
        ] {
            let (mut server, mut app) = setup();
            let feedback = commit_at_scale(&mut server, &mut app, [0, 0, 255, 255], 1, 2);
            let scene = [(app.window.raw(), 40, 30, 16, 12)];
            let prepared = fbo_presentation::prepare(&server.state, &mut gl.renderer, &scene)
                .expect("actual native XRGB import");
            let c = prepared.candidate();
            assert_eq!(c.texture_size, (32, 24));
            let (mut comp, receipt) = gl
                .renderer
                .with_context(|raw| {
                    let mut comp = unsafe { WaylandCompositor::new(raw, 96, 72, false) }.unwrap();
                    plain(&mut comp);
                    insert_opaque_test_window(&mut comp, c.window, c.texture, 32, 24);
                    comp.set_presentation_candidate(Some(c));
                    assert!(comp.render_frame(
                        raw,
                        &scene,
                        Some(c.window),
                        false,
                        false,
                        false,
                        None,
                        false
                    ));
                    let receipt = comp.take_presentation_receipt().unwrap();
                    (comp, receipt)
                })
                .unwrap();
            let proof = prepared
                .finish(receipt, &server.state)
                .unwrap()
                .bind_output(output)
                .unwrap();
            assert_eq!(proof.source_rect(), (40, 30, 16, 12));
            assert_eq!(proof.output(), Some(output));
            let target = output.local_rect(proof.target_rect()).unwrap();
            assert_eq!(target, (8, 6, 16, 12));
            // Transfer this output allocation's deletion to Smithay, matching
            // the production FBO element factory and teardown ownership mode.
            let texture = unsafe {
                GlesTexture::from_raw(
                    &gl.renderer,
                    Some(comp.output_texture_internal_format()),
                    false,
                    comp.output_texture,
                    (96, 72).into(),
                )
            };
            let background =
                compositor_frame_element_for_test(&gl.renderer, texture.clone(), output_origin);
            let baseline = composite_fbo_elements_for_test(
                &mut gl.renderer,
                &[background],
                (64, 48),
                output_scale,
            )
            .unwrap();
            let source_is_red = |pixels: &[u8]| {
                (6..18).all(|y| {
                    (8..24).all(|x| {
                        let offset = (y * 64 + x) * 4;
                        pixels[offset..offset + 4] == [255, 0, 0, 255]
                    })
                })
            };
            assert!(
                source_is_red(&baseline),
                "cropped FBO source must reach software composition at its output-local rectangle"
            );
            if case == "memory-outside" {
                let left = compositor_frame_element_for_test(&gl.renderer, texture.clone(), (0, 0));
                let pixels =
                    composite_fbo_elements_for_test(&mut gl.renderer, &[left], (32, 72), 1.0)
                        .unwrap();
                assert!(
                    pixels
                        .chunks_exact(4)
                        .all(|pixel| pixel != [255, 0, 0, 255])
                );
            }
            let solid = |x, y, width, height, color, kind| {
                KmsRenderElement::Solid(SolidColorRenderElement::new(
                    Id::new(),
                    Rectangle::new((x, y).into(), (width, height).into()),
                    0usize,
                    color,
                    kind,
                ))
            };
            let mut elements = Vec::new();
            if case == "fully-covered" {
                elements.push(solid(
                    8,
                    6,
                    16,
                    12,
                    Color32F::new(0.0, 1.0, 0.0, 1.0),
                    Kind::Cursor,
                ));
            } else if case == "solid-outside" || case == "shadow-overlap" {
                let (x, y) = if case == "solid-outside" {
                    (40, 20)
                } else {
                    (4, 6)
                };
                elements.push(solid(
                    x,
                    y,
                    4,
                    4,
                    Color32F::new(0.0, 1.0, 0.0, 1.0),
                    Kind::Cursor,
                ));
                // In shadow-overlap the body only touches the source's left
                // edge; its actual +1 shadow geometry overlaps by one pixel.
                elements.push(solid(
                    x + 1,
                    y + 1,
                    4,
                    4,
                    Color32F::new(0.0, 0.0, 0.0, 0.55),
                    Kind::Cursor,
                ));
            } else {
                let location = match case {
                    "memory-inside" => (12.0, 10.0),
                    // Pointer would be at x=27 with hotspot x=4. Only the
                    // actual element's x=23 bitmap rectangle is authoritative.
                    "hotspot-overlap" => (23.0, 8.0),
                    _ => (40.0, 20.0),
                };
                let memory = MemoryRenderBuffer::from_slice(
                    &[0u8, 255, 0, 255].repeat(4 * 4),
                    Fourcc::Abgr8888,
                    (4, 4),
                    1,
                    Transform::Normal,
                    None,
                );
                let kind = if case == "unknown-kind" {
                    Kind::Unspecified
                } else {
                    Kind::Cursor
                };
                let element = MemoryRenderBufferRenderElement::from_buffer(
                    &mut gl.renderer,
                    Point::<f64, Physical>::from(location),
                    &memory,
                    None,
                    None,
                    None,
                    kind,
                )
                .unwrap();
                elements.push(physical_cursor_element_for_test(element));
            }
            let cursor_prefix = elements.len();
            elements.push(compositor_frame_element_for_test(
                &gl.renderer,
                texture.clone(),
                output_origin,
            ));
            if case == "untrusted-extra" {
                elements.push(solid(
                    50,
                    30,
                    3,
                    3,
                    Color32F::new(0.0, 0.0, 1.0, 1.0),
                    Kind::Cursor,
                ));
            }
            let allowed = fbo_cursor_composition_for_test(
                &elements,
                cursor_prefix,
                Some(cursor_prefix),
                target,
                output_scale,
            );
            assert_eq!(
                allowed,
                !matches!(case, "fully-covered" | "unknown-kind" | "untrusted-extra"),
                "production actual-element gate: {case}"
            );
            let pixels = composite_fbo_elements_for_test(
                &mut gl.renderer,
                &elements,
                (64, 48),
                output_scale,
            )
            .expect("actual software composition");
            assert_eq!(
                source_is_red(&pixels),
                !matches!(
                    case,
                    "memory-inside" | "hotspot-overlap" | "shadow-overlap" | "fully-covered"
                ),
                "actual source pixel coverage: {case}"
            );
            assert_eq!(
                (6..18).any(|y| (8..24).any(|x| {
                    let offset = (y * 64 + x) * 4;
                    pixels[offset..offset + 4] == [255, 0, 0, 255]
                })),
                case != "fully-covered",
                "retained source pixels: {case}"
            );
            if matches!(case, "memory-outside" | "solid-outside") {
                let offset = (21 * 64 + 41) * 4;
                assert_eq!(
                    &pixels[offset..offset + 4],
                    &[0, 255, 0, 255],
                    "cursor must really draw outside source"
                );
            }
            if allowed {
                let callbacks = proof.consume(
                    &server.state,
                    comp.output_texture,
                    comp.output_texture_generation(),
                    comp.output_content_serial(),
                );
                assert_eq!(callbacks.len(), 1);
                // This is software offscreen verification, not a completed DRM
                // frame. Discard rather than invent a presented timestamp.
                for callback in callbacks {
                    callback.discarded();
                }
            } else {
                drop(proof);
            }
            server.roundtrip();
            let events = app.client.events();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.sender == feedback && event.opcode == 2)
                    .count(),
                1,
                "single feedback ownership: {case}"
            );
            assert!(
                events
                    .iter()
                    .all(|event| !(event.sender == feedback && event.opcode == 1))
            );
            drop(elements);
            gl.renderer
                .with_context(|raw| unsafe {
                    comp.release_gpu_resources(
                        raw,
                        CompositorOutputTextureOwnership::SmithayRenderer,
                    )
                })
                .unwrap();
            drop(texture);
        }
    }
}

#[test]
fn fullscreen_pq_scanout_requires_the_drawn_profile_and_unobscured_head() {
    use crate::backend::{
        api::CompositorRect, color_policy, edid::EdidHdrCapabilities,
        wayland_udev::color_pipeline::ColorTransform,
    };

    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        comp.focus_highlight_enabled = false;
        comp.inactive_opacity = 1.0;
        let texture = create_element_texture(&gl, 32, 48, &[255, 0, 0, 255].repeat(32 * 48));
        insert_opaque_test_window(&mut comp, 7, texture, 32, 48);
        comp.set_window_fullscreen(7, true);
        let output = CompositorRect::new(0.0, 0.0, 32.0, 48.0);
        assert!(draw(&mut comp, &gl, &[(7, 0, 0, 32, 48)]));

        let pq = ColorTransform::build_to_linear_srgb(&color_policy::params_from_edid(
            &EdidHdrCapabilities {
                supports_pq: true,
                supports_hlg: false,
                supports_bt2020: true,
                max_luminance_nits: 800.0,
                min_luminance_nits: 0.01,
                max_frame_average_nits: 400.0,
            },
        ));
        let gate =
            |comp: &WaylandCompositor| comp.output_scanout_with_profile(output, Some(7), Some(pq));
        let saved = (comp.scene_linear_requested, comp.linear_fbo);
        // Only the policy reads this GL name. Restore it before teardown.
        comp.scene_linear_requested = true;
        comp.linear_fbo = comp.output_fbo;
        assert!(gate(&comp).is_some());
        let sdr = ColorTransform::build_to_linear_srgb(&color_policy::srgb_params());
        comp.set_window_color_transform(7, Some(sdr));
        assert!(gate(&comp).is_some());
        comp.set_window_color_transform(7, Some(pq));
        assert!(comp.output_scanout_block_reason(output, Some(7)).is_some());
        assert_eq!(gate(&comp), None);
        comp.external_elements_drawn = true;
        assert!(gate(&comp).is_some());
        comp.external_elements_prev_rects.push([32, 0, 8, 8]);
        assert_eq!(gate(&comp), None);
        comp.external_elements_prev_rects[0][0] = 31;
        assert!(gate(&comp).is_some());
        comp.external_elements_drawn = false;
        comp.brightness = 0.75;
        assert!(gate(&comp).is_some());
        comp.brightness = 1.0;
        comp.mic_indicator_active = true;
        assert_eq!(gate(&comp), Some("mic indicator requires composition"));
        (comp.scene_linear_requested, comp.linear_fbo) = saved;
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &texture);
    }
}

#[test]
fn fullscreen_scanout_respects_real_occlusion_restack_and_pending_import() {
    use crate::backend::api::CompositorRect;

    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        comp.focus_highlight_enabled = false;
        comp.inactive_opacity = 1.0;
        let red = create_element_texture(&gl, 32, 48, &[255, 0, 0, 255].repeat(32 * 48));
        let blue = create_element_texture(&gl, 64, 48, &[0, 0, 255, 255].repeat(64 * 48));
        insert_opaque_test_window(&mut comp, 7, red, 32, 48);
        insert_opaque_test_window(&mut comp, 8, blue, 64, 48);
        comp.set_window_fullscreen(7, true);
        let output = CompositorRect::new(0.0, 0.0, 32.0, 48.0);
        let desktop = (8, 0, 0, 64, 48);
        let client = (7, 0, 0, 32, 48);
        assert!(draw(&mut comp, &gl, &[desktop, client]));
        let pixels = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(frame_pixel(&pixels, 64, 48, 31, 24), [255, 0, 0, 255]);
        assert_eq!(frame_pixel(&pixels, 64, 48, 32, 24), [0, 0, 255, 255]);
        assert_eq!(comp.output_scanout_block_reason(output, Some(7)), None);

        comp.force_full_redraw();
        assert!(draw(&mut comp, &gl, &[client, desktop]));
        let pixels = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(frame_pixel(&pixels, 64, 48, 31, 24), [0, 0, 255, 255]);
        assert!(comp.output_scanout_block_reason(output, Some(7)).is_some());

        // A newly configured top window with no texture cannot occlude
        // the old scene. It also cannot prove that the lower client is safe.
        comp.windows.get_mut(&8).unwrap().gl_texture = None;
        comp.force_full_redraw();
        assert!(draw(&mut comp, &gl, &[client, desktop]));
        let pixels = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(frame_pixel(&pixels, 64, 48, 31, 24), [255, 0, 0, 255]);
        assert_eq!(
            comp.output_scanout_block_reason(output, Some(7)),
            Some("another window has unknown draw bounds")
        );
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(2, [red, blue].as_ptr());
    }
}

#[test]
fn fullscreen_scanout_uses_drawn_focus_style_without_a_ring_on_the_neighbor() {
    use crate::backend::api::CompositorRect;

    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut comp = WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        plain(&mut comp);
        comp.border_enabled = true;
        comp.border_width = 3.0;
        comp.border_color_focused = [0.0, 1.0, 0.0, 1.0];
        comp.focus_highlight_enabled = false;
        comp.inactive_opacity = 0.98;
        comp.inactive_desaturate = 0.25;
        let texture = create_element_texture(&gl, 32, 48, &[255, 0, 0, 255].repeat(32 * 48));
        insert_opaque_test_window(&mut comp, 7, texture, 32, 48);
        comp.set_window_fullscreen(7, true);
        let output = CompositorRect::new(0.0, 0.0, 32.0, 48.0);
        let scene = [(7, 0, 0, 32, 48)];
        assert!(draw(&mut comp, &gl, &scene));
        let fullscreen = read_fbo_frame(&gl, comp.output_fbo, 64, 48);
        assert_eq!(frame_pixel(&fullscreen, 64, 48, 31, 24), [255, 0, 0, 255]);
        assert_eq!(
            frame_pixel(&fullscreen, 64, 48, 32, 24),
            frame_pixel(&fullscreen, 64, 48, 40, 24),
            "the first pixel of the next head must remain its background"
        );
        assert_eq!(comp.output_scanout_block_reason(output, Some(7)), None);
        comp.mic_indicator_active = true;
        assert_eq!(
            comp.output_scanout_block_reason(output, Some(7)),
            Some("mic indicator requires composition")
        );
        comp.mic_indicator_active = false;
        comp.windows.get_mut(&7).unwrap().opacity_override = Some(0.88);
        assert_eq!(
            comp.output_scanout_block_reason(output, Some(7)),
            Some("window opacity requires composition")
        );
        comp.windows.get_mut(&7).unwrap().opacity_override = None;
        comp.windows.get_mut(&7).unwrap().has_alpha = true;
        assert!(comp.output_scanout_block_reason(output, Some(7)).is_some());
        comp.windows.get_mut(&7).unwrap().has_alpha = false;
        comp.inactive_opacity = 1.0;
        comp.force_full_redraw();
        assert!(comp.render_frame(&gl, &scene, None, false, false, false, None, false));
        assert_eq!(
            comp.output_scanout_block_reason(output, Some(7)),
            Some("inactive window styling requires composition")
        );
        comp.force_full_redraw();
        assert!(draw(&mut comp, &gl, &[(7, 1, 0, 32, 48)]));
        assert_eq!(
            comp.output_scanout_block_reason(output, Some(7)),
            Some("fullscreen draw does not cover output")
        );
        insert_opaque_test_window(&mut comp, 8, texture, 32, 48);
        comp.force_full_redraw();
        assert!(draw(
            &mut comp,
            &gl,
            &[(7, 0, 0, 32, 48), (8, 32, 0, 32, 48)]
        ));
        assert_eq!(
            comp.output_scanout_block_reason(output, Some(7)),
            Some("another window or decoration intersects output")
        );
        comp.set_window_fullscreen(8, true);
        comp.force_full_redraw();
        assert!(draw(
            &mut comp,
            &gl,
            &[(7, 0, 0, 32, 48), (8, 32, 0, 32, 48)]
        ));
        assert_eq!(comp.output_scanout_block_reason(output, Some(7)), None);
        comp.release_gpu_resources(&gl, CompositorOutputTextureOwnership::RawCompositor);
        gl.DeleteTextures(1, &texture);
    }
}
