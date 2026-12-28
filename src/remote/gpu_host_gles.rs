//! RGB capture to the VA-API encoder pool when the driver's video processing
//! entry point is unavailable. No display, intermediate SHM or RGB download.
use super::{DrawObjects, GPU_WAIT_NS, Pipeline, RemoteResult, Video, gpu_import};
use crate::remote::gpu_host_video::Pixels;
use glow::HasContext;
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub(in crate::remote) struct GlesConverter {
    pipeline: Pipeline,
    // Never return an output with ambiguous GPU completion to a live VA pool.
    // The context is destroyed before the last reference to this target.
    retired: Option<gpu_import::GpuFrameLease>,
}

impl GlesConverter {
    pub(in crate::remote) fn new(node: &Path) -> RemoteResult<Self> {
        Ok(Self {
            pipeline: Pipeline::new(node, CONVERT)?,
            retired: None,
        })
    }

    pub(in crate::remote) fn convert(
        &mut self,
        pixels: &Pixels,
        frame: &mut Video,
        size: (u16, u16),
    ) -> RemoteResult<Duration> {
        if self.retired.is_some() {
            return Err("GLES capture converter has an unresolved target".into());
        }
        if (frame.width(), frame.height()) != (u32::from(size.0), u32::from(size.1)) {
            return Err("incompatible VA-API encode target dimensions".into());
        }
        let started = Instant::now();
        let target = gpu_import::GpuFrameLease::map_output(frame)?;
        let result = self.draw(pixels, &target, size, started);
        if result.is_err() {
            self.retired = Some(target);
        }
        result
    }

    fn draw(
        &self,
        pixels: &Pixels,
        target: &gpu_import::GpuFrameLease,
        size: (u16, u16),
        started: Instant,
    ) -> RemoteResult<Duration> {
        let (width, height) = (i32::from(size.0), i32::from(size.1));
        let pipeline = &self.pipeline;
        let _current = pipeline.egl.activate()?;
        let display = &pipeline.egl.display;
        let source = display.import(&pixels.egl_attributes(display.modifiers)?)?;
        let [y, uv] = target.nv12_attributes((width, height), display.modifiers)?;
        let luma = display.import(&y)?;
        let chroma = display.import(&uv)?;
        let gl = &pipeline.gl;
        // GL and EGL objects stay local to this thread and current context.
        // Source and target images are distinct. Finish both planes before
        // unmapping the writable lease or passing the surface to FFmpeg.
        unsafe {
            let mut buffers = DrawObjects::new(gl);
            for (index, handle) in [source.handle, luma.handle, chroma.handle]
                .into_iter()
                .enumerate()
            {
                buffers.attach(index, handle, pipeline.target_texture)?;
            }
            let imported = started.elapsed();
            draw_planes(&mut buffers, pipeline.program, pipeline.vao, width, height)?;
            Ok(imported)
        }
    }
}

// The private context must be current. Bind source RGB, R8 and GR88 in
// that order. The latter two must be writable and distinct from the source.
pub(super) unsafe fn draw_planes(
    buffers: &mut DrawObjects<'_>,
    program: glow::Program,
    vao: glow::VertexArray,
    width: i32,
    height: i32,
) -> RemoteResult<()> {
    let gl = buffers.gl;
    unsafe {
        gl.disable(glow::DITHER);
        gl.use_program(Some(program));
        gl.bind_vertex_array(Some(vao));
        let uniform = |name| gl.get_uniform_location(program, name);
        gl.uniform_1_i32(uniform("source_rgb").as_ref(), 0);
        gl.uniform_2_f32(
            uniform("step_uv").as_ref(),
            0.5 / width as f32,
            0.5 / height as f32,
        );
        let is_uv = uniform("is_uv");
        for (index, divisor) in [(1, 1), (2, 2)] {
            buffers.bind_output(index)?;
            gl.viewport(0, 0, width / divisor, height / divisor);
            gl.uniform_1_i32(is_uv.as_ref(), i32::from(index == 2));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
        let fence = gl.fence_sync(glow::SYNC_GPU_COMMANDS_COMPLETE, 0)?;
        let status = gl.client_wait_sync(fence, glow::SYNC_FLUSH_COMMANDS_BIT, GPU_WAIT_NS);
        gl.delete_sync(fence);
        if !matches!(status, glow::ALREADY_SIGNALED | glow::CONDITION_SATISFIED) {
            return Err(format!("GLES capture conversion fence failed (0x{status:04x})").into());
        }
        if gl.get_error() != glow::NO_ERROR {
            return Err("GLES rejected the capture conversion".into());
        }
    }
    Ok(())
}

// Limited-range BT.709 matches the encoder metadata. Form 4:2:0 chroma
// from the average of the four *scaled* luma sample positions. Only the
// granted visible rectangle is imported, so edge taps cannot read padding.
pub(super) const CONVERT: &str = r#"#version 300 es
precision highp float;
uniform sampler2D source_rgb;
uniform vec2 step_uv;
uniform bool is_uv;
in vec2 uv;
out vec4 result;
void main() {
    vec3 rgb;
    if (is_uv) {
        vec2 diag = vec2(step_uv.x, -step_uv.y);
        rgb = 0.25 * (texture(source_rgb, uv - step_uv).rgb +
                      texture(source_rgb, uv + step_uv).rgb +
                      texture(source_rgb, uv - diag).rgb +
                      texture(source_rgb, uv + diag).rgb);
    } else {
        rgb = texture(source_rgb, uv).rgb;
    }
    float y = dot(rgb, vec3(0.2126, 0.7152, 0.0722));
    if (is_uv) {
        vec2 c = (rgb.br - y) / vec2(1.8556, 1.5748);
        result = vec4((128.0 + 224.0 * c) / 255.0, 0.0, 1.0);
    } else {
        result = vec4((16.0 + 219.0 * y) / 255.0, 0.0, 0.0, 1.0);
    }
}
"#;
