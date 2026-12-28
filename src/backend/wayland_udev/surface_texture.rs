//! Import Wayland surface trees into the desktop compositor's texture cache.
//! Positions in a tree are logical. The raw texture path converts to buffer
//! pixels when computing UVs. Offscreen rendering lets Smithay do that work.
use super::kms::KmsRenderElement;
use crate::backend::wayland::shape::Mask;
use crate::sync_ext::MutexExt;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::utils::{RendererSurfaceStateUserData, import_surface_tree};
use smithay::backend::renderer::{
    Bind, BufferType, Color32F, Offscreen, Renderer, Texture, buffer_has_alpha, buffer_type,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform};
use smithay::wayland::compositor::{SurfaceAttributes, get_children, with_states};
use smithay::wayland::shell::xdg::SurfaceCachedState;
use smithay::wayland::viewporter::ViewportCachedState;
use std::collections::HashMap;

pub(super) type OffscreenCache = HashMap<u64, (GlesTexture, u32, u32)>;
pub(super) type TextureUpdate = (u64, GlesTexture, u32, u32, bool, bool, [f32; 4]);

/// One opaque SHM root enlarged to its whole logical surface. Drawing the
/// imported texture with the committed sampling rectangle avoids an extra
/// FBO copy and keeps its identity available for presentation feedback.
pub(super) struct ScaledRoot {
    pub(super) texture: GlesTexture,
    pub(super) size: (u32, u32),
    pub(super) destination: (u32, u32),
    pub(super) uv: [f32; 4],
}

pub(super) fn scaled_root(renderer: &mut GlesRenderer, surface: &WlSurface) -> Option<ScaledRoot> {
    if !get_children(surface).is_empty() {
        return None;
    }
    import_surface_tree(renderer, surface).ok()?;
    with_states(surface, |states| {
        let mut viewport = states.cached_state.get::<ViewportCachedState>();
        let viewport = viewport.current();
        let destination = viewport.dst?;
        let mut shell = states.cached_state.get::<SurfaceCachedState>();
        if shell
            .current()
            .geometry
            .is_some_and(|geo| geo != Rectangle::from_size(destination))
        {
            return None;
        }
        let data = states
            .data_map
            .get::<RendererSurfaceStateUserData>()?
            .lock_safe();
        let buffer = data.buffer()?;
        if !matches!(buffer_type(buffer), Some(BufferType::Shm))
            || buffer_has_alpha(buffer)?
            || data.buffer_transform() != Transform::Normal
            || data.buffer_scale() != 1
        {
            return None;
        }
        let view = data.view()?;
        let texture = data.texture::<GlesTexture>(renderer.context_id())?;
        let size = data.buffer_size()?;
        let bounds = Rectangle::from_size(size.to_f64());
        if size.is_empty()
            || (texture.width(), texture.height()) != (size.w as u32, size.h as u32)
            || view.offset != (0, 0).into()
            || view.dst != destination
            || destination.w < size.w
            || destination.h < size.h
            || view.src != viewport.src.unwrap_or(bounds)
            || view.src.size.w < 1.0
            || view.src.size.h < 1.0
            || !bounds.contains_rect(view.src)
        {
            return None;
        }
        let src = view.src;
        let uv = [
            (src.loc.x / bounds.size.w) as f32,
            (src.loc.y / bounds.size.h) as f32,
            (src.size.w / bounds.size.w) as f32,
            (src.size.h / bounds.size.h) as f32,
        ];
        Some(ScaledRoot {
            texture: texture.clone(),
            size: (size.w as u32, size.h as u32),
            destination: (destination.w as u32, destination.h as u32),
            uv,
        })
    })
}

/// Return the part of the popup that can contribute pixels, in coordinates
/// local to its root. Neither a client-supplied positioner nor a distant
/// subsurface should be able to size an offscreen texture beyond the desktop.
pub(super) fn popup_crop(
    desktop: Rectangle<i32, Logical>,
    geometry: Rectangle<i32, Logical>,
    tree: Rectangle<i32, Logical>,
    origin: Point<i32, Logical>,
) -> Option<Rectangle<i32, Logical>> {
    let rect = desktop.intersection(geometry)?.intersection(tree)?;
    if rect.size.is_empty() {
        return None;
    }
    Some(Rectangle::new(rect.loc - origin, rect.size))
}

pub(super) fn render_tree(
    renderer: &mut GlesRenderer,
    cache: &mut OffscreenCache,
    id: u64,
    root: &WlSurface,
    shape: Option<&Mask>,
    crop: Rectangle<i32, Logical>,
) -> Option<GlesTexture> {
    let _ = import_surface_tree(renderer, root);
    let elements = KmsRenderElement::window_tree(
        renderer,
        root,
        shape,
        (crop.loc.x.checked_neg()?, crop.loc.y.checked_neg()?).into(),
        Scale::from(1.0),
        Kind::Unspecified,
        false,
    );
    let (width, height) = (crop.size.w, crop.size.h);
    let size: Size<i32, Physical> = (width, height).into();
    if cache
        .get(&id)
        .is_none_or(|&(_, w, h)| (w, h) != (width as u32, height as u32))
    {
        let texture = Offscreen::<GlesTexture>::create_buffer(
            renderer,
            Fourcc::Abgr8888,
            (width, height).into(),
        )
        .map_err(|e| {
            log::error!("[crf] win={id:#x} offscreen create {width}x{height} failed: {e:?}")
        })
        .ok()?;
        cache.insert(id, (texture, width as u32, height as u32));
    }
    let (tex, _, _) = cache.get_mut(&id)?;
    let mut target = renderer
        .bind(tex)
        .map_err(|e| log::error!("[crf] win={id:#x} offscreen bind failed: {e:?}"))
        .ok()?;
    // Age zero forces a full redraw, including transparent pixels left
    // behind when an attached child moves or is destroyed.
    let mut tracker = OutputDamageTracker::new(size, Scale::from(1.0), Transform::Normal);
    tracker
        .render_output(renderer, &mut target, 0, &elements, Color32F::TRANSPARENT)
        .map_err(|e| log::error!("[crf] win={id:#x} offscreen render failed: {e:?}"))
        .ok()?;
    drop(target);
    Some(tex.clone())
}

/// A popup can contain the whole menu in a child surface or use a scaled
/// viewport. Only a simple, untransformed single buffer can be sampled as-is.
pub(super) fn import_popup(
    renderer: &mut GlesRenderer,
    cache: &mut OffscreenCache,
    id: u64,
    root: &WlSurface,
    crop: Rectangle<i32, Logical>,
) -> Option<TextureUpdate> {
    if crop.size.is_empty() {
        return None;
    }
    let needs_tree = !get_children(root).is_empty()
        || with_states(root, |states| {
            let mut cached = states.cached_state.get::<ViewportCachedState>();
            let viewport = cached.current();
            viewport.src.is_some()
                || viewport.dst.is_some()
                || states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .buffer_transform
                    != Transform::Normal.into()
        });
    if needs_tree {
        let texture = render_tree(renderer, cache, id, root, None, crop)?;
        return Some((
            id,
            texture,
            crop.size.w as u32,
            crop.size.h as u32,
            true,
            false,
            [0.0, 0.0, 1.0, 1.0],
        ));
    }
    let _ = import_surface_tree(renderer, root);
    let ctx_id = renderer.context_id();
    with_states(root, |states| {
        let locked = states
            .data_map
            .get::<RendererSurfaceStateUserData>()?
            .lock_safe();
        let texture = locked.texture::<GlesTexture>(ctx_id)?;
        let size = texture.size();
        if size.is_empty() {
            return None;
        }
        let alpha = locked
            .buffer()
            .and_then(|b| buffer_has_alpha(&**b))
            .unwrap_or(true);
        let scale = locked.buffer_scale().max(1) as f32;
        let u = crop.loc.x as f32 * scale / size.w as f32;
        let v = crop.loc.y as f32 * scale / size.h as f32;
        let uv = [
            u,
            v,
            (crop.size.w as f32 * scale / size.w as f32).min(1.0 - u),
            (crop.size.h as f32 * scale / size.h as f32).min(1.0 - v),
        ];
        Some((
            id,
            texture.clone(),
            size.w as u32,
            size.h as u32,
            alpha,
            texture.is_y_inverted(),
            uv,
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::wayland_udev::compositor::{
        XDG_POPUP_WINDOW_ID_PREFIX, headless_render::HeadlessSmithayGles, popup_surface_id,
    };
    use crate::backend::wayland_udev::image_copy_capture::{
        authority_tests::{App, sized_shm_buffer_file},
        popup_tests::Popup,
        wire_test_client::Server,
    };
    use smithay::backend::renderer::ExportMem;
    use smithay::reexports::wayland_server::Resource;

    #[test]
    fn popup_crop_keeps_only_visible_pixels_at_their_surface_coordinates() {
        let desktop = Rectangle::from_size((1920, 1080).into());
        let geometry = Rectangle::new((-20, 1000).into(), (i32::MAX, 600).into());
        let tree = Rectangle::new((-25, 990).into(), (300, 175).into());
        let crop = popup_crop(desktop, geometry, tree, tree.loc).unwrap();
        assert_eq!(crop, Rectangle::new((25, 10).into(), (275, 80).into()));
        assert_eq!(tree.loc + crop.loc, (0, 1000).into());
        let huge = Rectangle::new((-200, -300).into(), (i32::MAX, i32::MAX).into());
        let crop = popup_crop(desktop, huge, huge, (10, 20).into()).unwrap();
        assert_eq!(crop, Rectangle::new((-10, -20).into(), desktop.size));
        let offscreen = Rectangle::new((1920, 10).into(), (240, 60).into());
        assert!(popup_crop(desktop, offscreen, huge, offscreen.loc).is_none());
        let empty = Rectangle::new((20, 10).into(), (0, 0).into());
        assert!(popup_crop(desktop, huge, empty, empty.loc).is_none());
    }

    #[test]
    fn popup_textures_use_server_identity_across_independent_clients() {
        let mut server = Server::new();
        let mut new_window = || {
            let mut app = App::with_size_color(&mut server, [255; 4], 80, 60);
            let popup = Popup::new(
                &mut server,
                &mut app.client,
                app.xdg,
                (4, 5, 20, 12),
                [255; 4],
            );
            let root = server
                .state
                .popup_rects_for_toplevel(app.window)
                .remove(0)
                .0;
            (app, popup, root)
        };
        let (_a, _one, first) = new_window();
        let (_b, _two, second) = new_window();
        assert_eq!(first.id().protocol_id(), second.id().protocol_id());
        let first_id = popup_surface_id(&first);
        assert_eq!(popup_surface_id(&first), first_id);
        assert_ne!(popup_surface_id(&second), first_id);
    }

    #[test]
    fn scaled_popup_uvs_and_composited_children_follow_window_geometry() {
        let Some(mut gl) = HeadlessSmithayGles::new() else {
            return;
        };
        let mut server = Server::new();
        let mut app = App::with_size_color(&mut server, [255; 4], 80, 60);
        let popup = Popup::new(
            &mut server,
            &mut app.client,
            app.xdg,
            (4, 5, 20, 12),
            [255; 4],
        );
        let root = server
            .state
            .popup_rects_for_toplevel(app.window)
            .remove(0)
            .0;
        let c = &mut app.client;
        let (buffer, _file) = sized_shm_buffer_file(&mut server, c, [0, 0, 255, 255], 48, 28);
        c.request(popup.surface, 8, &[2]);
        c.request(popup.xdg, 3, &[2, 1, 20, 12]);
        c.request(popup.surface, 1, &[buffer, 0, 0]);
        c.request(popup.surface, 6, &[]);
        server.roundtrip();
        let id = XDG_POPUP_WINDOW_ID_PREFIX | popup_surface_id(&root);
        let mut cache = OffscreenCache::new();
        let crop = Rectangle::new(
            server.state.surface_window_geometry_loc(&root),
            (20, 12).into(),
        );
        assert_eq!(crop.loc, (2, 1).into());
        let (_, _, w, h, _, _, uv) =
            import_popup(&mut gl.renderer, &mut cache, id, &root, crop).unwrap();
        assert_eq!((w, h), (48, 28));
        assert_eq!(uv, [4. / 48., 2. / 28., 40. / 48., 24. / 28.]);
        assert!(cache.is_empty());

        let compositor = c.bind("wl_compositor", 6);
        let subcompositor = c.bind("wl_subcompositor", 1);
        let child = c.new_id();
        c.request(compositor, 0, &[child]);
        let sub = c.new_id();
        c.request(subcompositor, 1, &[sub, child, popup.surface]);
        c.request(sub, 1, &[6, 1]);
        let (buf, _backing) = sized_shm_buffer_file(&mut server, c, [0, 255, 0, 255], 6, 12);
        c.request(child, 1, &[buf, 0, 0]);
        c.request(child, 6, &[]);
        c.request(popup.surface, 6, &[]);
        server.roundtrip();
        let mut read = || {
            let (_, texture, w, h, _, _, uv) =
                import_popup(&mut gl.renderer, &mut cache, id, &root, crop).unwrap();
            assert_eq!((w, h), (20, 12));
            assert_eq!(uv, [0., 0., 1., 1.]);
            let mapping = gl
                .renderer
                .copy_texture(
                    &texture,
                    Rectangle::from_size((20, 12).into()),
                    Fourcc::Abgr8888,
                )
                .unwrap();
            gl.renderer.map_texture(&mapping).unwrap().to_vec()
        };
        let pixels = read();
        for (x, pixel) in pixels.chunks_exact(4).take(20).enumerate() {
            assert_eq!(
                pixel,
                if (4..10).contains(&x) {
                    [0, 255, 0, 255]
                } else {
                    [255, 0, 0, 255]
                }
            );
        }
        c.request(child, 1, &[0, 0, 0]);
        c.request(child, 6, &[]);
        c.request(popup.surface, 6, &[]);
        server.roundtrip();
        assert_eq!(read(), [255, 0, 0, 255].repeat(20 * 12));
    }
}
