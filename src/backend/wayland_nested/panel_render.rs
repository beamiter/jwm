//! Nested hosts share the desktop's text, control, placement and hit plans.
//! A panel-sized premultiplied buffer is uploaded only when its contents
//! change. The compositor moves that buffer, leaving live previews separate.
#[path = "panel_canvas.rs"]
mod canvas;
#[path = "panel_caret.rs"]
mod caret;
#[path = "panel_grids.rs"]
mod grids;
#[path = "panel_motion.rs"]
mod motion;
#[path = "overview.rs"]
pub(crate) mod overview;
#[path = "pair_divider.rs"]
pub(crate) mod pair_divider;
#[path = "snap.rs"]
pub(crate) mod snap;

use super::{Builder, JwmWaylandState, NestedElement, PanelState, workspace_preview};
use crate::backend::{
    api::{CompositorRect, SystemUiButton, SystemUiOverlay},
    common_define::WindowId,
    compositor_common::{
        dynamic_island::{IslandDock, RowHighlight},
        panel_scale::PanelSpace,
        panel_text, row_icons, switcher_cards,
        system_ui_panel::{self as panel, HitGeometry, Rect},
        tags_grid,
        ui_theme::{self, UiPalette},
        wallpaper_decode,
    },
};
use crate::config::{CONFIG, Config};
use canvas::{Canvas, Labels, dimensions, pixmap};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Color32F,
            element::{
                Id, Kind,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::SolidColorRenderElement,
            },
        },
    },
    utils::{Physical, Rectangle, Transform},
};
use std::{
    sync::{Arc, mpsc::TryRecvError},
    time::Instant,
};
use tiny_skia::Pixmap;

pub(super) type PanelHit = (
    u64,
    HitGeometry,
    Option<PanelSpace>,
    panel_text::QueryLayout,
);

#[derive(Default)]
struct Artwork {
    rows: Option<Arc<[Option<String>]>>,
    icons: row_icons::RowIconCache<Arc<Pixmap>>,
    preview: Option<wallpaper_decode::DeferredWallpaperLoad>,
    wallpaper: Option<Pixmap>,
}

impl Artwork {
    fn update(&mut self, overlay: &SystemUiOverlay, old: Option<&SystemUiOverlay>) -> bool {
        if overlay.locked {
            *self = Self::default();
            return false;
        }
        let next = row_icons::icons_for(&overlay.items);
        let changed = self.rows.is_some() != next.is_some()
            || panel_text::icon_band_changes_text(
                Some(overlay),
                self.rows.as_deref(),
                next.as_deref(),
                |key| self.icons.get(key).is_some(),
            );
        self.rows = next;
        self.icons.sync(self.rows.as_deref().unwrap_or_default());
        if old.and_then(|o| o.side_preview.as_ref().map(|p| (p, o.side_preview_second)))
            != overlay
                .side_preview
                .as_ref()
                .map(|p| (p, overlay.side_preview_second))
        {
            self.wallpaper = None;
            self.preview = overlay
                .side_preview
                .as_deref()
                .map(|path| wallpaper_decode::load_preview(path, overlay.side_preview_second));
        }
        changed
    }

    fn insert_icon(
        &mut self,
        overlay: &SystemUiOverlay,
        key: String,
        bitmap: Pixmap,
    ) -> panel_text::IconChange {
        let change = panel_text::icon_change(
            Some(overlay),
            self.rows.as_deref(),
            &key,
            self.icons.eviction_candidate(&key),
        );
        self.icons.insert_texture(key, Arc::new(bitmap));
        change
    }

    fn poll(&mut self, overlay: &SystemUiOverlay) -> panel_text::IconChange {
        let mut changed = panel_text::IconChange::default();
        if let Some(request) = self.preview.as_ref() {
            match request.try_recv() {
                Ok(data) => {
                    self.preview = None;
                    self.wallpaper = pixmap((data.rgba.to_vec(), data.width, data.height));
                    changed.redraw = true;
                    changed.text = true;
                }
                Err(TryRecvError::Disconnected) => self.preview = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        for (key, image) in self.icons.drain_completed() {
            if let Some(bitmap) = pixmap((image.rgba, image.width, image.height)) {
                let update = self.insert_icon(overlay, key, bitmap);
                changed.redraw |= update.redraw;
                changed.text |= update.text;
            } else {
                self.icons.mark_missed(&key);
            }
        }
        changed
    }

    fn icon(&self, row: usize) -> Option<&Pixmap> {
        self.icons
            .get(self.rows.as_ref()?.get(row)?.as_deref()?)
            .map(Arc::as_ref)
    }
}

fn sheet_buffer(pixels: &Pixmap) -> MemoryRenderBuffer {
    MemoryRenderBuffer::from_slice(
        pixels.data(),
        Fourcc::Abgr8888,
        (pixels.width() as i32, pixels.height() as i32),
        1,
        Transform::Normal,
        None,
    )
}

/// A static raster shared by live overview captions and snap controls.
/// Smithay moves the uploaded image without rerasterizing each frame.
struct Image {
    buffer: MemoryRenderBuffer,
    size: [f32; 2],
}

impl Image {
    fn from_rgba(bitmap: (Vec<u8>, u32, u32)) -> Option<Self> {
        pixmap(bitmap).as_ref().map(Self::new)
    }

    fn new(image: &tiny_skia::Pixmap) -> Self {
        Self {
            buffer: sheet_buffer(image),
            size: [image.width() as f32, image.height() as f32],
        }
    }

    fn draw(&self, b: &mut Builder<'_>, [x, y, w, h]: Rect, alpha: f32) {
        let size =
            smithay::utils::Size::<i32, Physical>::from((w.round() as i32, h.round() as i32));
        if size.is_empty() {
            return;
        }
        if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
            b.renderer,
            (x.round() as f64, y.round() as f64),
            &self.buffer,
            Some(alpha),
            None,
            Some(size.to_f64().to_logical(b.scale).to_i32_round()),
            Kind::Unspecified,
        ) {
            b.frame.elements.push(NestedElement::Memory(element));
        }
    }
}

struct WorkspaceGrid {
    panel: Rect,
    foreground: MemoryRenderBuffer,
    tiles: Vec<workspace_preview::Tile>,
}

struct SwitcherStrip {
    foreground: MemoryRenderBuffer,
    previews: Vec<workspace_preview::Tile>,
    indicator: Rect,
}

struct Sheet {
    caret_lit: bool,
    caret_patch: Option<caret::CaretPatch>,
    switcher: Option<SwitcherStrip>,
    workspace: Option<WorkspaceGrid>,
    card: Rect,
    buffer: MemoryRenderBuffer,
    pixels: smithay::utils::Size<i32, Physical>,
    origin: [f32; 2],
    hit: Option<HitGeometry>,
    preview: Option<(WindowId, Rect)>,
}

#[derive(Default)]
pub(super) struct PanelRenderer {
    labels: Labels,
    query: panel_text::QueryLayout,
    art: Artwork,
    previous: Option<Arc<SystemUiOverlay>>,
    bar: Option<Rect>,
    config: Option<Arc<Config>>,
    physical: Rect,
    revision: u64,
    width_floor: f32,
    sheet: Option<Sheet>,
    card_background: canvas::CardBackground,
    motion: motion::Motion,
    switcher_highlight: RowHighlight,
    last_card: Rect,
    solid: bool,
    blurred: bool,
    backdrop: super::panel_blur::Backdrop,
    ghost: Option<MemoryRenderBuffer>,
    animating: bool,
    caret: panel_text::CaretClock,
    scrim: Option<(Id, [f32; 4])>,
}

impl PanelRenderer {
    pub(super) fn clear(&mut self) {
        if self.previous.is_some() || self.animating || self.ghost.is_some() {
            self.motion.clear();
            *self = Self::default();
        }
    }

    pub(super) fn needs_frame(&self) -> bool {
        self.animating
            || self.art.icons.has_pending()
            || self.art.preview.is_some()
            || self.caret.due(Instant::now())
            || self
                .config
                .as_ref()
                .is_some_and(|c| !Arc::ptr_eq(c, &CONFIG.load()))
    }

    fn status_bar(
        output: &smithay::output::Output,
        clients: &JwmWaylandState,
        name: &str,
    ) -> Option<Rect> {
        if name.is_empty() {
            return None;
        }
        let bar = |win| {
            clients
                .window_app_id
                .get(win)
                .is_some_and(|id| id.contains(name))
                || clients
                    .window_title
                    .get(win)
                    .is_some_and(|title| title == name)
        };
        let layers = smithay::desktop::layer_map_for_output(output);
        for surface in layers.layers() {
            use smithay::reexports::wayland_server::Resource;
            if (surface.namespace().contains(name)
                || clients
                    .surface_to_window
                    .get(&surface.wl_surface().id())
                    .is_some_and(bar))
                && let Some(placement) = crate::backend::wayland::layer::placement(
                    &layers,
                    surface,
                    output.current_scale().fractional_scale(),
                )
            {
                let rect = placement.bounds;
                return Some([
                    rect.loc.x as f32,
                    rect.loc.y as f32,
                    rect.size.w as f32,
                    rect.size.h as f32,
                ]);
            }
        }
        // Some bars are ordinary or XWayland surfaces, outside layer-shell.
        clients
            .mapped_windows
            .iter()
            .filter(|win| bar(win))
            .find_map(|win| {
                let geo = clients.nested_drawing_geometry(*win)?;
                Some([geo.x as f32, geo.y as f32, geo.w as f32, geo.h as f32])
            })
    }

    pub(super) fn append(
        &mut self,
        b: &mut Builder<'_>,
        state: &PanelState,
        clients: &JwmWaylandState,
        size: (i32, i32),
        desktop_start: usize,
    ) {
        let Some(overlay) = state.overlay.as_deref() else {
            self.dismiss(b, size);
            return;
        };
        self.ghost = None;
        let frame_start = Instant::now();
        let config = CONFIG.load_full();
        let ui = ui_theme::palette();
        let physical = overlay.effective_viewport(size.0, size.1);
        let special = overlay.tags_grid.is_some() || overlay.filmstrip.is_some();
        let solid = overlay.locked || overlay.solid_control_center(config.control_center_solid());
        let blurred = self.backdrop.prepare(
            b,
            desktop_start,
            size,
            ui.glass.filter(|_| overlay.filmstrip.is_none() && !solid),
        );
        let scale = if overlay.locked || special {
            1.
        } else {
            PanelSpace::for_viewport(physical, overlay.content_scale)
                .map_or(1., |space| space.scale())
        };
        let viewport = [0., 0., physical[2] / scale, physical[3] / scale];
        let geometry_changed = self.physical != physical
            || self
                .config
                .as_ref()
                .is_none_or(|c| !Arc::ptr_eq(c, &config))
            || self.previous.as_ref().is_none_or(|o| {
                o.content_scale != overlay.content_scale
                    || o.locked != overlay.locked
                    || o.filmstrip.is_some() != overlay.filmstrip.is_some()
                    || o.tags_grid.is_some() != overlay.tags_grid.is_some()
            });
        let bar = if special || overlay.locked {
            None
        } else {
            Self::status_bar(b.output, clients, config.status_bar_name()).and_then(|bar| {
                PanelSpace::new(physical.map(f64::from), f64::from(scale))
                    .map(|space| space.rect_to_local(bar))
            })
        };
        let changed = self.revision != state.revision
            || geometry_changed
            || bar != self.bar
            || self.blurred != blurred;
        self.blurred = blurred;
        self.solid = solid;
        let old = self.previous.as_deref();
        let row_text_changed = changed && self.art.update(overlay, old);
        let artwork = self.art.poll(overlay);
        let repaint = changed || artwork.redraw || self.sheet.is_none();
        let now = Instant::now();
        let blink = !repaint
            && self.caret.due(now)
            && self
                .sheet
                .as_mut()
                .is_none_or(|sheet| !sheet.advance_caret(&mut self.caret, now));
        if repaint || blink {
            if geometry_changed
                || old.is_none_or(|o| o.panel_identity() != overlay.panel_identity())
            {
                self.width_floor = 0.;
            }
            let (full, detail) = panel_text::invalidations(
                old,
                Some(overlay),
                geometry_changed || row_text_changed || artwork.text,
            );
            if full || detail || self.query.needs_scroll(overlay) {
                for (slot, data) in panel_text::updates(
                    overlay,
                    viewport,
                    scale,
                    self.art.rows.as_deref(),
                    |key| self.art.icons.get(key).is_some(),
                    (full, detail),
                    &mut self.query,
                ) {
                    self.labels[slot] = pixmap(data);
                }
            }
            self.caret.reset_on_edit(old, Some(overlay));
            let painter = Painter {
                solid,
                blurred,
                overlay,
                state,
                ui,
                scale,
                viewport,
                labels: &self.labels,
                query: &self.query,
                art: &self.art,
                style: panel::ControlStyle {
                    ui,
                    accent: ui.panel_accent(UiPalette::configured_accent(&config)),
                    opacity: 1.,
                },
            };
            let background = if special
                || overlay.locked
                || overlay.switcher.is_some()
                || overlay.side_preview.is_some()
            {
                self.card_background = Default::default();
                None
            } else {
                Some(&mut self.card_background)
            };
            let previous = self
                .sheet
                .as_mut()
                .filter(|_| blink && !overlay.locked && overlay.password_prompt.is_none());
            self.sheet = painter.compose(
                &mut self.width_floor,
                bar,
                &mut self.caret,
                background,
                previous,
            );
            self.bar = bar;
            self.revision = state.revision;
            self.physical = physical;
            self.config = Some(config.clone());
            self.previous.clone_from(&state.overlay);
        }

        let card = self.sheet.as_ref().map_or([0.; 4], |s| {
            let [x, y, w, h] = s.card;
            [
                physical[0] + x * scale,
                physical[1] + y * scale,
                w * scale,
                h * scale,
            ]
        });
        let pose = self.motion.show(
            frame_start,
            Instant::now(),
            overlay,
            config.motion_enabled(),
        );
        self.animating = pose.animating;
        if overlay.switcher.is_none() {
            self.switcher_highlight.reset();
        }
        let opacity = pose.alpha;
        let dy = pose.offset_y.round().max(-card[1]);
        self.last_card = [card[0], card[1] + dy, card[2], card[3]];
        let origin = [physical[0], physical[1] + dy];
        let space = PanelSpace::new(
            [origin[0], origin[1], physical[2], physical[3]].map(f64::from),
            f64::from(scale),
        );
        if let Some(sheet) = &self.sheet {
            let output_scale = b.scale;
            let upload = |renderer: &mut smithay::backend::renderer::gles::GlesRenderer,
                          buffer: &MemoryRenderBuffer| {
                MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    (
                        f64::from(sheet.origin[0] + origin[0]),
                        f64::from(sheet.origin[1] + origin[1]),
                    ),
                    buffer,
                    Some(if solid { 1. } else { opacity }),
                    // The card was already rasterized at the desired pixel
                    // density. Keep the full texture as the source and let
                    // Smithay apply the output scale only to its destination.
                    Some(Rectangle::from_size(
                        (f64::from(sheet.pixels.w), f64::from(sheet.pixels.h)).into(),
                    )),
                    Some(
                        sheet
                            .pixels
                            .to_f64()
                            .to_logical(output_scale)
                            .to_i32_round(),
                    ),
                    Kind::Unspecified,
                )
            };
            if let Ok(element) = upload(b.renderer, &sheet.buffer) {
                if !overlay.locked
                    && let Some(strip) = &sheet.switcher
                    && let Ok(top) = upload(b.renderer, &strip.foreground)
                {
                    // The live trees sit below the static key labels. Only
                    // the small accent marker travels between fixed targets.
                    let marker = self.switcher_highlight.advance_panel(
                        Instant::now(),
                        strip.indicator,
                        config.motion_enabled(),
                        true,
                    );
                    self.animating |= self.switcher_highlight.animating(strip.indicator);
                    let [x, y, w, h] = marker;
                    let [r, g, blue, a] = ui.panel_accent(UiPalette::configured_accent(&config));
                    let a = a * opacity;
                    b.frame
                        .elements
                        .push(NestedElement::Solid(SolidColorRenderElement::new(
                            Id::new(),
                            Rectangle::new(
                                (
                                    (origin[0] + x * scale).round() as i32,
                                    (origin[1] + y * scale).round() as i32,
                                )
                                    .into(),
                                ((w * scale).round() as i32, (h * scale).round() as i32).into(),
                            ),
                            0usize,
                            Color32F::new(r * a, g * a, blue * a, a),
                            Kind::Unspecified,
                        )));
                    b.frame.elements.push(NestedElement::Memory(top));
                    workspace_preview::append(b, clients, &strip.previews, origin, opacity);
                }
                if !overlay.locked
                    && let Some(workspace) = &sheet.workspace
                    && let Ok(top) = upload(b.renderer, &workspace.foreground)
                {
                    b.frame.elements.push(NestedElement::Memory(top));
                    workspace_preview::append(b, clients, &workspace.tiles, origin, opacity);
                }
                if !overlay.locked
                    && let Some((window, [x, y, w, h])) = sheet.preview
                    && let Some((elements, surface)) = crate::backend::wayland::preview::render_at(
                        b.renderer,
                        clients,
                        window,
                        CompositorRect::new(
                            origin[0] + x * scale,
                            origin[1] + y * scale,
                            w * scale,
                            h * scale,
                        ),
                    )
                {
                    b.track(&surface);
                    b.frame
                        .elements
                        .extend(elements.into_iter().map(NestedElement::Preview));
                }
                b.frame.elements.push(NestedElement::Memory(element));
                if blurred
                    && let Some(glass) = ui.glass
                    && let Some(backdrop) = self.backdrop.element(
                        b,
                        sheet.workspace.as_ref().map_or(self.last_card, |grid| {
                            let [x, y, w, h] = grid.panel;
                            [origin[0] + x, origin[1] + y, w, h]
                        }),
                        ui.panel_radius * scale,
                        glass,
                        ui.scrim[3] * opacity,
                    )
                {
                    b.frame.elements.push(NestedElement::Glass(backdrop));
                }
                b.frame.panel_hit = sheet
                    .hit
                    .map(|geometry| (state.revision, geometry, space, self.query.clone()));
            }
        }
        let mut color = UiPalette::faded(ui.scrim, opacity);
        if overlay.locked {
            color = ui.lock_backdrop;
            color[3] = 1.;
        }
        self.append_scrim(b, physical, color);
    }

    fn dismiss(&mut self, b: &mut Builder<'_>, size: (i32, i32)) {
        if self.previous.is_none() && !self.animating {
            return;
        }
        let config = CONFIG.load();
        let ui = ui_theme::palette();
        let viewport = self.physical;
        let pose = self.motion.dismiss(
            Instant::now(),
            config.motion_enabled(),
            self.last_card,
            viewport,
            self.solid,
        );
        // Retire all content at the first close frame. The shrinking shell
        // below is freshly painted and cannot retain a label or client image.
        if self.previous.take().is_some() {
            self.sheet = None;
            self.labels = Default::default();
            self.query = Default::default();
            self.caret = Default::default();
            self.art = Artwork::default();
            self.card_background = Default::default();
            self.config = None;
            self.blurred = false;
            self.backdrop.retire();
            self.switcher_highlight.reset();
            self.width_floor = 0.;
        }
        self.animating = pose.animating;
        let Some((rect, alpha, scrim)) = pose.dismiss else {
            self.ghost = None;
            self.scrim = None;
            return;
        };
        if viewport[0] + viewport[2] > size.0 as f32 || viewport[1] + viewport[3] > size.1 as f32 {
            self.clear();
            return;
        }
        let [x, y, w, h] = rect;
        let [_, _, cw, ch] = self.last_card;
        if self.ghost.is_none()
            && let Some(mut canvas) = Canvas::new([0., 0., cw, ch], 1., &self.labels)
        {
            canvas.surface(
                [0., 0., cw, ch],
                ui,
                ui.panel_accent(UiPalette::configured_accent(&config)),
                self.solid,
                false,
            );
            let pixels = canvas.pixels;
            self.ghost = Some(MemoryRenderBuffer::from_slice(
                pixels.data(),
                Fourcc::Abgr8888,
                (pixels.width() as i32, pixels.height() as i32),
                1,
                Transform::Normal,
                None,
            ));
        }
        if let Some(ghost) = &self.ghost
            && let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                b.renderer,
                (f64::from(x), f64::from(y)),
                ghost,
                Some(alpha),
                Some(Rectangle::from_size((f64::from(cw), f64::from(ch)).into())),
                Some(
                    (
                        (w as f64 / b.scale.x).round().max(1.) as i32,
                        (h as f64 / b.scale.y).round().max(1.) as i32,
                    )
                        .into(),
                ),
                Kind::Unspecified,
            )
        {
            b.frame.elements.push(NestedElement::Memory(element));
        }
        self.append_scrim(b, viewport, UiPalette::faded(ui.scrim, scrim));
    }

    fn append_scrim(&mut self, b: &mut Builder<'_>, physical: Rect, color: Rect) {
        if self.scrim.as_ref().is_none_or(|(_, prior)| *prior != color) {
            self.scrim = Some((Id::new(), color));
        }
        let [x, y, w, h] = physical.map(|v| v.round() as i32);
        b.frame
            .elements
            .push(NestedElement::Solid(SolidColorRenderElement::new(
                self.scrim.as_ref().unwrap().0.clone(),
                Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into()),
                0usize,
                Color32F::new(
                    color[0] * color[3],
                    color[1] * color[3],
                    color[2] * color[3],
                    color[3],
                ),
                Kind::Unspecified,
            )));
    }
}

struct Painter<'a> {
    solid: bool,
    blurred: bool,
    overlay: &'a SystemUiOverlay,
    state: &'a PanelState,
    ui: &'a UiPalette,
    style: panel::ControlStyle<'a>,
    scale: f32,
    viewport: Rect,
    labels: &'a Labels,
    query: &'a panel_text::QueryLayout,
    art: &'a Artwork,
}

impl Painter<'_> {
    fn switcher(&self, geo: &switcher_cards::Geometry) -> Option<Sheet> {
        let data = self.overlay.switcher.as_ref()?;
        let [x, y, w, h] = geo.panel;
        let bounds = panel::clip_rect([x - 24., y - 24., w + 48., h + 56.], self.viewport)?;
        let mut base = Canvas::new(bounds, self.scale, self.labels)?;
        let mut top = Canvas::new(bounds, self.scale, self.labels)?;
        base.surface(geo.panel, self.ui, self.style.accent, false, self.blurred);
        for control in geo.controls(
            self.overlay,
            &self.style,
            self.state.hovered,
            self.state.buttons,
        ) {
            base.control(control);
        }
        for control in geo.foreground(self.overlay, &self.style) {
            top.control(control);
        }
        // Empty search has no preview strip or selection marker. Paint its
        // labels on the panel itself so the query remains visible.
        if geo.cards.is_empty() {
            base.label(2, x, y, Some(geo.panel));
        } else {
            top.label(2, x, y, Some(geo.panel));
        }
        let mut previews = Vec::with_capacity(geo.cards.len());
        for (card, entry) in geo.cards.iter().zip(&data.cards) {
            let Some(window) = entry.window else { continue };
            if let Some(icon) = self.art.icon(card.index) {
                top.picture(icon, card.icon, Some(card.rect));
                if entry.minimized {
                    let [x, y, w, h] = card.preview;
                    let edge = (h * 0.42).min(w * 0.5).min(72.);
                    base.picture(
                        icon,
                        [x + (w - edge) * 0.5, y + (h - edge) * 0.5, edge, edge],
                        Some(card.preview),
                    );
                }
            }
            previews.push(workspace_preview::Tile::switcher(
                window,
                card.preview,
                self.scale,
                entry.minimized,
            ));
        }
        Some(Sheet {
            caret_lit: false,
            caret_patch: None,
            card: geo.panel,
            origin: base.origin,
            workspace: None,
            pixels: (base.pixels.width() as i32, base.pixels.height() as i32).into(),
            buffer: sheet_buffer(&base.pixels),
            hit: Some(HitGeometry::for_switcher(geo)),
            preview: None,
            switcher: self
                .overlay
                .selected
                .and_then(|index| geo.indicator(index))
                .map(|indicator| SwitcherStrip {
                    foreground: sheet_buffer(&top.pixels),
                    previews,
                    indicator,
                }),
        })
    }

    fn compose(
        &self,
        floor: &mut f32,
        bar: Option<Rect>,
        caret: &mut panel_text::CaretClock,
        background: Option<&mut canvas::CardBackground>,
        previous: Option<&mut Sheet>,
    ) -> Option<Sheet> {
        let overlay = self.overlay;
        if let Some(geo) = overlay.switcher_geometry(self.viewport) {
            return self.switcher(&geo);
        }
        let dims = |slot| dimensions(self.labels, slot, self.scale);
        let picker = panel_text::PickerLabels::new(&dims);
        let footer_kind = panel::FooterKind::for_overlay(overlay);
        let buttons = std::array::from_fn(|i| dims(panel_text::BUTTON_START + i));
        let query = dims(1);
        let trailing = dims(panel_text::TRAILING);
        let viewport = self.viewport;
        let sizes = panel::SectionSizes {
            title: dims(0),
            query: (
                panel_text::field_width(overlay, query.0, trailing.0),
                query.1,
            ),
            items: (dims(2).0 + picker.reserved_width(), dims(2).1),
            row_icons: if self.art.rows.is_some() && overlay.hub().is_none() {
                panel::row_icon_slot(viewport[2])
            } else {
                0.
            },
            hint: footer_kind.size(buttons).unwrap_or_else(|| dims(3)),
        };
        let panes = panel::PickerPanes::new(overlay, viewport);
        let visible =
            panel::visible_section_sizes(sizes, overlay.items.len(), overlay.list_viewport);
        let (w, h) = panes.target_size(&visible, viewport[2], *floor);
        *floor = w;
        let card = if overlay.locked {
            let [x, y] = panel::lock_card_origin(viewport, w, h);
            [x, y, w, h]
        } else {
            IslandDock::for_bar(bar, viewport).contained_rect(w, h, 0.)
        };
        let special = overlay.filmstrip.is_some() || overlay.tags_grid.is_some();
        let side = (!overlay.locked && self.art.wallpaper.is_some())
            .then(|| panel::side_preview_frame(card, viewport))
            .flatten();
        let [x, y, w, h] = card;
        let grid = overlay
            .tags_grid
            .as_ref()
            .filter(|_| !overlay.locked && overlay.filmstrip.is_none());
        let workspace_geometry =
            grid.map(|g| tags_grid::grid_geometry(viewport, g.cells.len(), g.cols));
        let bounds = if let Some(geometry) = &workspace_geometry {
            // Both transparent layers need only cover the panel and shadow.
            let [x, y, w, h] = geometry.panel;
            panel::clip_rect([x - 24., y - 24., w + 48., h + 56.], viewport)?
        } else if special || side.is_some() {
            viewport
        } else {
            panel::clip_rect([x - 24., y - 24., w + 48., h + 56.], viewport)?
        };
        let mut canvas = Canvas::new(bounds, self.scale, self.labels)?;
        let mut hit = None;
        let mut preview = None;
        let mut caret_lit = false;
        let mut workspace = None;
        if special {
            grids::draw(
                &mut canvas,
                overlay,
                viewport,
                self.ui,
                self.style.accent,
                workspace_geometry.as_ref(),
                self.blurred,
            );
            if let (Some(grid), Some(geometry)) = (grid, workspace_geometry) {
                let mut top = Canvas::new(bounds, self.scale, self.labels)?;
                grids::foreground(&mut top, overlay, &geometry, self.ui, self.style.accent);
                workspace = Some(WorkspaceGrid {
                    panel: geometry.panel,
                    tiles: workspace_preview::tiles(grid, &geometry),
                    foreground: sheet_buffer(&top.pixels),
                });
            }
        } else {
            if let Some(background) = background {
                background.draw(
                    &mut canvas,
                    card,
                    self.ui,
                    self.style.accent,
                    self.solid,
                    self.blurred,
                );
            } else {
                canvas.surface(card, self.ui, self.style.accent, self.solid, self.blurred);
            }
            if let (Some(frame), Some(image)) = (side, self.art.wallpaper.as_ref()) {
                canvas.surface(frame, self.ui, self.style.accent, self.solid, false);
                canvas.picture(image, frame, None);
            }
            let layout = panes.layout(card, &sizes, overlay, overlay.selected);
            let field = panel_text::SearchField::new(
                &layout,
                overlay,
                &self.style,
                query,
                trailing,
                self.query,
                caret,
            );
            let footer = footer_kind.layout(card, &layout, buttons);
            let labels = picker.layout(&layout, card, &sizes, overlay);
            let image = panel_text::selected_image(
                overlay,
                &layout,
                self.art.rows.as_deref(),
                &self.art.icons,
            );
            let detail = panel_text::Detail::layout(
                &layout,
                overlay,
                &self.style,
                panel_text::Detail::sizes(&dims),
                image.is_some(),
                overlay.launcher_preview().is_some(),
                self.state.buttons,
            );
            if let Some((month, origin)) = overlay.calendar.zip(layout.items) {
                for control in month.controls(origin, &self.style, self.state.buttons) {
                    canvas.control(control);
                }
            }
            let quiet_bar = overlay
                .quiet_bar
                .as_ref()
                .and_then(|header| header.bar.place(card, &layout, sizes.title));
            if let Some(bar) = quiet_bar {
                for control in bar.controls(&self.style, self.state.buttons) {
                    canvas.control(control);
                }
            }
            let timeline = overlay
                .wallpaper_timeline
                .and_then(|strip| strip.place(card, &layout, sizes.hint));
            if let Some(strip) = timeline {
                for control in strip.controls(&self.style, self.state.buttons) {
                    canvas.control(control);
                }
            }
            let tabs = overlay
                .search_tabs
                .and_then(|tabs| tabs.place(card, &layout, sizes.title));
            if let Some(tabs) = tabs {
                for control in tabs.controls(&self.style, self.state.buttons) {
                    canvas.control(control);
                }
            }
            hit = Some(
                HitGeometry::new(card, &layout, overlay.items.len())
                    .with_timeline(timeline)
                    .with_search_tabs(tabs)
                    .with_clipboard_buttons(detail.clipboard_buttons)
                    .with_quiet_bar(quiet_bar)
                    .with_calendar(overlay.calendar, &layout)
                    .with_query_clear(field.clear)
                    .with_footer_buttons(footer)
                    .with_side_preview(side),
            );
            preview = overlay.launcher_preview().zip(detail.window);
            let hover = self
                .state
                .hovered
                .filter(|row| overlay.selected != Some(*row) && *row < overlay.items.len())
                .and_then(|row| panes.layout(card, &sizes, overlay, Some(row)).selection);
            caret_lit = field.caret.is_some();
            let trailing_pos = field.trailing_pos;
            self.controls(&mut canvas, card, &layout, field, footer, hover);
            for control in labels
                .keycaps(&self.style)
                .chain(detail.controls.into_iter().flatten())
            {
                canvas.control(control);
            }
            let cutouts = self.accessories(&mut canvas, card, &layout, picker.reserved_width());
            let pair = |[x, y]: [f32; 2]| (x, y);
            let positions = [
                Some(pair(layout.title)),
                layout.query_text.map(pair),
                layout.items.map(pair),
                layout.hint.filter(|_| footer.is_none()).map(pair),
                trailing_pos,
            ];
            let actions = footer.map_or([None; 3], |f| f.positions(buttons));
            for (slot, pos) in positions
                .into_iter()
                .chain(actions)
                .chain(labels.positions)
                .chain(detail.positions)
                .enumerate()
            {
                let Some((x, y)) = pos else { continue };
                if slot == 2 {
                    let (w, h) = dims(2);
                    for ([px, py], clip) in layout.texture_passes() {
                        if overlay.hub().is_none() {
                            for mask in panel::control_text_clips([px, py, w, h], clip, cutouts) {
                                canvas.label(slot, px, py, mask);
                            }
                        } else {
                            canvas.label(slot, px, py, clip);
                        }
                    }
                } else {
                    canvas.label(
                        slot,
                        x,
                        y,
                        if slot == panel_text::ROW_LABELS {
                            labels.clip
                        } else {
                            None
                        },
                    );
                }
            }
            if let (Some(rect), Some(image)) = (detail.image, image.as_deref()) {
                canvas.picture(image, rect, None);
            }
            self.icons(&mut canvas, &layout);
        }
        let pixels = canvas.pixels;
        let (buffer, caret_patch) = match caret::CaretPatch::capture(
            previous.filter(|s| s.card == card && s.origin == canvas.origin),
            &pixels,
            caret_lit,
        ) {
            Some((buffer, patch)) => (buffer, Some(patch)),
            None => (sheet_buffer(&pixels), None),
        };
        Some(Sheet {
            caret_lit,
            caret_patch,
            switcher: None,
            card: if special { [0.; 4] } else { card },
            pixels: (pixels.width() as i32, pixels.height() as i32).into(),
            buffer,
            workspace,
            origin: canvas.origin,
            hit,
            preview,
        })
    }

    fn controls(
        &self,
        c: &mut Canvas,
        card: Rect,
        layout: &panel::PanelContents,
        field: panel_text::SearchField,
        footer: Option<panel::FooterButtons>,
        hover: Option<Rect>,
    ) {
        let ui = self.ui;
        let overlay = self.overlay;
        let style = &self.style;
        let buttons = self.state.buttons;
        let clear = field.clear_control(
            layout,
            style,
            buttons.interaction(SystemUiButton::QueryClear),
        );
        for control in [field.background, clear, field.selection, field.caret]
            .into_iter()
            .flatten()
        {
            c.control(control);
        }
        if let Some(board) = overlay.notices() {
            if let Some(detail) = layout.detail_frame {
                for control in board.controls(card, detail, style, buttons) {
                    c.control(control);
                }
            }
            for control in board.row_controls(layout, style, buttons) {
                c.control(control);
            }
        }
        if let (Some(grid), Some(origin)) = (overlay.hub(), layout.items) {
            for tile in &grid.tiles {
                for control in tile.controls(origin, style).into_iter().flatten() {
                    c.control(control);
                }
            }
        }
        if overlay.control_center && !overlay.locked {
            for rect in layout.section_card_rects(card, &overlay.section_rules, overlay.items.len())
            {
                c.round(
                    rect,
                    panel::selection_radius(layout.row_height) + 2.,
                    UiPalette::faded(ui.field, 0.34),
                    Some(UiPalette::ink(ui.hint_ink, 0.16)),
                );
            }
        }
        let clipped = |rect| match layout.list_clip {
            Some(clip) => panel::clip_rect(rect, clip),
            None => Some(rect),
        };
        if let Some(rect) = hover.and_then(clipped) {
            c.control(style.row(rect, Some(1.)));
        }
        if let Some(rect) = layout.selection.and_then(clipped) {
            c.control(
                style.list_selection(rect, footer.is_none() || overlay.preview_focus.is_none()),
            );
        }
        if let Some(footer) = footer {
            for control in footer.controls(style, buttons) {
                c.control(control);
            }
            if let Some(action) = overlay.preview_focus {
                let ring = style.preview_focus(footer.rects[action.index()]);
                c.shape(
                    ring.rect,
                    ring.radius,
                    [0.; 4],
                    Some((ring.color, ring.width)),
                );
            }
        }
        if let Some(rect) = layout.divider {
            c.round(rect, 0., UiPalette::ink(ui.hint_ink, 0.22), None);
        }
        if let (Some(track), Some(thumb)) = (layout.scroll_track, layout.scroll_thumb) {
            c.round(track, panel::SCROLLBAR_RADIUS, ui.track, None);
            c.round(
                thumb,
                panel::SCROLLBAR_RADIUS,
                UiPalette::ink(ui.item_ink, 0.55),
                None,
            );
        }
    }

    fn accessories(
        &self,
        c: &mut Canvas,
        card: Rect,
        layout: &panel::PanelContents,
        reserved: f32,
    ) -> [Option<Rect>; 5] {
        let mut masks = [None; 5];
        let overlay = self.overlay;
        if overlay.locked {
            return masks;
        }
        let ui = self.ui;
        let accent = self.style.accent;
        for rule in &overlay.section_rules {
            if let Some(rect) = layout.section_rule_rect(card, rule.row, rule.label_width) {
                c.round(rect, 0., UiPalette::ink(ui.hint_ink, 0.26), None);
            }
        }
        for swatch in &overlay.theme_swatches {
            if let Some(rect @ [x, y, w, h]) =
                layout.theme_swatch_rect(card, swatch.row, swatch.label_width, reserved)
            {
                let ring = if swatch.is_current {
                    accent
                } else {
                    UiPalette::ink(ui.hint_ink, 0.32)
                };
                c.round(rect, h * 0.5, swatch.surface, Some(ring));
                c.round([x + 3., y + 3., h - 6., h - 6.], h, swatch.accent, None);
                c.round(
                    [x + h + 2., y + h * 0.44, w - h - 8., 2.],
                    1.,
                    swatch.ink,
                    None,
                );
            }
        }
        for switch in &overlay.switches {
            let Some(mask) = masks[2..].get_mut(usize::from(switch.slot)) else {
                continue;
            };
            let geometry = match overlay.hub() {
                Some(grid) => layout.items.and_then(|p| grid.switch(p, switch.row)),
                None => layout.toggle_switch_glass(card, *switch),
            };
            if let Some(geom) = geometry {
                *mask = Some(geom.ink_cutout);
                let [x, y, w, h] = geom.track;
                c.round(
                    geom.track,
                    h * 0.5,
                    if switch.on { accent } else { ui.track },
                    None,
                );
                let side = h - 4.;
                c.round(
                    [
                        x + if switch.on { w - side - 2. } else { 2. },
                        y + 2.,
                        side,
                        side,
                    ],
                    side * 0.5,
                    ui.control_thumb_fill(),
                    Some(ui.dnd_thumb_edge(switch.on)),
                );
            }
        }
        for (i, rail) in [overlay.brightness_rail, overlay.volume_rail]
            .into_iter()
            .enumerate()
        {
            let Some(rail) = rail else { continue };
            let level = f32::from(rail.percent.min(100)) / 100.;
            let geometry = match overlay.hub() {
                Some(grid) => layout
                    .items
                    .and_then(|p| grid.slider(p, rail.row, level, rail.pressed)),
                None => {
                    layout.control_glass_at_level(card, rail, level, CONFIG.load().motion_enabled())
                }
            };
            if let Some(geom) = geometry {
                masks[i] = Some(geom.ink_cutout);
                let radius = geom.track[3] * 0.5;
                c.round(geom.track, radius, ui.slider_track, None);
                if let Some(fill) = geom.fill {
                    c.round(fill, radius, accent, None);
                }
                c.round(
                    geom.thumb,
                    geom.thumb[3] * 0.5,
                    ui.control_thumb_fill(),
                    Some(ui.dnd_thumb_edge(false)),
                );
            }
        }
        masks
    }

    fn icons(&self, c: &mut Canvas, layout: &panel::PanelContents) {
        let Some(rows) = &self.art.rows else { return };
        for row in 0..rows.len() {
            let Some(icon) = self.art.icon(row) else {
                continue;
            };
            let Some((origin, clip)) = layout.row_origin(row) else {
                continue;
            };
            let rect = if let Some(grid) = self.overlay.hub() {
                let Some((_, tile)) = grid.media().filter(|(i, _)| *i == row) else {
                    continue;
                };
                tile.art_frame(origin)
            } else {
                panel::row_icon_frame(origin, layout.row_height, row, layout.row_icons)
            };
            c.picture(icon, rect, clip);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_icon_arrivals_reuse_plain_labels_and_retain_background_images() {
        let overlay = SystemUiOverlay {
            items: vec![
                "Browser".into(),
                format!("{}Report", row_icons::WINDOW_ROW_GLYPH),
            ],
            ..Default::default()
        };
        let mut art = Artwork {
            rows: Some(Arc::from([Some("app".into()), Some("window".into())])),
            ..Default::default()
        };
        let bitmap = || Pixmap::new(16, 16).unwrap();
        let hidden = art.insert_icon(&overlay, "old".into(), bitmap());
        assert!(!hidden.redraw && !hidden.text);
        let plain = art.insert_icon(&overlay, "app".into(), bitmap());
        assert!(plain.redraw && !plain.text);
        assert!(art.icon(0).is_some() && art.icon(1).is_none());
        let fallback = art.insert_icon(&overlay, "window".into(), bitmap());
        assert!(fallback.redraw && fallback.text);
        assert!(art.icon(1).is_some());
        art.rows = Some(Arc::from([Some("old".into())]));
        assert!(art.icon(0).is_some());
        assert_eq!(art.poll(&overlay), panel_text::IconChange::default());
    }
}
