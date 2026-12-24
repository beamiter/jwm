// ---------------------------------------------------------------------------
// Matrix math utilities for OpenGL (column-major)
// ---------------------------------------------------------------------------

/// Scale the two ends of each span independently. A shared edge must land
/// on exactly the same pixel from either side, including in a preview.
#[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
pub(crate) fn project_shape_rect(
    rect: crate::core::types::Rect,
    offset: [f64; 2],
    scale: [f64; 2],
) -> crate::core::types::Rect {
    let span = |start: i32, length: i32, offset: f64, scale: f64| {
        let start = f64::from(start);
        let end = start + f64::from(length.max(0));
        let a = (start * scale + offset).round() as i32;
        let b = (end * scale + offset).round() as i32;
        (a, b.saturating_sub(a).max(0))
    };
    let (x, w) = span(rect.x, rect.w, offset[0], scale[0]);
    let (y, h) = span(rect.y, rect.h, offset[1], scale[1]);
    crate::core::types::Rect::new(x, y, w, h)
}

/// Convert top-left screen coordinates to bottom-left GL pixels.
/// A fully offscreen output has an empty scissor, never an unrestricted one.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) fn gl_scissor(
    rect: crate::core::types::Rect,
    width: u32,
    height: u32,
) -> (i32, i32, i32, i32) {
    let max_x = i64::from(width.min(i32::MAX as u32));
    let max_y = i64::from(height.min(i32::MAX as u32));
    let x = i64::from(rect.x);
    let y = i64::from(rect.y);
    let left = x.clamp(0, max_x);
    let top = y.clamp(0, max_y);
    let right = (x + i64::from(rect.w.max(0))).clamp(0, max_x);
    let bottom = (y + i64::from(rect.h.max(0))).clamp(0, max_y);
    (
        left as i32,
        (max_y - bottom) as i32,
        (right - left) as i32,
        (bottom - top) as i32,
    )
}

pub fn ortho(left: f32, right: f32, bottom: f32, top: f32, near: f32, far: f32) -> [f32; 16] {
    let tx = -(right + left) / (right - left);
    let ty = -(top + bottom) / (top - bottom);
    let tz = -(far + near) / (far - near);
    #[rustfmt::skip]
    let m = [
        2.0 / (right - left), 0.0,                   0.0,                  0.0,
        0.0,                  2.0 / (top - bottom),  0.0,                  0.0,
        0.0,                  0.0,                  -2.0 / (far - near),   0.0,
        tx,                   ty,                    tz,                   1.0,
    ];
    m
}

pub fn perspective_matrix(fov_y: f32, aspect: f32, near: f32, far: f32) -> [f32; 16] {
    let f = 1.0 / (fov_y * 0.5).tan();
    #[rustfmt::skip]
    let m = [
        f / aspect, 0.0, 0.0,                                0.0,
        0.0,        f,   0.0,                                0.0,
        0.0,        0.0, (far + near) / (near - far),       -1.0,
        0.0,        0.0, (2.0 * far * near) / (near - far),  0.0,
    ];
    m
}

pub fn translate_matrix(x: f32, y: f32, z: f32) -> [f32; 16] {
    #[rustfmt::skip]
    let m = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        x,   y,   z,   1.0,
    ];
    m
}

pub fn rotate_y_matrix(angle: f32) -> [f32; 16] {
    let c = angle.cos();
    let s = angle.sin();
    #[rustfmt::skip]
    let m = [
         c,  0.0, -s,  0.0,
        0.0, 1.0, 0.0, 0.0,
         s,  0.0,  c,  0.0,
        0.0, 0.0, 0.0, 1.0,
    ];
    m
}

#[allow(dead_code)]
pub fn rotate_x_matrix(angle: f32) -> [f32; 16] {
    let c = angle.cos();
    let s = angle.sin();
    #[rustfmt::skip]
    let m = [
        1.0, 0.0, 0.0, 0.0,
        0.0,  c,   s,  0.0,
        0.0, -s,   c,  0.0,
        0.0, 0.0, 0.0, 1.0,
    ];
    m
}

pub fn scale_matrix(sx: f32, sy: f32, sz: f32) -> [f32; 16] {
    #[rustfmt::skip]
    let m = [
        sx,  0.0, 0.0, 0.0,
        0.0, sy,  0.0, 0.0,
        0.0, 0.0, sz,  0.0,
        0.0, 0.0, 0.0, 1.0,
    ];
    m
}

pub fn mat4_mul(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut m = [0.0f32; 16];
    for col in 0..4 {
        for row in 0..4 {
            m[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
        }
    }
    m
}
