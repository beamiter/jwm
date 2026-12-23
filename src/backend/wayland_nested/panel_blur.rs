//! GPU-only nested panel backdrop. Repaint the same desktop layers at a
//! reduced resolution before adding the scrim, card, previews and pointer.
//! This uses the same top-left scene coordinates on both nested hosts.
use super::{Builder, NestedElement};
use crate::backend::compositor_common::{system_ui_panel::Rect, ui_theme::GlassParams};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Color32F, Frame, Offscreen, Renderer,
            element::{Element, Id, Kind, RenderElement, texture::TextureRenderElement},
            gles::{
                GlesError, GlesRenderer, GlesTexProgram, GlesTexture, Uniform, UniformName,
                UniformType, element::TextureShaderElement,
            },
            utils::CommitCounter,
        },
    },
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform},
};

type Area = Rectangle<i32, Physical>;
type Extent = Size<i32, Physical>;

/// Translation, cropping, restacking and opacity can change the composite
/// without a client committing a new buffer.
#[derive(PartialEq)]
enum Content {
    // Window borders get a new Smithay ID on each scene traversal. Their
    // pixels depend on color and geometry, independent of that short-lived ID.
    Solid(Color32F),
    Texture(Id, CommitCounter),
}

#[derive(PartialEq)]
struct LayerStamp {
    content: Content,
    geometry: Area,
    src: Rectangle<f64, Buffer>,
    transform: Transform,
    alpha: f32,
}

impl LayerStamp {
    fn new(layer: &NestedElement, scale: Scale<f64>) -> Self {
        Self {
            content: match layer {
                NestedElement::Solid(solid) => Content::Solid(solid.color()),
                _ => Content::Texture(layer.id().clone(), layer.current_commit()),
            },
            geometry: layer.geometry(scale),
            src: layer.src(),
            transform: layer.transform(),
            alpha: layer.alpha(),
        }
    }
}

struct Passes {
    output: Extent,
    size: Extent,
    color: GlesTexture,
    scratch: GlesTexture,
    stamps: Vec<LayerStamp>,
    levels: u32,
}

fn reduced(size: Extent) -> Extent {
    let axis = |v: i32| ((v.max(1) - 1) / 4 + 1).min(1024);
    (axis(size.w), axis(size.h)).into()
}

/// Shared boundaries must round to the same pixel for adjacent surfaces.
fn project(rect: Area, output: Extent, size: Extent) -> Option<Area> {
    let map = |v: i32, src: i32, dst: i32| {
        (f64::from(v) * f64::from(dst) / f64::from(src)).round() as i32
    };
    let x = |v| map(v, output.w, size.w);
    let y = |v| map(v, output.h, size.h);
    let left = x(rect.loc.x);
    let top = y(rect.loc.y);
    let width = x(rect.loc.x.saturating_add(rect.size.w)).saturating_sub(left);
    let height = y(rect.loc.y.saturating_add(rect.size.h)).saturating_sub(top);
    let dst = Area::new((left, top).into(), (width, height).into());
    (!dst.is_empty() && dst.overlaps(Area::from_size(size))).then_some(dst)
}

impl Passes {
    fn new(renderer: &mut GlesRenderer, output: Extent) -> Result<Self, GlesError> {
        let size = reduced(output);
        let mut texture = || {
            Offscreen::<GlesTexture>::create_buffer(
                renderer,
                Fourcc::Abgr8888,
                (size.w, size.h).into(),
            )
        };
        Ok(Self {
            output,
            size,
            color: texture()?,
            scratch: texture()?,
            stamps: Vec::new(),
            levels: 0,
        })
    }

    fn update(
        &mut self,
        renderer: &mut GlesRenderer,
        shader: &GlesTexProgram,
        layers: &[NestedElement],
        scale: Scale<f64>,
        levels: u32,
    ) -> Result<(), GlesError> {
        let stamps = layers.iter().map(|layer| LayerStamp::new(layer, scale));
        if self.levels == levels
            && self.stamps.len() == layers.len()
            && stamps
                .clone()
                .zip(&self.stamps)
                .all(|(next, previous)| next == *previous)
        {
            return Ok(());
        }
        // Recycle the existing allocation. An unsuccessful pass is retired
        // together with its stamps by Backdrop::prepare.
        self.stamps.clear();
        self.stamps.extend(stamps);
        let full = Area::from_size(self.size);
        {
            let mut target = renderer.bind(&mut self.color)?;
            let mut frame = renderer.render(&mut target, self.size, Transform::Normal)?;
            frame.clear(Color32F::new(0., 0., 0., 1.), &[full])?;
            // Reuse already imported surfaces. No second surface traversal,
            // output enter or client frame callback belongs to this pass.
            for (layer, stamp) in layers.iter().zip(&self.stamps).rev() {
                let Some(dst) = project(stamp.geometry, self.output, self.size) else {
                    continue;
                };
                layer.draw(
                    &mut frame,
                    stamp.src,
                    dst,
                    &[Area::from_size(dst.size)],
                    &[],
                    None,
                )?;
            }
            let _ = frame.finish()?;
        }
        let stride = (levels as f32 / 5.).clamp(0.5, 1.4);
        blur_pass(
            renderer,
            shader,
            &self.color,
            &mut self.scratch,
            full,
            [stride / self.size.w as f32, 0.],
        )?;
        blur_pass(
            renderer,
            shader,
            &self.scratch,
            &mut self.color,
            full,
            [0., stride / self.size.h as f32],
        )?;
        self.levels = levels;
        Ok(())
    }
}

fn blur_pass(
    renderer: &mut GlesRenderer,
    shader: &GlesTexProgram,
    source: &GlesTexture,
    dest: &mut GlesTexture,
    area: Area,
    axis: [f32; 2],
) -> Result<(), GlesError> {
    let mut target = renderer.bind(dest)?;
    let mut frame = renderer.render(&mut target, area.size, Transform::Normal)?;
    frame.render_texture_from_to(
        source,
        Rectangle::from_size((f64::from(area.size.w), f64::from(area.size.h)).into()),
        area,
        &[area],
        &[],
        Transform::Normal,
        1.,
        Some(shader),
        &[
            Uniform::new("axis", axis),
            Uniform::new("shape", [0f32; 4]),
            Uniform::new("optics", [0f32; 4]),
            Uniform::new("output_size", [area.size.w as f32, area.size.h as f32]),
        ],
    )?;
    let _ = frame.finish()?;
    Ok(())
}

#[derive(Default)]
pub(super) struct Backdrop {
    shader: Option<GlesTexProgram>,
    passes: Option<Passes>,
    failed: bool,
}

impl Backdrop {
    pub(super) fn retire(&mut self) {
        self.passes = None;
    }

    pub(super) fn prepare(
        &mut self,
        b: &mut Builder<'_>,
        start: usize,
        size: (i32, i32),
        glass: Option<GlassParams>,
    ) -> bool {
        let Some(glass) = glass.filter(|_| !self.failed && size.0 > 0 && size.1 > 0) else {
            self.retire();
            return false;
        };
        if let Err(error) = self.refresh(
            b.renderer,
            &b.frame.elements[start..],
            b.scale,
            size.into(),
            glass.blur_levels,
        ) {
            log::warn!("Nested glass unavailable, using tinted panels: {error:?}");
            self.failed = true;
            self.retire();
            return false;
        }
        true
    }

    fn refresh(
        &mut self,
        renderer: &mut GlesRenderer,
        layers: &[NestedElement],
        scale: Scale<f64>,
        output: Extent,
        levels: u32,
    ) -> Result<(), GlesError> {
        let shader = match self.shader.as_ref() {
            Some(shader) => shader,
            None => self.shader.insert(renderer.compile_custom_texture_shader(
                include_str!("panel_blur.frag"),
                &[
                    UniformName::new("axis", UniformType::_2f),
                    UniformName::new("shape", UniformType::_4f),
                    UniformName::new("optics", UniformType::_4f),
                    UniformName::new("output_size", UniformType::_2f),
                ],
            )?),
        };
        if self.passes.as_ref().is_none_or(|p| p.output != output) {
            self.passes = Some(Passes::new(renderer, output)?);
        }
        self.passes
            .as_mut()
            .unwrap()
            .update(renderer, shader, layers, scale, levels)
    }

    pub(super) fn element(
        &self,
        b: &Builder<'_>,
        card: Rect,
        radius: f32,
        params: GlassParams,
        dim: f32,
    ) -> Option<TextureShaderElement> {
        let passes = self.passes.as_ref()?;
        let [x, y, w, h] = card;
        if w <= 0. || h <= 0. {
            return None;
        }
        let sx = f64::from(passes.size.w) / f64::from(passes.output.w);
        let sy = f64::from(passes.size.h) / f64::from(passes.output.h);
        let crop = Rectangle::new(
            (f64::from(x) * sx, f64::from(y) * sy).into(),
            (f64::from(w) * sx, f64::from(h) * sy).into(),
        );
        let size = (
            (f64::from(w) / b.scale.x).round().max(1.) as i32,
            (f64::from(h) / b.scale.y).round().max(1.) as i32,
        );
        let texture = TextureRenderElement::from_static_texture(
            Id::new(),
            b.renderer.context_id(),
            (f64::from(x), f64::from(y)),
            passes.color.clone(),
            1,
            Transform::Normal,
            // Keep the scene underneath the incoming labels fully diffused.
            // Only the foreground, shadow and dimming wash ease into view.
            Some(1.),
            Some(crop),
            Some(size.into()),
            None,
            Kind::Unspecified,
        );
        Some(TextureShaderElement::new(
            texture,
            self.shader.as_ref()?.clone(),
            vec![
                Uniform::new("axis", [0f32, radius]),
                Uniform::new("shape", card),
                Uniform::new(
                    "optics",
                    [
                        params.saturation,
                        params.luminance * (1. - dim),
                        params.bevel_width,
                        params.refraction,
                    ],
                ),
                Uniform::new(
                    "output_size",
                    [passes.output.w as f32, passes.output.h as f32],
                ),
            ],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn border_cache_tracks_color_and_geometry_without_relying_on_temporary_ids() {
        use smithay::backend::renderer::element::solid::SolidColorRenderElement;
        let border = |x, red| {
            let layer = NestedElement::Solid(SolidColorRenderElement::new(
                Id::new(),
                Area::new((x, 35).into(), (440, 230).into()),
                0usize,
                Color32F::new(red, 0.25, 0.5, 1.),
                Kind::Unspecified,
            ));
            LayerStamp::new(&layer, Scale::from(1.0))
        };
        let first = border(23, 0.5);
        assert!(first == border(23, 0.5));
        assert!(first != border(24, 0.5));
        assert!(first != border(23, 0.2));
    }

    #[test]
    fn reduced_desktop_bounds_and_shared_edges_stay_aligned() {
        let output: Extent = (1281, 801).into();
        let small = reduced(output);
        assert_eq!(small, (321, 201).into());
        let left = project(Area::new((0, 0).into(), (651, 801).into()), output, small).unwrap();
        let right = project(Area::new((651, 0).into(), (630, 801).into()), output, small).unwrap();
        assert_eq!(left.size.w, right.loc.x);
        assert_eq!(right.loc.x + right.size.w, small.w);
        assert!(
            project(
                Area::new((-120, 0).into(), (110, 200).into()),
                output,
                small
            )
            .is_none()
        );
        assert_eq!(reduced((1, 16384).into()), (1, 1024).into());
    }
}
