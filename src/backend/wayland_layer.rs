//! LayerMap works in output-local logical units. JWM's desktop, KMS,
//! nested renderer and pointer use upright pixels with signed head origins.
use smithay::{
    desktop::{LayerMap, LayerSurface},
    output::Output,
    utils::{Logical, Physical, Point, Rectangle},
};

pub(crate) fn seat_bounds(output: &Output) -> Option<Rectangle<i32, Logical>> {
    let size = output
        .current_transform()
        .transform_size(output.current_mode()?.size);
    Some(Rectangle::new(
        output.current_location(),
        (size.w, size.h).into(),
    ))
}

pub(crate) struct Placement {
    /// Surface tree rendering applies the root's own buffer offset.
    pub root: Point<i32, Physical>,
    pub bounds: Rectangle<i32, Physical>,
}

impl Placement {
    pub(crate) fn visible(&self, (w, h): (i32, i32)) -> bool {
        self.bounds.overlaps(Rectangle::from_size((w, h).into()))
    }

    /// Return the position relative to the root in client coordinates. Use
    /// the same rounded origin as the renderer before undoing scaling.
    pub(crate) fn local(&self, point: Point<f64, Logical>, scale: f64) -> Point<f64, Logical> {
        (
            (point.x - f64::from(self.root.x)) / scale,
            (point.y - f64::from(self.root.y)) / scale,
        )
            .into()
    }
}

pub(crate) fn placement(map: &LayerMap, surface: &LayerSurface, scale: f64) -> Option<Placement> {
    let geometry = map.layer_geometry(surface)?;
    let root = geometry.loc - surface.geometry().loc;
    Some(Placement {
        root: root.to_physical_precise_round(scale),
        bounds: geometry.to_physical_precise_round(scale),
    })
}
