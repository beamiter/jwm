//! Headless GL test harness.
//!
//! Creates a surfaceless EGL context (OpenGL ES 3 for the Wayland backend's
//! `#version 300 es` shaders, or desktop GL 3.3 core for the X11 backend's
//! `#version 330 core` shaders) so the real shaders in both backends'
//! `compositor::shaders` modules can be compiled and exercised under
//! `cargo test`, without a display server or window. On a machine with no usable
//! EGL/GL the harness normally returns `None` and the tests skip. CI sets
//! `JWM_REQUIRE_HEADLESS_GL=1`, turning that soft skip into a failure so a
//! missing surfaceless setup cannot silently pass the shader gate. Where Mesa
//! is present (including the llvmpipe software rasteriser) the tests run for
//! real and catch shader-compile regressions and pixel-math bugs that previously
//! could only be found by eyeballing a live compositor.

use glow::HasContext as _;
use std::os::raw::c_void;

/// Which client API / profile the headless context exposes.
#[derive(Clone, Copy, Debug)]
enum GlApi {
    /// OpenGL ES 3 — for the Wayland backend's `#version 300 es` shaders.
    Gles3,
    /// Desktop OpenGL 3.3 core — for the X11 backend's `#version 330 core` shaders.
    #[cfg_attr(not(feature = "x11-backends"), allow(dead_code))]
    GlCore33,
}

/// Serializes every headless GL section in the process.
///
/// The test harness runs these tests on as many threads as the machine has
/// cores, and they all drive the same driver through the one `EGLDisplay` that
/// `EGL_DEFAULT_DISPLAY` hands out. NVIDIA's EGL implementation crashes under
/// that: with four threads compiling shaders concurrently and its on-disk
/// shader cache disabled, `cargo test` segfaulted inside
/// `libnvidia-eglcore.so` in 5 runs out of 5, while the same binary at
/// `--test-threads=1` was clean in 5 out of 5.
///
/// It normally hides because the driver's shader cache absorbs the second and
/// later runs, so the crash surfaces exactly when shader source changes — which
/// is when someone is most likely to blame their own edit for it.
///
/// The tests gain nothing from overlapping their GPU work, so the lock is held
/// for the whole life of the context: creation, compilation, drawing, readback
/// and teardown. Everything else in the suite still runs in parallel.
static HEADLESS_GL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct HeadlessGl {
    gl: glow::Context,
    display: egl::EGLDisplay,
    context: egl::EGLContext,
    #[cfg(feature = "x11-backends")]
    config: egl::EGLConfig,
    /// Released only once the context above is gone. Declared last so it drops
    /// after `Drop for HeadlessGl` has finished tearing the context down.
    _serialized: std::sync::MutexGuard<'static, ()>,
}

impl HeadlessGl {
    fn new(api: GlApi) -> Option<Self> {
        let result = Self::try_new(api);
        if result.is_none()
            && std::env::var_os("JWM_REQUIRE_HEADLESS_GL").is_some_and(|value| value != "0")
        {
            panic!(
                "headless EGL/GL is required but unavailable; configure a surfaceless Mesa platform"
            );
        }
        result
    }

    fn try_new(api: GlApi) -> Option<Self> {
        // Taken before the first EGL call. A poisoned lock only means some
        // earlier test panicked; the GL state is rebuilt from scratch here
        // anyway, so it is not a reason to fail every test after it.
        let serialized = HEADLESS_GL_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // EGL enums not surfaced by the egl 0.2.7 crate.
        const EGL_OPENGL_BIT: egl::EGLint = 0x0008;
        const EGL_CONTEXT_MINOR_VERSION: egl::EGLint = 0x30FB;
        const EGL_CONTEXT_OPENGL_PROFILE_MASK: egl::EGLint = 0x30FD;
        const EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT: egl::EGLint = 0x0001;

        let display = egl::get_display(egl::EGL_DEFAULT_DISPLAY)?;
        let (mut major, mut minor) = (0, 0);
        if !egl::initialize(display, &mut major, &mut minor) {
            return None;
        }

        let (egl_api, renderable, ctx_attrs): (egl::EGLenum, egl::EGLint, Vec<egl::EGLint>) =
            match api {
                GlApi::Gles3 => (
                    egl::EGL_OPENGL_ES_API,
                    // ES2-renderable configs also serve ES3 contexts on Mesa.
                    egl::EGL_OPENGL_ES2_BIT,
                    vec![egl::EGL_CONTEXT_CLIENT_VERSION, 3, egl::EGL_NONE],
                ),
                GlApi::GlCore33 => (
                    egl::EGL_OPENGL_API,
                    EGL_OPENGL_BIT,
                    vec![
                        // EGL_CONTEXT_CLIENT_VERSION aliases EGL_CONTEXT_MAJOR_VERSION.
                        egl::EGL_CONTEXT_CLIENT_VERSION,
                        3,
                        EGL_CONTEXT_MINOR_VERSION,
                        3,
                        EGL_CONTEXT_OPENGL_PROFILE_MASK,
                        EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                        egl::EGL_NONE,
                    ],
                ),
            };

        if !egl::bind_api(egl_api) {
            return None;
        }
        let cfg_attrs = [
            egl::EGL_SURFACE_TYPE,
            egl::EGL_PBUFFER_BIT,
            egl::EGL_RENDERABLE_TYPE,
            renderable,
            egl::EGL_RED_SIZE,
            8,
            egl::EGL_GREEN_SIZE,
            8,
            egl::EGL_BLUE_SIZE,
            8,
            egl::EGL_ALPHA_SIZE,
            8,
            egl::EGL_NONE,
        ];
        let config = egl::choose_config(display, &cfg_attrs, 1)?;
        let context = egl::create_context(display, config, egl::EGL_NO_CONTEXT, &ctx_attrs)?;
        if !egl::make_current(display, egl::EGL_NO_SURFACE, egl::EGL_NO_SURFACE, context) {
            return None;
        }
        // Mesa advertises EGL_KHR_get_all_proc_addresses, so core GL/GLES entry
        // points resolve through eglGetProcAddress.
        let gl = unsafe {
            glow::Context::from_loader_function(|s| egl::get_proc_address(s) as *const c_void)
        };
        Some(Self {
            gl,
            display,
            context,
            #[cfg(feature = "x11-backends")]
            config,
            _serialized: serialized,
        })
    }
}

impl Drop for HeadlessGl {
    fn drop(&mut self) {
        // Release the context from this thread and then actually destroy it.
        //
        // Dropping only the binding used to leak the `EGLContext`. Every
        // headless test creates one, `EGL_DEFAULT_DISPLAY` hands them all the
        // same shared `EGLDisplay`, and the test harness creates them on worker
        // threads that then exit — so the driver was left holding a growing set
        // of live contexts whose creating threads were gone, and tore that down
        // in its own exit handler after the harness had reported every test as
        // passing. That is the shape of the intermittent SIGSEGV at the end of
        // `cargo test`: no test failed, the process just could not exit.
        egl::make_current(
            self.display,
            egl::EGL_NO_SURFACE,
            egl::EGL_NO_SURFACE,
            egl::EGL_NO_CONTEXT,
        );
        egl::destroy_context(self.display, self.context);
    }
}

/// A Smithay `GlesRenderer` without a display server, for tests that drive
/// the KMS backend's own Smithay render paths. Like [`HeadlessGl`] it holds
/// [`HEADLESS_GL_LOCK`] for its whole life and honours
/// `JWM_REQUIRE_HEADLESS_GL`.
#[cfg(feature = "backend-wayland-udev")]
pub(crate) struct HeadlessSmithayGles {
    pub(crate) renderer: smithay::backend::renderer::gles::GlesRenderer,
    /// Released only once the renderer above, and with it its context and
    /// display, is gone. Declared last so it drops last.
    _serialized: std::sync::MutexGuard<'static, ()>,
}

#[cfg(feature = "backend-wayland-udev")]
impl HeadlessSmithayGles {
    #[cfg(all(feature = "remote-wayland", feature = "remote-h264"))]
    pub(crate) fn on_render_node(node: &std::path::Path) -> Result<Self, String> {
        use smithay::backend::egl::{EGLContext, EGLDisplay};
        use smithay::backend::renderer::gles::{GlesRenderer, ffi};
        use std::{ffi::CStr, fs::OpenOptions};

        let serialized = HEADLESS_GL_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(node)
            .map_err(|e| e.to_string())?;
        let device = gbm::Device::new(file).map_err(|e| e.to_string())?;
        let display = unsafe { EGLDisplay::new(device) }.map_err(|e| format!("{e:?}"))?;
        let context = EGLContext::new(&display).map_err(|e| format!("{e:?}"))?;
        let mut renderer = unsafe { GlesRenderer::new(context) }.map_err(|e| format!("{e:?}"))?;
        let name = renderer
            .with_context(|gl| {
                let name = unsafe { gl.GetString(ffi::RENDERER) };
                if name.is_null() {
                    String::new()
                } else {
                    unsafe { CStr::from_ptr(name.cast()) }
                        .to_string_lossy()
                        .into_owned()
                }
            })
            .map_err(|e| format!("{e:?}"))?;
        let normalized = name.to_ascii_lowercase();
        if name.is_empty()
            || ["llvmpipe", "softpipe", "swrast"]
                .iter()
                .any(|driver| normalized.contains(driver))
        {
            return Err(format!(
                "render node initialized a software GLES renderer: {name}"
            ));
        }
        eprintln!("JWM_NATIVE_WAYLAND_RENDERER={name}");
        Ok(Self {
            renderer,
            _serialized: serialized,
        })
    }

    pub(crate) fn new() -> Option<Self> {
        let result = Self::try_new();
        if result.is_none()
            && std::env::var_os("JWM_REQUIRE_HEADLESS_GL").is_some_and(|value| value != "0")
        {
            panic!(
                "headless EGL/GL is required but unavailable; configure a surfaceless Mesa platform"
            );
        }
        result
    }

    fn try_new() -> Option<Self> {
        use smithay::backend::egl::native::EGLSurfacelessDisplay;
        use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
        use smithay::backend::renderer::gles::GlesRenderer;

        let serialized = HEADLESS_GL_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let renderer_on = |display: EGLDisplay| {
            let context = EGLContext::new(&display).ok()?;
            unsafe { GlesRenderer::new(context) }.ok()
        };
        // Mesa's surfaceless platform is what `HeadlessGl` and CI run on.
        // Without it, any EGL device will do, the software one first: it
        // needs no GPU node.
        let renderer = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }
            .ok()
            .and_then(renderer_on)
            .or_else(|| {
                let mut devices: Vec<EGLDevice> = EGLDevice::enumerate().ok()?.collect();
                devices.sort_by_key(|device| !device.is_software());
                devices.into_iter().find_map(|device| {
                    unsafe { EGLDisplay::new(device) }
                        .ok()
                        .and_then(renderer_on)
                })
            })?;
        Some(Self {
            renderer,
            _serialized: serialized,
        })
    }
}

#[derive(Clone, Copy)]
enum Stage {
    Vertex,
    Fragment,
}

fn compile(gl: &glow::Context, stage: Stage, src: &str) -> Result<glow::Shader, String> {
    let ty = match stage {
        Stage::Vertex => glow::VERTEX_SHADER,
        Stage::Fragment => glow::FRAGMENT_SHADER,
    };
    unsafe {
        let sh = gl.create_shader(ty)?;
        gl.shader_source(sh, src);
        gl.compile_shader(sh);
        if !gl.get_shader_compile_status(sh) {
            let log = gl.get_shader_info_log(sh);
            gl.delete_shader(sh);
            return Err(log);
        }
        Ok(sh)
    }
}

fn link(gl: &glow::Context, vs: &str, fs: &str) -> Result<glow::Program, String> {
    unsafe {
        let v = compile(gl, Stage::Vertex, vs)?;
        let f = compile(gl, Stage::Fragment, fs)?;
        let prog = gl.create_program()?;
        gl.attach_shader(prog, v);
        gl.attach_shader(prog, f);
        gl.link_program(prog);
        let ok = gl.get_program_link_status(prog);
        gl.delete_shader(v);
        gl.delete_shader(f);
        if !ok {
            let log = gl.get_program_info_log(prog);
            gl.delete_program(prog);
            return Err(log);
        }
        Ok(prog)
    }
}

/// Column-major orthographic projection mapping pixel coords [0,w]x[0,h] to NDC.
fn ortho(w: f32, h: f32) -> [f32; 16] {
    [
        2.0 / w,
        0.0,
        0.0,
        0.0, //
        0.0,
        2.0 / h,
        0.0,
        0.0, //
        0.0,
        0.0,
        -1.0,
        0.0, //
        -1.0,
        -1.0,
        0.0,
        1.0,
    ]
}

fn read_center(gl: &glow::Context, w: i32, h: i32) -> [u8; 4] {
    let mut buf = [0u8; 4];
    unsafe {
        gl.read_pixels(
            w / 2,
            h / 2,
            1,
            1,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut buf)),
        );
    }
    buf
}

fn create_quad_vao(gl: &glow::Context) -> (glow::VertexArray, glow::Buffer) {
    let vertices = super::quad_vertices();
    let bytes = unsafe {
        std::slice::from_raw_parts(
            vertices.as_ptr().cast::<u8>(),
            vertices.len() * std::mem::size_of::<f32>(),
        )
    };

    let (vao, vbo) = unsafe {
        let vao = gl.create_vertex_array().unwrap();
        let vbo = gl.create_buffer().unwrap();
        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STATIC_DRAW);
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
        gl.bind_buffer(glow::ARRAY_BUFFER, None);
        gl.bind_vertex_array(None);
        (vao, vbo)
    };

    (vao, vbo)
}

#[track_caller]
fn assert_pixel(got: [u8; 4], want: [u8; 4], tol: i32, label: &str) {
    for i in 0..4 {
        let d = (got[i] as i32 - want[i] as i32).abs();
        assert!(
            d <= tol,
            "{label}: channel {i} got {} want {} (tol {tol}); full got {:?} want {:?}",
            got[i],
            want[i],
            got,
            want
        );
    }
}

fn transfer_pixel_oracle(
    input: [u8; 4],
    transfer: crate::backend::wayland_udev::color_pipeline::TransferKind,
    decode: bool,
) -> [u8; 4] {
    let mut expected = input;
    for (source, target) in input[..3].iter().zip(expected[..3].iter_mut()) {
        let normalized = f32::from(*source) / 255.0;
        let mapped = if decode {
            transfer.inverse(normalized)
        } else {
            transfer.forward(normalized)
        };
        *target = (mapped.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    expected
}

fn output_transform_pixel_oracle(
    input_linear: [f32; 4],
    matrix_row_major: [f32; 9],
    transfer: crate::backend::wayland_udev::color_pipeline::TransferKind,
) -> [u8; 4] {
    let mapped = [
        matrix_row_major[0] * input_linear[0]
            + matrix_row_major[1] * input_linear[1]
            + matrix_row_major[2] * input_linear[2],
        matrix_row_major[3] * input_linear[0]
            + matrix_row_major[4] * input_linear[1]
            + matrix_row_major[5] * input_linear[2],
        matrix_row_major[6] * input_linear[0]
            + matrix_row_major[7] * input_linear[1]
            + matrix_row_major[8] * input_linear[2],
    ];
    let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    [
        quantize(transfer.forward(mapped[0])),
        quantize(transfer.forward(mapped[1])),
        quantize(transfer.forward(mapped[2])),
        quantize(input_linear[3]),
    ]
}

/// CPU model of one delivery-region encode with the tone-map stage wired:
/// gamut matrix, then the plan's policy remap in working units, then the
/// re-anchor division onto the output transfer's native scale, then the OETF.
/// `OutputToneMapPlan::IDENTITY` reproduces the legacy (pre-tone-map) result
/// exactly: pass-through policy and a unit divisor.
fn planned_output_transform_pixel_oracle(
    input_linear: [f32; 4],
    matrix_row_major: [f32; 9],
    plan: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan,
    transfer: crate::backend::wayland_udev::color_pipeline::TransferKind,
) -> [u8; 4] {
    let mapped = [
        matrix_row_major[0] * input_linear[0]
            + matrix_row_major[1] * input_linear[1]
            + matrix_row_major[2] * input_linear[2],
        matrix_row_major[3] * input_linear[0]
            + matrix_row_major[4] * input_linear[1]
            + matrix_row_major[5] * input_linear[2],
        matrix_row_major[6] * input_linear[0]
            + matrix_row_major[7] * input_linear[1]
            + matrix_row_major[8] * input_linear[2],
    ];
    let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let encoded = plan.map_rgb_to_output_scale(mapped, transfer);
    [
        quantize(transfer.forward(encoded[0])),
        quantize(transfer.forward(encoded[1])),
        quantize(transfer.forward(encoded[2])),
        quantize(input_linear[3]),
    ]
}

/// Render a fullscreen quad with `prog` over a solid `input` texel into a WxH
/// RGBA8 FBO and return the center pixel. The input is a 2x2 solid texture with
/// NEAREST/CLAMP_TO_EDGE, so every neighbour fetch returns the same texel —
/// this is what makes blur passes a pure identity on a flat color. `uniforms`
/// runs after the program is bound and the input texture is live on unit 0.
/// Vertex shaders read the same location-0 quad attribute as the real
/// compositor fullscreen passes.
fn render_quad(
    gl: &glow::Context,
    prog: glow::Program,
    input: [u8; 4],
    w: i32,
    h: i32,
    uniforms: impl FnOnce(&glow::Context),
) -> [u8; 4] {
    let frame = render_quad_frame(gl, prog, input, w, h, uniforms);
    let centre = ((h / 2) * w + w / 2) as usize * 4;
    [
        frame[centre],
        frame[centre + 1],
        frame[centre + 2],
        frame[centre + 3],
    ]
}

/// As [`render_quad`], but returns every pixel in OpenGL's bottom-left row
/// order for tests that need to probe a shape rather than a colour.
fn render_quad_frame(
    gl: &glow::Context,
    prog: glow::Program,
    input: [u8; 4],
    w: i32,
    h: i32,
    uniforms: impl FnOnce(&glow::Context),
) -> Vec<u8> {
    render_program_frame(
        gl,
        prog,
        input,
        w,
        h,
        [0.0, 0.0, 0.0, 1.0],
        uniforms,
        |gl| unsafe { gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4) },
    )
}

/// Render an arbitrary generated primitive with `prog`. This keeps the real
/// headless FBO/VAO path shared with fullscreen tests while allowing shaders
/// driven by `gl_VertexID`, such as overview caps, to choose their draw call.
fn render_program_frame(
    gl: &glow::Context,
    prog: glow::Program,
    input: [u8; 4],
    w: i32,
    h: i32,
    clear: [f32; 4],
    uniforms: impl FnOnce(&glow::Context),
    draw: impl FnOnce(&glow::Context),
) -> Vec<u8> {
    render_packed_frame(gl, prog, input, w, h, clear, false, uniforms, draw)
}

/// Both RGBA8 and RGB10_A2 occupy four bytes per pixel. An 8-bit readback
/// hides small transfer errors in the sampler, especially near HLG white.
fn render_packed_frame(
    gl: &glow::Context,
    prog: glow::Program,
    input: [u8; 4],
    w: i32,
    h: i32,
    clear: [f32; 4],
    ten_bit: bool,
    uniforms: impl FnOnce(&glow::Context),
    draw: impl FnOnce(&glow::Context),
) -> Vec<u8> {
    let (format, pixel_type) = if ten_bit {
        (glow::RGB10_A2, glow::UNSIGNED_INT_2_10_10_10_REV)
    } else {
        (glow::RGBA, glow::UNSIGNED_BYTE)
    };
    unsafe {
        let input_pixels: Vec<u8> = input.iter().copied().cycle().take(4 * 4).collect();
        let input_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            2,
            2,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&input_pixels)),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );

        let out_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(out_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            format as i32,
            w,
            h,
            0,
            glow::RGBA,
            pixel_type,
            glow::PixelUnpackData::Slice(None),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        let fbo = gl.create_framebuffer().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(out_tex),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE,
            "output FBO incomplete"
        );

        gl.viewport(0, 0, w, h);
        gl.disable(glow::BLEND);
        gl.use_program(Some(prog));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
        uniforms(gl);

        let (vao, vbo) = create_quad_vao(gl);
        gl.bind_vertex_array(Some(vao));
        gl.clear_color(clear[0], clear[1], clear[2], clear[3]);
        gl.clear(glow::COLOR_BUFFER_BIT);
        draw(gl);
        gl.finish();
        let mut frame = vec![0u8; (w * h * 4) as usize];
        gl.read_pixels(
            0,
            0,
            w,
            h,
            glow::RGBA,
            pixel_type,
            glow::PixelPackData::Slice(Some(&mut frame)),
        );

        gl.bind_vertex_array(None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(fbo);
        gl.delete_texture(out_tex);
        gl.delete_texture(input_tex);
        frame
    }
}

/// Render the wobbly grid mesh over an opaque white texel into a WxH RGBA8 FBO
/// cleared to black, and return every pixel in OpenGL's bottom-left row order.
///
/// Unlike [`render_quad`] the mesh takes no vertex attributes: the wobbly
/// vertex shader derives each node from `gl_VertexID` over `(grid_n - 1)^2`
/// quads, exactly as both compositors draw it. A pixel is therefore "covered"
/// iff a mesh triangle landed on it, which is what makes the deformation
/// measurable from a readback.
fn render_mesh(
    gl: &glow::Context,
    prog: glow::Program,
    w: i32,
    h: i32,
    grid_n: i32,
    uniforms: impl FnOnce(&glow::Context),
) -> Vec<u8> {
    unsafe {
        let input_pixels = [255u8; 16];
        let input_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            2,
            2,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&input_pixels)),
        );
        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
        }
        for wrap in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, wrap, glow::CLAMP_TO_EDGE as i32);
        }

        let out_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(out_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            w,
            h,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
        }
        let fbo = gl.create_framebuffer().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(out_tex),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE,
            "mesh output FBO incomplete"
        );

        gl.viewport(0, 0, w, h);
        gl.disable(glow::BLEND);
        gl.use_program(Some(prog));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
        uniforms(gl);

        // Core profiles still require a bound VAO for attribute-less draws.
        let vao = gl.create_vertex_array().unwrap();
        gl.bind_vertex_array(Some(vao));
        gl.clear_color(0.0, 0.0, 0.0, 1.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        let quads = (grid_n - 1).max(1);
        gl.draw_arrays(glow::TRIANGLES, 0, quads * quads * 6);
        gl.finish();

        let mut frame = vec![0u8; (w * h * 4) as usize];
        gl.read_pixels(
            0,
            0,
            w,
            h,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut frame)),
        );

        gl.bind_vertex_array(None);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(fbo);
        gl.delete_texture(out_tex);
        gl.delete_texture(input_tex);
        frame
    }
}

/// Render the real X11 WaterLily volume shader into an RGBA8 FBO and return
/// every pixel in OpenGL's bottom-left row order.  The volume deliberately
/// uses LINEAR filtering: the production texture uses the same sampler state,
/// and the empty-space probe must agree with the wider tricubic B-spline
/// reconstruction built on top of those hardware trilinear taps.
#[cfg(feature = "x11-backends")]
fn render_waterlily_volume_frame(
    gl: &glow::Context,
    fragment_shader: &str,
    voxels: &[u8],
    dimensions: [i32; 3],
    output_size: [i32; 2],
    box_half_extents: [f32; 3],
    scene_available: bool,
) -> Vec<u8> {
    render_waterlily_volume_frame_with_material(
        gl,
        fragment_shader,
        (voxels, None),
        dimensions,
        output_size,
        box_half_extents,
        scene_available,
    )
}

/// The same real-shader fixture with an optional version-3 material plane.
/// Pair the input planes explicitly so legacy callers keep testing version 2.
#[cfg(feature = "x11-backends")]
fn render_waterlily_volume_frame_with_material(
    gl: &glow::Context,
    fragment_shader: &str,
    planes: (&[u8], Option<&[u8]>),
    dimensions: [i32; 3],
    output_size: [i32; 2],
    box_half_extents: [f32; 3],
    scene_available: bool,
) -> Vec<u8> {
    use crate::backend::x11::compositor::shaders as s;

    let (voxels, material) = planes;
    let [volume_w, volume_h, volume_d] = dimensions;
    let [output_w, output_h] = output_size;
    assert!(volume_w >= 1 && volume_h >= 1 && volume_d >= 1);
    assert_eq!(
        voxels.len(),
        volume_w as usize * volume_h as usize * volume_d as usize * 4
    );
    if let Some(material) = material {
        assert_eq!(material.len(), voxels.len());
    }

    unsafe {
        let program = link(gl, s::VERTEX_SHADER, fragment_shader)
            .expect("WaterLily volume shaders must link");

        let volume = gl.create_texture().unwrap();
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_3D, Some(volume));
        let unpack_alignment = gl.get_parameter_i32(glow::UNPACK_ALIGNMENT);
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.tex_image_3d(
            glow::TEXTURE_3D,
            0,
            glow::RGBA as i32,
            volume_w,
            volume_h,
            volume_d,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(voxels)),
        );
        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, filter, glow::LINEAR as i32);
        }
        for wrap in [
            glow::TEXTURE_WRAP_S,
            glow::TEXTURE_WRAP_T,
            glow::TEXTURE_WRAP_R,
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, wrap, glow::CLAMP_TO_EDGE as i32);
        }

        // Bind a complete fallback even for legacy fixtures. On version-3
        // fixtures, this uses exactly the production linear aux sampling.
        let material_texture = gl.create_texture().unwrap();
        gl.active_texture(glow::TEXTURE3);
        gl.bind_texture(glow::TEXTURE_3D, Some(material_texture));
        let material_size = if material.is_some() {
            [volume_w, volume_h, volume_d]
        } else {
            [1; 3]
        };
        gl.tex_image_3d(
            glow::TEXTURE_3D,
            0,
            glow::RGBA as i32,
            material_size[0],
            material_size[1],
            material_size[2],
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(material.unwrap_or(&[128, 128, 0, 0]))),
        );
        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, filter, glow::LINEAR as i32);
        }
        for wrap in [
            glow::TEXTURE_WRAP_S,
            glow::TEXTURE_WRAP_T,
            glow::TEXTURE_WRAP_R,
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, wrap, glow::CLAMP_TO_EDGE as i32);
        }

        let mut occupancy = vec![0_u8; (volume_w * volume_h * volume_d) as usize];
        let plane = (volume_w * volume_h) as usize;
        for z in 0..volume_d as usize {
            for y in 0..volume_h as usize {
                for x in 0..volume_w as usize {
                    let source = (z * plane + y * volume_w as usize + x) * 4;
                    if voxels[source + 3] == 0 {
                        continue;
                    }
                    for target_z in z.saturating_sub(1)..=(z + 1).min(volume_d as usize - 1) {
                        for target_y in y.saturating_sub(1)..=(y + 1).min(volume_h as usize - 1) {
                            for target_x in x.saturating_sub(1)..=(x + 1).min(volume_w as usize - 1)
                            {
                                occupancy
                                    [target_z * plane + target_y * volume_w as usize + target_x] =
                                    u8::MAX;
                            }
                        }
                    }
                }
            }
        }
        let occupancy_texture = gl.create_texture().unwrap();
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_3D, Some(occupancy_texture));
        gl.tex_image_3d(
            glow::TEXTURE_3D,
            0,
            glow::R8 as i32,
            volume_w,
            volume_h,
            volume_d,
            0,
            glow::RED,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&occupancy)),
        );
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, unpack_alignment);
        gl.tex_parameter_i32(glow::TEXTURE_3D, glow::TEXTURE_SWIZZLE_A, glow::RED as i32);
        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, filter, glow::LINEAR as i32);
        }
        for wrap in [
            glow::TEXTURE_WRAP_S,
            glow::TEXTURE_WRAP_T,
            glow::TEXTURE_WRAP_R,
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, wrap, glow::CLAMP_TO_EDGE as i32);
        }

        // A low-frequency two-axis gradient makes refraction observable
        // without importing high-frequency checker noise into the firefly
        // metric. Bind a valid 1x1 fallback even when the scene path is off:
        // some drivers validate every active sampler across dynamic branches.
        let scene_side = if scene_available { 32 } else { 1 };
        let mut scene_pixels = Vec::with_capacity(scene_side * scene_side * 4);
        for y in 0..scene_side {
            for x in 0..scene_side {
                scene_pixels.extend_from_slice(&[
                    30 + (5 * x) as u8,
                    42 + (4 * y) as u8,
                    70 + (2 * (x + y)) as u8,
                    255,
                ]);
            }
        }
        let scene = gl.create_texture().unwrap();
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(scene));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            scene_side as i32,
            scene_side as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&scene_pixels)),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            if scene_available {
                glow::LINEAR_MIPMAP_LINEAR as i32
            } else {
                glow::NEAREST as i32
            },
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            if scene_available {
                glow::LINEAR as i32
            } else {
                glow::NEAREST as i32
            },
        );
        for wrap in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, wrap, glow::CLAMP_TO_EDGE as i32);
        }
        if scene_available {
            gl.generate_mipmap(glow::TEXTURE_2D);
        }

        let output = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(output));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            output_w,
            output_h,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        let framebuffer = gl.create_framebuffer().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(output),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE,
            "WaterLily volume output FBO incomplete"
        );

        gl.viewport(0, 0, output_w, output_h);
        let blend_was_enabled = gl.is_enabled(glow::BLEND);
        let dither_was_enabled = gl.is_enabled(glow::DITHER);
        if blend_was_enabled {
            gl.disable(glow::BLEND);
        }
        if dither_was_enabled {
            gl.disable(glow::DITHER);
        }
        gl.use_program(Some(program));
        let uniform = |name: &str| gl.get_uniform_location(program, name);
        gl.uniform_4_f32(
            uniform("u_rect").as_ref(),
            0.0,
            0.0,
            output_w as f32,
            output_h as f32,
        );
        gl.uniform_matrix_4_f32_slice(
            uniform("u_projection").as_ref(),
            false,
            &ortho(output_w as f32, output_h as f32),
        );
        gl.uniform_1_i32(uniform("u_volume").as_ref(), 0);
        gl.uniform_1_i32(uniform("u_occupancy").as_ref(), 2);
        gl.uniform_1_i32(uniform("u_material").as_ref(), 3);
        gl.uniform_1_i32(
            uniform("u_material_available").as_ref(),
            i32::from(material.is_some()),
        );
        gl.uniform_1_i32(uniform("u_scene_texture").as_ref(), 1);
        gl.uniform_1_i32(
            uniform("u_scene_available").as_ref(),
            i32::from(scene_available),
        );
        gl.uniform_2_f32(
            uniform("u_screen_size").as_ref(),
            output_w as f32,
            output_h as f32,
        );
        gl.uniform_1_f32(uniform("u_opacity").as_ref(), 1.0);
        gl.uniform_3_f32(uniform("u_camera_position").as_ref(), 0.0, 0.0, -3.0);
        gl.uniform_3_f32(uniform("u_camera_right").as_ref(), 1.0, 0.0, 0.0);
        gl.uniform_3_f32(uniform("u_camera_up").as_ref(), 0.0, 1.0, 0.0);
        gl.uniform_3_f32(uniform("u_camera_forward").as_ref(), 0.0, 0.0, 1.0);
        gl.uniform_1_f32(uniform("u_tan_half_fov").as_ref(), 0.35);
        gl.uniform_3_f32(
            uniform("u_box_half_extents").as_ref(),
            box_half_extents[0],
            box_half_extents[1],
            box_half_extents[2],
        );
        gl.uniform_1_f32(uniform("u_time").as_ref(), 0.0);

        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(scene));
        gl.active_texture(glow::TEXTURE2);
        gl.bind_texture(glow::TEXTURE_3D, Some(occupancy_texture));
        gl.active_texture(glow::TEXTURE3);
        gl.bind_texture(glow::TEXTURE_3D, Some(material_texture));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_3D, Some(volume));
        let (vao, vbo) = create_quad_vao(gl);
        gl.bind_vertex_array(Some(vao));
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.finish();

        let mut pixels = vec![0_u8; output_w as usize * output_h as usize * 4];
        gl.read_pixels(
            0,
            0,
            output_w,
            output_h,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut pixels)),
        );

        gl.bind_vertex_array(None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(framebuffer);
        gl.delete_texture(output);
        gl.delete_texture(scene);
        gl.delete_texture(occupancy_texture);
        gl.delete_texture(material_texture);
        gl.delete_texture(volume);
        gl.delete_program(program);
        if blend_was_enabled {
            gl.enable(glow::BLEND);
        }
        if dither_was_enabled {
            gl.enable(glow::DITHER);
        }
        pixels
    }
}

/// Every shader used by the Wayland backend, tagged with its pipeline stage.
/// Most live in `shaders`; purpose-specific programs such as the minimized
/// thumbnail downsampler are listed explicitly as well. A missing entry simply
/// is not compile-checked.
fn wayland_shaders() -> Vec<(&'static str, Stage, &'static str)> {
    use super::shaders as s;
    use Stage::{Fragment as F, Vertex as V};
    vec![
        ("VERTEX_SHADER", V, s::VERTEX_SHADER),
        ("FRAGMENT_SHADER", F, s::FRAGMENT_SHADER),
        ("SHADOW_VERTEX_SHADER", V, s::SHADOW_VERTEX_SHADER),
        ("SHADOW_FRAGMENT_SHADER", F, s::SHADOW_FRAGMENT_SHADER),
        ("BLUR_DOWN_VERTEX", V, s::BLUR_DOWN_VERTEX),
        ("BLUR_DOWN_FRAGMENT", F, s::BLUR_DOWN_FRAGMENT),
        ("BLUR_UP_FRAGMENT", F, s::BLUR_UP_FRAGMENT),
        ("BOX_BLUR_FRAGMENT", F, s::BOX_BLUR_FRAGMENT),
        ("BORDER_VERTEX_SHADER", V, s::BORDER_VERTEX_SHADER),
        ("BORDER_FRAGMENT_SHADER", F, s::BORDER_FRAGMENT_SHADER),
        (
            "GRADIENT_BORDER_FRAGMENT_SHADER",
            F,
            s::GRADIENT_BORDER_FRAGMENT_SHADER,
        ),
        (
            "POSTPROCESS_FRAGMENT_SHADER",
            F,
            s::POSTPROCESS_FRAGMENT_SHADER,
        ),
        (
            "SCENE_LINEAR_ENCODE_FRAGMENT",
            F,
            s::SCENE_LINEAR_ENCODE_FRAGMENT,
        ),
        (
            "SCENE_LINEAR_DECODE_FRAGMENT",
            F,
            s::SCENE_LINEAR_DECODE_FRAGMENT,
        ),
        ("GLASS_FRAGMENT_SHADER", F, s::GLASS_FRAGMENT_SHADER),
        ("HUD_FRAGMENT_SHADER", F, s::HUD_FRAGMENT_SHADER),
        ("HUD_TEXT_FRAGMENT_SHADER", F, s::HUD_TEXT_FRAGMENT_SHADER),
        ("CUBE_VERTEX_SHADER", V, s::CUBE_VERTEX_SHADER),
        ("CUBE_FRAGMENT_SHADER", F, s::CUBE_FRAGMENT_SHADER),
        (
            "OVERVIEW_CAP_VERTEX_SHADER",
            V,
            s::OVERVIEW_CAP_VERTEX_SHADER,
        ),
        (
            "OVERVIEW_CAP_FRAGMENT_SHADER",
            F,
            s::OVERVIEW_CAP_FRAGMENT_SHADER,
        ),
        ("PORTAL_FRAGMENT_SHADER", F, s::PORTAL_FRAGMENT_SHADER),
        (
            "TRANSITION_FRAGMENT_SHADER",
            F,
            s::TRANSITION_FRAGMENT_SHADER,
        ),
        ("EDGE_GLOW_FRAGMENT_SHADER", F, s::EDGE_GLOW_FRAGMENT_SHADER),
        (
            "MAGNIFIER_POSTPROCESS_FRAGMENT_SHADER",
            F,
            s::MAGNIFIER_POSTPROCESS_FRAGMENT_SHADER,
        ),
        ("TILT_VERTEX_SHADER", V, s::TILT_VERTEX_SHADER),
        ("TILT_FRAGMENT_SHADER", F, s::TILT_FRAGMENT_SHADER),
        ("WOBBLY_VERTEX_SHADER", V, s::WOBBLY_VERTEX_SHADER),
        ("PARTICLE_VERTEX_SHADER", V, s::PARTICLE_VERTEX_SHADER),
        ("PARTICLE_FRAGMENT_SHADER", F, s::PARTICLE_FRAGMENT_SHADER),
        (
            "OVERVIEW_BG_FRAGMENT_SHADER",
            F,
            s::OVERVIEW_BG_FRAGMENT_SHADER,
        ),
        (
            "OVERVIEW_SKYDOME_FRAGMENT_SHADER",
            F,
            s::OVERVIEW_SKYDOME_FRAGMENT_SHADER,
        ),
        ("GENIE_VERTEX_SHADER", V, s::GENIE_VERTEX_SHADER),
        ("TEMPORAL_BLUR_MIX_VERTEX", V, s::TEMPORAL_BLUR_MIX_VERTEX),
        (
            "TEMPORAL_BLUR_MIX_FRAGMENT",
            F,
            s::TEMPORAL_BLUR_MIX_FRAGMENT,
        ),
        ("LINE_VERTEX_SHADER", V, s::LINE_VERTEX_SHADER),
        ("LINE_FRAGMENT_SHADER", F, s::LINE_FRAGMENT_SHADER),
        (
            "MINIMIZED_THUMBNAIL_VERTEX_SHADER",
            V,
            super::minimized_thumbnail::THUMBNAIL_DOWNSAMPLE_VERTEX_SHADER,
        ),
        (
            "MINIMIZED_THUMBNAIL_FRAGMENT_SHADER",
            F,
            crate::backend::compositor_common::minimized_thumbnail::THUMBNAIL_DOWNSAMPLE_FRAGMENT_SHADER,
        ),
    ]
}

/// Every shader constant in the X11 backend's `shaders` module (desktop GL
/// `#version 330 core`). These have diverged from the Wayland set (different
/// GLSL dialect) and must be validated against a desktop-GL core context.
#[cfg(feature = "x11-backends")]
fn x11_shaders() -> Vec<(&'static str, Stage, &'static str)> {
    use crate::backend::x11::compositor::shaders as s;
    use Stage::{Fragment as F, Vertex as V};
    vec![
        ("VERTEX_SHADER", V, s::VERTEX_SHADER),
        ("FRAGMENT_SHADER", F, s::FRAGMENT_SHADER),
        (
            "FILTERED_PREVIEW_FRAGMENT_SHADER",
            F,
            s::FILTERED_PREVIEW_FRAGMENT_SHADER,
        ),
        (
            "FILTERED_HUD_TEXT_FRAGMENT_SHADER",
            F,
            s::FILTERED_HUD_TEXT_FRAGMENT_SHADER,
        ),
        ("SHADOW_VERTEX_SHADER", V, s::SHADOW_VERTEX_SHADER),
        ("SHADOW_FRAGMENT_SHADER", F, s::SHADOW_FRAGMENT_SHADER),
        ("BLUR_DOWN_VERTEX", V, s::BLUR_DOWN_VERTEX),
        ("BLUR_DOWN_FRAGMENT", F, s::BLUR_DOWN_FRAGMENT),
        ("BLUR_UP_FRAGMENT", F, s::BLUR_UP_FRAGMENT),
        ("BOX_BLUR_FRAGMENT", F, s::BOX_BLUR_FRAGMENT),
        ("BORDER_VERTEX_SHADER", V, s::BORDER_VERTEX_SHADER),
        ("BORDER_FRAGMENT_SHADER", F, s::BORDER_FRAGMENT_SHADER),
        (
            "GRADIENT_BORDER_FRAGMENT_SHADER",
            F,
            s::GRADIENT_BORDER_FRAGMENT_SHADER,
        ),
        (
            "POSTPROCESS_FRAGMENT_SHADER",
            F,
            s::POSTPROCESS_FRAGMENT_SHADER,
        ),
        ("GLASS_FRAGMENT_SHADER", F, s::GLASS_FRAGMENT_SHADER),
        ("HUD_FRAGMENT_SHADER", F, s::HUD_FRAGMENT_SHADER),
        ("HUD_TEXT_FRAGMENT_SHADER", F, s::HUD_TEXT_FRAGMENT_SHADER),
        ("PORTAL_FRAGMENT_SHADER", F, s::PORTAL_FRAGMENT_SHADER),
        (
            "TRANSITION_FRAGMENT_SHADER",
            F,
            s::TRANSITION_FRAGMENT_SHADER,
        ),
        ("EDGE_GLOW_FRAGMENT_SHADER", F, s::EDGE_GLOW_FRAGMENT_SHADER),
        (
            "ADVANCED_POSTPROCESS_FRAGMENT_SHADER",
            F,
            s::ADVANCED_POSTPROCESS_FRAGMENT_SHADER,
        ),
        ("WATERLILY_FRAGMENT_SHADER", F, s::WATERLILY_FRAGMENT_SHADER),
        (
            "WATERLILY_VOLUME_FRAGMENT_SHADER",
            F,
            s::WATERLILY_VOLUME_FRAGMENT_SHADER,
        ),
        ("TILT_VERTEX_SHADER", V, s::TILT_VERTEX_SHADER),
        ("TILT_FRAGMENT_SHADER", F, s::TILT_FRAGMENT_SHADER),
        ("WOBBLY_VERTEX_SHADER", V, s::WOBBLY_VERTEX_SHADER),
        ("PARTICLE_VERTEX_SHADER", V, s::PARTICLE_VERTEX_SHADER),
        ("PARTICLE_FRAGMENT_SHADER", F, s::PARTICLE_FRAGMENT_SHADER),
        (
            "OVERVIEW_BG_FRAGMENT_SHADER",
            F,
            s::OVERVIEW_BG_FRAGMENT_SHADER,
        ),
        (
            "OVERVIEW_FACE_VERTEX_SHADER",
            V,
            s::OVERVIEW_FACE_VERTEX_SHADER,
        ),
        (
            "OVERVIEW_FACE_FRAGMENT_SHADER",
            F,
            s::OVERVIEW_FACE_FRAGMENT_SHADER,
        ),
        (
            "OVERVIEW_CAP_VERTEX_SHADER",
            V,
            s::OVERVIEW_CAP_VERTEX_SHADER,
        ),
        (
            "OVERVIEW_CAP_FRAGMENT_SHADER",
            F,
            s::OVERVIEW_CAP_FRAGMENT_SHADER,
        ),
        ("GENIE_VERTEX_SHADER", V, s::GENIE_VERTEX_SHADER),
        ("TEMPORAL_BLUR_MIX_VERTEX", V, s::TEMPORAL_BLUR_MIX_VERTEX),
        (
            "TEMPORAL_BLUR_MIX_FRAGMENT",
            F,
            s::TEMPORAL_BLUR_MIX_FRAGMENT,
        ),
    ]
}

fn assert_all_compile<N: AsRef<str>, S: AsRef<str>>(
    api: GlApi,
    what: &str,
    shaders: Vec<(N, Stage, S)>,
) {
    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;

    let mut failures = Vec::new();
    for (name, stage, src) in shaders {
        if let Err(log) = compile(gl, stage, src.as_ref()) {
            failures.push(format!("{}:\n{log}", name.as_ref()));
        }
    }
    assert!(
        failures.is_empty(),
        "{}: {} shader(s) failed to compile:\n\n{}",
        what,
        failures.len(),
        failures.join("\n---\n")
    );
}

#[test]
fn wayland_shaders_compile() {
    assert_all_compile(GlApi::Gles3, "wayland_shaders_compile", wayland_shaders());
}

#[test]
fn wayland_scene_transfer_shaders_match_cpu_oracle() {
    use crate::backend::wayland_udev::color_pipeline::TransferKind;

    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping scene transfer shader test");
        return;
    };
    let gl = &h.gl;
    let decode_program = link(
        gl,
        super::shaders::BLUR_DOWN_VERTEX,
        super::shaders::SCENE_LINEAR_DECODE_FRAGMENT,
    )
    .expect("scene-linear decode shaders must link");
    let encode_program = link(
        gl,
        super::shaders::BLUR_DOWN_VERTEX,
        super::shaders::SCENE_LINEAR_ENCODE_FRAGMENT,
    )
    .expect("scene-linear encode shaders must link");

    for (program, label, uniforms) in [
        (
            decode_program,
            "decode",
            &[
                "u_rect",
                "u_projection",
                "u_texture",
                "u_decode_tf",
                "u_decode_gamma",
            ][..],
        ),
        (
            encode_program,
            "encode",
            &[
                "u_rect",
                "u_projection",
                "u_texture",
                "u_encode_tf",
                "u_encode_gamma",
                "u_color_matrix",
            ][..],
        ),
    ] {
        for name in uniforms {
            assert!(
                unsafe { gl.get_uniform_location(program, name) }.is_some(),
                "scene-linear {label} program optimized out required uniform {name}"
            );
        }
    }

    let render =
        |program: glow::Program, input: [u8; 4], transfer_id: i32, gamma: f32, decode: bool| {
            render_quad(gl, program, input, 8, 8, |gl| unsafe {
                let u = |name: &str| gl.get_uniform_location(program, name);
                gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 8.0, 8.0);
                gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &ortho(8.0, 8.0));
                gl.uniform_1_i32(u("u_texture").as_ref(), 0);
                if decode {
                    gl.uniform_1_i32(u("u_decode_tf").as_ref(), transfer_id);
                    gl.uniform_1_f32(u("u_decode_gamma").as_ref(), gamma);
                } else {
                    gl.uniform_1_i32(u("u_encode_tf").as_ref(), transfer_id);
                    gl.uniform_1_f32(u("u_encode_gamma").as_ref(), gamma);
                    gl.uniform_matrix_3_f32_slice(
                        u("u_color_matrix").as_ref(),
                        false,
                        &crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
                    );
                }
            })
        };

    let transfers = [
        ("Linear", TransferKind::Linear),
        (
            "Power-1.8",
            TransferKind::Power {
                gamma_x10000: 18_000,
            },
        ),
        ("BT.1886", TransferKind::Bt1886),
        ("Gamma-2.2", TransferKind::Gamma22),
        ("PQ", TransferKind::St2084Pq),
        ("HLG", TransferKind::Hlg),
        ("sRGB", TransferKind::Srgb),
    ];
    // The frame transform normally sees an opaque completed output. The second
    // vector deliberately carries premultiplied-looking half-alpha storage to
    // lock the shader boundary: RGB is transformed exactly as stored and alpha
    // is passed through; this fullscreen pass must not infer surface coverage
    // and unpremultiply a framebuffer that is opaque in production.
    let inputs = [
        ("opaque", [51, 127, 204, 255]),
        ("sRGB toe", [3, 26, 180, 255]),
        ("half-alpha storage", [26, 64, 102, 128]),
    ];

    for (transfer_label, transfer) in transfers {
        for (input_label, input) in inputs {
            let gamma = transfer.gamma_for_shader();
            let decoded = render(decode_program, input, transfer.shader_id(), gamma, true);
            assert_pixel(
                decoded,
                transfer_pixel_oracle(input, transfer, true),
                1,
                &format!("{transfer_label} {input_label} decode"),
            );
            let encoded = render(encode_program, input, transfer.shader_id(), gamma, false);
            assert_pixel(
                encoded,
                transfer_pixel_oracle(input, transfer, false),
                1,
                &format!("{transfer_label} {input_label} encode"),
            );
            assert_eq!(
                decoded[3], input[3],
                "{transfer_label} decode changed alpha"
            );
            assert_eq!(
                encoded[3], input[3],
                "{transfer_label} encode changed alpha"
            );
        }
    }

    // The renderer uses -1 for the historical/default sRGB decode, and unknown
    // IDs intentionally share that fallback on both sides of the round trip.
    let fallback_input = [37, 149, 221, 173];
    for (program, decode) in [(decode_program, true), (encode_program, false)] {
        for (transfer_id, id_label) in [(-1, "default"), (99, "unknown")] {
            let got = render(program, fallback_input, transfer_id, 1.0, decode);
            assert_pixel(
                got,
                transfer_pixel_oracle(fallback_input, TransferKind::Srgb, decode),
                1,
                &format!(
                    "{id_label} sRGB {}",
                    if decode { "decode" } else { "encode" }
                ),
            );
        }
    }

    // The software overview re-entry dispatches both programs under a monitor
    // scissor. Exercise the real shaders over a sentinel-filled framebuffer so
    // a fullscreen overwrite, an origin mix-up, or accidental alpha rewrite is
    // observable without depending on compositor geometry.
    const REGION_W: i32 = 8;
    const REGION_H: i32 = 6;
    const REGION: [i32; 4] = [2, 1, 4, 3];
    let region_input = [73, 151, 219, 137];
    let sentinel = [13, 29, 47, 211];
    let clear = sentinel.map(|channel| f32::from(channel) / 255.0);
    let transfer = TransferKind::Hlg;
    for (program, decode, label) in [
        (decode_program, true, "decode"),
        (encode_program, false, "encode"),
    ] {
        let frame = render_program_frame(
            gl,
            program,
            region_input,
            REGION_W,
            REGION_H,
            clear,
            |gl| unsafe {
                let u = |name: &str| gl.get_uniform_location(program, name);
                gl.uniform_4_f32(
                    u("u_rect").as_ref(),
                    0.0,
                    0.0,
                    REGION_W as f32,
                    REGION_H as f32,
                );
                gl.uniform_matrix_4_f32_slice(
                    u("u_projection").as_ref(),
                    false,
                    &ortho(REGION_W as f32, REGION_H as f32),
                );
                gl.uniform_1_i32(u("u_texture").as_ref(), 0);
                if decode {
                    gl.uniform_1_i32(u("u_decode_tf").as_ref(), transfer.shader_id());
                    gl.uniform_1_f32(u("u_decode_gamma").as_ref(), transfer.gamma_for_shader());
                } else {
                    gl.uniform_1_i32(u("u_encode_tf").as_ref(), transfer.shader_id());
                    gl.uniform_1_f32(u("u_encode_gamma").as_ref(), transfer.gamma_for_shader());
                    gl.uniform_matrix_3_f32_slice(
                        u("u_color_matrix").as_ref(),
                        false,
                        &crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
                    );
                }
            },
            |gl| unsafe {
                gl.enable(glow::SCISSOR_TEST);
                gl.scissor(REGION[0], REGION[1], REGION[2], REGION[3]);
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                gl.disable(glow::SCISSOR_TEST);
            },
        );
        let transformed = transfer_pixel_oracle(region_input, transfer, decode);
        for y in 0..REGION_H {
            for x in 0..REGION_W {
                let offset = ((y * REGION_W + x) * 4) as usize;
                let got = [
                    frame[offset],
                    frame[offset + 1],
                    frame[offset + 2],
                    frame[offset + 3],
                ];
                let inside = x >= REGION[0]
                    && x < REGION[0] + REGION[2]
                    && y >= REGION[1]
                    && y < REGION[1] + REGION[3];
                assert_pixel(
                    got,
                    if inside { transformed } else { sentinel },
                    if inside { 1 } else { 0 },
                    &format!("scissored {label} pixel ({x}, {y})"),
                );
            }
        }
    }

    unsafe {
        gl.delete_program(decode_program);
        gl.delete_program(encode_program);
    }
}

#[test]
fn wayland_output_transform_shader_matches_cpu_oracle() {
    use crate::backend::wayland_udev::color_pipeline::{TransferKind, matrix_to_column_major};

    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping output transform shader test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::BLUR_DOWN_VERTEX,
        super::shaders::SCENE_LINEAR_ENCODE_FRAGMENT,
    )
    .expect("per-output transform shaders must link");

    for name in [
        "u_rect",
        "u_projection",
        "u_texture",
        "u_encode_tf",
        "u_encode_gamma",
        "u_color_matrix",
    ] {
        assert!(
            unsafe { gl.get_uniform_location(program, name) }.is_some(),
            "per-output transform optimized out required uniform {name}"
        );
    }

    // A cyclic channel permutation is deliberately non-symmetric. Uploading
    // this row-major matrix without the production column-major conversion
    // yields the inverse permutation and therefore visibly different bytes.
    const MATRIX: [f32; 9] = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0];
    let matrix_column_major = matrix_to_column_major(MATRIX);
    let input = [51_u8, 127, 204, 137];
    let input_linear = [
        f32::from(input[0]) / 255.0,
        f32::from(input[1]) / 255.0,
        f32::from(input[2]) / 255.0,
        f32::from(input[3]) / 255.0,
    ];
    let transfers = [
        ("Linear", TransferKind::Linear),
        (
            "Power-1.8",
            TransferKind::Power {
                gamma_x10000: 18_000,
            },
        ),
        ("PQ", TransferKind::St2084Pq),
        ("HLG", TransferKind::Hlg),
    ];

    let dither_was_enabled = unsafe { gl.is_enabled(glow::DITHER) };
    unsafe {
        gl.disable(glow::DITHER);
    }
    let mut linear_pixel = [0_u8; 4];
    for (label, transfer) in transfers {
        let got = render_quad(gl, program, input, 8, 8, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 8.0, 8.0);
            gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &ortho(8.0, 8.0));
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_1_i32(u("u_encode_tf").as_ref(), transfer.shader_id());
            gl.uniform_1_f32(u("u_encode_gamma").as_ref(), transfer.gamma_for_shader());
            gl.uniform_matrix_3_f32_slice(
                u("u_color_matrix").as_ref(),
                false,
                &matrix_column_major,
            );
        });
        assert_pixel(
            got,
            output_transform_pixel_oracle(input_linear, MATRIX, transfer),
            1,
            &format!("{label} non-symmetric output transform"),
        );
        assert_eq!(got[3], input[3], "{label} output transform changed alpha");
        if transfer == TransferKind::Linear {
            linear_pixel = got;
        }
    }

    let transposed_oracle =
        output_transform_pixel_oracle(input_linear, matrix_column_major, TransferKind::Linear);
    assert!(
        linear_pixel[..3]
            .iter()
            .zip(&transposed_oracle[..3])
            .any(|(got, wrong)| (i32::from(*got) - i32::from(*wrong)).abs() > 40),
        "non-symmetric matrix did not distinguish column-major upload: got={linear_pixel:?}, transposed={transposed_oracle:?}"
    );

    // Wide-gamut conversion can legitimately produce extended negative
    // components before the final output-gamut boundary. Fractional power
    // curves must clip those values instead of evaluating pow(negative),
    // which is NaN/implementation-defined in GLSL.
    const NEGATIVE_MATRIX: [f32; 9] = [1.0, -1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    let negative_column_major = matrix_to_column_major(NEGATIVE_MATRIX);
    let transfer = TransferKind::Power {
        gamma_x10000: 18_000,
    };
    let got = render_quad(gl, program, input, 8, 8, |gl| unsafe {
        let u = |name: &str| gl.get_uniform_location(program, name);
        gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 8.0, 8.0);
        gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &ortho(8.0, 8.0));
        gl.uniform_1_i32(u("u_texture").as_ref(), 0);
        gl.uniform_1_i32(u("u_encode_tf").as_ref(), transfer.shader_id());
        gl.uniform_1_f32(u("u_encode_gamma").as_ref(), transfer.gamma_for_shader());
        gl.uniform_matrix_3_f32_slice(u("u_color_matrix").as_ref(), false, &negative_column_major);
    });
    assert_pixel(
        got,
        output_transform_pixel_oracle(input_linear, NEGATIVE_MATRIX, transfer),
        1,
        "negative extended gamut clips before Power OETF",
    );
    assert_eq!(got[0], 0);
    assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);

    unsafe {
        gl.delete_program(program);
        if dither_was_enabled {
            gl.enable(glow::DITHER);
        }
    }
}

#[test]
fn wayland_per_output_transform_regions_are_pixel_isolated() {
    use crate::backend::wayland_udev::color_pipeline::{
        IDENTITY_CTM, OutputColorRegion, TransferKind, matrix_to_column_major,
    };

    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping per-output region isolation test");
        return;
    };
    let gl = &h.gl;
    const W: i32 = 12;
    const H: i32 = 8;
    const COMMON_LINEAR: [f32; 4] = [0.25, 0.5, 0.75, 0.625];
    const SENTINEL: [u8; 4] = [11, 29, 47, 193];
    const ROTATE: [f32; 9] = [0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0];
    const MIX: [f32; 9] = [0.5, 0.5, 0.0, 0.0, 0.5, 0.5, 0.5, 0.0, 0.5];
    let regions = [
        OutputColorRegion {
            // Top-left-origin physical framebuffer coordinates.
            // The tone_map field is not consulted here: this test drives the
            // raw program and binds only the legacy uniforms, which exercises
            // the zero-initialized (pass-through, unit-rescale) contract.
            rect: [1, 1, 3, 3],
            output_tf: TransferKind::Linear,
            working_to_output_row_major: IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        },
        OutputColorRegion {
            rect: [6, 0, 5, 4],
            output_tf: TransferKind::St2084Pq,
            working_to_output_row_major: ROTATE,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        },
        OutputColorRegion {
            rect: [2, 6, 6, 2],
            output_tf: TransferKind::Hlg,
            working_to_output_row_major: MIX,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        },
    ];
    let sentinel_pixels: Vec<u8> = SENTINEL
        .iter()
        .copied()
        .cycle()
        .take((W * H * 4) as usize)
        .collect();

    unsafe {
        let program = link(
            gl,
            super::shaders::BLUR_DOWN_VERTEX,
            super::shaders::SCENE_LINEAR_ENCODE_FRAGMENT,
        )
        .expect("per-output transform shaders must link");
        let (vao, vbo) = create_quad_vao(gl);

        let create_target =
            |internal_format: i32, pixel_type: u32, pixels: Option<&[u8]>, label: &str| {
                let texture = gl.create_texture().unwrap();
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    internal_format,
                    W,
                    H,
                    0,
                    glow::RGBA,
                    pixel_type,
                    glow::PixelUnpackData::Slice(pixels),
                );
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
                }
                for wrap in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, wrap, glow::CLAMP_TO_EDGE as i32);
                }
                let framebuffer = gl.create_framebuffer().unwrap();
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                assert_eq!(
                    gl.check_framebuffer_status(glow::FRAMEBUFFER),
                    glow::FRAMEBUFFER_COMPLETE,
                    "{label} framebuffer is incomplete"
                );
                (framebuffer, texture)
            };
        let (output_fbo, output_texture) = create_target(
            glow::RGBA8 as i32,
            glow::UNSIGNED_BYTE,
            Some(&sentinel_pixels),
            "partitioned encoded output",
        );
        let (linear_fbo, linear_texture) = create_target(
            glow::RGBA16F as i32,
            glow::HALF_FLOAT,
            None,
            "common linear-sRGB input",
        );

        let dither_was_enabled = gl.is_enabled(glow::DITHER);
        let blend_was_enabled = gl.is_enabled(glow::BLEND);
        let scissor_was_enabled = gl.is_enabled(glow::SCISSOR_TEST);
        gl.disable(glow::DITHER);
        gl.disable(glow::BLEND);
        gl.disable(glow::SCISSOR_TEST);

        // Binary fractions survive RGBA16F storage exactly, keeping the CPU
        // oracle independent of implementation-specific half conversion.
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(linear_fbo));
        gl.viewport(0, 0, W, H);
        gl.clear_color(
            COMMON_LINEAR[0],
            COMMON_LINEAR[1],
            COMMON_LINEAR[2],
            COMMON_LINEAR[3],
        );
        gl.clear(glow::COLOR_BUFFER_BIT);

        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(output_fbo));
        gl.viewport(0, 0, W, H);
        gl.use_program(Some(program));
        let uniform = |name: &str| gl.get_uniform_location(program, name);
        gl.uniform_4_f32(uniform("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
        gl.uniform_matrix_4_f32_slice(
            uniform("u_projection").as_ref(),
            false,
            &ortho(W as f32, H as f32),
        );
        gl.uniform_1_i32(uniform("u_texture").as_ref(), 0);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(linear_texture));
        gl.bind_vertex_array(Some(vao));
        gl.enable(glow::SCISSOR_TEST);

        for region in &regions {
            let [x, top, width, height] = region.rect;
            let gl_y = H - top - height;
            assert!(x >= 0 && gl_y >= 0 && width > 0 && height > 0);
            assert!(x + width <= W && gl_y + height <= H);
            gl.scissor(x, gl_y, width, height);
            gl.uniform_1_i32(
                uniform("u_encode_tf").as_ref(),
                region.output_tf.shader_id(),
            );
            gl.uniform_1_f32(
                uniform("u_encode_gamma").as_ref(),
                region.output_tf.gamma_for_shader(),
            );
            let matrix = matrix_to_column_major(region.working_to_output_row_major);
            gl.uniform_matrix_3_f32_slice(uniform("u_color_matrix").as_ref(), false, &matrix);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
        gl.disable(glow::SCISSOR_TEST);
        gl.finish();

        let mut frame = vec![0_u8; (W * H * 4) as usize];
        gl.read_pixels(
            0,
            0,
            W,
            H,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut frame)),
        );

        for y in 0..H {
            for x in 0..W {
                let owners = regions
                    .iter()
                    .enumerate()
                    .filter_map(|(index, region)| {
                        let [left, top, width, height] = region.rect;
                        let bottom = H - top - height;
                        (x >= left && x < left + width && y >= bottom && y < bottom + height)
                            .then_some(index)
                    })
                    .collect::<Vec<_>>();
                assert!(owners.len() <= 1, "test regions overlap at ({x}, {y})");
                let offset = ((y * W + x) * 4) as usize;
                let got = [
                    frame[offset],
                    frame[offset + 1],
                    frame[offset + 2],
                    frame[offset + 3],
                ];
                if let Some(&owner) = owners.first() {
                    let region = &regions[owner];
                    let expected = output_transform_pixel_oracle(
                        COMMON_LINEAR,
                        region.working_to_output_row_major,
                        region.output_tf,
                    );
                    assert_pixel(
                        got,
                        expected,
                        1,
                        &format!("output region {owner} pixel ({x}, {y})"),
                    );
                } else {
                    assert_pixel(
                        got,
                        SENTINEL,
                        0,
                        &format!("output gap sentinel pixel ({x}, {y})"),
                    );
                }
            }
        }

        gl.use_program(None);
        gl.bind_vertex_array(None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(linear_fbo);
        gl.delete_framebuffer(output_fbo);
        gl.delete_texture(linear_texture);
        gl.delete_texture(output_texture);
        gl.delete_program(program);
        if dither_was_enabled {
            gl.enable(glow::DITHER);
        }
        if blend_was_enabled {
            gl.enable(glow::BLEND);
        }
        if scissor_was_enabled {
            gl.enable(glow::SCISSOR_TEST);
        }
    }
}

/// The delivery tone-map stage of the scene-linear encode shader, verified
/// against the CPU oracle that shares the region's `OutputToneMapPlan`.
/// Pins the three production behaviors: the SDR identity plan is byte-exact
/// against the zero-initialized legacy uniform contract, the PQ-output
/// rescale anchors SDR reference white at 203 cd/m², and the Reinhard
/// shoulder keeps highlight gradation a plain clip would destroy.
#[test]
fn wayland_scene_linear_encode_tone_map_matches_cpu_oracle() {
    use crate::backend::wayland_udev::color_pipeline::{
        IDENTITY_CTM, OutputToneMapPlan, ToneMapPolicy, TransferKind, pq_encode_nits,
        working_space_scale,
    };

    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping tone-map encode test");
        return;
    };
    let gl = &h.gl;
    const W: i32 = 8;
    const H: i32 = 8;
    let program = link(
        gl,
        super::shaders::BLUR_DOWN_VERTEX,
        super::shaders::SCENE_LINEAR_ENCODE_FRAGMENT,
    )
    .expect("scene-linear encode shaders must link");

    // The production dispatcher binds all four delivery uniforms on every
    // call; the linker must not have optimized them out.
    for name in [
        "u_tone_map",
        "u_source_peak",
        "u_target_peak",
        "u_hdr_scale",
    ] {
        assert!(
            unsafe { gl.get_uniform_location(program, name) }.is_some(),
            "scene-linear encode optimized out required uniform {name}"
        );
    }

    unsafe {
        let (vao, vbo) = create_quad_vao(gl);
        let make_target = |internal_format: i32, pixel_type: u32| {
            let texture = gl.create_texture().unwrap();
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                internal_format,
                W,
                H,
                0,
                glow::RGBA,
                pixel_type,
                glow::PixelUnpackData::Slice(None),
            );
            for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
            }
            for wrap in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, wrap, glow::CLAMP_TO_EDGE as i32);
            }
            let framebuffer = gl.create_framebuffer().unwrap();
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            assert_eq!(
                gl.check_framebuffer_status(glow::FRAMEBUFFER),
                glow::FRAMEBUFFER_COMPLETE
            );
            (framebuffer, texture)
        };
        let (output_fbo, output_texture) = make_target(glow::RGBA8 as i32, glow::UNSIGNED_BYTE);
        let (linear_fbo, linear_texture) = make_target(glow::RGBA16F as i32, glow::HALF_FLOAT);

        let dither_was_enabled = gl.is_enabled(glow::DITHER);
        gl.disable(glow::DITHER);
        gl.disable(glow::BLEND);
        gl.disable(glow::SCISSOR_TEST);

        // Render the encode pass over a solid working-linear input. `plan` =
        // None leaves the delivery uniforms at their GL zero default, which
        // the shader contract defines as the legacy pass-through behavior.
        let run = |input: [f32; 4], transfer: TransferKind, plan: Option<OutputToneMapPlan>| {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(linear_fbo));
            gl.viewport(0, 0, W, H);
            gl.clear_color(input[0], input[1], input[2], input[3]);
            gl.clear(glow::COLOR_BUFFER_BIT);

            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(output_fbo));
            gl.viewport(0, 0, W, H);
            gl.use_program(Some(program));
            let uniform = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_4_f32(uniform("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
            gl.uniform_matrix_4_f32_slice(
                uniform("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_1_i32(uniform("u_texture").as_ref(), 0);
            gl.uniform_1_i32(uniform("u_encode_tf").as_ref(), transfer.shader_id());
            gl.uniform_1_f32(
                uniform("u_encode_gamma").as_ref(),
                transfer.gamma_for_shader(),
            );
            gl.uniform_matrix_3_f32_slice(uniform("u_color_matrix").as_ref(), false, &IDENTITY_CTM);
            if let Some(plan) = plan {
                gl.uniform_1_i32(uniform("u_tone_map").as_ref(), plan.policy.shader_id());
                gl.uniform_1_f32(uniform("u_source_peak").as_ref(), plan.source_peak_working);
                gl.uniform_1_f32(uniform("u_target_peak").as_ref(), plan.target_peak_working);
                gl.uniform_2_f32(
                    uniform("u_hdr_scale").as_ref(),
                    plan.transfer_scale_working,
                    plan.hlg_inverse_ootf_exponent(),
                );
            }
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(linear_texture));
            gl.bind_vertex_array(Some(vao));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.bind_vertex_array(None);
            read_center(gl, W, H)
        };

        // 1. SDR identity: the explicitly bound identity plan must reproduce
        // the untouched-legacy-uniform render and the pre-tone-map CPU oracle
        // byte for byte. Binary fractions are FP16-exact, keeping this strict.
        let input = [0.25_f32, 0.5, 0.75, 1.0];
        let legacy = run(input, TransferKind::Srgb, None);
        let planned = run(input, TransferKind::Srgb, Some(OutputToneMapPlan::IDENTITY));
        assert_eq!(
            legacy, planned,
            "identity tone-map plan changed SDR encode bytes"
        );
        assert_pixel(
            planned,
            output_transform_pixel_oracle(input, IDENTITY_CTM, TransferKind::Srgb),
            1,
            "identity plan diverged from the legacy sRGB oracle",
        );

        // 2. PQ output: the rescale re-anchors reference white onto the
        // 10 000 cd/m² scale. Working 1.0 must encode as 203 nits.
        let pq_plan = OutputToneMapPlan::for_output(1.0, TransferKind::St2084Pq);
        assert_eq!(pq_plan.policy, ToneMapPolicy::ReferenceWhite);
        let got = run([1.0, 1.0, 1.0, 1.0], TransferKind::St2084Pq, Some(pq_plan));
        let anchor = (pq_encode_nits(203.0).clamp(0.0, 1.0) * 255.0).round() as u8;
        assert_pixel(
            got,
            [anchor, anchor, anchor, 255],
            1,
            "PQ delivery must encode working 1.0 as 203 cd/m²",
        );
        let colored = [0.5_f32, 0.25, 0.75, 1.0];
        assert_pixel(
            run(colored, TransferKind::St2084Pq, Some(pq_plan)),
            planned_output_transform_pixel_oracle(
                colored,
                IDENTITY_CTM,
                pq_plan,
                TransferKind::St2084Pq,
            ),
            1,
            "PQ delivery encode diverged from the CPU oracle",
        );

        // 3. Clip: full-range PQ content onto an SDR output clamps at
        // reference white; in-range content is untouched.
        let pq_peak = working_space_scale(TransferKind::St2084Pq);
        let clip_plan = OutputToneMapPlan::for_output(pq_peak, TransferKind::Srgb);
        assert_eq!(clip_plan.policy, ToneMapPolicy::Clip);
        let input = [2.0_f32, 0.5, 0.25, 1.0];
        let got = run(input, TransferKind::Srgb, Some(clip_plan));
        assert_pixel(
            got,
            planned_output_transform_pixel_oracle(
                input,
                IDENTITY_CTM,
                clip_plan,
                TransferKind::Srgb,
            ),
            1,
            "clip delivery encode diverged from the CPU oracle",
        );
        assert_eq!(got[0], 255, "HDR highlight must clip at SDR white");

        // 4. Reinhard shoulder: highlight gradation above reference white
        // survives, and the shader matches the definition-layer curve.
        let reinhard_plan = OutputToneMapPlan {
            policy: ToneMapPolicy::ReinhardShoulder,
            source_peak_working: pq_peak,
            target_peak_working: 1.0,
            transfer_scale_working: 1.0,
        };
        let got = run(input, TransferKind::Srgb, Some(reinhard_plan));
        assert_pixel(
            got,
            planned_output_transform_pixel_oracle(
                input,
                IDENTITY_CTM,
                reinhard_plan,
                TransferKind::Srgb,
            ),
            1,
            "Reinhard delivery encode diverged from the CPU oracle",
        );
        let white = run(
            [1.0_f32, 1.0, 1.0, 1.0],
            TransferKind::Srgb,
            Some(reinhard_plan),
        );
        assert!(
            got[0] > white[0] && got[0] < 255,
            "Reinhard shoulder must keep gradation between reference white and the clip: white={white:?} highlight={got:?}"
        );

        // 5. Draw consecutive HDR regions through the same shader. A
        // profile change must update the shoulder and transfer scale while
        // leaving reference white at its absolute level.
        let mut highlights = Vec::new();
        for tf in [TransferKind::St2084Pq, TransferKind::Hlg] {
            for peak in [600.0, 1000.0, 1600.0] {
                let plan = OutputToneMapPlan::for_panel(pq_peak, tf, Some(peak));
                for rgb in [
                    [0.0; 3],
                    [1.0; 3],
                    [2.0, 0.5, 0.25],
                    [8.0, 2.0, 1.0],
                    [50.0; 3],
                ] {
                    let input = [rgb[0], rgb[1], rgb[2], 1.0];
                    let pixel = run(input, tf, Some(plan));
                    assert_pixel(
                        pixel,
                        planned_output_transform_pixel_oracle(input, IDENTITY_CTM, plan, tf),
                        1,
                        &format!("{tf:?}, {peak} nits, {rgb:?}"),
                    );
                    if tf == TransferKind::St2084Pq && rgb == [50.0; 3] {
                        highlights.push(pixel[0]);
                        let code = (pq_encode_nits(peak) * 255.0).round() as u8;
                        assert_pixel(pixel, [code, code, code, 255], 1, "PQ panel peak");
                    }
                    if tf == TransferKind::Hlg && peak == 1000.0 && rgb == [1.0; 3] {
                        assert_pixel(pixel, [191, 191, 191, 255], 1, "HLG 75% diffuse white");
                    }
                }
            }
        }
        assert!(highlights.windows(2).all(|pair| pair[0] < pair[1]));
        assert_pixel(
            run(input, TransferKind::Srgb, Some(clip_plan)),
            [255, 188, 137, 255],
            1,
            "next SDR region must be independent of the HLG profile",
        );

        gl.use_program(None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(linear_fbo);
        gl.delete_framebuffer(output_fbo);
        gl.delete_texture(linear_texture);
        gl.delete_texture(output_texture);
        gl.delete_program(program);
        if dither_was_enabled {
            gl.enable(glow::DITHER);
        }
    }
}

#[test]
fn wayland_scissored_linear_reentry_primitive_composites_before_hlg_encode() {
    use crate::backend::wayland_udev::color_pipeline::TransferKind;

    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping overview re-entry integration test");
        return;
    };
    let gl = &h.gl;
    const W: i32 = 8;
    const H: i32 = 6;
    const REGION: [i32; 4] = [2, 1, 4, 4];
    let transfer = TransferKind::Hlg;
    let source_srgb = [0.62_f32, 0.40, 0.15];
    let destination_srgb = [0.10_f32, 0.20, 0.35];
    let source_alpha = 0.5_f32;
    let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut sentinel = [0_u8; 4];
    for channel in 0..3 {
        sentinel[channel] =
            quantize(transfer.forward(TransferKind::Srgb.inverse(destination_srgb[channel])));
    }
    sentinel[3] = 255;
    let target_pixels: Vec<u8> = sentinel
        .iter()
        .copied()
        .cycle()
        .take((W * H * 4) as usize)
        .collect();

    unsafe {
        let decode_program = link(
            gl,
            super::shaders::BLUR_DOWN_VERTEX,
            super::shaders::SCENE_LINEAR_DECODE_FRAGMENT,
        )
        .expect("scene-linear decode shaders must link");
        let encode_program = link(
            gl,
            super::shaders::BLUR_DOWN_VERTEX,
            super::shaders::SCENE_LINEAR_ENCODE_FRAGMENT,
        )
        .expect("scene-linear encode shaders must link");
        let border_program = link(
            gl,
            super::shaders::VERTEX_SHADER,
            super::shaders::BORDER_FRAGMENT_SHADER,
        )
        .expect("border shaders must link");
        let (vao, vbo) = create_quad_vao(gl);

        let create_target =
            |internal_format: i32, pixel_type: u32, pixels: Option<&[u8]>, label: &str| {
                let texture = gl.create_texture().unwrap();
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    internal_format,
                    W,
                    H,
                    0,
                    glow::RGBA,
                    pixel_type,
                    glow::PixelUnpackData::Slice(pixels),
                );
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::NEAREST as i32);
                }
                for wrap in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, wrap, glow::CLAMP_TO_EDGE as i32);
                }
                let framebuffer = gl.create_framebuffer().unwrap();
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                assert_eq!(
                    gl.check_framebuffer_status(glow::FRAMEBUFFER),
                    glow::FRAMEBUFFER_COMPLETE,
                    "{label} framebuffer is incomplete"
                );
                (framebuffer, texture)
            };
        let (output_fbo, output_texture) = create_target(
            glow::RGBA8 as i32,
            glow::UNSIGNED_BYTE,
            Some(&target_pixels),
            "encoded output",
        );
        let (linear_fbo, linear_texture) = create_target(
            glow::RGBA16F as i32,
            glow::HALF_FLOAT,
            None,
            "linear intermediate",
        );

        let dither_was_enabled = gl.is_enabled(glow::DITHER);
        gl.disable(glow::DITHER);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::BLEND);
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(linear_fbo));
        gl.viewport(0, 0, W, H);
        // A deliberately unrelated clear makes a missing encode scissor alter
        // the sentinel outside REGION instead of hiding behind a round trip.
        gl.clear_color(0.73, 0.11, 0.49, 1.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.bind_vertex_array(Some(vao));
        gl.enable(glow::SCISSOR_TEST);
        gl.scissor(REGION[0], REGION[1], REGION[2], REGION[3]);

        // Pass 1: decode the already target-encoded output into an FP16 linear
        // intermediate, restricted to the overview monitor.
        gl.use_program(Some(decode_program));
        let decode_uniform = |name: &str| gl.get_uniform_location(decode_program, name);
        gl.uniform_4_f32(
            decode_uniform("u_rect").as_ref(),
            0.0,
            0.0,
            W as f32,
            H as f32,
        );
        gl.uniform_matrix_4_f32_slice(
            decode_uniform("u_projection").as_ref(),
            false,
            &ortho(W as f32, H as f32),
        );
        gl.uniform_1_i32(decode_uniform("u_texture").as_ref(), 0);
        gl.uniform_1_i32(decode_uniform("u_decode_tf").as_ref(), transfer.shader_id());
        gl.uniform_1_f32(
            decode_uniform("u_decode_gamma").as_ref(),
            transfer.gamma_for_shader(),
        );
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(output_texture));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

        // Pass 2: the overview strip's real border shader decodes its authored
        // sRGB material and blends premultiplied RGB in the linear intermediate.
        gl.use_program(Some(border_program));
        let border_uniform = |name: &str| gl.get_uniform_location(border_program, name);
        gl.uniform_4_f32(
            border_uniform("u_rect").as_ref(),
            0.0,
            0.0,
            W as f32,
            H as f32,
        );
        gl.uniform_matrix_4_f32_slice(
            border_uniform("u_projection").as_ref(),
            false,
            &ortho(W as f32, H as f32),
        );
        gl.uniform_4_f32(
            border_uniform("u_border_color").as_ref(),
            source_srgb[0],
            source_srgb[1],
            source_srgb[2],
            source_alpha,
        );
        gl.uniform_2_f32(border_uniform("u_size").as_ref(), W as f32, H as f32);
        gl.uniform_1_f32(border_uniform("u_radius").as_ref(), 0.0);
        gl.uniform_1_f32(border_uniform("u_radius_top").as_ref(), 0.0);
        gl.uniform_1_f32(border_uniform("u_border_width").as_ref(), W as f32);
        gl.uniform_1_i32(border_uniform("u_scene_linear").as_ref(), 1);
        gl.enable(glow::BLEND);
        gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

        // Pass 3: encode the same monitor region back into the original target.
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(output_fbo));
        gl.disable(glow::BLEND);
        gl.use_program(Some(encode_program));
        let encode_uniform = |name: &str| gl.get_uniform_location(encode_program, name);
        gl.uniform_4_f32(
            encode_uniform("u_rect").as_ref(),
            0.0,
            0.0,
            W as f32,
            H as f32,
        );
        gl.uniform_matrix_4_f32_slice(
            encode_uniform("u_projection").as_ref(),
            false,
            &ortho(W as f32, H as f32),
        );
        gl.uniform_1_i32(encode_uniform("u_texture").as_ref(), 0);
        gl.uniform_1_i32(encode_uniform("u_encode_tf").as_ref(), transfer.shader_id());
        gl.uniform_1_f32(
            encode_uniform("u_encode_gamma").as_ref(),
            transfer.gamma_for_shader(),
        );
        gl.uniform_matrix_3_f32_slice(
            encode_uniform("u_color_matrix").as_ref(),
            false,
            &crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
        );
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(linear_texture));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.disable(glow::SCISSOR_TEST);
        gl.finish();

        let mut frame = vec![0_u8; (W * H * 4) as usize];
        gl.read_pixels(
            0,
            0,
            W,
            H,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut frame)),
        );

        let mut expected = [0_u8; 4];
        let mut direct_encoded_blend = [0_u8; 4];
        for channel in 0..3 {
            let destination_linear = transfer.inverse(f32::from(sentinel[channel]) / 255.0);
            let source_linear = TransferKind::Srgb.inverse(source_srgb[channel]);
            expected[channel] =
                quantize(transfer.forward(
                    source_linear * source_alpha + destination_linear * (1.0 - source_alpha),
                ));
            let source_encoded = transfer.forward(source_linear);
            direct_encoded_blend[channel] = quantize(
                source_encoded * source_alpha
                    + f32::from(sentinel[channel]) / 255.0 * (1.0 - source_alpha),
            );
        }
        expected[3] = 255;
        direct_encoded_blend[3] = 255;

        for y in 0..H {
            for x in 0..W {
                let offset = ((y * W + x) * 4) as usize;
                let got = [
                    frame[offset],
                    frame[offset + 1],
                    frame[offset + 2],
                    frame[offset + 3],
                ];
                let inside = x >= REGION[0]
                    && x < REGION[0] + REGION[2]
                    && y >= REGION[1]
                    && y < REGION[1] + REGION[3];
                assert_pixel(
                    got,
                    if inside { expected } else { sentinel },
                    if inside { 2 } else { 0 },
                    &format!("three-pass HLG pixel ({x}, {y})"),
                );
            }
        }
        let centre_offset =
            (((REGION[1] + REGION[3] / 2) * W + REGION[0] + REGION[2] / 2) * 4) as usize;
        let centre = [
            frame[centre_offset],
            frame[centre_offset + 1],
            frame[centre_offset + 2],
            frame[centre_offset + 3],
        ];
        assert!(
            (i32::from(centre[0]) - i32::from(direct_encoded_blend[0])).abs() > 30,
            "linear HLG composition must differ visibly from encoded-domain blending: linear={centre:?}, encoded={direct_encoded_blend:?}"
        );

        gl.use_program(None);
        gl.bind_vertex_array(None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(linear_fbo);
        gl.delete_framebuffer(output_fbo);
        gl.delete_texture(linear_texture);
        gl.delete_texture(output_texture);
        gl.delete_program(border_program);
        gl.delete_program(encode_program);
        gl.delete_program(decode_program);
        if dither_was_enabled {
            gl.enable(glow::DITHER);
        }
    }
}

#[test]
fn wayland_cube_shader_legacy_mode_is_brightness_only() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping cube legacy-mode test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::CUBE_VERTEX_SHADER,
        super::shaders::CUBE_FRAGMENT_SHADER,
    )
    .expect("cube shaders must link");
    for name in [
        "u_model",
        "u_camera",
        "u_accent",
        "u_alpha",
        "u_desat",
        "u_edge",
        "u_lit",
        "u_scene_linear",
        "u_has_alpha",
        "u_filler",
        "u_reflection",
        "u_floor_y",
        "u_color_managed",
        "u_color_matrix",
        "u_decode_tf",
        "u_decode_gamma",
        "u_encode_tf",
        "u_encode_gamma",
    ] {
        assert!(
            unsafe { gl.get_uniform_location(program, name) }.is_some(),
            "cube program optimized out required uniform {name}"
        );
    }
    let identity = [
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ];

    let render = |scene_linear: i32| {
        render_quad(gl, program, [120, 80, 40, 200], 8, 8, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &identity);
            gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &identity);
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_aspect").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_brightness").as_ref(), 0.5);

            // Hostile lit-material values must be irrelevant while u_lit is zero.
            gl.uniform_3_f32(u("u_camera").as_ref(), -4.0, 3.0, 0.25);
            gl.uniform_4_f32(u("u_accent").as_ref(), 1.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_alpha").as_ref(), 0.1);
            gl.uniform_1_f32(u("u_desat").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_edge").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_lit").as_ref(), 0.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
            gl.uniform_1_i32(u("u_has_alpha").as_ref(), 0);
            gl.uniform_1_i32(u("u_filler").as_ref(), 1);
            gl.uniform_1_i32(u("u_reflection").as_ref(), 1);
            gl.uniform_1_f32(u("u_floor_y").as_ref(), -100.0);
            gl.uniform_1_i32(u("u_color_managed").as_ref(), 1);
            gl.uniform_matrix_3_f32_slice(
                u("u_color_matrix").as_ref(),
                false,
                &[0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0],
            );
            gl.uniform_1_i32(u("u_decode_tf").as_ref(), 4);
            gl.uniform_1_f32(u("u_decode_gamma").as_ref(), 7.0);
            gl.uniform_1_i32(u("u_encode_tf").as_ref(), 5);
            gl.uniform_1_f32(u("u_encode_gamma").as_ref(), 0.2);
        })
    };
    // Encoded target: exactly the historical brightness-only pixels.
    assert_pixel(render(0), [60, 40, 20, 100], 1, "cube legacy mode");
    // Linear target (workspace transition on a deferred route): the same
    // premultiplied encoded-sRGB snapshot re-expressed as premultiplied linear
    // light, then dimmed. straight (0.6, 0.4, 0.2) decodes to
    // (0.319, 0.133, 0.033); x alpha 200/255 x brightness 0.5.
    assert_pixel(
        render(1),
        [32, 13, 3, 100],
        1,
        "cube legacy mode, linear target",
    );
    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_workspace_swipe_moves_both_images_and_clips_to_the_owner_monitor() {
    use smithay::backend::renderer::gles::ffi;
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping interactive workspace render test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 64, 32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.set_transition_mode("slide");
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Viewport(0, 0, 64, 32);
        gl.Disable(ffi::SCISSOR_TEST);
        gl.ClearColor(1.0, 0.0, 0.0, 1.0);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        compositor.workspace_swipe_source_valid = true;
        assert!(compositor.begin_workspace_swipe((16, 0, 32, 32)));
        compositor.capture_transition_snapshot(&gl);
        compositor.transition_snapshot_pending = false;
        let projection = super::ortho(0.0, 64.0, 32.0, 0.0);
        let pixel = |x| {
            let mut rgba = [0_u8; 4];
            gl.ReadPixels(
                x,
                16,
                1,
                1,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                rgba.as_mut_ptr().cast(),
            );
            rgba
        };
        for (direction, source_x, destination_x) in [(1, 24, 44), (-1, 40, 20)] {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
            gl.ClearColor(0.0, 0.0, 1.0, 1.0);
            gl.Clear(ffi::COLOR_BUFFER_BIT);
            compositor.update_workspace_swipe(0.25, direction);
            compositor.render_transition(&gl, &projection, false);
            assert_pixel(
                pixel(source_x),
                [255, 0, 0, 255],
                1,
                "outgoing workspace follows fingers",
            );
            assert_pixel(
                pixel(destination_x),
                [0, 0, 255, 255],
                1,
                "incoming workspace follows fingers",
            );
            assert_pixel(
                pixel(8),
                [0, 0, 255, 255],
                1,
                "left adjacent monitor remains untouched",
            );
            assert_pixel(
                pixel(56),
                [0, 0, 255, 255],
                1,
                "right adjacent monitor remains untouched",
            );
            assert_eq!(gl.GetError(), ffi::NO_ERROR);
        }
        compositor.end_workspace_swipe(false, false);
        assert!(!compositor.workspace_swipe_active());
        assert!(compositor.release_gpu_resources(
            &gl, super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

#[test]
fn wayland_restore_preview_draws_the_selected_hidden_window_without_restoring_it() {
    use crate::backend::{api::SystemUiOverlay, common_define::WindowId};
    use smithay::backend::renderer::gles::ffi;
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 1024;
    const H: i32 = 768;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        for (id, color) in [(1, [240, 20, 30, 255]), (2, [20, 30, 240, 255])] {
            let texture = create_element_texture(&gl, 128, 96, &color.repeat(128 * 96));
            compositor.install_minimized_snapshot_for_tests(id, texture, 128, 96);
            compositor.minimized_windows.insert(id);
        }
        for id in [1, 2] {
            let overlay = SystemUiOverlay {
                title: "RESTORE WINDOWS".into(),
                items: vec!["Selected minimized window".into()],
                selected: Some(0),
                window_preview: Some(WindowId::from_raw(id)),
                ..Default::default()
            };
            compositor.set_system_ui(Some(overlay));
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            // Settle only the UI's opening spring. The normal full-frame path
            // supplies all GL state used by its retained-window thumbnail.
            compositor.system_ui_island.advance_with_motion(
                std::time::Instant::now(),
                400.0,
                200.0,
                false,
            );
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            let pixels = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            let red = pixels
                .chunks_exact(4)
                .filter(|p| p[0] > 180 && p[1] < 80 && p[2] < 80)
                .count();
            let blue = pixels
                .chunks_exact(4)
                .filter(|p| p[2] > 180 && p[0] < 80 && p[1] < 80)
                .count();
            if id == 1 {
                assert!(
                    red > 1000 && blue < red / 2,
                    "red preview pixels: red={red}, blue={blue}"
                );
            } else {
                assert!(
                    blue > 1000 && red < blue / 2,
                    "blue preview pixels: red={red}, blue={blue}"
                );
            }
            assert_eq!(
                compositor.minimized_windows.len(),
                2,
                "preview never restores either client"
            );
            assert!(
                compositor.windows.is_empty(),
                "preview uses retained snapshots without a live surface"
            );
        }
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

#[test]
fn wayland_transition_shader_decodes_the_encoded_snapshot_for_a_linear_target() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping transition domain test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::VERTEX_SHADER,
        super::shaders::TRANSITION_FRAGMENT_SHADER,
    )
    .expect("transition shaders must link");
    assert!(
        unsafe { gl.get_uniform_location(program, "u_scene_linear") }.is_some(),
        "transition program optimized out u_scene_linear"
    );
    let render = |scene_linear: i32| {
        render_quad(gl, program, [120, 80, 40, 200], 8, 8, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 8.0, 8.0);
            gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &ortho(8.0, 8.0));
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_opacity").as_ref(), 0.5);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
        })
    };
    assert_pixel(
        render(0),
        [60, 40, 20, 100],
        1,
        "transition, encoded target",
    );
    assert_pixel(render(1), [32, 13, 3, 100], 1, "transition, linear target");
    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_portal_shader_decodes_snapshot_and_glow_for_a_linear_target() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping portal domain test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::VERTEX_SHADER,
        super::shaders::PORTAL_FRAGMENT_SHADER,
    )
    .expect("portal shaders must link");
    assert!(
        unsafe { gl.get_uniform_location(program, "u_scene_linear") }.is_some(),
        "portal program optimized out u_scene_linear"
    );
    // At the centre with progress 0 the iris mask and the glow ring are both
    // fully on, so the snapshot and the glow can be probed independently.
    let render = |input: [u8; 4], glow: f32, scene_linear: i32| {
        render_quad(gl, program, input, 8, 8, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 8.0, 8.0);
            gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &ortho(8.0, 8.0));
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_progress").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_glow").as_ref(), glow);
            gl.uniform_2_f32(u("u_center").as_ref(), 0.5, 0.5);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
        })
    };
    let snapshot = [120, 80, 40, 200];
    assert_pixel(
        render(snapshot, 0.0, 0),
        snapshot,
        1,
        "portal snapshot, encoded",
    );
    assert_pixel(
        render(snapshot, 0.0, 1),
        [64, 27, 7, 200],
        1,
        "portal snapshot, linear",
    );
    // Glow alone over a transparent snapshot. The probe pixel sits just off
    // the ring's peak, so read the encoded glow and require the linear route
    // to write exactly its sRGB decode (same hue, not a clipped white).
    let clear = [0, 0, 0, 0];
    let encoded = render(clear, 0.25, 0);
    assert!(
        encoded[2] > encoded[1] && encoded[1] > encoded[0] && encoded[0] > 0,
        "portal glow must be a visible blue ramp: {encoded:?}"
    );
    let decode = |byte: u8| {
        let c = f32::from(byte) / 255.0;
        let linear = if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        };
        (linear * 255.0).round() as u8
    };
    assert_pixel(
        render(clear, 0.25, 1),
        [
            decode(encoded[0]),
            decode(encoded[1]),
            decode(encoded[2]),
            0,
        ],
        1,
        "portal glow, linear",
    );
    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_cube_shader_lit_mode_embeds_selection_in_the_face() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping cube lit-mode test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::CUBE_VERTEX_SHADER,
        super::shaders::CUBE_FRAGMENT_SHADER,
    )
    .expect("cube shaders must link");
    let identity = [
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ];
    let render = |accent_strength: f32| {
        render_quad_frame(gl, program, [72, 96, 128, 255], 64, 64, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &identity);
            gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &identity);
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_aspect").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_brightness").as_ref(), 0.85);
            gl.uniform_3_f32(u("u_camera").as_ref(), 0.0, 0.0, 4.0);
            gl.uniform_4_f32(u("u_accent").as_ref(), 0.32, 0.62, 1.0, accent_strength);
            gl.uniform_1_f32(u("u_alpha").as_ref(), 0.8);
            gl.uniform_1_f32(u("u_desat").as_ref(), 0.2);
            gl.uniform_1_f32(u("u_edge").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_lit").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), 0);
            gl.uniform_1_i32(u("u_has_alpha").as_ref(), 1);
            gl.uniform_1_i32(u("u_filler").as_ref(), 0);
        })
    };

    let ordinary = render(0.15);
    let selected = render(1.0);
    let border_blue = |frame: &[u8]| -> u64 {
        let mut sum = 0_u64;
        for y in 0..64_usize {
            for x in 0..64_usize {
                if x < 6 || x >= 58 || y < 6 || y >= 58 {
                    sum += u64::from(frame[(y * 64 + x) * 4 + 2]);
                }
            }
        }
        sum
    };
    assert!(
        border_blue(&selected) > border_blue(&ordinary) + 2_000,
        "selection strength must brighten the in-plane accent bevel"
    );
    let centre = (32 * 64 + 32) * 4;
    assert_eq!(
        selected[centre..centre + 4],
        ordinary[centre..centre + 4],
        "the illuminated trim must leave the window content legible"
    );
    assert!(
        (195..=210).contains(&selected[centre + 3]),
        "lit face must preserve the requested premultiplied alpha"
    );
    assert!(
        selected[centre..centre + 3]
            .iter()
            .any(|&channel| channel > 0)
    );
    for pixel in selected.chunks_exact(4) {
        assert!(
            pixel[..3].iter().all(|&channel| channel <= pixel[3]),
            "lit face must remain premultiplied at highlights and rounded edges: {pixel:?}"
        );
    }

    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_cube_reflection_fades_from_contact_to_far_edge() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping cube reflection test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::CUBE_VERTEX_SHADER,
        super::shaders::CUBE_FRAGMENT_SHADER,
    )
    .expect("cube shaders must link");
    let identity = [
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ];
    // local y=-1 touches floor y=0; local y=+1 reaches world y=-2.
    let mirrored_model = [
        1.0, 0.0, 0.0, 0.0, //
        0.0, -1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, -1.0, 0.0, 1.0,
    ];
    let render = |scene_linear: i32| {
        render_quad_frame(gl, program, [96, 128, 176, 255], 64, 64, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &identity);
            gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &mirrored_model);
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_aspect").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_brightness").as_ref(), 1.0);
            gl.uniform_3_f32(u("u_camera").as_ref(), 0.0, 0.0, 4.0);
            gl.uniform_4_f32(u("u_accent").as_ref(), 0.32, 0.62, 1.0, 0.15);
            gl.uniform_1_f32(u("u_alpha").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_desat").as_ref(), 0.18);
            gl.uniform_1_f32(u("u_edge").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_lit").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
            gl.uniform_1_i32(u("u_has_alpha").as_ref(), 1);
            gl.uniform_1_i32(u("u_filler").as_ref(), 0);
            gl.uniform_1_i32(u("u_reflection").as_ref(), 1);
            gl.uniform_1_f32(u("u_floor_y").as_ref(), 0.0);
        })
    };

    let encoded = render(0);
    let linear = render(1);
    let contact = (8 * 64 + 32) * 4;
    let far = (48 * 64 + 32) * 4;
    assert!(
        encoded[contact + 3] > 70,
        "reflection must remain visible at floor contact: {:?}",
        &encoded[contact..contact + 4]
    );
    assert!(
        encoded[far + 3] * 4 < encoded[contact + 3],
        "reflection must fade strongly away from contact: near={:?}, far={:?}",
        &encoded[contact..contact + 4],
        &encoded[far..far + 4]
    );
    assert_eq!(encoded[contact + 3], linear[contact + 3]);
    assert_ne!(
        &encoded[contact..contact + 3],
        &linear[contact..contact + 3]
    );
    for (label, frame) in [("encoded", encoded), ("linear", linear)] {
        for pixel in frame.chunks_exact(4) {
            assert!(
                pixel[..3].iter().all(|&channel| channel <= pixel[3]),
                "{label} reflection must remain premultiplied: {pixel:?}"
            );
        }
    }

    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_cube_shader_lit_mode_respects_output_domain_and_opaque_regions() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping cube color-domain test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::CUBE_VERTEX_SHADER,
        super::shaders::CUBE_FRAGMENT_SHADER,
    )
    .expect("cube shaders must link");
    let identity = [
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ];
    let render = |input: [u8; 4], scene_linear: i32, has_alpha: i32| {
        render_quad(gl, program, input, 8, 8, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &identity);
            gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &identity);
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_aspect").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_brightness").as_ref(), 1.0);
            gl.uniform_3_f32(u("u_camera").as_ref(), 0.0, 0.0, -4.0);
            gl.uniform_4_f32(u("u_accent").as_ref(), 0.0, 0.0, 0.0, 0.0);
            gl.uniform_1_f32(u("u_alpha").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_desat").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_edge").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_lit").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
            gl.uniform_1_i32(u("u_has_alpha").as_ref(), has_alpha);
            gl.uniform_1_i32(u("u_filler").as_ref(), 0);
        })
    };

    assert_pixel(
        render([128, 128, 128, 255], 0, 1),
        [100, 100, 100, 255],
        2,
        "cube encoded output",
    );
    assert_pixel(
        render([128, 128, 128, 255], 1, 1),
        [43, 43, 43, 255],
        2,
        "cube scene-linear output",
    );
    assert_pixel(
        render([128, 64, 32, 128], 1, 1),
        [100, 22, 6, 255],
        2,
        "cube scene-linear premultiplied source",
    );
    let opaque_region = render([128, 64, 32, 128], 1, 0);
    assert_pixel(
        opaque_region,
        [43, 10, 3, 255],
        2,
        "cube scene-linear opaque region",
    );
    assert_pixel(
        render([128, 64, 32, 255], 1, 0),
        opaque_region,
        0,
        "opaque-region semantics ignore texture alpha",
    );

    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_cube_color_management_covers_solid_and_reflection() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping cube color-management test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::CUBE_VERTEX_SHADER,
        super::shaders::CUBE_FRAGMENT_SHADER,
    )
    .expect("cube shaders must link");
    let identity4 = [
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ];
    let identity3 = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    let render = |input: [u8; 4],
                  managed: i32,
                  reflection: i32,
                  scene_linear: i32,
                  matrix: [f32; 9],
                  decode_tf: i32,
                  decode_gamma: f32,
                  encode_tf: i32,
                  encode_gamma: f32| {
        render_quad(gl, program, input, 16, 16, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &identity4);
            gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &identity4);
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_aspect").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_brightness").as_ref(), 1.0);
            gl.uniform_3_f32(u("u_camera").as_ref(), 0.0, 0.0, -4.0);
            gl.uniform_4_f32(u("u_accent").as_ref(), 0.0, 0.0, 0.0, 0.0);
            gl.uniform_1_f32(u("u_alpha").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_desat").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_edge").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_lit").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
            gl.uniform_1_i32(u("u_has_alpha").as_ref(), 1);
            gl.uniform_1_i32(u("u_filler").as_ref(), 0);
            gl.uniform_1_i32(u("u_reflection").as_ref(), reflection);
            gl.uniform_1_f32(u("u_floor_y").as_ref(), 0.0);
            gl.uniform_1_i32(u("u_color_managed").as_ref(), managed);
            gl.uniform_matrix_3_f32_slice(u("u_color_matrix").as_ref(), false, &matrix);
            gl.uniform_1_i32(u("u_decode_tf").as_ref(), decode_tf);
            gl.uniform_1_f32(u("u_decode_gamma").as_ref(), decode_gamma);
            gl.uniform_1_i32(u("u_encode_tf").as_ref(), encode_tf);
            gl.uniform_1_f32(u("u_encode_gamma").as_ref(), encode_gamma);
        })
    };

    let input = [160, 96, 48, 255];
    let unmanaged = render(input, 0, 0, 0, identity3, 0, 1.0, 0, 1.0);
    let identity = render(input, 1, 0, 0, identity3, 0, 1.0, 0, 1.0);
    assert_eq!(
        unmanaged, identity,
        "explicit linear identity must preserve the ordinary face material"
    );

    let channel_cycle = crate::backend::wayland_udev::color_pipeline::ColorTransform {
        inverse_eotf: crate::backend::wayland_udev::color_pipeline::TransferKind::Linear,
        matrix_row_major: [0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0],
        forward_eotf: crate::backend::wayland_udev::color_pipeline::TransferKind::Linear,
    }
    .matrix_column_major();
    let transformed = render(input, 1, 0, 0, channel_cycle, 0, 1.0, 0, 1.0);
    let cycled_reference = render([96, 48, 160, 255], 0, 0, 0, identity3, 0, 1.0, 0, 1.0);
    assert_pixel(
        transformed,
        cycled_reference,
        2,
        "non-symmetric overview gamut matrix",
    );
    assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);

    let reflected_unmanaged = render(input, 0, 1, 0, identity3, 0, 1.0, 0, 1.0);
    let reflected_transformed = render(input, 1, 1, 0, channel_cycle, 0, 1.0, 0, 1.0);
    let reflected_reference = render([96, 48, 160, 255], 0, 1, 0, identity3, 0, 1.0, 0, 1.0);
    assert_pixel(
        reflected_transformed,
        reflected_reference,
        2,
        "mirrored non-symmetric overview gamut matrix",
    );
    assert_eq!(reflected_transformed[3], reflected_unmanaged[3]);

    // Same-space HDR is mathematically an identity in encoded output, but it
    // must remain an explicit plan so a scene-linear target decodes the stated
    // EOTF instead of falling through to the undescribed-sRGB assumption.
    for (label, tf, gamma, hdr_input) in [
        ("Power-1.8", 1, 1.8, [128, 128, 128, 255]),
        ("PQ", 4, 1.0, [130, 130, 130, 255]),
        ("HLG", 5, 1.0, [128, 128, 128, 255]),
    ] {
        let unmanaged_encoded = render(hdr_input, 0, 0, 0, identity3, 0, 1.0, 0, 1.0);
        let managed_encoded = render(hdr_input, 1, 0, 0, identity3, tf, gamma, tf, gamma);
        let managed_linear = render(hdr_input, 1, 0, 1, identity3, tf, gamma, tf, gamma);
        let fallback_linear = render(hdr_input, 0, 0, 1, identity3, 0, 1.0, 0, 1.0);
        assert_pixel(
            managed_encoded,
            unmanaged_encoded,
            3,
            &format!("same-space {label} encoded round-trip"),
        );
        assert!(
            (i32::from(managed_linear[0]) - i32::from(fallback_linear[0])).abs() > 10,
            "explicit {label} must decode differently from legacy sRGB: managed={managed_linear:?}, fallback={fallback_linear:?}"
        );
        for pixel in [
            unmanaged_encoded,
            managed_encoded,
            managed_linear,
            fallback_linear,
        ] {
            assert!(
                pixel[..3].iter().all(|&channel| channel <= pixel[3]),
                "{label} prism output must remain premultiplied: {pixel:?}"
            );
        }
    }

    // Nonlinear CM must operate on straight color: unpremultiply the source,
    // decode/convert it, then premultiply the converted contribution again.
    // The opaque backing makes the finished face opaque, so the half-alpha
    // result is the affine mix of the same straight opaque source and a fully
    // transparent source over that backing.
    let straight = [96, 128, 160, 255];
    let half_premultiplied = [48, 64, 80, 128];
    let opaque = render(straight, 1, 0, 1, identity3, 5, 1.0, 5, 1.0);
    let half = render(half_premultiplied, 1, 0, 1, identity3, 5, 1.0, 5, 1.0);
    let transparent = render([0, 0, 0, 0], 1, 0, 1, identity3, 5, 1.0, 5, 1.0);
    let hostile_transparent = render([255, 0, 255, 0], 1, 0, 1, identity3, 5, 1.0, 5, 1.0);
    assert_eq!(
        hostile_transparent, transparent,
        "RGB behind alpha=0 must not leak through nonlinear color conversion"
    );
    let source_alpha = 128.0 / 255.0;
    for channel in 0..3 {
        let expected = (opaque[channel] as f32 * source_alpha
            + transparent[channel] as f32 * (1.0 - source_alpha))
            .round() as i32;
        assert!(
            (i32::from(half[channel]) - expected).abs() <= 3,
            "premultiplied HLG channel {channel} must follow straight-color affine composition: opaque={opaque:?}, half={half:?}, transparent={transparent:?}"
        );
    }
    assert_eq!(opaque[3], 255);
    assert_eq!(half[3], 255);
    assert_eq!(transparent[3], 255);

    for pixel in [
        unmanaged,
        identity,
        transformed,
        cycled_reference,
        reflected_unmanaged,
        reflected_transformed,
        reflected_reference,
        opaque,
        half,
        transparent,
        hostile_transparent,
    ] {
        assert!(
            pixel[..3].iter().all(|&channel| channel <= pixel[3]),
            "color-managed prism output must remain premultiplied: {pixel:?}"
        );
    }

    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_overview_color_upload_is_column_major_and_resets() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping overview color upload test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    let transform = crate::backend::wayland_udev::color_pipeline::ColorTransform {
        inverse_eotf: crate::backend::wayland_udev::color_pipeline::TransferKind::Power {
            gamma_x10000: 18_000,
        },
        // Non-symmetric channel cycle: [r,g,b] -> [g,b,r].
        matrix_row_major: [0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0],
        forward_eotf: crate::backend::wayland_udev::color_pipeline::TransferKind::Hlg,
    };
    let expected_matrix = transform.matrix_column_major();

    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 32, 24, false)
            .expect("headless Wayland compositor must initialize");
        gl.UseProgram(compositor.cube_program);
        compositor.upload_overview_color_transform(&gl, Some(&transform));

        let mut managed = -1;
        gl.GetUniformiv(
            compositor.cube_program,
            compositor.cube_uniforms.color_managed,
            &mut managed,
        );
        assert_eq!(managed, 1);
        let mut matrix = [0.0_f32; 9];
        gl.GetUniformfv(
            compositor.cube_program,
            compositor.cube_uniforms.color_matrix,
            matrix.as_mut_ptr(),
        );
        assert_eq!(matrix, expected_matrix);

        let mut decode_tf = -1;
        let mut encode_tf = -1;
        let mut decode_gamma = 0.0;
        let mut encode_gamma = 0.0;
        gl.GetUniformiv(
            compositor.cube_program,
            compositor.cube_uniforms.decode_tf,
            &mut decode_tf,
        );
        gl.GetUniformiv(
            compositor.cube_program,
            compositor.cube_uniforms.encode_tf,
            &mut encode_tf,
        );
        gl.GetUniformfv(
            compositor.cube_program,
            compositor.cube_uniforms.decode_gamma,
            &mut decode_gamma,
        );
        gl.GetUniformfv(
            compositor.cube_program,
            compositor.cube_uniforms.encode_gamma,
            &mut encode_gamma,
        );
        assert_eq!(decode_tf, 1);
        assert_eq!(encode_tf, 5);
        assert!((decode_gamma - 1.8).abs() < 1.0e-6);
        assert!((encode_gamma - 1.0).abs() < 1.0e-6);
        assert_eq!(
            gl.GetError(),
            smithay::backend::renderer::gles::ffi::NO_ERROR
        );

        compositor.upload_overview_color_transform(&gl, None);
        gl.GetUniformiv(
            compositor.cube_program,
            compositor.cube_uniforms.color_managed,
            &mut managed,
        );
        assert_eq!(managed, 0, "an unmanaged face must clear hostile CM state");
        assert_eq!(
            gl.GetError(),
            smithay::backend::renderer::gles::ffi::NO_ERROR
        );

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

#[test]
fn wayland_cube_shader_filler_is_texture_independent_and_premultiplied() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping cube filler test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::CUBE_VERTEX_SHADER,
        super::shaders::CUBE_FRAGMENT_SHADER,
    )
    .expect("cube shaders must link");
    let identity = [
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ];
    let render = |input: [u8; 4], scene_linear: i32, color_managed: i32| {
        render_quad(gl, program, input, 16, 16, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &identity);
            gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &identity);
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_aspect").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_brightness").as_ref(), 1.0);
            gl.uniform_3_f32(u("u_camera").as_ref(), 0.0, 0.0, 4.0);
            gl.uniform_4_f32(u("u_accent").as_ref(), 0.32, 0.62, 1.0, 1.0);
            gl.uniform_1_f32(u("u_alpha").as_ref(), 0.65);
            gl.uniform_1_f32(u("u_desat").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_edge").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_lit").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
            // These values are intentionally hostile: filler material must
            // neither sample the texture nor inherit its alpha contract.
            gl.uniform_1_i32(u("u_has_alpha").as_ref(), 1);
            gl.uniform_1_i32(u("u_filler").as_ref(), 1);
            gl.uniform_1_i32(u("u_color_managed").as_ref(), color_managed);
            gl.uniform_matrix_3_f32_slice(
                u("u_color_matrix").as_ref(),
                false,
                &[0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            );
            gl.uniform_1_i32(u("u_decode_tf").as_ref(), 4);
            gl.uniform_1_f32(u("u_decode_gamma").as_ref(), 7.0);
            gl.uniform_1_i32(u("u_encode_tf").as_ref(), 5);
            gl.uniform_1_f32(u("u_encode_gamma").as_ref(), 0.2);
        })
    };

    let encoded = render([255, 0, 255, 0], 0, 1);
    assert_eq!(
        encoded,
        render([1, 240, 17, 255], 0, 1),
        "filler output must not depend on the bound texture"
    );
    assert_eq!(
        encoded,
        render([255, 0, 255, 0], 0, 0),
        "filler output must bypass hostile per-window color management"
    );
    let linear = render([255, 0, 255, 0], 1, 1);
    assert_ne!(
        &encoded[..3],
        &linear[..3],
        "scene-linear filler must decode encoded material constants"
    );
    for (label, pixel) in [("encoded", encoded), ("linear", linear)] {
        assert!(
            (164..=167).contains(&pixel[3]),
            "{label} filler must preserve global fade alpha: {pixel:?}"
        );
        assert!(
            pixel[..3].iter().all(|&channel| channel <= pixel[3]),
            "{label} filler must be premultiplied: {pixel:?}"
        );
    }

    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_overview_cap_shader_links_and_renders_scene_linear_premultiplied_pixels() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping overview cap test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::OVERVIEW_CAP_VERTEX_SHADER,
        super::shaders::OVERVIEW_CAP_FRAGMENT_SHADER,
    )
    .expect("overview cap shaders must link");
    for name in [
        "u_mvp",
        "u_model",
        "u_radius",
        "u_y",
        "u_sides",
        "u_color",
        "u_accent",
        "u_camera",
        "u_scene_linear",
        "u_reflection",
        "u_floor_y",
    ] {
        assert!(
            unsafe { gl.get_uniform_location(program, name) }.is_some(),
            "overview cap program optimized out required uniform {name}"
        );
    }

    let identity = [
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ];
    // Project model x/z onto clip x/y so the horizontal cap faces the
    // headless framebuffer instead of degenerating to a line.
    let cap_projection = [
        1.0, 0.0, 0.0, 0.0, // clip x = model x
        0.0, 0.0, 0.0, 0.0, // model y is intentionally projected out
        0.0, 1.0, 0.0, 0.0, // clip y = model z
        0.0, 0.0, 0.0, 1.0,
    ];
    let render = |scene_linear: i32| {
        render_program_frame(
            gl,
            program,
            [255, 0, 255, 0],
            64,
            64,
            [0.0, 0.0, 0.0, 0.0],
            |gl| unsafe {
                let u = |name: &str| gl.get_uniform_location(program, name);
                gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &cap_projection);
                gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &identity);
                gl.uniform_1_f32(u("u_radius").as_ref(), 0.72);
                gl.uniform_1_f32(u("u_y").as_ref(), 1.0);
                gl.uniform_1_f32(u("u_sides").as_ref(), 4.0);
                gl.uniform_4_f32(u("u_color").as_ref(), 0.25, 0.32, 0.45, 0.60);
                gl.uniform_3_f32(u("u_accent").as_ref(), 0.32, 0.62, 1.0);
                gl.uniform_3_f32(u("u_camera").as_ref(), 0.0, 4.0, 0.0);
                gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
                gl.uniform_1_i32(u("u_reflection").as_ref(), 0);
                gl.uniform_1_f32(u("u_floor_y").as_ref(), 0.0);
            },
            |gl| unsafe { gl.draw_arrays(glow::TRIANGLE_FAN, 0, 6) },
        )
    };

    let encoded = render(0);
    let linear = render(1);
    let centre = (32 * 64 + 32) * 4;
    let encoded_centre = &encoded[centre..centre + 4];
    let linear_centre = &linear[centre..centre + 4];
    assert!(
        (152..=154).contains(&encoded_centre[3]),
        "cap must preserve material alpha: {encoded_centre:?}"
    );
    assert_eq!(encoded_centre[3], linear_centre[3]);
    assert_ne!(
        &encoded_centre[..3],
        &linear_centre[..3],
        "scene-linear cap must decode its encoded material"
    );
    // In this projection the square's inscribed radius is about 16 pixels.
    // The hub should read as a light source distinct from the first groove.
    let groove = centre + 4 * 4;
    for frame in [&encoded, &linear] {
        assert!(
            frame[centre] > frame[groove].saturating_add(20),
            "the centre of the dial should shine brighter than its tracks"
        );
    }
    for (label, pixel) in [("encoded", encoded_centre), ("linear", linear_centre)] {
        assert!(
            pixel[..3].iter().all(|&channel| channel <= pixel[3]),
            "{label} cap must be premultiplied: {pixel:?}"
        );
    }
    assert_eq!(
        &encoded[..4],
        &[0, 0, 0, 0],
        "pixels outside the generated polygon must remain uncovered"
    );

    let render_reflection = |model_y: f32| {
        let mut model = identity;
        model[13] = model_y;
        render_program_frame(
            gl,
            program,
            [255, 0, 255, 0],
            64,
            64,
            [0.0, 0.0, 0.0, 0.0],
            |gl| unsafe {
                let u = |name: &str| gl.get_uniform_location(program, name);
                gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &cap_projection);
                gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &model);
                gl.uniform_1_f32(u("u_radius").as_ref(), 0.72);
                gl.uniform_1_f32(u("u_y").as_ref(), 1.0);
                gl.uniform_1_f32(u("u_sides").as_ref(), 4.0);
                gl.uniform_4_f32(u("u_color").as_ref(), 0.25, 0.32, 0.45, 0.60);
                gl.uniform_3_f32(u("u_accent").as_ref(), 0.32, 0.62, 1.0);
                gl.uniform_3_f32(u("u_camera").as_ref(), 0.0, 4.0, 0.0);
                gl.uniform_1_i32(u("u_scene_linear").as_ref(), 0);
                gl.uniform_1_i32(u("u_reflection").as_ref(), 1);
                gl.uniform_1_f32(u("u_floor_y").as_ref(), 0.0);
            },
            |gl| unsafe { gl.draw_arrays(glow::TRIANGLE_FAN, 0, 6) },
        )
    };
    // u_y=1 plus model_y=-1 puts this cap on the floor; translating the
    // identical projected fan further down only changes reflection falloff.
    let contact = render_reflection(-1.0);
    let far = render_reflection(-3.0);
    let contact_centre = &contact[centre..centre + 4];
    let far_centre = &far[centre..centre + 4];
    assert!(
        contact_centre[3] > 55,
        "reflected cap must remain visible at contact: {contact_centre:?}"
    );
    assert!(
        far_centre[3] * 4 < contact_centre[3],
        "reflected cap must fade below the floor: contact={contact_centre:?}, far={far_centre:?}"
    );
    for pixel in [contact_centre, far_centre] {
        assert!(
            pixel[..3].iter().all(|&channel| channel <= pixel[3]),
            "reflected cap must remain premultiplied: {pixel:?}"
        );
    }

    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_overview_backdrop_respects_the_output_color_domain() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping overview backdrop domain test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::VERTEX_SHADER,
        super::shaders::OVERVIEW_BG_FRAGMENT_SHADER,
    )
    .expect("overview backdrop shaders must link");
    let projection = ortho(8.0, 8.0);
    let render = |scene_linear: i32| {
        render_quad(gl, program, [0, 0, 0, 0], 8, 8, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 8.0, 8.0);
            gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &projection);
            gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
        })
    };

    let encoded = render(0);
    let linear = render(1);
    assert_pixel(encoded, [11, 14, 19, 199], 1, "encoded overview backdrop");
    assert_pixel(linear, [1, 1, 2, 199], 1, "linear overview backdrop");

    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_overview_skydome_is_static_scene_linear_and_premultiplied() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping overview skydome test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::VERTEX_SHADER,
        super::shaders::OVERVIEW_SKYDOME_FRAGMENT_SHADER,
    )
    .expect("overview skydome shaders must link");
    for name in [
        "u_rect",
        "u_projection",
        "u_opacity",
        "u_angle",
        "u_spin",
        "u_ground",
        "u_accent",
        "u_scene_linear",
    ] {
        assert!(
            unsafe { gl.get_uniform_location(program, name) }.is_some(),
            "overview skydome optimized out required uniform {name}"
        );
    }
    assert!(
        !super::shaders::OVERVIEW_SKYDOME_FRAGMENT_SHADER.contains("u_time"),
        "a settled skydome must not introduce an animation-only time source"
    );

    let projection = ortho(32.0, 32.0);
    let render = |scene_linear: i32, spin: f32| {
        render_quad_frame(gl, program, [255, 0, 255, 0], 32, 32, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 32.0, 32.0);
            gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &projection);
            gl.uniform_1_f32(u("u_opacity").as_ref(), 0.76);
            gl.uniform_1_f32(u("u_angle").as_ref(), 0.63);
            gl.uniform_1_f32(u("u_spin").as_ref(), spin);
            gl.uniform_2_f32(u("u_ground").as_ref(), 0.38, 0.72);
            gl.uniform_3_f32(u("u_accent").as_ref(), 0.32, 0.62, 1.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
        })
    };

    let encoded = render(0, 0.0);
    assert_eq!(
        encoded,
        render(0, 0.0),
        "same geometry and angle must produce a bit-stable static skydome"
    );
    let moving = render(0, 1.0);
    let floor = 32 * 20 * 4;
    assert_ne!(encoded[floor..], moving[floor..], "spin lights the floor");
    assert!(
        encoded
            .chunks_exact(4)
            .zip(moving.chunks_exact(4))
            .all(|(still, moving)| still[3] == moving[3]),
        "spin must not change the opacity envelope"
    );
    let linear = render(1, 0.0);
    let centre = (16 * 32 + 16) * 4;
    assert_eq!(encoded[centre + 3], linear[centre + 3]);
    assert_ne!(&encoded[centre..centre + 3], &linear[centre..centre + 3]);
    assert!((193..=195).contains(&encoded[centre + 3]));
    for (label, frame) in [("encoded", encoded), ("linear", linear)] {
        for pixel in frame.chunks_exact(4) {
            assert!(
                pixel[..3].iter().all(|&channel| channel <= pixel[3]),
                "{label} skydome must remain premultiplied: {pixel:?}"
            );
        }
    }

    unsafe { gl.delete_program(program) };
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_overview_skydome_responds_to_spin_only_in_the_switcher() {
    use crate::backend::x11::compositor::shaders as s;
    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        return;
    };
    let gl = &h.gl;
    let program = link(gl, s::VERTEX_SHADER, s::OVERVIEW_BG_FRAGMENT_SHADER)
        .expect("X11 skydome shaders must link");
    let projection = ortho(128.0, 72.0);
    let render = |overview: bool, spin: f32| {
        render_quad_frame(gl, program, [0; 4], 128, 72, |gl| unsafe {
            let u = |name: &str| gl.get_uniform_location(program, name);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0., 0., 128., 72.);
            gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &projection);
            gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_overview").as_ref(), i32::from(overview));
            gl.uniform_1_f32(u("u_spin").as_ref(), spin);
            gl.uniform_2_f32(u("u_ground").as_ref(), 0.14, 0.62);
            gl.uniform_3_f32(u("u_accent").as_ref(), 0.75, 0.23, 0.49);
        })
    };
    let workspace = render(false, 0.);
    let still = render(true, 0.);
    let moving = render(true, 1.);
    assert!(moving != still);
    assert!(
        workspace == render(false, 1.),
        "overview lighting must not leak into a later tag switch"
    );
    assert!(
        still.chunks_exact(4).all(|p| p[3] == 255),
        "settled sky must cover bars and windows on every pixel"
    );
    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_overview_keeps_the_live_face_above_tabs_and_leaves_the_other_output_alone() {
    use crate::backend::compositor_common::window_tabs::{Tab, TabGroup};
    use smithay::backend::renderer::gles::ffi;
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        for linear in [false, true] {
            let mut c = super::WaylandCompositor::new(&gl, 640, 240, false).unwrap();
            c.scene_linear_requested = linear;
            c.sync_scene_linear_target(&gl);
            c.active_opacity = 1.;
            c.inactive_opacity = 1.;
            c.inactive_dim = 1.;
            c.inactive_desaturate = 0.;
            c.border_enabled = false;
            c.shadow_enabled = false;
            c.window_animation_enabled = false;
            c.edge_glow_enabled = false;
            c.blur_enabled = false;
            c.overview_enabled = true;
            c.window_tabs_enabled = true;
            c.set_window_groups(
                [0., 320.]
                    .map(|x| TabGroup {
                        bar: [x, 0., 320., 22.],
                        tabs: vec![
                            Tab {
                                title: "One".into(),
                                active: true,
                                window: 1,
                            },
                            Tab {
                                title: "Two".into(),
                                active: false,
                                window: 2,
                            },
                        ],
                    })
                    .to_vec(),
            );
            c.tab_appears
                .advance(std::time::Instant::now(), &c.window_groups, false);
            let colors = [[232, 0, 0, 255], [0, 0, 232, 255], [0, 232, 0, 255]];
            let textures = colors.map(|color| create_element_texture(&gl, 1, 1, &color));
            // Blue exceeds the right and bottom edges of the framebuffer
            // (a minimum-sized tile), but is visible only on the right head.
            // Green really spans two heads. Its left portion must survive.
            let scene = [
                (1, 0, 22, 320, 218),
                (2, 320, 22, 360, 248),
                (3, 296, 160, 64, 48),
            ];
            for ((id, _, _, w, h), texture) in scene.into_iter().zip(textures) {
                insert_opaque_test_window(&mut c, id, texture, w, h);
            }
            let draw = |c: &mut super::WaylandCompositor| {
                c.force_full_redraw();
                assert!(c.render_frame(&gl, &scene, Some(2), linear, linear, false, None, true));
                let frame = read_fbo_frame(&gl, c.capture_readback_fbo().unwrap(), 640, 240);
                move |x, y| frame_pixel(&frame, 640, 240, x, y)
            };
            let desktop = draw(&mut c);
            assert_pixel(desktop(610, 120), colors[1], 2, "ordinary desktop");
            c.set_overview_monitor(320, 0, 320, 240);
            c.set_overview_mode(true, &[(2, 0., 0., 1., 1., true, "Blue".into())]);
            c.overview_opacity = 1.;
            let overview = draw(&mut c);
            assert!(!c.composited_window_bounds.contains_key(&2));
            assert!(overview(480, 120)[2] > 128, "blue live face");
            assert!(
                overview(610, 120)[2] < 110,
                "no second client behind the prism"
            );
            assert_ne!(overview(370, 11), desktop(370, 11), "tabs below skydome");
            assert_pixel(overview(50, 11), desktop(50, 11), 1, "neighbor tabs");
            assert_pixel(overview(90, 120), colors[0], 2, "neighbor client");
            assert_pixel(overview(308, 184), colors[2], 2, "spanning client");

            // Slot 0 survives, slot 1 is new. Drawing at a fractional drag
            // offset must not paint, crop or tint the neighbouring head.
            c.set_overview_mode(
                true,
                &[
                    (2, 0., 0., 1., 1., true, "Blue".into()),
                    (3, 0., 0., 1., 1., false, "Green".into()),
                ],
            );
            c.set_overview_drag(Some((0, 0.375)));
            let turn = draw(&mut c);
            assert_pixel(turn(308, 184), colors[2], 2, "drag across seam");
            assert_eq!(c.overview_title_textures.len(), 2);
            let blue = c.overview_title_textures[0].0;
            assert_ne!(blue, 0);
            assert_eq!(c.overview_title_textures[1].0, 0);
            c.set_overview_selection(3);
            c.set_overview_drag(Some((1, 0.0)));
            let turned = draw(&mut c);
            assert!(turned(480, 120)[1] > 128, "selected live green face");
            assert_eq!(c.overview_title_textures[0].0, blue);
            assert_ne!(c.overview_title_textures[1].0, 0);
            c.set_overview_drag(None);
            c.set_overview_mode(true, &[(2, 0., 0., 1., 1., true, "Blue".into())]);
            c.set_overview_drag(Some((0, 0.0)));
            c.set_overview_drag(None);
            c.set_overview_monitor(0, 0, 640, 240);
            let full = draw(&mut c);
            assert!(!c.composited_window_bounds.contains_key(&2));
            assert!(full(320, 120)[2] > 128, "full canvas live face");
            assert!(full(610, 120)[2] < 110, "no offscreen tile behind sky");
            c.set_overview_mode(false, &[]);
            c.overview_opacity = 0.;
            assert_pixel(draw(&mut c)(610, 120), colors[1], 2, "desktop restored");
            assert!(c.overview_title_textures.is_empty());
            c.windows.clear();
            gl.DeleteTextures(3, textures.as_ptr());
            c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor);
            assert_eq!(gl.GetError(), ffi::NO_ERROR);
        }
    }
}

#[test]
fn wayland_minimized_thumbnail_program_links() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping minimized thumbnail link test");
        return;
    };
    let program = link(
        &h.gl,
        super::minimized_thumbnail::THUMBNAIL_DOWNSAMPLE_VERTEX_SHADER,
        crate::backend::compositor_common::minimized_thumbnail::THUMBNAIL_DOWNSAMPLE_FRAGMENT_SHADER,
    )
    .unwrap_or_else(|error| panic!("minimized thumbnail shader failed to link: {error}"));
    unsafe { h.gl.delete_program(program) };
}

fn assert_constructor_probe_names_are_deleted(
    gl: &smithay::backend::renderer::gles::ffi::Gles2,
    probe: &super::CompositorConstructionProbe,
) {
    unsafe {
        for &program in &probe.programs {
            assert_eq!(
                gl.IsProgram(program),
                0,
                "constructor program {program} survived rollback"
            );
        }
        for &vertex_array in &probe.vertex_arrays {
            assert_eq!(
                gl.IsVertexArray(vertex_array),
                0,
                "constructor VAO {vertex_array} survived rollback"
            );
        }
        for &buffer in &probe.buffers {
            assert_eq!(
                gl.IsBuffer(buffer),
                0,
                "constructor buffer {buffer} survived rollback"
            );
        }
        for &framebuffer in &probe.framebuffers {
            assert_eq!(
                gl.IsFramebuffer(framebuffer),
                0,
                "constructor framebuffer {framebuffer} survived rollback"
            );
        }
        for &texture in &probe.textures {
            assert_eq!(
                gl.IsTexture(texture),
                0,
                "constructor texture {texture} survived rollback"
            );
        }

        for (binding, label) in [
            (
                smithay::backend::renderer::gles::ffi::CURRENT_PROGRAM,
                "program",
            ),
            (
                smithay::backend::renderer::gles::ffi::VERTEX_ARRAY_BINDING,
                "vertex array",
            ),
            (
                smithay::backend::renderer::gles::ffi::ARRAY_BUFFER_BINDING,
                "array buffer",
            ),
            (
                smithay::backend::renderer::gles::ffi::FRAMEBUFFER_BINDING,
                "framebuffer",
            ),
            (
                smithay::backend::renderer::gles::ffi::TEXTURE_BINDING_2D,
                "2D texture",
            ),
        ] {
            let mut value = -1;
            gl.GetIntegerv(binding, &mut value);
            assert_eq!(value, 0, "constructor rollback left {label} bound");
        }
    }
}

unsafe fn expect_constructor_error(
    gl: &smithay::backend::renderer::gles::ffi::Gles2,
    result: Result<super::WaylandCompositor, String>,
    message: &str,
) -> String {
    match result {
        Err(error) => error,
        Ok(mut compositor) => {
            unsafe {
                compositor.release_gpu_resources(
                    gl,
                    super::CompositorOutputTextureOwnership::RawCompositor,
                );
            }
            panic!("{message}");
        }
    }
}

#[test]
fn wayland_constructor_rolls_back_every_raw_gpu_name_on_failure() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping constructor rollback test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    unsafe {
        // A synthetic shader-stage failure exercises the same `?` exits as a
        // real compile/link error and includes the independently-owned
        // thumbnail program in the rollback inventory.
        let mut program_failure = super::CompositorConstructionProbe {
            fail_before_program_count: Some(12),
            ..Default::default()
        };
        let error = expect_constructor_error(
            &gl,
            super::WaylandCompositor::new_inner(&gl, 64, 48, false, Some(&mut program_failure)),
            "injected program construction failure must propagate",
        );
        assert!(error.contains("before program 12"));
        assert_eq!(program_failure.programs.len(), 12);
        assert!(program_failure.vertex_arrays.is_empty());
        assert_constructor_probe_names_are_deleted(&gl, &program_failure);

        // Fail after several complete framebuffer pairs.  The failing helper
        // owns and self-cleans its incomplete pair; the guard must clean every
        // earlier program, VAO/VBO, FBO and texture.
        let mut framebuffer_failure = super::CompositorConstructionProbe {
            fail_before_framebuffer_count: Some(4),
            ..Default::default()
        };
        let error = expect_constructor_error(
            &gl,
            super::WaylandCompositor::new_inner(&gl, 64, 48, false, Some(&mut framebuffer_failure)),
            "injected framebuffer construction failure must propagate",
        );
        assert!(error.contains("framebuffer"));
        assert_eq!(framebuffer_failure.programs.len(), 26);
        assert_eq!(framebuffer_failure.vertex_arrays.len(), 1);
        assert_eq!(framebuffer_failure.buffers.len(), 1);
        assert_eq!(framebuffer_failure.framebuffers.len(), 4);
        assert_eq!(framebuffer_failure.textures.len(), 4);
        assert_constructor_probe_names_are_deleted(&gl, &framebuffer_failure);

        // The final injection happens after the complete Self value exists,
        // proving the guard remains armed through particle resources and all
        // aggregate field initialization until the explicit commit.
        let mut commit_failure = super::CompositorConstructionProbe {
            fail_before_commit: true,
            ..Default::default()
        };
        let error = expect_constructor_error(
            &gl,
            super::WaylandCompositor::new_inner(&gl, 64, 48, false, Some(&mut commit_failure)),
            "injected pre-commit failure must propagate",
        );
        assert!(error.contains("before commit"));
        assert_eq!(commit_failure.programs.len(), 26);
        assert_eq!(commit_failure.vertex_arrays.len(), 2);
        assert_eq!(commit_failure.buffers.len(), 2);
        assert!(commit_failure.framebuffers.len() >= 10);
        assert_eq!(
            commit_failure.framebuffers.len(),
            commit_failure.textures.len()
        );
        assert_constructor_probe_names_are_deleted(&gl, &commit_failure);
    }
}

#[test]
fn wayland_dvr_socket_upload_draw_disconnect_and_resize_are_one_bounded_lifecycle() {
    use smithay::backend::renderer::gles::ffi;
    use std::io::{Read, Write};
    use std::os::unix::{fs::PermissionsExt, net::UnixStream};
    use std::time::{Duration, Instant};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GLES unavailable - skipping DVR consumer lifecycle");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    let directory = std::env::temp_dir().join(format!(
        "jwm-wayland-dvr-{}-{}",
        std::process::id(),
        super::next_output_texture_generation()
    ));
    std::fs::create_dir(&directory).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = directory.join("visual.sock");
    let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        compositor
            .initialize_desktop_visual_at(&gl, socket.clone(), event_loop.get_signal())
            .unwrap();
        let mut producer = UnixStream::connect(&socket).unwrap();
        producer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut hello = [0u8; desktop_visual::HEADER_BYTES];
        producer.read_exact(&mut hello).unwrap();
        assert_eq!(
            desktop_visual::Hello::parse(&hello).unwrap().output,
            desktop_visual::OutputSize {
                width: 64,
                height: 48
            }
        );
        let header = desktop_visual::Header {
            width: 2,
            height: 2,
            stride: 8,
            alpha: desktop_visual::AlphaMode::Opaque,
            sequence: 1,
            timestamp_ns: 0,
        };
        producer.write_all(&header.encode().unwrap()).unwrap();
        producer.write_all(&[250u8, 30, 10, 0].repeat(4)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            compositor.poll_desktop_visual(&gl);
            if compositor.desktop_visual.as_ref().unwrap().visible() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "complete DVR frame was never uploaded"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let rect = crate::backend::api::CompositorRect::new(0., 0., 64., 48.);
        assert_eq!(
            compositor.direct_scanout_block_reason(rect, None, None),
            Some("desktop visual layer requires composition")
        );
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Viewport(0, 0, 64, 48);
        gl.ClearColor(0., 0., 1., 1.);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        compositor.render_desktop_visual(&gl, &ortho(64., 48.), false);
        let pixels = read_fbo_frame(&gl, compositor.output_fbo, 64, 48);
        assert!(
            pixels
                .chunks_exact(4)
                .all(|pixel| pixel == [250, 30, 10, 255])
        );
        // Observe the actual completed wakes, not a transient pending=false:
        // set_waker, authenticated connection, then publication of this frame.
        // No route exists yet and the producer remains connected and idle.
        let deadline = Instant::now() + Duration::from_secs(2);
        while compositor
            .desktop_visual
            .as_ref()
            .unwrap()
            .wake_count_for_test()
            < 3
        {
            assert!(
                Instant::now() < deadline,
                "static frame publication wake did not complete within 2 seconds"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            compositor
                .desktop_visual
                .as_ref()
                .unwrap()
                .wake_count_for_test(),
            3
        );
        compositor.poll_desktop_visual(&gl);
        assert!(
            compositor.desktop_visual.as_ref().unwrap().visible(),
            "draining the publication wake must retain the static frame"
        );
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Viewport(0, 0, 64, 48);
        gl.ClearColor(0., 0., 1., 1.);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        compositor.render_desktop_visual(&gl, &ortho(64., 48.), false);
        assert_eq!(
            read_fbo_frame(&gl, compositor.output_fbo, 64, 48),
            pixels,
            "draining the publication wake must not change the static pixels"
        );
        assert!(
            !compositor.desktop_visual.as_ref().unwrap().pending(),
            "static frame must not keep scheduling work"
        );
        let selected_socket = directory.join("DP-1.sock");
        let configured =
            std::collections::BTreeMap::from([("DP-1".to_string(), selected_socket.clone())]);
        let layout = [("DP-1".to_string(), [32., 0., 32., 48.])];
        compositor.configure_desktop_visual_outputs_at(&gl, &layout, &configured);
        let mut selected = UnixStream::connect(&selected_socket).unwrap();
        selected
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        selected.read_exact(&mut hello).unwrap();
        assert_eq!(
            desktop_visual::Hello::parse(&hello).unwrap().output,
            desktop_visual::OutputSize {
                width: 32,
                height: 48
            }
        );
        selected.write_all(&header.encode().unwrap()).unwrap();
        selected.write_all(&[0u8, 255, 0, 255].repeat(4)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            compositor.poll_desktop_visual(&gl);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
            compositor.render_desktop_visual(&gl, &ortho(64., 48.), false);
            let pixels = read_fbo_frame(&gl, compositor.output_fbo, 64, 48);
            if pixels[(24 * 64 + 48) * 4..][..4] == [0, 255, 0, 255] {
                assert_eq!(&pixels[(24 * 64 + 16) * 4..][..4], &[250, 30, 10, 255]);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "selected output frame did not draw in its own rectangle"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        compositor.configure_desktop_visual_outputs_at(&gl, &[], &configured);
        assert!(
            !selected_socket.exists(),
            "unplug withdraws the exact selected endpoint"
        );
        // Same-size replug is a fresh socket/connection and cannot retain pixels.
        compositor.configure_desktop_visual_outputs_at(&gl, &layout, &configured);
        let mut replugged = UnixStream::connect(&selected_socket).unwrap();
        replugged
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        replugged.read_exact(&mut hello).unwrap();
        assert_eq!(
            desktop_visual::Hello::parse(&hello).unwrap().output,
            desktop_visual::OutputSize {
                width: 32,
                height: 48
            }
        );
        drop(selected);
        drop(replugged);
        compositor.configure_desktop_visual_outputs_at(&gl, &[], &configured);
        compositor.resize(&gl, 32, 24).unwrap();
        compositor.poll_desktop_visual(&gl);
        assert!(
            !compositor.desktop_visual.as_ref().unwrap().visible(),
            "old canvas cannot survive resize"
        );
        drop(producer);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            compositor.poll_desktop_visual(&gl);
            if !compositor.desktop_visual.as_ref().unwrap().pending() {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut producer = UnixStream::connect(&socket).unwrap();
        producer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        producer.read_exact(&mut hello).unwrap();
        assert_eq!(
            desktop_visual::Hello::parse(&hello).unwrap().output,
            desktop_visual::OutputSize {
                width: 32,
                height: 24
            }
        );
        drop(producer);
        compositor
            .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor);
        assert!(
            !socket.exists(),
            "DVR teardown must remove its owned endpoint"
        );
    }
    std::fs::remove_dir(directory).unwrap();
}

#[test]
fn wayland_resize_failure_keeps_the_complete_old_target_chain() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping transactional resize test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 64, 48, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(
            compositor.linear_fbo, 0,
            "headless GLES3 must provide the requested FP16 scene target"
        );

        let (capture_fbo, capture_texture) = super::create_fbo_texture(&gl, 64, 48);
        compositor.capture_view_fbo = capture_fbo;
        compositor.capture_view_texture = capture_texture;
        compositor.capture_view_size = (64, 48);
        let old_size = compositor.screen_size();
        let old_generation = compositor.output_texture_generation();
        let old_framebuffers = std::iter::once(compositor.output_fbo)
            .chain(std::iter::once(compositor.linear_fbo))
            .chain(std::iter::once(compositor.scene_fbo))
            .chain(compositor.blur_fbos.iter().map(|level| level.fbo))
            .chain(std::iter::once(compositor.postprocess_fbo))
            .chain(std::iter::once(compositor.transition_fbo))
            .chain(std::iter::once(compositor.capture_view_fbo))
            .collect::<Vec<_>>();
        let old_textures = std::iter::once(compositor.output_texture)
            .chain(std::iter::once(compositor.linear_texture))
            .chain(std::iter::once(compositor.scene_texture))
            .chain(compositor.blur_fbos.iter().map(|level| level.texture))
            .chain(std::iter::once(compositor.postprocess_texture))
            .chain(std::iter::once(compositor.transition_texture))
            .chain(std::iter::once(compositor.capture_view_texture))
            .collect::<Vec<_>>();

        // Fail only after several replacement pairs exist. The allocation
        // guard must delete those new names without changing any live field.
        let mut resize_failure = super::CompositorConstructionProbe {
            fail_before_framebuffer_count: Some(4),
            ..Default::default()
        };
        let error = compositor
            .resize_inner(&gl, 96, 72, Some(&mut resize_failure))
            .expect_err("injected resize allocation failure must propagate");
        assert!(error.contains("framebuffer"));
        assert_eq!(resize_failure.framebuffers.len(), 4);
        assert_eq!(resize_failure.textures.len(), 4);
        assert_eq!(compositor.screen_size(), old_size);
        assert_eq!(compositor.output_texture_generation(), old_generation);
        assert_eq!(
            old_framebuffers,
            std::iter::once(compositor.output_fbo)
                .chain(std::iter::once(compositor.linear_fbo))
                .chain(std::iter::once(compositor.scene_fbo))
                .chain(compositor.blur_fbos.iter().map(|level| level.fbo))
                .chain(std::iter::once(compositor.postprocess_fbo))
                .chain(std::iter::once(compositor.transition_fbo))
                .chain(std::iter::once(compositor.capture_view_fbo))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            old_textures,
            std::iter::once(compositor.output_texture)
                .chain(std::iter::once(compositor.linear_texture))
                .chain(std::iter::once(compositor.scene_texture))
                .chain(compositor.blur_fbos.iter().map(|level| level.texture))
                .chain(std::iter::once(compositor.postprocess_texture))
                .chain(std::iter::once(compositor.transition_texture))
                .chain(std::iter::once(compositor.capture_view_texture))
                .collect::<Vec<_>>()
        );
        for &framebuffer in &old_framebuffers {
            assert_eq!(gl.IsFramebuffer(framebuffer), 1);
        }
        for &texture in &old_textures {
            assert_eq!(gl.IsTexture(texture), 1);
        }
        assert_constructor_probe_names_are_deleted(&gl, &resize_failure);

        let mut max_texture_size = 0;
        gl.GetIntegerv(super::GL_MAX_TEXTURE_SIZE, &mut max_texture_size);
        let error = compositor
            .resize(&gl, max_texture_size as u32 + 1, 48)
            .expect_err("oversized compositor targets must be rejected");
        assert!(error.contains("GL_MAX_TEXTURE_SIZE"));
        assert_eq!(compositor.screen_size(), old_size);

        // Preparation spans the KMS transaction without publishing dimensions
        // or losing the currently usable chain. Failed modesets cancel only
        // the candidate, including repeated prepare/cancel cycles.
        for attempt in 0..100 {
            compositor
                .prepare_resize(&gl, 80 + attempt % 2, 60)
                .unwrap();
            assert_eq!(compositor.screen_size(), old_size);
            assert_eq!(compositor.output_texture_generation(), old_generation);
            let candidate = compositor.prepared_resize.as_ref().unwrap();
            let candidate_texture = candidate.targets.output_texture;
            let candidate_fbo = candidate.targets.output_fbo;
            assert_eq!(gl.IsTexture(candidate_texture), 1);
            assert_eq!(gl.IsFramebuffer(candidate_fbo), 1);
            compositor.discard_prepared_resize(&gl);
            assert!(compositor.prepared_resize.is_none());
            assert_eq!(gl.IsTexture(candidate_texture), 0);
            assert_eq!(gl.IsFramebuffer(candidate_fbo), 0);
            for &texture in &old_textures {
                assert_eq!(gl.IsTexture(texture), 1);
            }
        }
        compositor.prepare_resize(&gl, 80, 60).unwrap();
        // Simulate another publication while the candidate was staged. A stale
        // generation cannot replace live targets even when numeric GL names
        // might eventually be recycled.
        compositor
            .prepared_resize
            .as_mut()
            .unwrap()
            .source_generation = old_generation.wrapping_add(1);
        let stale = compositor
            .prepared_resize
            .as_ref()
            .unwrap()
            .targets
            .output_texture;
        assert!(compositor.commit_prepared_resize(&gl).is_err());
        assert_eq!(compositor.screen_size(), old_size);
        assert_eq!(gl.IsTexture(stale), 0);

        compositor
            .resize(&gl, 80, 60)
            .expect("complete replacement chain should resize transactionally");
        assert_eq!(compositor.screen_size(), (80, 60));
        assert_eq!(compositor.capture_view_size, (80, 60));
        assert_eq!(gl.IsTexture(compositor.capture_view_texture), 1);
        assert_ne!(compositor.output_texture_generation(), old_generation);
        assert_ne!(compositor.linear_fbo, 0);
        for &framebuffer in &old_framebuffers {
            assert_eq!(gl.IsFramebuffer(framebuffer), 0);
        }
        for &texture in &old_textures {
            assert_eq!(gl.IsTexture(texture), 0);
        }

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

#[test]
fn wayland_scene_linear_delivery_blocks_scanout_but_accepts_annotation_tail() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping scene-linear safety test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 32, 24, false)
            .expect("headless Wayland compositor must initialize");
        let saved_requested = compositor.scene_linear_requested;
        let saved_linear_fbo = compositor.linear_fbo;
        compositor.scene_linear_requested = true;
        // The policy only needs a live non-zero target. Borrow an existing GL
        // name for the assertion and restore it before resource teardown.
        compositor.linear_fbo = compositor.output_fbo;

        assert_eq!(
            compositor.direct_scanout_block_reason(
                crate::backend::api::CompositorRect::new(0.0, 0.0, 32.0, 24.0),
                None,
                None
            ),
            Some("scene-linear output conversion requires composition")
        );

        compositor.annotation_active = true;
        compositor.annotation_strokes.clear();
        compositor.annotation_quads.clear();
        compositor.annotation_labels.clear();
        assert!(
            compositor.linear_tail_status().linear_tail_safe(),
            "annotation-only late passes use common-linear delivery"
        );

        compositor.scene_linear_requested = saved_requested;
        compositor.linear_fbo = saved_linear_fbo;
    }
}

/// Premultiplied passthrough standing in for Smithay's KMS element draw:
/// the scanout assembly samples the element texture unchanged and blends it
/// (GL_ONE, GL_ONE_MINUS_SRC_ALPHA) over the compositor texture in the
/// encoded domain.
const KMS_PASSTHROUGH_FRAGMENT: &str = r#"#version 300 es
precision mediump float;
uniform sampler2D u_texture;
in vec2 v_uv;
out vec4 frag_color;
void main() { frag_color = texture(u_texture, v_uv); }
"#;

/// Read back a whole compositor-owned FBO in GL's bottom-left row order.
unsafe fn read_fbo_frame(
    gl: &smithay::backend::renderer::gles::ffi::Gles2,
    fbo: u32,
    w: i32,
    h: i32,
) -> Vec<u8> {
    use smithay::backend::renderer::gles::ffi;
    unsafe {
        gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
        let mut frame = vec![0u8; (w * h * 4) as usize];
        gl.ReadPixels(
            0,
            0,
            w,
            h,
            ffi::RGBA,
            ffi::UNSIGNED_BYTE,
            frame.as_mut_ptr().cast(),
        );
        gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
        frame
    }
}

/// Sample `frame` (bottom-left row order) at top-left-origin coordinates.
fn frame_pixel(frame: &[u8], w: usize, h: usize, x: usize, y_top_left: usize) -> [u8; 4] {
    let row = h - 1 - y_top_left;
    let idx = (row * w + x) * 4;
    [frame[idx], frame[idx + 1], frame[idx + 2], frame[idx + 3]]
}

/// Upload `pixels` (top-to-bottom RGBA rows) as a GL texture the compositor
/// may stage as an external element.
unsafe fn create_element_texture(
    gl: &smithay::backend::renderer::gles::ffi::Gles2,
    w: i32,
    h: i32,
    pixels: &[u8],
) -> u32 {
    use smithay::backend::renderer::gles::ffi;
    unsafe {
        let mut tex = 0;
        gl.GenTextures(1, &mut tex);
        gl.BindTexture(ffi::TEXTURE_2D, tex);
        gl.TexImage2D(
            ffi::TEXTURE_2D,
            0,
            ffi::RGBA as i32,
            w,
            h,
            0,
            ffi::RGBA,
            ffi::UNSIGNED_BYTE,
            pixels.as_ptr().cast(),
        );
        gl.TexParameteri(
            ffi::TEXTURE_2D,
            ffi::TEXTURE_MIN_FILTER,
            ffi::NEAREST as i32,
        );
        gl.TexParameteri(
            ffi::TEXTURE_2D,
            ffi::TEXTURE_MAG_FILTER,
            ffi::NEAREST as i32,
        );
        gl.TexParameteri(
            ffi::TEXTURE_2D,
            ffi::TEXTURE_WRAP_S,
            ffi::CLAMP_TO_EDGE as i32,
        );
        gl.TexParameteri(
            ffi::TEXTURE_2D,
            ffi::TEXTURE_WRAP_T,
            ffi::CLAMP_TO_EDGE as i32,
        );
        gl.BindTexture(ffi::TEXTURE_2D, 0);
        tex
    }
}

/// CPU model of the internalized pipeline for one pixel: premultiplied
/// encoded source → unpremultiply → sRGB ingress decode → premultiply →
/// linear over-blend over the decoded background → the region's delivery
/// tone-map plan → output OETF. The plan is taken from the region under test
/// so the oracle and the shader share one delivery decision; the SDR plan is
/// `OutputToneMapPlan::IDENTITY`, for which the tone-map stage is a bitwise
/// no-op.
fn internalized_pixel_oracle(
    src: [u8; 4],
    dst_encoded: [u8; 4],
    transfer: crate::backend::wayland_udev::color_pipeline::TransferKind,
    tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan,
) -> [u8; 4] {
    use crate::backend::wayland_udev::color_pipeline::TransferKind;
    let src_a = f32::from(src[3]) / 255.0;
    let mut blended = [0.0f32; 3];
    for (channel, blended) in blended.iter_mut().enumerate() {
        let premult = f32::from(src[channel]) / 255.0;
        let straight = if src_a > 1e-6 { premult / src_a } else { 0.0 };
        let src_linear = TransferKind::Srgb.inverse(straight.clamp(0.0, 1.0)) * src_a;
        let dst_linear = TransferKind::Srgb.inverse(f32::from(dst_encoded[channel]) / 255.0);
        *blended = src_linear + (1.0 - src_a) * dst_linear;
    }
    let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let encoded = tone_map.map_rgb_to_output_scale(blended, transfer);
    [
        quantize(transfer.forward(encoded[0])),
        quantize(transfer.forward(encoded[1])),
        quantize(transfer.forward(encoded[2])),
        quantize(src_a + (1.0 - src_a) * f32::from(dst_encoded[3]) / 255.0),
    ]
}

/// CPU model of the legacy KMS assembly for one pixel: premultiplied
/// texels blended in the encoded domain, no color transform at all.
fn legacy_kms_pixel_oracle(src: [u8; 4], dst_encoded: [u8; 4]) -> [u8; 4] {
    let src_a = f32::from(src[3]) / 255.0;
    let mut out = [0u8; 4];
    for channel in 0..4 {
        let src = f32::from(src[channel]) / 255.0;
        let dst = f32::from(dst_encoded[channel]) / 255.0;
        out[channel] = ((src + (1.0 - src_a) * dst).clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    out
}

/// The encoded-domain background texel the compositor clear produces through
/// one decode/encode roundtrip (RGBA8 quantization of the f32 clear color).
fn background_texel() -> [u8; 4] {
    [
        (0.1f32 * 255.0).round() as u8,
        (0.15f32 * 255.0).round() as u8,
        (0.25f32 * 255.0).round() as u8,
        255,
    ]
}

/// The deferred common-linear route must place positioned content at exactly
/// the scene coordinates the legacy encoded route produces. The scene-linear
/// decode/encode passes flip the storage convention between the two FBOs
/// unless they sample V-flipped; this regression test pins the contract for
/// the window pass that KMS external element staging also relies on.
#[test]
fn wayland_scene_linear_route_preserves_window_scene_position() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping scene-linear positioning test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        // Keep the probe free of intentional linear-domain effects: the dim
        // scalar commutes with premultiplied alpha but not with the sRGB
        // transfer, so an unfocused window would legitimately differ.
        compositor.inactive_dim = 1.0;
        compositor.inactive_desaturate = 0.0;
        // Semi-transparent borders intentionally blend differently in linear
        // light. Keep this opaque geometry/transfer round-trip probe free of
        // that separate effect, just as it excludes dim and desaturation.
        compositor.border_enabled = false;
        let pixels = [40u8, 40, 200, 255].repeat(8 * 6);
        let win_tex = create_element_texture(&gl, 8, 6, &pixels);
        compositor.windows.insert(
            7,
            super::WindowState {
                gl_texture: Some(win_tex),
                texture_owner: None,
                width: 8,
                height: 6,
                has_alpha: false,
                y_inverted: false,
                fade_opacity: 1.0,
                fading_out: false,
                anim_scale: 1.0,
                anim_scale_target: 1.0,
                wobbly: None,
                motion_trail: Default::default(),
                opacity_override: None,
                corner_radius_override: Some(0.0),
                frame_extents: [0; 4],
                bounding_shape: None,
                is_shell_layer: false,
                is_fullscreen: false,
                is_urgent: false,
                is_pip: false,
                is_moving: false,
                is_frosted: false,
                frosted_strength: 0.0,
                class_name: String::new(),
                scale: 1.0,
                audio_sync_target: None,
                ripple_progress: 0.0,
                ripple_active: false,
                content_uv: [0.0, 0.0, 1.0, 1.0],
                closing_rect: None,
                is_genie_minimizing: false,
                is_genie_restoring: false,
                color_transform: None,
            },
        );
        let scene = [(7u64, 10i32, 20i32, 8u32, 6u32)];
        let blue_bbox = |frame: &[u8]| {
            let mut bbox = [usize::MAX, usize::MAX, 0usize, 0usize];
            for y in 0..H as usize {
                for x in 0..W as usize {
                    let p = frame_pixel(frame, W as usize, H as usize, x, y);
                    if p[2] > 150 && p[0] < 100 {
                        bbox[0] = bbox[0].min(x);
                        bbox[1] = bbox[1].min(y);
                        bbox[2] = bbox[2].max(x);
                        bbox[3] = bbox[3].max(y);
                    }
                }
            }
            bbox
        };

        // Legacy route: no linear target, windows draw straight into output_fbo.
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &scene, None, false, false, false, None, false));
        let legacy = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let legacy_bbox = blue_bbox(&legacy);
        assert_eq!(
            legacy_bbox,
            [10, 20, 17, 25],
            "legacy route window bbox changed: {legacy_bbox:?}"
        );

        // Deferred-regions route through the common-linear target.
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        let region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &scene,
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&region)),
            false,
        ));
        let linear = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let linear_bbox = blue_bbox(&linear);
        assert_eq!(
            linear_bbox, legacy_bbox,
            "deferred common-linear route must preserve the window's scene position"
        );
        // The whole frame must round-trip, not just the window bbox. The
        // probe window is opaque with sharp corners, so no intentional
        // linear-domain blend differences are in play.
        let mut worst = 0i32;
        let mut worst_pixel = None;
        for y in 0..H as usize {
            for x in 0..W as usize {
                let a = frame_pixel(&legacy, W as usize, H as usize, x, y);
                let b = frame_pixel(&linear, W as usize, H as usize, x, y);
                for channel in 0..4 {
                    let delta = (a[channel] as i32 - b[channel] as i32).abs();
                    if delta > worst {
                        worst = delta;
                        worst_pixel = Some((x, y, channel, a, b));
                    }
                }
            }
        }
        assert!(
            worst <= 2,
            "scene-linear round trip diverged from the legacy frame by {worst} LSB at {worst_pixel:?}"
        );

        gl.DeleteTextures(1, &win_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

#[test]
fn wayland_internalized_external_element_matches_legacy_srgb_scanout() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping external element pipeline test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);

    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(
            compositor.linear_fbo, 0,
            "headless GLES3 must provide the requested FP16 scene target"
        );

        // Element A, 4x4 premultiplied: left two columns opaque red, right
        // two columns 50%-alpha green — exercises both the exact roundtrip
        // and the semi-transparent blend edge. Element B, 4x4 opaque blue,
        // staged later (nearer the front) and overlapping A's bottom-right,
        // probes the back-to-front draw order.
        let mut pixels = [0u8; 16 * 4];
        for texel in 0..16usize {
            let column = texel % 4;
            let rgba: [u8; 4] = if column < 2 {
                [200, 40, 40, 255]
            } else {
                [0, 128, 0, 128]
            };
            pixels[texel * 4..texel * 4 + 4].copy_from_slice(&rgba);
        }
        let element_a_tex = create_element_texture(&gl, 4, 4, &pixels);
        let rect_a = [10, 20, 4, 4];
        let element_b_tex = create_element_texture(&gl, 4, 4, &[40u8, 40, 200, 255].repeat(16));
        let rect_b = [12, 22, 4, 4];

        // Frame A — legacy reference: no staged elements, tail-unsafe frame,
        // then the KMS stand-in draws both elements over the encoded output
        // in painter's order.
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
        let reference_program =
            super::create_program(&gl, super::shaders::VERTEX_SHADER, KMS_PASSTHROUGH_FRAGMENT)
                .expect("passthrough reference program must link");
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Viewport(0, 0, W, H);
        gl.Enable(ffi::BLEND);
        gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);
        gl.UseProgram(reference_program);
        let projection = super::ortho(0.0, W as f32, H as f32, 0.0);
        let projection_loc =
            gl.GetUniformLocation(reference_program, b"u_projection\0".as_ptr() as *const _);
        let rect_loc = gl.GetUniformLocation(reference_program, b"u_rect\0".as_ptr() as *const _);
        let texture_loc =
            gl.GetUniformLocation(reference_program, b"u_texture\0".as_ptr() as *const _);
        gl.UniformMatrix4fv(projection_loc, 1, ffi::FALSE as u8, projection.as_ptr());
        gl.Uniform1i(texture_loc, 0);
        gl.ActiveTexture(ffi::TEXTURE0);
        gl.BindVertexArray(compositor.quad_vao);
        for (tex, rect) in [(element_a_tex, rect_a), (element_b_tex, rect_b)] {
            gl.Uniform4f(
                rect_loc,
                rect[0] as f32,
                rect[1] as f32,
                rect[2] as f32,
                rect[3] as f32,
            );
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            gl.DrawArrays(ffi::TRIANGLE_STRIP, 0, 4);
        }
        gl.BindVertexArray(0);
        gl.UseProgram(0);
        gl.DeleteProgram(reference_program);
        let legacy_frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);

        // Frame B — internalized: the elements ride the common-linear target
        // and the per-output sRGB region encode.
        compositor.set_external_elements(
            vec![
                super::ExternalElementVisual {
                    texture: element_a_tex,
                    owner: None,
                    rect: rect_a,
                    content_key: 1,
                },
                super::ExternalElementVisual {
                    texture: element_b_tex,
                    owner: None,
                    rect: rect_b,
                    content_key: 2,
                },
            ],
            // Generic staged stand-ins; the flag only matters to recording.
            false,
        );
        let srgb_region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &[],
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&srgb_region)),
            false,
        ));
        let internalized_frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);

        let background = background_texel();
        // Opaque content and the untouched background must match the legacy
        // KMS assembly within FP16 + double-quantization tolerance. The
        // half-alpha green texels are exempt here: the linear pipeline blends
        // them in linear light by design (same domain change the compositor's
        // own windows take); their per-domain oracles are pinned below.
        let green_visible = |x: usize, y: usize| (12..=13).contains(&x) && (20..=21).contains(&y);
        let mut worst = 0i32;
        for y in 0..H as usize {
            for x in 0..W as usize {
                if green_visible(x, y) {
                    continue;
                }
                let legacy = frame_pixel(&legacy_frame, W as usize, H as usize, x, y);
                let internalized = frame_pixel(&internalized_frame, W as usize, H as usize, x, y);
                for channel in 0..4 {
                    worst =
                        worst.max((legacy[channel] as i32 - internalized[channel] as i32).abs());
                }
            }
        }
        assert!(
            worst <= 2,
            "internalized sRGB output diverged from legacy KMS pixels by {worst} LSB"
        );

        // The overlap region proves painter order: B's opaque blue must win
        // over A in both assembly paths.
        let overlap = frame_pixel(&internalized_frame, W as usize, H as usize, 12, 22);
        assert_pixel(
            overlap,
            [40, 40, 200, 255],
            2,
            "front element must win the overlap",
        );
        assert_pixel(
            frame_pixel(&legacy_frame, W as usize, H as usize, 12, 22),
            overlap,
            1,
            "legacy overlap must match internalized overlap",
        );

        // Point oracles against both CPU models.
        use crate::backend::wayland_udev::color_pipeline::TransferKind;
        let opaque = frame_pixel(&internalized_frame, W as usize, H as usize, 10, 20);
        assert_pixel(
            opaque,
            internalized_pixel_oracle(
                [200, 40, 40, 255],
                background,
                TransferKind::Srgb,
                srgb_region.tone_map,
            ),
            2,
            "internalized opaque texel",
        );
        assert_pixel(
            opaque,
            legacy_kms_pixel_oracle([200, 40, 40, 255], background),
            1,
            "opaque texel must match the legacy encoded blend exactly",
        );
        let half_alpha = frame_pixel(&internalized_frame, W as usize, H as usize, 12, 20);
        assert_pixel(
            half_alpha,
            internalized_pixel_oracle(
                [0, 128, 0, 128],
                background,
                TransferKind::Srgb,
                srgb_region.tone_map,
            ),
            2,
            "internalized half-alpha texel blends in linear light",
        );
        assert_pixel(
            frame_pixel(&legacy_frame, W as usize, H as usize, 12, 20),
            legacy_kms_pixel_oracle([0, 128, 0, 128], background),
            2,
            "legacy half-alpha texel blends in the encoded domain",
        );
        assert_pixel(
            frame_pixel(&internalized_frame, W as usize, H as usize, 40, 10),
            background,
            1,
            "background outside the element",
        );
        // Placement: the pixel just outside each element edge stays background.
        assert_pixel(
            frame_pixel(&internalized_frame, W as usize, H as usize, 9, 20),
            background,
            1,
            "element left edge must not bleed",
        );
        assert_pixel(
            frame_pixel(&internalized_frame, W as usize, H as usize, 10, 19),
            background,
            1,
            "element top edge must not bleed",
        );

        // Frame C — same staged elements through a PQ output region: exactly
        // one OETF application over the linear blend, with the delivery
        // rescale re-anchoring SDR content at 203 cd/m² on the PQ scale (the
        // ReferenceWhite plan SDR content selects on a PQ output).
        let pq_region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            output_tf: TransferKind::St2084Pq,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::for_output(
                1.0,
                TransferKind::St2084Pq,
            ),
            ..srgb_region.clone()
        };
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &[],
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&pq_region)),
            false,
        ));
        let pq_frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&pq_frame, W as usize, H as usize, 10, 20),
            internalized_pixel_oracle(
                [200, 40, 40, 255],
                background,
                TransferKind::St2084Pq,
                pq_region.tone_map,
            ),
            3,
            "PQ opaque texel encodes the linear blend exactly once",
        );
        assert_pixel(
            frame_pixel(&pq_frame, W as usize, H as usize, 12, 20),
            internalized_pixel_oracle(
                [0, 128, 0, 128],
                background,
                TransferKind::St2084Pq,
                pq_region.tone_map,
            ),
            3,
            "PQ half-alpha texel encodes the linear blend exactly once",
        );
        assert_pixel(
            frame_pixel(&pq_frame, W as usize, H as usize, 12, 22),
            internalized_pixel_oracle(
                [40, 40, 200, 255],
                background,
                TransferKind::St2084Pq,
                pq_region.tone_map,
            ),
            3,
            "PQ overlap texel keeps the front element",
        );

        gl.DeleteTextures(1, &element_a_tex);
        gl.DeleteTextures(1, &element_b_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

#[test]
fn wayland_internalized_external_element_moves_without_ghosting_under_partial_damage() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping external element damage test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    const W: i32 = 96;
    const H: i32 = 64;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        compositor.set_partial_damage(true);

        let pixels = [200u8, 40, 40, 255].repeat(16);
        let element_tex = create_element_texture(&gl, 4, 4, &pixels);
        let region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };

        // Frame 1 places the element (this is the full-damage transition
        // frame after enabling partial repair).
        compositor.set_external_elements(
            vec![super::ExternalElementVisual {
                texture: element_tex,
                owner: None,
                rect: [8, 8, 4, 4],
                content_key: 1,
            }],
            false,
        );
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &[],
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&region)),
            false,
        ));
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let placed = frame_pixel(&frame, W as usize, H as usize, 10, 10);
        assert!(
            (placed[0] as i32 - 200).abs() <= 2 && (placed[1] as i32 - 40).abs() <= 2,
            "element not drawn at its staged position: {placed:?}"
        );

        // Frame 2 moves only the element. The compositor must repair both
        // footprints: the previous position baked into output_fbo last frame
        // and the new one in the linear target.
        compositor.set_external_elements(
            vec![super::ExternalElementVisual {
                texture: element_tex,
                owner: None,
                rect: [40, 24, 4, 4],
                content_key: 1,
            }],
            false,
        );
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &[],
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&region)),
            false,
        ));
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let background = background_texel();
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 10, 10),
            background,
            1,
            "previous element footprint must be repaired, not ghosted",
        );
        let moved = frame_pixel(&frame, W as usize, H as usize, 42, 26);
        assert!(
            (moved[0] as i32 - 200).abs() <= 2 && (moved[1] as i32 - 40).abs() <= 2,
            "element missing at its moved position: {moved:?}"
        );

        gl.DeleteTextures(1, &element_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// Insert an opaque, sharp-cornered test window showing a solid texture.
fn insert_opaque_test_window(
    compositor: &mut super::WaylandCompositor,
    win_id: u64,
    tex: u32,
    w: u32,
    h: u32,
) {
    compositor.windows.insert(
        win_id,
        super::WindowState {
            gl_texture: Some(tex),
            texture_owner: None,
            width: w,
            height: h,
            has_alpha: false,
            y_inverted: false,
            fade_opacity: 1.0,
            fading_out: false,
            anim_scale: 1.0,
            anim_scale_target: 1.0,
            wobbly: None,
            motion_trail: Default::default(),
            opacity_override: None,
            corner_radius_override: Some(0.0),
            frame_extents: [0; 4],
            bounding_shape: None,
            is_shell_layer: false,
            is_fullscreen: false,
            is_urgent: false,
            is_pip: false,
            is_moving: false,
            is_frosted: false,
            frosted_strength: 0.0,
            class_name: String::new(),
            scale: 1.0,
            audio_sync_target: None,
            ripple_progress: 0.0,
            ripple_active: false,
            content_uv: [0.0, 0.0, 1.0, 1.0],
            closing_rect: None,
            is_genie_minimizing: false,
            is_genie_restoring: false,
            color_transform: None,
        },
    );
}

fn smoothstep_oracle(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// CPU model of the expose/peek scrim (`OVERVIEW_BG_FRAGMENT_SHADER`) over an
/// opaque background, for the pixel whose top-left-origin center sits at
/// normalized `(u, v)`. `linear` selects the common-linear draw (tint decoded
/// at ingress, over-blend in linear light, one sRGB OETF at delivery) versus
/// the historical encoded draw — the two domains the migration moves between.
fn expose_scrim_pixel_oracle(
    u: f32,
    v: f32,
    opacity: f32,
    background: [u8; 4],
    linear: bool,
) -> [u8; 4] {
    use crate::backend::wayland_udev::color_pipeline::TransferKind;
    let centered = (u - 0.5, (v - 0.5) * 0.85);
    let dist = (centered.0 * centered.0 + centered.1 * centered.1).sqrt();
    let vignette = smoothstep_oracle(0.1, 0.85, dist);
    let mix_t = (v * 1.15).clamp(0.0, 1.0);
    let alpha = (0.78 + vignette * 0.12) * opacity;
    let top = [0.10f32, 0.12, 0.16];
    let bottom = [0.03f32, 0.04, 0.06];
    let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut out = [0u8; 4];
    for channel in 0..3 {
        let tint = top[channel] + (bottom[channel] - top[channel]) * mix_t;
        let bg = f32::from(background[channel]) / 255.0;
        let blended = if linear {
            let tint_linear = TransferKind::Srgb.inverse(tint);
            let bg_linear = TransferKind::Srgb.inverse(bg);
            TransferKind::Srgb.forward(tint_linear * alpha + (1.0 - alpha) * bg_linear)
        } else {
            tint * alpha + (1.0 - alpha) * bg
        };
        out[channel] = quantize(blended);
    }
    out[3] = 255;
    out
}

/// The migrated expose overlay (frame-tail domain table: common-linear-aware)
/// must reproduce the legacy encoded-route SDR picture wherever blending is
/// domain-invariant, and follow the pipeline's linear-blend semantic — pinned
/// by a CPU oracle — where it is not.
#[test]
fn wayland_tail_overlay_expose_matches_legacy_srgb_scanout() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping expose tail-domain test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        // Keep the probe free of intentional linear-domain effects: the dim
        // scalar commutes with premultiplied alpha but not with the sRGB
        // transfer, and expose inherits the window pass's desat uniform.
        compositor.inactive_dim = 1.0;
        compositor.inactive_desaturate = 0.0;
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);

        let win_tex = create_element_texture(&gl, 8, 6, &[40u8, 40, 200, 255].repeat(8 * 6));
        insert_opaque_test_window(&mut compositor, 7, win_tex, 8, 6);
        let scene = [(7u64, 10i32, 20i32, 8u32, 6u32)];

        // Expose fully open, one entry showing the window at a grid slot.
        compositor.expose_active = true;
        compositor.expose_opacity = 1.0;
        compositor.expose_entries = vec![crate::backend::compositor_common::expose::ExposeEntry {
            cell_width: 0.,
            label_size: [0.; 2],
            id: 7_u64,
            title: String::new(),
            orig_x: 10.0,
            orig_y: 20.0,
            orig_w: 8.0,
            orig_h: 6.0,
            target_x: 4.0,
            target_y: 30.0,
            target_w: 12.0,
            target_h: 9.0,
            current_x: 4.0,
            current_y: 30.0,
            current_w: 12.0,
            current_h: 9.0,
            is_hovered: false,
        }];

        // Frame A — the pre-migration path: the tail gate forced the explicit
        // early-sRGB fallback, so expose drew into the encoded output target.
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &scene, None, false, false, false, None, false,));
        let legacy = read_fbo_frame(&gl, compositor.output_fbo, W, H);

        // Frame B — migrated: expose is common-linear-aware, so the frame
        // rides the deferred sRGB region route and expose draws into the
        // linear target ahead of the single output OETF.
        let srgb_region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &scene,
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&srgb_region)),
            false,
        ));
        let linear = read_fbo_frame(&gl, compositor.output_fbo, W, H);

        // Opaque thumbnail interior: blending degenerates to an overwrite, so
        // the migrated path must match the legacy picture exactly (modulo the
        // FP16 roundtrip).
        assert_pixel(
            frame_pixel(&legacy, W as usize, H as usize, 8, 34),
            [40, 40, 200, 255],
            1,
            "legacy expose thumbnail texel",
        );
        assert_pixel(
            frame_pixel(&linear, W as usize, H as usize, 8, 34),
            frame_pixel(&legacy, W as usize, H as usize, 8, 34),
            2,
            "migrated expose thumbnail must match the legacy SDR picture",
        );

        // Semi-transparent scrim over the clear color: each domain pinned
        // against its CPU oracle (linear blending is the pipeline's defined
        // semantic for the common-linear target, same standard as the KMS
        // external-element internalization).
        let (sx, sy) = (50usize, 5usize);
        let (u, v) = ((sx as f32 + 0.5) / W as f32, (sy as f32 + 0.5) / H as f32);
        let background = background_texel();
        assert_pixel(
            frame_pixel(&legacy, W as usize, H as usize, sx, sy),
            expose_scrim_pixel_oracle(u, v, 1.0 * 0.85, background, false),
            3,
            "legacy expose scrim blends in the encoded domain",
        );
        assert_pixel(
            frame_pixel(&linear, W as usize, H as usize, sx, sy),
            expose_scrim_pixel_oracle(u, v, 1.0 * 0.85, background, true),
            3,
            "migrated expose scrim blends in linear light with a single OETF",
        );

        gl.DeleteTextures(1, &win_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// The capture view is derived downstream of the route decision: asking for
/// it must not change the scanout texture by one bit, and its contents are
/// canonical encoded sRGB even when the scanout region encodes PQ.
#[test]
fn wayland_capture_view_is_route_neutral_and_explicitly_encoded() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping capture view test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        // See the expose test: keep intentional linear-domain effects out of
        // the probe (the window pass's dim/desat state leaks into overlays).
        compositor.inactive_dim = 1.0;
        compositor.inactive_desaturate = 0.0;
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);

        let win_tex = create_element_texture(&gl, 8, 6, &[200u8, 40, 40, 255].repeat(8 * 6));
        insert_opaque_test_window(&mut compositor, 7, win_tex, 8, 6);
        let scene = [(7u64, 10i32, 20i32, 8u32, 6u32)];
        let srgb_region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };

        // Frame A: deferred sRGB region route, no capture consumer. No view
        // is derived, and the view state reports Unavailable rather than
        // letting anyone read the output-referred scanout texture.
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &scene,
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&srgb_region)),
            false,
        ));
        let reference = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_eq!(
            compositor.capture_view(),
            super::CompositorCaptureView::Unavailable,
            "no capture consumer must mean no derived view"
        );

        // Frame B: identical frame with a capture consumer waiting. The
        // scanout texture must be bit-identical — capture never constrains
        // the physical route — and the dedicated view must now exist.
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &scene,
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&srgb_region)),
            true,
        ));
        let with_capture = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_eq!(
            reference, with_capture,
            "deriving the capture view changed the physical scanout pixels"
        );
        let capture_view_texture = match compositor.capture_view() {
            super::CompositorCaptureView::Dedicated { texture, .. } => texture,
            other => panic!("capture view must be Dedicated on a deferred route: {other:?}"),
        };
        assert_eq!(capture_view_texture, compositor.capture_view_texture);
        assert_ne!(compositor.capture_view_fbo, 0);
        let capture = read_fbo_frame(&gl, compositor.capture_view_fbo, W, H);
        // The sRGB region encode and the capture view encode apply the same
        // identity-matrix sRGB OETF, so the view matches the SDR scanout.
        let mut worst = 0i32;
        for y in 0..H as usize {
            for x in 0..W as usize {
                let a = frame_pixel(&reference, W as usize, H as usize, x, y);
                let b = frame_pixel(&capture, W as usize, H as usize, x, y);
                for channel in 0..4 {
                    worst = worst.max((a[channel] as i32 - b[channel] as i32).abs());
                }
            }
        }
        assert!(
            worst <= 2,
            "capture view diverged from the SDR scanout by {worst} LSB"
        );

        // Frame C: the scanout region encodes PQ. The capture view must stay
        // canonical sRGB while the scanout texture carries PQ-encoded pixels.
        // The region's tone-map plan is the pass-through (ReferenceWhite) that
        // SDR content selects on a PQ output, with the delivery rescale
        // re-anchoring working values onto the 10 000 cd/m² PQ scale.
        let pq_region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::St2084Pq,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::for_output(
                1.0,
                crate::backend::wayland_udev::color_pipeline::TransferKind::St2084Pq,
            ),
            ..srgb_region.clone()
        };
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &scene,
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&pq_region)),
            true,
        ));
        let pq_scanout = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let pq_capture = read_fbo_frame(&gl, compositor.capture_view_fbo, W, H);
        assert_pixel(
            frame_pixel(&pq_scanout, W as usize, H as usize, 12, 22),
            planned_output_transform_pixel_oracle(
                [
                    crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb
                        .inverse(200.0 / 255.0),
                    crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb
                        .inverse(40.0 / 255.0),
                    crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb
                        .inverse(40.0 / 255.0),
                    1.0,
                ],
                crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
                pq_region.tone_map,
                crate::backend::wayland_udev::color_pipeline::TransferKind::St2084Pq,
            ),
            3,
            "PQ scanout pixel must carry the PQ OETF",
        );
        assert_pixel(
            frame_pixel(&pq_capture, W as usize, H as usize, 12, 22),
            frame_pixel(&reference, W as usize, H as usize, 12, 22),
            2,
            "capture view stays canonical sRGB under a PQ scanout",
        );
        assert_pixel(
            frame_pixel(&pq_capture, W as usize, H as usize, 40, 10),
            background_texel(),
            2,
            "capture view background stays canonical sRGB under a PQ scanout",
        );

        // Legacy route: no linear target, so output_fbo is already the
        // canonical encoded view and no dedicated target is derived.
        compositor.scene_linear_requested = false;
        compositor.sync_scene_linear_target(&gl);
        assert_eq!(compositor.linear_fbo, 0);
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &scene, None, false, false, false, None, true));
        assert_eq!(
            compositor.capture_view(),
            super::CompositorCaptureView::EncodedOutput,
            "the legacy route's output target is the encoded capture view"
        );

        gl.DeleteTextures(1, &win_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// CPU model of the snap preview's two border-program passes (full-rect fill,
/// then the 2px outline ring) for the pixel at `local` = rect-relative
/// coordinates. `linear` selects the common-linear draw (colors decoded at
/// ingress, blends in linear light, one sRGB OETF at delivery); the encoded
/// model additionally quantizes the fill into RGBA8 before the outline blend,
/// matching the legacy target's storage.
#[allow(clippy::too_many_arguments)]
fn snap_preview_pixel_oracle(
    local: (f32, f32),
    size: (f32, f32),
    fill_rgb: [f32; 3],
    fill_a: f32,
    outline_rgb: [f32; 3],
    outline_a: f32,
    background: [u8; 4],
    linear: bool,
) -> [u8; 4] {
    use crate::backend::wayland_udev::color_pipeline::TransferKind;
    let (half_w, half_h) = (size.0 * 0.5, size.1 * 0.5);
    let (px, py) = (local.0 - half_w, local.1 - half_h);
    let radius = 8.0;
    let dx = px.abs() - half_w + radius;
    let dy = py.abs() - half_h + radius;
    let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
    let mask = |width: f32| {
        ((1.0 - smoothstep_oracle(-1.0, 1.0, dist))
            - (1.0 - smoothstep_oracle(-1.0, 1.0, dist + width)))
        .clamp(0.0, 1.0)
    };
    // The fill draws with a border width covering the whole rect; the outline
    // follows with the real 2px ring.
    let fill_mask = mask(24.0);
    let outline_mask = mask(2.0);
    let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut out = [0u8; 4];
    for channel in 0..3 {
        let bg = f32::from(background[channel]) / 255.0;
        let value = if linear {
            let c1 = TransferKind::Srgb.inverse(fill_rgb[channel]) * (fill_a * fill_mask)
                + TransferKind::Srgb.inverse(bg) * (1.0 - fill_a * fill_mask);
            let c2 = TransferKind::Srgb.inverse(outline_rgb[channel]) * (outline_a * outline_mask)
                + c1 * (1.0 - outline_a * outline_mask);
            TransferKind::Srgb.forward(c2)
        } else {
            let c1 = f32::from(quantize(
                fill_rgb[channel] * (fill_a * fill_mask) + bg * (1.0 - fill_a * fill_mask),
            )) / 255.0;
            outline_rgb[channel] * (outline_a * outline_mask)
                + c1 * (1.0 - outline_a * outline_mask)
        };
        out[channel] = quantize(value);
    }
    out[3] = 255;
    out
}

/// The migrated snap preview (border program, domain tracked through
/// `sync_overlay_color_domain`) keeps the legacy SDR picture wherever the
/// coverage is opaque, and follows the pipeline's per-domain blend semantics
/// — pinned by CPU oracles — for the translucent fill and the ring's AA band.
#[test]
fn wayland_tail_overlay_snap_preview_matches_legacy_srgb_scanout() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping snap preview tail-domain test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    let srgb_region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
        rect: [0, 0, W, H],
        output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
        working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
        tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
    };
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        compositor.snap_preview = Some((8.0, 8.0, 24.0, 16.0));
        compositor.snap_preview_opacity = 1.0;
        // Compare a steady preview on both routes. Leaving the target hidden
        // starts a fade between frames and makes the pixel oracle depend on
        // how long other tests occupy the CPU.
        compositor.snap_preview_target_visible = true;
        let background = background_texel();

        let render_pair = |compositor: &mut super::WaylandCompositor| -> (Vec<u8>, Vec<u8>) {
            // Pre-migration path: the tail gate forced the explicit early-sRGB
            // fallback, so the preview drew into the encoded output target.
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            let legacy = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            // Migrated path: common-linear-aware preview on the deferred sRGB
            // region route.
            compositor.force_full_redraw();
            assert!(compositor.render_frame(
                &gl,
                &[],
                None,
                true,
                false,
                false,
                Some(std::slice::from_ref(&srgb_region)),
                false,
            ));
            let linear = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            (legacy, linear)
        };

        // Opaque fill: the preview interior must match the legacy picture
        // exactly (modulo the FP16 roundtrip). The 2px ring and its AA bands
        // stay outside the compared region.
        compositor.snap_preview_color = [0.2, 0.3, 0.4, 1.0];
        let (legacy, linear) = render_pair(&mut compositor);
        for y in 13..=19usize {
            for x in 14..=25usize {
                let a = frame_pixel(&legacy, W as usize, H as usize, x, y);
                let b = frame_pixel(&linear, W as usize, H as usize, x, y);
                assert_pixel(a, [51, 77, 102, 255], 1, "legacy opaque fill");
                assert_pixel(b, a, 2, "migrated opaque fill matches legacy SDR");
            }
        }

        // Translucent fill ([0.2,0.3,0.4] @ 0.5, outline [0.3,0.45,0.6] @ 1.0
        // per snap_preview_colors): pin each domain against its CPU oracle.
        compositor.snap_preview_color = [0.2, 0.3, 0.4, 0.5];
        let (legacy, linear) = render_pair(&mut compositor);
        let fill_rgb = [0.2f32, 0.3, 0.4];
        let outline_rgb = [0.3f32, 0.45, 0.6];
        for (x, y, label) in [(20usize, 15usize, "fill center"), (20, 9, "outline ring")] {
            let local = (x as f32 + 0.5 - 8.0, y as f32 + 0.5 - 8.0);
            assert_pixel(
                frame_pixel(&legacy, W as usize, H as usize, x, y),
                snap_preview_pixel_oracle(
                    local,
                    (24.0, 16.0),
                    fill_rgb,
                    0.5,
                    outline_rgb,
                    1.0,
                    background,
                    false,
                ),
                3,
                if label == "fill center" {
                    "legacy snap fill blends in the encoded domain"
                } else {
                    "legacy snap ring blends in the encoded domain"
                },
            );
            assert_pixel(
                frame_pixel(&linear, W as usize, H as usize, x, y),
                snap_preview_pixel_oracle(
                    local,
                    (24.0, 16.0),
                    fill_rgb,
                    0.5,
                    outline_rgb,
                    1.0,
                    background,
                    true,
                ),
                3,
                if label == "fill center" {
                    "migrated snap fill blends in linear light with a single OETF"
                } else {
                    "migrated snap ring blends in linear light with a single OETF"
                },
            );
        }
        // Outside the rect the preview must leave the background untouched.
        for (x, y) in [(7usize, 7usize), (40, 30)] {
            assert_pixel(
                frame_pixel(&linear, W as usize, H as usize, x, y),
                background,
                1,
                "snap preview must not bleed outside its rect",
            );
        }

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// CPU model of `EDGE_GLOW_FRAGMENT_SHADER` blended over an opaque background.
/// `linear` selects common-linear draw (color decoded at ingress, blend in
/// linear light, one sRGB OETF) versus the legacy encoded draw.
fn edge_glow_pixel_oracle(
    pixel: (f32, f32),
    mouse: (f32, f32),
    screen: (f32, f32),
    glow_color: [f32; 4],
    glow_width: f32,
    background: [u8; 4],
    linear: bool,
) -> [u8; 4] {
    use crate::backend::wayland_udev::color_pipeline::TransferKind;
    let glow_width = glow_width.max(0.001);
    let (px, py) = pixel;
    let dist_left = px;
    let dist_right = screen.0 - px;
    let dist_top = py;
    let dist_bottom = screen.1 - py;
    let mouse_dist_left = mouse.0;
    let mouse_dist_right = screen.0 - mouse.0;
    let mouse_dist_top = mouse.1;
    let mouse_dist_bottom = screen.1 - mouse.1;
    let mouse_min = mouse_dist_left
        .min(mouse_dist_right)
        .min(mouse_dist_top)
        .min(mouse_dist_bottom);
    let mut edge_dist = glow_width;
    if mouse_min < glow_width {
        edge_dist = if (mouse_min - mouse_dist_left).abs() < f32::EPSILON {
            dist_left
        } else if (mouse_min - mouse_dist_right).abs() < f32::EPSILON {
            dist_right
        } else if (mouse_min - mouse_dist_top).abs() < f32::EPSILON {
            dist_top
        } else {
            dist_bottom
        };
    }
    let mut alpha = 1.0 - smoothstep_oracle(0.0, glow_width, edge_dist);
    alpha *= alpha;
    let mouse_factor = 1.0 - smoothstep_oracle(0.0, glow_width, mouse_min);
    alpha *= mouse_factor;
    let final_a = (glow_color[3] * alpha).clamp(0.0, 1.0);
    let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut out = [0u8; 4];
    for channel in 0..3 {
        let bg = f32::from(background[channel]) / 255.0;
        let value = if linear {
            let src = TransferKind::Srgb.inverse(glow_color[channel]) * final_a
                + TransferKind::Srgb.inverse(bg) * (1.0 - final_a);
            TransferKind::Srgb.forward(src)
        } else {
            glow_color[channel] * final_a + bg * (1.0 - final_a)
        };
        out[channel] = quantize(value);
    }
    out[3] = 255;
    out
}

/// Migrated edge glow (dedicated shader + `u_scene_linear`) keeps the legacy
/// SDR picture on opaque edge cores and follows per-domain blend semantics
/// for the soft falloff — pinned by CPU oracles.
#[test]
fn wayland_tail_overlay_edge_glow_matches_legacy_srgb_scanout() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping edge glow tail-domain test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    let srgb_region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
        rect: [0, 0, W, H],
        output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
        working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
        tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
    };
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        compositor.edge_glow_enabled = true;
        compositor.edge_glow_active = true;
        compositor.edge_glow_suppressed = false;
        compositor.edge_glow_width = 16.0;
        // Mouse on the left edge center so glow cores there are fully opaque.
        compositor.mouse_x = 0.0;
        compositor.mouse_y = H as f32 * 0.5;
        let background = background_texel();
        let screen = (W as f32, H as f32);
        let mouse = (compositor.mouse_x, compositor.mouse_y);

        let render_pair = |compositor: &mut super::WaylandCompositor| -> (Vec<u8>, Vec<u8>) {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            let legacy = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            compositor.force_full_redraw();
            assert!(compositor.render_frame(
                &gl,
                &[],
                None,
                true,
                false,
                false,
                Some(std::slice::from_ref(&srgb_region)),
                false,
            ));
            let linear = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            (legacy, linear)
        };

        // Opaque authored color on the edge core: legacy ≈ migrated.
        compositor.edge_glow_color = [0.2, 0.4, 0.8, 1.0];
        let (legacy, linear) = render_pair(&mut compositor);
        let core = (0usize, (H as usize) / 2);
        let a = frame_pixel(&legacy, W as usize, H as usize, core.0, core.1);
        let b = frame_pixel(&linear, W as usize, H as usize, core.0, core.1);
        assert_pixel(a, [51, 102, 204, 255], 2, "legacy opaque edge-glow core");
        assert_pixel(b, a, 2, "migrated opaque edge-glow core matches legacy SDR");

        // Soft translucent band: pin each domain against its CPU oracle.
        compositor.edge_glow_color = [0.3, 0.6, 1.0, 0.6];
        let glow = compositor.edge_glow_color;
        let width = compositor.edge_glow_width;
        let (legacy, linear) = render_pair(&mut compositor);
        for (x, y, label) in [
            (0usize, H as usize / 2, "opaque-ish core"),
            (6usize, H as usize / 2, "soft falloff"),
        ] {
            let pixel = (x as f32 + 0.5, y as f32 + 0.5);
            assert_pixel(
                frame_pixel(&legacy, W as usize, H as usize, x, y),
                edge_glow_pixel_oracle(pixel, mouse, screen, glow, width, background, false),
                3,
                &format!("legacy edge glow {label} blends in the encoded domain"),
            );
            assert_pixel(
                frame_pixel(&linear, W as usize, H as usize, x, y),
                edge_glow_pixel_oracle(pixel, mouse, screen, glow, width, background, true),
                3,
                &format!("migrated edge glow {label} blends in linear light with a single OETF"),
            );
        }
        // Far from the mouse edge the glow must leave the background untouched.
        assert_pixel(
            frame_pixel(
                &linear,
                W as usize,
                H as usize,
                W as usize - 2,
                H as usize / 2,
            ),
            background,
            1,
            "edge glow must not bleed onto the far edge",
        );

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

#[test]
fn edge_glow_fragment_shader_declares_scene_linear_ingress() {
    assert!(
        super::shaders::EDGE_GLOW_FRAGMENT_SHADER.contains("u_scene_linear"),
        "edge glow must honor the bound target's color domain"
    );
}

#[test]
fn particle_fragment_shader_declares_scene_linear_ingress() {
    assert!(
        super::shaders::PARTICLE_FRAGMENT_SHADER.contains("u_scene_linear"),
        "particles must honor the bound target's color domain"
    );
    assert!(
        super::shaders::PARTICLE_FRAGMENT_SHADER.contains("srgb_inverse"),
        "particles must decode authored RGB before premultiply when linear"
    );
}

#[test]
fn glass_fragment_shader_declares_scene_linear_ingress() {
    assert!(
        super::shaders::GLASS_FRAGMENT_SHADER.contains("u_scene_linear"),
        "frosted glass must honor the bound target's color domain"
    );
    assert!(
        super::shaders::GLASS_FRAGMENT_SHADER.contains("srgb_inverse(u_tint.rgb)")
            || super::shaders::GLASS_FRAGMENT_SHADER.contains("srgb_inverse(u_tint"),
        "glass must decode authored tint before mixing when linear"
    );
    assert!(
        super::shaders::GLASS_FRAGMENT_SHADER.contains("srgb_inverse(u_rim_tint)"),
        "glass must decode authored rim tint when linear"
    );
}

/// The two backends draw the same material from two separately maintained
/// copies of the same program, so the solid-glass optics are asserted on both
/// strings at once. A backend that keeps only the old thin-film sheen would
/// otherwise diverge silently — nothing links these two files.
#[test]
fn both_glass_fragment_shaders_carry_the_solid_glass_optics() {
    // Built from cfg-gated arrays rather than a pushed-to Vec, so a profile
    // without the X11 backends has nothing mutable left over to warn about.
    let wayland = [("wayland", super::shaders::GLASS_FRAGMENT_SHADER)];
    #[cfg(feature = "x11-backends")]
    let x11 = [(
        "x11",
        crate::backend::x11::compositor::shaders::GLASS_FRAGMENT_SHADER,
    )];
    #[cfg(not(feature = "x11-backends"))]
    let x11: [(&str, &str); 0] = [];

    for (backend, src) in wayland.into_iter().chain(x11) {
        for token in [
            // Fresnel reflectance, and the normalized weight the rim and the
            // inner glow are gated by.
            "fresnel",
            "fresnel_w",
            // Interior parallax: the sheet is a slab, not a film.
            "thickness",
            // Real specular instead of a flat diagonal wash.
            "spec",
            // Dual-tap backdrop fetch that keeps the half-res chain stable
            // under refraction.
            "backdrop_uv + tap",
            "backdrop_uv - tap",
            // Softer, never-sub-pixel edge band.
            "fwidth(dist) * 1.25",
        ] {
            assert!(
                src.contains(token),
                "{backend} glass shader is missing `{token}`: the two backends' \
                 glass must stay in lockstep"
            );
        }
    }
}

#[test]
fn wayland_runtime_gpu_release_is_complete_idempotent_and_recreatable() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping runtime GPU release test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 64, 48, false)
            .expect("headless Wayland compositor must initialize");
        let genie_program = compositor.genie_program;
        let line_program = compositor.line_program;
        let overview_skydome_program = compositor.overview_skydome_program;
        let thumbnail_program = compositor
            .minimized_thumbnails
            .downsample_program_for_tests();
        let output_fbo = compositor.output_fbo;
        let output_texture = compositor.output_texture;
        let quad_vao = compositor.quad_vao;
        let quad_vbo = compositor.quad_vbo;

        let allocate_texture = || {
            let mut texture = 0;
            gl.GenTextures(1, &mut texture);
            gl.BindTexture(smithay::backend::renderer::gles::ffi::TEXTURE_2D, texture);
            gl.TexImage2D(
                smithay::backend::renderer::gles::ffi::TEXTURE_2D,
                0,
                smithay::backend::renderer::gles::ffi::RGBA8 as i32,
                1,
                1,
                0,
                smithay::backend::renderer::gles::ffi::RGBA,
                smithay::backend::renderer::gles::ffi::UNSIGNED_BYTE,
                [0u8; 4].as_ptr().cast(),
            );
            texture
        };
        let cached_textures = (0..13).map(|_| allocate_texture()).collect::<Vec<_>>();
        compositor.overview_title_textures = vec![(cached_textures[0], 1, 1)];
        compositor.tab_title_textures = vec![vec![Some((cached_textures[1], 1, 1))]];
        compositor.annotation_label_textures = vec![Some((cached_textures[2], 1, 1))];
        compositor.screenshot_toolbar_icons = vec![Some((cached_textures[3], 1, 1))];
        compositor.hud_textures[0] = Some((cached_textures[4], 1, 1));
        compositor.sysui_textures[0] = Some((cached_textures[5], 1, 1));
        compositor.toast_textures.insert(
            1,
            super::ToastTextureSet {
                text: [Some((cached_textures[6], 1, 1)), None],
                buttons: Vec::new(),
            },
        );
        compositor.osd_texture = Some(("test".into(), cached_textures[7], 1, 1));
        compositor.wallpaper_texture = Some(cached_textures[8]);
        compositor.old_wallpaper_texture = Some(cached_textures[9]);
        compositor.monitor_wallpapers.push(super::MonitorWallpaper {
            identity: None,
            mon_x: 0,
            mon_y: 0,
            mon_w: 1,
            mon_h: 1,
            texture: Some(cached_textures[10]),
            previous: Some(
                crate::backend::compositor_common::wallpaper::WallpaperTransition {
                    texture: cached_textures[12],
                    mode: crate::backend::compositor_common::wallpaper::WallpaperMode::Fit,
                    width: 1,
                    height: 1,
                    started: std::time::Instant::now(),
                },
            ),
            mode: crate::backend::compositor_common::wallpaper::WallpaperMode::Fill,
            requested_mode: crate::backend::compositor_common::wallpaper::WallpaperMode::Fill,
            img_w: 1,
            img_h: 1,
            current_path: String::new(),
            load_failed: false,
        });
        compositor
            .retired_wallpaper_textures
            .push(cached_textures[11]);

        let (previous_blur_fbo, previous_blur_texture) = super::create_fbo_texture(&gl, 2, 2);
        let (temporal_mix_fbo, temporal_mix_texture) = super::create_fbo_texture(&gl, 2, 2);
        compositor.prev_blur_fbo = Some((previous_blur_fbo, previous_blur_texture));
        compositor.temporal_mix_fbo = Some((temporal_mix_fbo, temporal_mix_texture));
        gl.GenFramebuffers(1, &mut compositor.blur_blit_src_fbo);
        let blur_blit_src_fbo = compositor.blur_blit_src_fbo;

        let pooled_texture = compositor.texture_pool.acquire(&gl, 2, 2);
        assert_eq!(compositor.texture_pool.in_use_count(), 1);
        assert!(compositor.pbo_uploader.upload_texture(
            &gl,
            output_texture,
            1,
            1,
            smithay::backend::renderer::gles::ffi::RGBA,
            &[0, 0, 0, 0],
        ));
        compositor.gpu_fence_sync_mgr.register_fence(&gl, 7);
        gl.BindFramebuffer(
            smithay::backend::renderer::gles::ffi::FRAMEBUFFER,
            output_fbo,
        );
        let mut screenshot_queue =
            crate::backend::compositor_common::screenshot::ScreenshotQueue::isolated_for_test();
        screenshot_queue
            .request_full("/tmp/jwm-cancelled-headless-readback.png".into())
            .unwrap();
        let crate::backend::compositor_common::screenshot::ScreenshotRequest::Full { path, permit } =
            screenshot_queue.take_all().pop_front().unwrap()
        else {
            unreachable!()
        };
        compositor
            .screenshot_readback
            .enqueue(&gl, path, 0, 0, 1, 1, permit);
        compositor
            .recording
            .seed_inactive_gpu_resources_for_tests(&gl);
        let (recording_pbos, recording_fbo, recording_texture) =
            compositor.recording.gpu_resources_for_tests();

        assert_ne!(gl.IsProgram(genie_program), 0);
        assert_ne!(gl.IsProgram(line_program), 0);
        assert_ne!(gl.IsProgram(overview_skydome_program), 0);
        assert_ne!(gl.IsProgram(thumbnail_program), 0);
        assert_ne!(gl.IsFramebuffer(output_fbo), 0);
        assert_ne!(gl.IsTexture(output_texture), 0);
        assert_ne!(gl.IsVertexArray(quad_vao), 0);
        assert_ne!(gl.IsBuffer(quad_vbo), 0);

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
        assert_eq!(gl.IsProgram(genie_program), 0);
        assert_eq!(gl.IsProgram(line_program), 0);
        assert_eq!(gl.IsProgram(overview_skydome_program), 0);
        assert_eq!(gl.IsProgram(thumbnail_program), 0);
        assert_eq!(gl.IsFramebuffer(output_fbo), 0);
        assert_eq!(gl.IsTexture(output_texture), 0);
        assert_eq!(gl.IsVertexArray(quad_vao), 0);
        assert_eq!(gl.IsBuffer(quad_vbo), 0);
        for texture in cached_textures.iter().copied().chain([
            pooled_texture,
            previous_blur_texture,
            temporal_mix_texture,
            recording_texture,
        ]) {
            assert_eq!(
                gl.IsTexture(texture),
                0,
                "texture {texture} survived teardown"
            );
        }
        for framebuffer in [
            previous_blur_fbo,
            temporal_mix_fbo,
            blur_blit_src_fbo,
            recording_fbo,
        ] {
            assert_eq!(
                gl.IsFramebuffer(framebuffer),
                0,
                "framebuffer {framebuffer} survived teardown"
            );
        }
        for buffer in recording_pbos {
            assert_eq!(
                gl.IsBuffer(buffer),
                0,
                "recording PBO {buffer} survived teardown"
            );
        }
        assert!(!compositor.screenshot_readback.has_pending());
        assert_eq!(compositor.gpu_fence_sync_mgr.stats().3, 0);
        assert_eq!(compositor.pbo_uploader.stats().2, 0);
        assert_eq!(compositor.texture_pool.available_count(), 0);
        assert_eq!(compositor.texture_pool.in_use_count(), 0);
        assert_eq!(
            compositor.recording.gpu_resources_for_tests(),
            ([0; 2], 0, 0)
        );
        assert!(!compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));

        // A renderer-owned output is the sole texture exception: the
        // compositor removes its FBO/raw alias, while Smithay performs the
        // one and only texture delete after its GlesTexture wrapper retires.
        let mut renderer_owned = super::WaylandCompositor::new(&gl, 32, 24, false)
            .expect("same-context compositor recreation must initialize");
        let renderer_owned_output = renderer_owned.output_texture;
        assert!(renderer_owned.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::SmithayRenderer,
        ));
        assert_ne!(gl.IsTexture(renderer_owned_output), 0);
        gl.DeleteTextures(1, &renderer_owned_output);
        assert_eq!(gl.IsTexture(renderer_owned_output), 0);

        let mut recreated = super::WaylandCompositor::new(&gl, 16, 16, false)
            .expect("release must leave the same EGL context reusable");
        assert!(recreated.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_shaders_compile() {
    assert_all_compile(GlApi::GlCore33, "x11_shaders_compile", x11_shaders());
}

/// The X11 compositor does not always get a desktop-GL context: on an EGL
/// platform it reports `graphics API=egl/gles3` and `ShaderCache` rewrites the
/// `#version 330 core` sources into ESSL 3.00 on the fly. ESSL is the stricter
/// dialect (mandatory precision qualifiers, no implicit int/float conversions),
/// so `x11_shaders_compile` passing says nothing about that path — compile the
/// rewritten form the GLES path actually feeds the driver. A failure here takes
/// the whole compositor down, not just the offending effect, because
/// `Compositor::new` compiles every program up front.
#[cfg(feature = "x11-backends")]
#[test]
fn x11_shaders_compile_as_gles() {
    use crate::backend::x11::compositor::ShaderCache;

    let rewritten: Vec<(&'static str, Stage, String)> = x11_shaders()
        .into_iter()
        .map(|(name, stage, src)| {
            (
                name,
                stage,
                ShaderCache::prepare_source(src, true).into_owned(),
            )
        })
        .collect();
    assert_all_compile(GlApi::Gles3, "x11_shaders_compile_as_gles", rewritten);
}

/// When an effect's shader will not compile, `Compositor::optional_program`
/// keeps the compositor alive by binding a stand-in program in its place. Draw
/// sites are unaware of the substitution — they bind it and issue their draw
/// exactly as before — so the stand-in has to rasterise nothing at all, or a
/// disabled effect would paint garbage over the desktop instead of vanishing.
/// Check that on both context flavours the X11 compositor can be handed, since
/// the ESSL rewrite applies to the stand-in too.
#[cfg(feature = "x11-backends")]
#[test]
fn disabled_effect_stand_in_draws_nothing() {
    use crate::backend::x11::compositor::ShaderCache;
    use crate::backend::x11::compositor::init::{DISABLED_EFFECT_FRAGMENT, DISABLED_EFFECT_VERTEX};

    for (api, label) in [(GlApi::GlCore33, "gl33"), (GlApi::Gles3, "gles3")] {
        let Some(h) = HeadlessGl::new(api) else {
            eprintln!("headless GL unavailable - skipping disabled_effect_stand_in ({label})");
            continue;
        };
        let is_gles = matches!(api, GlApi::Gles3);
        let vs = ShaderCache::prepare_source(DISABLED_EFFECT_VERTEX, is_gles).into_owned();
        let fs = ShaderCache::prepare_source(DISABLED_EFFECT_FRAGMENT, is_gles).into_owned();
        let prog = link(&h.gl, &vs, &fs)
            .unwrap_or_else(|e| panic!("stand-in program failed to build on {label}: {e}"));

        // Opaque red input, so a stand-in that did rasterise would be obvious
        // against the black clear `render_quad_frame` starts from.
        let frame = render_quad_frame(&h.gl, prog, [255, 0, 0, 255], 8, 8, |_| {});
        let touched = frame
            .chunks_exact(4)
            .filter(|p| *p != [0, 0, 0, 255])
            .count();
        assert_eq!(
            touched, 0,
            "stand-in program shaded {touched} pixel(s) on {label}; it must draw nothing"
        );
    }
}

#[cfg(feature = "x11-backends")]
#[test]
fn waterlily_shader_keys_white_to_translucent_scene_and_preserves_color() {
    use crate::backend::x11::compositor::shaders as s;

    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        eprintln!(
            "headless GL unavailable - skipping \
             waterlily_shader_keys_white_to_translucent_scene_and_preserves_color"
        );
        return;
    };
    let gl = &h.gl;
    const W: i32 = 16;
    const H: i32 = 16;

    unsafe {
        let prog = link(gl, s::VERTEX_SHADER, s::WATERLILY_FRAGMENT_SHADER)
            .expect("WaterLily shaders must link");
        let scene_pixels: Vec<u8> = [40u8, 80, 120, 255]
            .iter()
            .copied()
            .cycle()
            .take(4 * 4)
            .collect();
        let scene_tex = gl.create_texture().unwrap();
        gl.active_texture(glow::TEXTURE1);
        gl.bind_texture(glow::TEXTURE_2D, Some(scene_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            2,
            2,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&scene_pixels)),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );

        let render = |simulation| {
            render_quad(gl, prog, simulation, W, H, |gl| {
                let u = |name: &str| gl.get_uniform_location(prog, name);
                gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
                gl.uniform_matrix_4_f32_slice(
                    u("u_projection").as_ref(),
                    false,
                    &ortho(W as f32, H as f32),
                );
                gl.uniform_1_i32(u("u_texture").as_ref(), 0);
                gl.uniform_1_i32(u("u_scene_texture").as_ref(), 1);
                gl.uniform_1_i32(u("u_scene_available").as_ref(), 1);
                gl.uniform_2_f32(u("u_screen_size").as_ref(), W as f32, H as f32);
                gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(scene_tex));
                gl.active_texture(glow::TEXTURE0);
            })
        };

        // Pure white becomes a 58%-opaque premultiplied sample of the blurred
        // scene, ready for the compositor's ONE/ONE_MINUS_SRC_ALPHA blend.
        assert_pixel(
            render([255, 255, 255, 255]),
            [23, 46, 70, 148],
            1,
            "WaterLily white backdrop",
        );
        // Saturated simulation details are not keyed or made translucent.
        assert_pixel(
            render([20, 80, 220, 255]),
            [20, 80, 220, 255],
            1,
            "WaterLily colored flow",
        );
        // A translucent pixel is a water lens: on a flat alpha field the
        // refraction offset is zero, so the sharp scene shows through tinted
        // by the producer color at its alpha, and the output is opaque.
        assert_pixel(
            render([100, 120, 140, 60]),
            [54, 89, 125, 255],
            2,
            "WaterLily water lens",
        );

        gl.delete_texture(scene_tex);
        gl.delete_program(prog);
    }
}

/// The volumetric WaterLily ray-marcher must composit front to back: a red
/// front slice fully occludes a green back slice from the resting camera,
/// and orbiting to the opposite side reverses which slice wins. This pins
/// the protocol's front-to-back slice order, the camera basis convention,
/// and the emission/absorption accumulation in one observable behavior.
#[cfg(feature = "x11-backends")]
#[test]
fn waterlily_volume_shader_occludes_front_to_back() {
    use crate::backend::x11::compositor::shaders as s;

    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        eprintln!(
            "headless GL unavailable - skipping waterlily_volume_shader_occludes_front_to_back"
        );
        return;
    };
    let gl = &h.gl;
    const W: i32 = 16;
    const H: i32 = 16;

    unsafe {
        let prog = link(gl, s::VERTEX_SHADER, s::WATERLILY_VOLUME_FRAGMENT_SHADER)
            .expect("WaterLily volume shaders must link");

        // 1x1x4 volume: two opaque red front slices, two opaque green back
        // slices. Two slices per color keep the pinned occlusion behavior
        // independent of the reconstruction kernel's support so the first
        // material sample lands in a pure-color region.
        let voxels: [u8; 16] = [
            255, 0, 0, 255, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
        ];
        let volume = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_3D, Some(volume));
        gl.tex_image_3d(
            glow::TEXTURE_3D,
            0,
            glow::RGBA as i32,
            1,
            1,
            4,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&voxels)),
        );
        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, filter, glow::NEAREST as i32);
        }
        for wrap in [
            glow::TEXTURE_WRAP_S,
            glow::TEXTURE_WRAP_T,
            glow::TEXTURE_WRAP_R,
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, wrap, glow::CLAMP_TO_EDGE as i32);
        }

        let out_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(out_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            W,
            H,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        let fbo = gl.create_framebuffer().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(out_tex),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE,
            "volume output FBO incomplete"
        );

        let (vao, vbo) = create_quad_vao(gl);
        let render_from = |position: [f32; 3], forward: [f32; 3], right: [f32; 3]| -> [u8; 4] {
            gl.viewport(0, 0, W, H);
            gl.disable(glow::BLEND);
            gl.use_program(Some(prog));
            let u = |name: &str| gl.get_uniform_location(prog, name);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_1_i32(u("u_volume").as_ref(), 0);
            // Unit 1 even when unused: sharing unit 0 with the sampler3D
            // would make the program invalid to draw with.
            gl.uniform_1_i32(u("u_scene_texture").as_ref(), 1);
            gl.uniform_1_i32(u("u_scene_available").as_ref(), 0);
            gl.uniform_2_f32(u("u_screen_size").as_ref(), W as f32, H as f32);
            gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
            gl.uniform_3_f32(
                u("u_camera_position").as_ref(),
                position[0],
                position[1],
                position[2],
            );
            gl.uniform_3_f32(u("u_camera_right").as_ref(), right[0], right[1], right[2]);
            gl.uniform_3_f32(u("u_camera_up").as_ref(), 0.0, 1.0, 0.0);
            gl.uniform_3_f32(
                u("u_camera_forward").as_ref(),
                forward[0],
                forward[1],
                forward[2],
            );
            gl.uniform_1_f32(u("u_tan_half_fov").as_ref(), 0.35);
            gl.uniform_3_f32(u("u_box_half_extents").as_ref(), 0.5, 0.5, 0.5);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_3D, Some(volume));
            gl.bind_vertex_array(Some(vao));
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            gl.finish();
            read_center(gl, W, H)
        };

        // Resting camera on the front side: the red front slice owns the
        // pixel; the green back slice is completely occluded.
        let front_view = render_from([0.0, 0.0, -3.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        assert!(
            front_view[0] > 200
                && u16::from(front_view[0]) > u16::from(front_view[1]) + 40
                && u16::from(front_view[0]) > u16::from(front_view[2]) + 30
                && front_view[3] == 255,
            "front view must be red-dominant and opaque, got {front_view:?}"
        );
        let mut outside = [0_u8; 4];
        gl.read_pixels(
            0,
            0,
            1,
            1,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut outside)),
        );
        assert_eq!(
            outside,
            [0, 0, 0, 0],
            "a ray outside the projected aquarium must remain transparent"
        );

        // Orbited behind the tank: the same volume now leads with green.
        // The key light carries a front bias, so the back view is legally
        // dimmer than the front one; the pinned contract is the occlusion
        // order and the surviving hue, not matched brightness.
        let back_view = render_from([0.0, 0.0, 3.0], [0.0, 0.0, -1.0], [-1.0, 0.0, 0.0]);
        assert!(
            back_view[1] > 120
                && u16::from(back_view[1]) > u16::from(back_view[0]) + 40
                && u16::from(back_view[1]) > u16::from(back_view[2]) + 30
                && back_view[3] == 255,
            "back view must be green-dominant and opaque, got {back_view:?}"
        );

        gl.bind_vertex_array(None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(fbo);
        gl.delete_texture(out_tex);
        gl.delete_texture(volume);
        gl.delete_program(prog);
    }
}

/// A translucent low-alpha wake voxel must keep its authored palette hue on
/// screen. This guards the volumetric transfer/lighting redesign: the old
/// flat gray emission floor lifted every wake wisp to the same near-white,
/// which read as cotton-wool fog around the jellyfish; the floor is now
/// proportional to the voxel's own albedo, so a green vortex ring stays
/// visibly green and clearly translucent.
#[cfg(feature = "x11-backends")]
#[test]
fn waterlily_volume_shader_preserves_wake_hue() {
    use crate::backend::x11::compositor::shaders as s;

    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        eprintln!("headless GL unavailable - skipping waterlily_volume_shader_preserves_wake_hue");
        return;
    };
    let gl = &h.gl;
    const W: i32 = 16;
    const H: i32 = 16;

    unsafe {
        let prog = link(gl, s::VERTEX_SHADER, s::WATERLILY_VOLUME_FRAGMENT_SHADER)
            .expect("WaterLily volume shaders must link");

        // A uniform green wake medium in the producer's low-alpha band.
        let voxel: [u8; 4] = [60, 220, 80, 26];
        let voxels: Vec<u8> = voxel.iter().copied().cycle().take(4 * 4).collect();
        let volume = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_3D, Some(volume));
        gl.tex_image_3d(
            glow::TEXTURE_3D,
            0,
            glow::RGBA as i32,
            1,
            1,
            4,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&voxels)),
        );
        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, filter, glow::NEAREST as i32);
        }
        for wrap in [
            glow::TEXTURE_WRAP_S,
            glow::TEXTURE_WRAP_T,
            glow::TEXTURE_WRAP_R,
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_3D, wrap, glow::CLAMP_TO_EDGE as i32);
        }

        let out_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(out_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            W,
            H,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        let fbo = gl.create_framebuffer().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(out_tex),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE,
            "wake hue output FBO incomplete"
        );

        let (vao, vbo) = create_quad_vao(gl);
        gl.viewport(0, 0, W, H);
        gl.disable(glow::BLEND);
        gl.use_program(Some(prog));
        let u = |name: &str| gl.get_uniform_location(prog, name);
        gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
        gl.uniform_matrix_4_f32_slice(
            u("u_projection").as_ref(),
            false,
            &ortho(W as f32, H as f32),
        );
        gl.uniform_1_i32(u("u_volume").as_ref(), 0);
        gl.uniform_1_i32(u("u_scene_texture").as_ref(), 1);
        gl.uniform_1_i32(u("u_scene_available").as_ref(), 0);
        gl.uniform_2_f32(u("u_screen_size").as_ref(), W as f32, H as f32);
        gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
        gl.uniform_3_f32(u("u_camera_position").as_ref(), 0.0, 0.0, -3.0);
        gl.uniform_3_f32(u("u_camera_right").as_ref(), 1.0, 0.0, 0.0);
        gl.uniform_3_f32(u("u_camera_up").as_ref(), 0.0, 1.0, 0.0);
        gl.uniform_3_f32(u("u_camera_forward").as_ref(), 0.0, 0.0, 1.0);
        gl.uniform_1_f32(u("u_tan_half_fov").as_ref(), 0.35);
        gl.uniform_3_f32(u("u_box_half_extents").as_ref(), 0.5, 0.5, 0.5);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_3D, Some(volume));
        gl.bind_vertex_array(Some(vao));
        gl.clear_color(0.0, 0.0, 0.0, 0.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.finish();
        let wake = read_center(gl, W, H);

        assert!(
            wake[1] > 18,
            "the wake medium must remain visible, got {wake:?}"
        );
        assert!(
            wake[1] >= wake[0] + 8 && wake[1] >= wake[2] + 4,
            "the wake must keep its green hue instead of washing to gray, got {wake:?}"
        );
        assert!(
            wake[3] > 30 && wake[3] < 140,
            "a low-alpha wake column must stay clearly translucent, got {wake:?}"
        );

        gl.bind_vertex_array(None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(fbo);
        gl.delete_texture(out_tex);
        gl.delete_texture(volume);
        gl.delete_program(prog);
    }
}

/// Build a test-only reference variant of the volume shader which always
/// evaluates the tricubic reconstruction. The production shader keeps its
/// empty-space optimization; comparing it with this oracle makes probe/tail
/// disagreement observable without pinning driver-specific absolute colors.
#[cfg(feature = "x11-backends")]
fn waterlily_volume_shader_without_empty_space_skip(source: &str) -> String {
    const PROBE: &str = "            if (texture(u_occupancy, tex).a <= 1e-6) {\n                continue;\n            }\n";
    assert_eq!(
        source.matches(PROBE).count(),
        1,
        "the volume occupancy guard must remain uniquely discoverable"
    );
    // Remove only the guard: version-3 material sampling can precede the
    // color reconstruction and must remain present in the no-skip oracle.
    source.replacen(PROBE, "", 1)
}

/// Build a test-only control which keeps the complete scene/backdrop path but
/// zeros the confidence shared by front-interface lighting and refraction.
/// Comparing it with production output proves the curved-shell regression is
/// actually exercising that path rather than merely rendering over a scene.
#[cfg(feature = "x11-backends")]
fn waterlily_volume_shader_without_front_interface(source: &str) -> String {
    const NEEDLE: &str = "float interface_confidence = smoothstep(";
    assert_eq!(
        source.matches(NEEDLE).count(),
        1,
        "front-interface confidence must remain uniquely discoverable"
    );
    source.replacen(NEEDLE, "float interface_confidence = 0.0 * smoothstep(", 1)
}

/// Fine-grid optical scaling can put genuine tissue below the complete
/// legacy wake band. Version-3 validity, not alpha, must retain its interface;
/// conversely an empty material plane must leave ordinary wake unchanged.
#[cfg(feature = "x11-backends")]
#[test]
fn waterlily_volume_material_identity_is_independent_of_opacity() {
    use crate::backend::x11::compositor::shaders as s;

    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        eprintln!(
            "headless GL unavailable - skipping \
             waterlily_volume_material_identity_is_independent_of_opacity"
        );
        return;
    };
    const N: usize = 16;
    const OUTPUT: i32 = 64;
    let mut voxels = vec![0_u8; N * N * N * 4];
    let mut material = vec![0_u8; voxels.len()];
    let mut empty_material = vec![0_u8; voxels.len()];
    for voxel in voxels.chunks_exact_mut(4) {
        voxel[..3].copy_from_slice(&[180, 150, 240]);
    }
    for aux in material.chunks_exact_mut(4) {
        aux[..2].copy_from_slice(&[128, 128]);
    }
    for aux in empty_material.chunks_exact_mut(4) {
        aux[..2].copy_from_slice(&[128, 128]);
    }
    for z in 7..9 {
        for row in 3..13 {
            for x in 3..13 {
                let base = ((z * N + row) * N + x) * 4;
                voxels[base + 3] = 22; // Below 0.115 even before reconstruction.
                // A coherent tilted, forward-facing normal and optical depth.
                material[base..base + 4].copy_from_slice(&[184, 72, 128, 255]);
            }
        }
    }
    let render = |shader: &str, aux: Option<&[u8]>| {
        render_waterlily_volume_frame_with_material(
            &h.gl,
            shader,
            (&voxels, aux),
            [N as i32; 3],
            [OUTPUT; 2],
            [0.5; 3],
            true,
        )
    };
    let legacy_wake = render(s::WATERLILY_VOLUME_FRAGMENT_SHADER, None);
    let aux_wake = render(s::WATERLILY_VOLUME_FRAGMENT_SHADER, Some(&empty_material));
    assert_eq!(
        legacy_wake, aux_wake,
        "zero-validity material must preserve the legacy wake without tissue glow"
    );

    let tissue = render(s::WATERLILY_VOLUME_FRAGMENT_SHADER, Some(&material));
    let repeated = render(s::WATERLILY_VOLUME_FRAGMENT_SHADER, Some(&material));
    assert_eq!(
        tissue, repeated,
        "authored thin tissue must be deterministic"
    );
    assert_ne!(
        tissue, aux_wake,
        "low-alpha authored tissue must not become wake"
    );
    let no_skip_shader =
        waterlily_volume_shader_without_empty_space_skip(s::WATERLILY_VOLUME_FRAGMENT_SHADER);
    let without_skip = render(&no_skip_shader, Some(&material));
    assert_eq!(
        tissue, without_skip,
        "the conservative occupancy guard must preserve authored fine tissue"
    );
    let no_interface_shader =
        waterlily_volume_shader_without_front_interface(s::WATERLILY_VOLUME_FRAGMENT_SHADER);
    let without_interface = render(&no_interface_shader, Some(&material));
    assert_ne!(
        tissue, without_interface,
        "low-alpha authored tissue must receive real front-interface shading"
    );
    for pixel in tissue.chunks_exact(4) {
        assert!(
            pixel[..3]
                .iter()
                .all(|channel| *channel <= pixel[3].saturating_add(1)),
            "authored material output must stay premultiplied, got {pixel:?}"
        );
    }
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_presented_scene_preserves_drawable_precision_and_partial_repairs() {
    for api in [GlApi::GlCore33, GlApi::Gles3] {
        let Some(h) = HeadlessGl::new(api) else {
            continue;
        };
        let surface = egl::create_pbuffer_surface(
            h.display,
            h.config,
            &[egl::EGL_WIDTH, 8, egl::EGL_HEIGHT, 4, egl::EGL_NONE],
        )
        .expect("8-bit EGL pbuffer");
        assert!(egl::make_current(h.display, surface, surface, h.context));
        // A desktop context first bound without a surface can retain GL_NONE
        // on NVIDIA after the pbuffer is attached. Enable its colour buffer
        // before testing the actual snapshot blit and partial repairs.
        if matches!(api, GlApi::GlCore33) {
            unsafe {
                if h.gl.get_parameter_i32(glow::DRAW_BUFFER) as u32 == glow::NONE {
                    h.gl.draw_buffer(glow::BACK);
                }
                if h.gl.get_parameter_i32(glow::READ_BUFFER) as u32 == glow::NONE {
                    h.gl.read_buffer(glow::BACK);
                }
            }
        }
        // EGL defers destruction while the pbuffer is current. The harness
        // unbinds it even if the assertions below unwind.
        assert!(egl::destroy_surface(h.display, surface));
        crate::backend::x11::compositor::check_presented_scene_for_test(&h.gl);
    }
}

/// The production renderer, not a reimplementation, must resolve MSAA, blur
/// only tissue, restore inherited GL state, and resize without leaking errors.
#[test]
fn jelly_geometry_pipeline_preserves_state_and_premultiplication() {
    for api in [GlApi::GlCore33, GlApi::Gles3] {
        let Some(h) = HeadlessGl::new(api) else {
            eprintln!("headless GL unavailable - skipping jelly geometry pipeline {api:?}");
            continue;
        };
        crate::backend::compositor_common::waterlily_gl::check_jelly_pipeline_for_test(&h.gl);
    }
}

/// A low-alpha voxel column has a one-voxel-wide trilinear footprint but a
/// two-voxel-wide cubic B-spline footprint. The cheap center probe must not
/// punch black holes into that wider reconstructed tail. This is the exact
/// failure mode that made isolated dark dots trace the jelly wake's rings.
#[cfg(feature = "x11-backends")]
#[test]
fn waterlily_volume_probe_preserves_sparse_bspline_tail() {
    use crate::backend::x11::compositor::shaders as s;

    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        eprintln!(
            "headless GL unavailable - skipping \
             waterlily_volume_probe_preserves_sparse_bspline_tail"
        );
        return;
    };
    let gl = &h.gl;
    const N: usize = 12;
    const OUTPUT: i32 = 64;

    // Four colored cells out of 12^3 form a short view-aligned wake column.
    // Alpha 28/255 stays in the shader's low-alpha medium branch while being
    // strong enough for its B-spline tail to survive RGBA8 readback.
    let mut voxels = vec![0_u8; N * N * N * 4];
    for z in 4..8 {
        let base = ((z * N + 6) * N + 6) * 4;
        voxels[base..base + 4].copy_from_slice(&[48, 224, 72, 28]);
    }

    let reference_shader =
        waterlily_volume_shader_without_empty_space_skip(s::WATERLILY_VOLUME_FRAGMENT_SHADER);
    // Exercise both non-default branches of the helper's state restoration:
    // the focused render must not leak its blend/dither choices into the next
    // test pass that shares this context.
    unsafe {
        gl.enable(glow::BLEND);
        gl.disable(glow::DITHER);
    }
    let optimized = render_waterlily_volume_frame(
        gl,
        s::WATERLILY_VOLUME_FRAGMENT_SHADER,
        &voxels,
        [N as i32; 3],
        [OUTPUT; 2],
        [0.5; 3],
        false,
    );
    unsafe {
        assert!(gl.is_enabled(glow::BLEND));
        assert!(!gl.is_enabled(glow::DITHER));
    }
    let repeated = render_waterlily_volume_frame(
        gl,
        s::WATERLILY_VOLUME_FRAGMENT_SHADER,
        &voxels,
        [N as i32; 3],
        [OUTPUT; 2],
        [0.5; 3],
        false,
    );
    assert_eq!(
        optimized, repeated,
        "an unchanged volume and timestamp must render bit-identically"
    );

    let reference = render_waterlily_volume_frame(
        gl,
        &reference_shader,
        &voxels,
        [N as i32; 3],
        [OUTPUT; 2],
        [0.5; 3],
        false,
    );
    let empty = render_waterlily_volume_frame(
        gl,
        s::WATERLILY_VOLUME_FRAGMENT_SHADER,
        &vec![0_u8; N * N * N * 4],
        [N as i32; 3],
        [OUTPUT; 2],
        [0.5; 3],
        false,
    );

    let mut visible_reference_pixels = 0_usize;
    let mut black_holes = 0_usize;
    let mut max_alpha_loss = 0_i16;
    let mut max_green_loss = 0_i16;
    for ((got, want), clear) in optimized
        .chunks_exact(4)
        .zip(reference.chunks_exact(4))
        .zip(empty.chunks_exact(4))
    {
        let reference_alpha_gain = i16::from(want[3]) - i16::from(clear[3]);
        if reference_alpha_gain >= 2 {
            visible_reference_pixels += 1;
            let alpha_loss = i16::from(want[3]) - i16::from(got[3]);
            let green_loss = i16::from(want[1]) - i16::from(got[1]);
            max_alpha_loss = max_alpha_loss.max(alpha_loss);
            max_green_loss = max_green_loss.max(green_loss);
            if alpha_loss >= 2 || green_loss >= 3 {
                black_holes += 1;
            }
        }
        assert!(
            got[0] <= got[3].saturating_add(1)
                && got[1] <= got[3].saturating_add(1)
                && got[2] <= got[3].saturating_add(1),
            "volume shader output must remain premultiplied, got {got:?}"
        );
    }

    eprintln!(
        "sparse B-spline tail: visible={visible_reference_pixels} \
         black_holes={black_holes} max_alpha_loss={max_alpha_loss} \
         max_green_loss={max_green_loss}"
    );
    assert!(
        visible_reference_pixels >= 8,
        "the synthetic sparse column must expose a measurable B-spline tail"
    );
    assert_eq!(
        black_holes, 0,
        "the center probe must not discard visibly reconstructed tail pixels \
         (max alpha loss {max_alpha_loss}, max green loss {max_green_loss})"
    );
}

/// A ray chord ending exactly around a half-step boundary must not gain or
/// lose one complete opacity sample. The two boxes differ by only 0.00064 of
/// a voxel in optical length, so RGBA8 output should remain within one code;
/// the former midpoint cutoff jumped by roughly six alpha codes here.
#[cfg(feature = "x11-backends")]
#[test]
fn waterlily_volume_fractional_tail_is_continuous() {
    use crate::backend::x11::compositor::shaders as s;

    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        eprintln!(
            "headless GL unavailable - skipping \
             waterlily_volume_fractional_tail_is_continuous"
        );
        return;
    };
    const N: usize = 8;
    const HALF_STEP_BOUNDARY: f32 = 0.390_625;
    const EPSILON: f32 = 0.000_02;
    let voxels = [190_u8, 140, 220, 48]
        .into_iter()
        .cycle()
        .take(N * N * N * 4)
        .collect::<Vec<_>>();
    let render = |half_depth| {
        render_waterlily_volume_frame(
            &h.gl,
            s::WATERLILY_VOLUME_FRAGMENT_SHADER,
            &voxels,
            [N as i32; 3],
            [1, 1],
            [0.5, 0.5, half_depth],
            false,
        )
    };
    let below = render(HALF_STEP_BOUNDARY - EPSILON);
    let above = render(HALF_STEP_BOUNDARY + EPSILON);

    assert!(below[3] > 20, "uniform volume must be visibly integrated");
    for channel in 0..4 {
        assert!(
            below[channel].abs_diff(above[channel]) <= 1,
            "fractional tail discontinuity in channel {channel}: \
             below={below:?}, above={above:?}"
        );
    }
}

/// A producer-shaped bell membrane exercises a broad curved surface instead
/// of one specially aligned voxel column.  The source follows Jelly's
/// antialiased spherical-shell coverage, tissue opacity band, and
/// apex-to-rim violet palette.  Rendering the complete frame through the
/// production LINEAR volume and occupancy samplers makes both isolated
/// probe holes and concentric transfer/shadow bands observable as spatial
/// discontinuities without relying on driver-specific golden pixels.
#[cfg(feature = "x11-backends")]
#[test]
fn waterlily_volume_curved_shell_is_spatially_coherent() {
    use crate::backend::x11::compositor::shaders as s;

    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        eprintln!(
            "headless GL unavailable - skipping \
             waterlily_volume_curved_shell_is_spatially_coherent"
        );
        return;
    };
    let gl = &h.gl;
    const N: usize = 32;
    const OUTPUT: usize = 96;

    // Reproduce the worker's analytic bell material at cell centres: an
    // approximately two-cell spherical shell, smoothly cut at its mouth and
    // feathered across about 1.6 cells. Quiescent volume RGB is the violet
    // palette's white midpoint even where alpha is zero, just like the
    // producer; this prevents straight-alpha reconstruction from inventing
    // an artificial black fringe around the membrane.
    let mut voxels = vec![0_u8; N * N * N * 4];
    let center = (N as f32 - 1.0) * 0.5;
    let radius = N as f32 * 0.31;
    for voxel in voxels.chunks_exact_mut(4) {
        voxel[..3].copy_from_slice(&[0xfa, 0xfa, 0xfd]);
    }
    for z in 0..N {
        let depth = z as f32 - center;
        for row in 0..N {
            // Published volume rows are top-to-bottom while world +Y is up.
            let height = center - row as f32;
            for x in 0..N {
                let lateral = x as f32 - center;
                let shell = ((lateral * lateral + height * height + depth * depth).sqrt() - radius)
                    .abs()
                    - 1.0;
                let mouth = -height;
                let lip_blend = (0.5 + 0.5 * (shell - mouth) / 1.2).clamp(0.0, 1.0);
                let lip = mouth + (shell - mouth) * lip_blend + 1.2 * lip_blend * (1.0 - lip_blend);
                let surface = (0.5 - 0.62 * lip).clamp(0.0, 1.0);
                if surface <= 0.0 {
                    continue;
                }

                let polar = (height / radius).clamp(-1.0, 1.0);
                let polar_t = ((polar + 0.35) / 1.20).clamp(0.0, 1.0);
                let apex_mix = polar_t * polar_t * (3.0 - 2.0 * polar_t);
                let rim = [216.0_f32, 212.0_f32, 255.0_f32];
                let apex = [184.0_f32, 156.0_f32, 246.0_f32];
                let membrane_mix = 0.95 * surface;
                let base = ((z * N + row) * N + x) * 4;
                for channel in 0..3 {
                    let membrane = rim[channel] + (apex[channel] - rim[channel]) * apex_mix;
                    voxels[base + channel] =
                        (250.0 + (membrane - 250.0) * membrane_mix).round() as u8;
                }
                // Producer tissue density is 0.44 * coverage and is encoded
                // with its 190/255 per-cell opacity range (max alpha ~= 0.33).
                voxels[base + 3] = (190.0 * 0.44 * surface).round() as u8;
            }
        }
    }

    let frame = render_waterlily_volume_frame(
        gl,
        s::WATERLILY_VOLUME_FRAGMENT_SHADER,
        &voxels,
        [N as i32; 3],
        [OUTPUT as i32; 2],
        [0.5; 3],
        true,
    );
    let repeated = render_waterlily_volume_frame(
        gl,
        s::WATERLILY_VOLUME_FRAGMENT_SHADER,
        &voxels,
        [N as i32; 3],
        [OUTPUT as i32; 2],
        [0.5; 3],
        true,
    );
    assert_eq!(
        frame, repeated,
        "a fixed curved volume and timestamp must render bit-identically"
    );

    let no_interface_shader =
        waterlily_volume_shader_without_front_interface(s::WATERLILY_VOLUME_FRAGMENT_SHADER);
    let without_interface = render_waterlily_volume_frame(
        gl,
        &no_interface_shader,
        &voxels,
        [N as i32; 3],
        [OUTPUT as i32; 2],
        [0.5; 3],
        true,
    );

    let mut clear_voxels = voxels.clone();
    for voxel in clear_voxels.chunks_exact_mut(4) {
        voxel[3] = 0;
    }
    let clear = render_waterlily_volume_frame(
        gl,
        s::WATERLILY_VOLUME_FRAGMENT_SHADER,
        &clear_voxels,
        [N as i32; 3],
        [OUTPUT as i32; 2],
        [0.5; 3],
        true,
    );

    let luma = |pixel: &[u8]| -> i32 {
        // Integer Rec.709 weights are sufficient for spatial comparisons and
        // keep the metric deterministic across host floating-point modes.
        (54 * i32::from(pixel[0]) + 183 * i32::from(pixel[1]) + 19 * i32::from(pixel[2]) + 128)
            / 256
    };
    let mut shell_signal = vec![0_i32; OUTPUT * OUTPUT];
    let mut alpha_gain = vec![0_i32; OUTPUT * OUTPUT];
    let mut visible_pixels = 0_usize;
    let mut bounds = [OUTPUT, OUTPUT, 0_usize, 0_usize];
    for (index, (got, background)) in frame.chunks_exact(4).zip(clear.chunks_exact(4)).enumerate() {
        assert!(
            got[0] <= got[3].saturating_add(1)
                && got[1] <= got[3].saturating_add(1)
                && got[2] <= got[3].saturating_add(1),
            "curved-shell output must remain premultiplied, got {got:?}"
        );
        shell_signal[index] = luma(got) - luma(background);
        alpha_gain[index] = i32::from(got[3]) - i32::from(background[3]);
        if alpha_gain[index] >= 4 {
            visible_pixels += 1;
            let x = index % OUTPUT;
            let y = index / OUTPUT;
            bounds[0] = bounds[0].min(x);
            bounds[1] = bounds[1].min(y);
            bounds[2] = bounds[2].max(x);
            bounds[3] = bounds[3].max(y);
        }
    }
    assert!(
        visible_pixels >= 240,
        "the synthetic bell must cover enough pixels for spatial analysis; \
         got {visible_pixels}"
    );

    let mut interface_changed_pixels = 0_usize;
    let mut max_interface_delta = 0_u8;
    for (index, (got, control)) in frame
        .chunks_exact(4)
        .zip(without_interface.chunks_exact(4))
        .enumerate()
    {
        if alpha_gain[index] < 4 {
            continue;
        }
        let pixel_delta = (0..3)
            .map(|channel| got[channel].abs_diff(control[channel]))
            .max()
            .unwrap_or(0);
        max_interface_delta = max_interface_delta.max(pixel_delta);
        if pixel_delta >= 1 {
            interface_changed_pixels += 1;
        }
    }
    eprintln!(
        "front interface: changed={interface_changed_pixels} \
         max_delta={max_interface_delta}"
    );
    assert!(
        interface_changed_pixels >= 12 && max_interface_delta >= 1,
        "the scene-enabled curved shell must measurably exercise its \
         confidence-gated interface lighting/refraction; changed \
         {interface_changed_pixels} pixels, max delta {max_interface_delta}"
    );

    // A skipped or invalid material sample becomes a dark singleton amid
    // eight well-covered neighbours, while an unstable normal/specular term
    // becomes an isolated bright firefly. Measure absolute output luma so
    // both sides of that spatial discontinuity remain observable.
    let mut interior_candidates = 0_usize;
    let mut isolated_dark_holes = 0_usize;
    let mut isolated_bright_fireflies = 0_usize;
    let mut worst_local_deficit = 0_i32;
    let mut worst_local_surplus = 0_i32;
    for y in 1..OUTPUT - 1 {
        for x in 1..OUTPUT - 1 {
            let index = y * OUTPUT + x;
            let mut neighbour_min = i32::MAX;
            let mut neighbour_max = i32::MIN;
            let mut surrounded = true;
            for dy in -1_isize..=1 {
                for dx in -1_isize..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let neighbour =
                        (y.wrapping_add_signed(dy)) * OUTPUT + x.wrapping_add_signed(dx);
                    surrounded &= alpha_gain[neighbour] >= 4;
                    let neighbour_luma = luma(&frame[neighbour * 4..neighbour * 4 + 4]);
                    neighbour_min = neighbour_min.min(neighbour_luma);
                    neighbour_max = neighbour_max.max(neighbour_luma);
                }
            }
            if surrounded {
                interior_candidates += 1;
                let center_luma = luma(&frame[index * 4..index * 4 + 4]);
                let deficit = neighbour_min - center_luma;
                let surplus = center_luma - neighbour_max;
                worst_local_deficit = worst_local_deficit.max(deficit);
                worst_local_surplus = worst_local_surplus.max(surplus);
                if deficit >= 10 {
                    isolated_dark_holes += 1;
                }
                if surplus >= 10 {
                    isolated_bright_fireflies += 1;
                }
            }
        }
    }
    assert!(
        interior_candidates >= 120,
        "the shell must expose a substantial covered interior; got \
         {interior_candidates} candidates within bounds {bounds:?}"
    );
    assert_eq!(
        isolated_dark_holes, 0,
        "the curved tissue interior must not contain isolated dark holes \
         (worst neighbour deficit {worst_local_deficit})"
    );
    assert_eq!(
        isolated_bright_fireflies, 0,
        "the curved tissue interior must not contain isolated bright fireflies \
         (worst neighbour surplus {worst_local_surplus})"
    );

    // Average concentric half-annuli through the dome's interior. Real
    // lighting and shell chord length may turn once or twice, but alternating
    // opacity/shadow isocontours produce repeated significant slope reversals.
    const RADIAL_BINS: usize = 7;
    let center_x = (OUTPUT as f32 - 1.0) * 0.5;
    let center_y = (OUTPUT as f32 - 1.0) * 0.5;
    let projected_radius =
        ((bounds[2] as f32 - center_x).max(center_x - bounds[0] as f32)).max(1.0);
    let mut radial_sum = [0_i64; RADIAL_BINS];
    let mut radial_count = [0_usize; RADIAL_BINS];
    for y in 0..OUTPUT {
        for x in 0..OUTPUT {
            // With OpenGL's bottom-left readback order, producer-world +Y
            // (the retained dome) occupies the lower framebuffer half.
            if y as f32 > center_y {
                continue;
            }
            let dx = x as f32 - center_x;
            let dy = center_y - y as f32;
            let radius_fraction = (dx * dx + dy * dy).sqrt() / projected_radius;
            if !(0.12..0.82).contains(&radius_fraction) {
                continue;
            }
            let bin = (((radius_fraction - 0.12) / 0.70) * RADIAL_BINS as f32).floor() as usize;
            let index = y * OUTPUT + x;
            radial_sum[bin] += i64::from(shell_signal[index]);
            radial_count[bin] += 1;
        }
    }
    assert!(
        radial_count.iter().all(|count| *count >= 6),
        "every radial band must be sampled, got counts {radial_count:?}"
    );
    let radial_luma: Vec<f32> = radial_sum
        .iter()
        .zip(radial_count)
        .map(|(sum, count)| *sum as f32 / count as f32)
        .collect();
    let mut slope_reversals = 0_usize;
    let mut previous_direction = 0_i32;
    let mut total_variation = 0.0_f32;
    for pair in radial_luma.windows(2) {
        let delta = pair[1] - pair[0];
        total_variation += delta.abs();
        let direction = if delta > 1.25 {
            1
        } else if delta < -1.25 {
            -1
        } else {
            0
        };
        if direction != 0 {
            if previous_direction != 0 && direction != previous_direction {
                slope_reversals += 1;
            }
            previous_direction = direction;
        }
    }
    let radial_min = radial_luma.iter().copied().fold(f32::INFINITY, f32::min);
    let radial_max = radial_luma
        .iter()
        .copied()
        .fold(f32::NEG_INFINITY, f32::max);
    let radial_span = radial_max - radial_min;
    eprintln!(
        "curved shell: visible={visible_pixels} bounds={bounds:?} \
         interior={interior_candidates} worst_hole={worst_local_deficit} \
         worst_firefly={worst_local_surplus} \
         radial_luma={radial_luma:?} reversals={slope_reversals} \
         variation={total_variation:.2} span={radial_span:.2}"
    );
    assert!(
        slope_reversals <= 2,
        "the bell must not develop concentric luma oscillations; radial \
         profile {radial_luma:?} has {slope_reversals} significant reversals"
    );
    assert!(
        total_variation <= 2.75 * radial_span + 6.0,
        "radial luma variation is excessive for one smooth shell: profile \
         {radial_luma:?}, variation {total_variation}, span {radial_span}"
    );
}

#[test]
fn main_window_shader_renders_opacity_and_dim() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping main_window_shader_renders_opacity_and_dim");
        return;
    };
    let gl = &h.gl;

    unsafe {
        let prog = link(
            gl,
            super::shaders::VERTEX_SHADER,
            super::shaders::FRAGMENT_SHADER,
        )
        .expect("main window shaders must link");

        const W: i32 = 16;
        const H: i32 = 16;

        // Input: solid premultiplied-style 2x2 texture with partial alpha.
        let texel = [100u8, 50, 25, 128];
        let mut input_pixels = Vec::with_capacity(4 * 4);
        for _ in 0..4 {
            input_pixels.extend_from_slice(&texel);
        }
        let input_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            2,
            2,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&input_pixels)),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );

        // Output FBO (RGBA8, WxH).
        let out_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(out_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            W,
            H,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        let fbo = gl.create_framebuffer().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(out_tex),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE,
            "output FBO incomplete"
        );

        gl.viewport(0, 0, W, H);
        gl.disable(glow::BLEND);
        gl.use_program(Some(prog));

        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));

        let proj = ortho(W as f32, H as f32);
        let u = |n: &str| gl.get_uniform_location(prog, n);
        gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
        gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &proj);
        gl.uniform_1_i32(u("u_texture").as_ref(), 0);
        gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
        gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
        gl.uniform_2_f32(u("u_size").as_ref(), W as f32, H as f32);
        gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
        gl.uniform_1_f32(u("u_ripple_progress").as_ref(), -1.0);
        gl.uniform_1_f32(u("u_ripple_amplitude").as_ref(), 0.0);

        let (vao, vbo) = create_quad_vao(gl);
        gl.bind_vertex_array(Some(vao));

        // Case 1: forced-opaque, no dim -> the texel passes through unchanged.
        gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
        gl.uniform_1_f32(u("u_dim").as_ref(), 1.0);
        gl.clear_color(0.0, 0.0, 0.0, 1.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.finish();
        assert_pixel(
            read_center(gl, W, H),
            [100, 50, 25, 255],
            2,
            "opaque/no-dim",
        );

        // Case 2: dim 0.5 -> RGB halved, alpha stays opaque (u_opacity >= 0).
        gl.uniform_1_f32(u("u_dim").as_ref(), 0.5);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.finish();
        assert_pixel(read_center(gl, W, H), [50, 25, 13, 255], 2, "dim-0.5");

        // Case 3: negative opacity selects texture alpha; its magnitude is the
        // layer fade and must scale premultiplied RGB and alpha exactly once.
        gl.uniform_1_f32(u("u_opacity").as_ref(), -0.5);
        gl.uniform_1_f32(u("u_dim").as_ref(), 1.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.finish();
        assert_pixel(
            read_center(gl, W, H),
            [50, 25, 13, 64],
            2,
            "texture-alpha/layer-0.5",
        );

        gl.bind_vertex_array(None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
    }
}

/// When `u_color_managed = 1` with linear→linear EOTFs and an identity gamut
/// matrix, the per-surface color pipeline must be a no-op. This guards both
/// the "gate-on but no work to do" path and the GLSL helpers (decode_eotf /
/// encode_eotf / mat3 bind) against regressions that would tint pixels even
/// when the transform should be identity.
#[test]
fn main_window_shader_color_management_identity_is_passthrough() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping color_management_identity_is_passthrough");
        return;
    };
    let gl = &h.gl;

    unsafe {
        let prog = link(
            gl,
            super::shaders::VERTEX_SHADER,
            super::shaders::FRAGMENT_SHADER,
        )
        .expect("main window shaders must link");

        const W: i32 = 8;
        const H: i32 = 8;

        let texel = [180u8, 90, 30, 255];
        let mut input_pixels = Vec::with_capacity(4 * 4);
        for _ in 0..4 {
            input_pixels.extend_from_slice(&texel);
        }
        let input_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            2,
            2,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&input_pixels)),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );

        let out_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(out_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            W,
            H,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        let fbo = gl.create_framebuffer().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(out_tex),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE,
            "output FBO incomplete"
        );

        gl.viewport(0, 0, W, H);
        gl.disable(glow::BLEND);
        gl.use_program(Some(prog));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(input_tex));

        let proj = ortho(W as f32, H as f32);
        let u = |n: &str| gl.get_uniform_location(prog, n);
        gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
        gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &proj);
        gl.uniform_1_i32(u("u_texture").as_ref(), 0);
        gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
        gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
        gl.uniform_2_f32(u("u_size").as_ref(), W as f32, H as f32);
        gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
        gl.uniform_1_f32(u("u_ripple_progress").as_ref(), -1.0);
        gl.uniform_1_f32(u("u_ripple_amplitude").as_ref(), 0.0);
        gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
        gl.uniform_1_f32(u("u_dim").as_ref(), 1.0);

        // Enable color management with an identity transform: linear→linear,
        // identity matrix. The fragment shader should leave the texel pixels
        // unchanged within rounding error.
        gl.uniform_1_i32(u("u_color_managed").as_ref(), 1);
        let identity = [1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        gl.uniform_matrix_3_f32_slice(u("u_color_matrix").as_ref(), false, &identity);
        gl.uniform_1_i32(u("u_decode_tf").as_ref(), 0); // Linear
        gl.uniform_1_f32(u("u_decode_gamma").as_ref(), 1.0);
        gl.uniform_1_i32(u("u_encode_tf").as_ref(), 0); // Linear
        gl.uniform_1_f32(u("u_encode_gamma").as_ref(), 1.0);

        let (vao, vbo) = create_quad_vao(gl);
        gl.bind_vertex_array(Some(vao));

        gl.clear_color(0.0, 0.0, 0.0, 1.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.finish();
        assert_pixel(read_center(gl, W, H), [180, 90, 30, 255], 2, "cm-identity");

        // Gate off: same shader, same texel, must still pass through.
        gl.uniform_1_i32(u("u_color_managed").as_ref(), 0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.finish();
        assert_pixel(read_center(gl, W, H), [180, 90, 30, 255], 2, "cm-off");

        gl.bind_vertex_array(None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
    }
}

#[test]
fn main_window_shader_scene_linear_transforms_straight_premultiplied_color() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping main-window premultiplied color test");
        return;
    };
    let gl = &h.gl;
    let program = link(
        gl,
        super::shaders::VERTEX_SHADER,
        super::shaders::FRAGMENT_SHADER,
    )
    .expect("main window shaders must link");
    use crate::backend::wayland_udev::color_pipeline::{
        IDENTITY_CTM, TransferKind, hlg_decode_nits, nits_to_working_linear, working_space_scale,
    };
    let matrix = IDENTITY_CTM.map(|x| x * working_space_scale(TransferKind::Hlg));

    let draw = |input: [u8; 4], managed: i32, opacity: f32, ten_bit| -> [u8; 4] {
        let pixels = render_packed_frame(
            gl,
            program,
            input,
            8,
            8,
            [0.0; 4],
            ten_bit,
            |gl| unsafe {
                let u = |name: &str| gl.get_uniform_location(program, name);
                gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 8.0, 8.0);
                gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &ortho(8.0, 8.0));
                gl.uniform_1_i32(u("u_texture").as_ref(), 0);
                gl.uniform_1_f32(u("u_opacity").as_ref(), opacity);
                gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
                gl.uniform_2_f32(u("u_size").as_ref(), 8.0, 8.0);
                gl.uniform_1_f32(u("u_dim").as_ref(), 1.0);
                gl.uniform_1_f32(u("u_desat").as_ref(), 0.0);
                gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
                gl.uniform_1_f32(u("u_ripple_progress").as_ref(), -1.0);
                gl.uniform_1_f32(u("u_ripple_amplitude").as_ref(), 0.0);
                gl.uniform_1_i32(u("u_color_managed").as_ref(), managed);
                gl.uniform_matrix_3_f32_slice(u("u_color_matrix").as_ref(), false, &matrix);
                // HLG makes decoding premultiplied RGB observably different from
                // decoding the straight source color.
                gl.uniform_1_i32(u("u_decode_tf").as_ref(), 5);
                gl.uniform_1_f32(u("u_decode_gamma").as_ref(), 1.0);
                gl.uniform_1_i32(u("u_encode_tf").as_ref(), 5);
                gl.uniform_1_f32(u("u_encode_gamma").as_ref(), 1.0);
                gl.uniform_1_i32(u("u_scene_linear").as_ref(), 1);
            },
            |gl| unsafe { gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4) },
        );
        let center = (4 * 8 + 4) * 4;
        pixels[center..center + 4].try_into().unwrap()
    };
    let render = |input, managed, opacity| draw(input, managed, opacity, false);

    // HLG scene light needs the nominal display OOTF before blending with
    // SDR or PQ. The matrix applies only the 1000/203 working-space scale.
    for code in [64_u8, 128, 160, 191] {
        let absolute = hlg_decode_nits(f32::from(code) / 255.0);
        let expected = (nits_to_working_linear(absolute) * 255.0).round() as u8;
        assert_pixel(
            render([code, code, code, 255], 1, -1.0),
            [expected, expected, expected, 255],
            1,
            "HLG nominal-display luminance",
        );
        let packed = u32::from_ne_bytes(draw([code, code, code, 255], 1, -1.0, true));
        let expected = (nits_to_working_linear(absolute) * 1023.0).round() as u32;
        for shift in [0, 10, 20] {
            let channel = (packed >> shift) & 1023;
            assert!(
                channel.abs_diff(expected) <= 2,
                "HLG source {code} encoded as {channel}, expected {expected} in RGB10_A2"
            );
        }
        assert_eq!(packed >> 30, 3);
    }

    let straight = [96, 128, 160, 255];
    let half_premultiplied = [48, 64, 80, 128];
    for (label, managed) in [("legacy-sRGB", 0), ("managed-HLG", 1)] {
        let opaque = render(straight, managed, -1.0);
        let half = render(half_premultiplied, managed, -1.0);
        let transparent = render([0, 0, 0, 0], managed, -1.0);
        let hostile_transparent = render([255, 0, 255, 0], managed, -1.0);

        assert_eq!(
            hostile_transparent, transparent,
            "{label} RGB behind alpha=0 must not leak through transfer conversion"
        );
        assert_eq!(transparent, [0, 0, 0, 0]);
        assert_eq!(half[3], 128);
        let source_alpha = 128.0 / 255.0;
        for channel in 0..3 {
            let expected = (opaque[channel] as f32 * source_alpha).round() as i32;
            assert!(
                (i32::from(half[channel]) - expected).abs() <= 3,
                "{label} channel {channel} must decode straight color before repremultiplying: opaque={opaque:?}, half={half:?}"
            );
        }
    }

    // Force-opaque regions ignore raw texture alpha for both coverage and the
    // color fed into the scene-linear transfer function.
    for managed in [0, 1] {
        let partial_raw_alpha = render([48, 64, 80, 128], managed, 1.0);
        let opaque_raw_alpha = render([48, 64, 80, 255], managed, 1.0);
        assert_pixel(
            partial_raw_alpha,
            opaque_raw_alpha,
            0,
            "force-opaque main-window color ignores raw alpha",
        );
        assert_eq!(partial_raw_alpha[3], 255);
    }

    assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
    unsafe { gl.delete_program(program) };
}

/// Blurring a flat color must return that same color, whatever the kernel
/// weights are (Kawase down sums to 8, Kawase up to 12, box to 9). With a solid
/// input texture every neighbour tap is identical, so the weighted average
/// collapses to the input. This catches kernel-normalization regressions
/// (forgetting to divide by the weight total tints or darkens the result).
#[test]
fn blur_shaders_preserve_solid_color() {
    use super::shaders as s;
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping blur_shaders_preserve_solid_color");
        return;
    };
    let gl = &h.gl;

    const W: i32 = 16;
    const H: i32 = 16;
    let input = [173u8, 92, 211, 255];

    for (name, fs) in [
        ("BLUR_DOWN_FRAGMENT", s::BLUR_DOWN_FRAGMENT),
        ("BLUR_UP_FRAGMENT", s::BLUR_UP_FRAGMENT),
        ("BOX_BLUR_FRAGMENT", s::BOX_BLUR_FRAGMENT),
    ] {
        let prog = link(gl, s::BLUR_DOWN_VERTEX, fs)
            .unwrap_or_else(|log| panic!("{name} must link:\n{log}"));
        let got = render_quad(gl, prog, input, W, H, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_2_f32(u("u_halfpixel").as_ref(), 0.5 / W as f32, 0.5 / H as f32);
        });
        assert_pixel(got, input, 2, name);
        unsafe { gl.delete_program(prog) };
    }
}

/// The post-process shader must be a pass-through under neutral settings, and
/// must collapse to luminance when forced to grayscale. Guards the color-math
/// (saturation/brightness/contrast/temperature) against accidental drift.
#[test]
fn postprocess_identity_and_grayscale() {
    use super::shaders as s;
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping postprocess_identity_and_grayscale");
        return;
    };
    let gl = &h.gl;

    const W: i32 = 16;
    const H: i32 = 16;
    let input = [200u8, 100, 50, 255];

    let prog = link(gl, s::BLUR_DOWN_VERTEX, s::POSTPROCESS_FRAGMENT_SHADER)
        .unwrap_or_else(|log| panic!("postprocess must link:\n{log}"));

    let set_common = |gl: &glow::Context, grayscale: i32| unsafe {
        let u = |n: &str| gl.get_uniform_location(prog, n);
        // Fullscreen quad geometry (BLUR_DOWN_VERTEX); without these the quad
        // collapses to the origin and nothing covers the readback pixel.
        gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
        gl.uniform_matrix_4_f32_slice(
            u("u_projection").as_ref(),
            false,
            &ortho(W as f32, H as f32),
        );
        gl.uniform_1_i32(u("u_texture").as_ref(), 0);
        gl.uniform_1_f32(u("u_color_temp").as_ref(), 0.0);
        gl.uniform_1_f32(u("u_saturation").as_ref(), 1.0);
        gl.uniform_1_f32(u("u_brightness").as_ref(), 1.0);
        gl.uniform_1_f32(u("u_contrast").as_ref(), 1.0);
        gl.uniform_1_i32(u("u_invert").as_ref(), 0);
        gl.uniform_1_i32(u("u_grayscale").as_ref(), grayscale);
    };

    // Identity: neutral params pass the texel through unchanged.
    let got = render_quad(gl, prog, input, W, H, |gl| set_common(gl, 0));
    assert_pixel(got, input, 2, "postprocess-identity");

    // Grayscale: rgb collapse to luminance dot(rgb, 0.2126/0.7152/0.0722).
    // For (200,100,50) that is ~118; alpha is untouched.
    let got = render_quad(gl, prog, input, W, H, |gl| set_common(gl, 1));
    assert_pixel(got, [118, 118, 118, 255], 2, "postprocess-grayscale");

    unsafe { gl.delete_program(prog) };
}

/// The live post-process program (the magnifier superset) runs its filters on
/// an encoded sRGB copy on every route. On a linear target only the result is
/// decoded, so a filtered pixel is the sRGB decode of the encoded-route pixel.
#[test]
fn magnifier_postprocess_decodes_its_result_for_a_linear_target() {
    use super::shaders as s;
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping postprocess linear-target test");
        return;
    };
    let gl = &h.gl;
    const W: i32 = 16;
    const H: i32 = 16;
    let input = [200u8, 100, 50, 255];
    let prog = link(
        gl,
        s::VERTEX_SHADER,
        s::MAGNIFIER_POSTPROCESS_FRAGMENT_SHADER,
    )
    .unwrap_or_else(|log| panic!("magnifier postprocess must link:\n{log}"));
    assert!(
        unsafe { gl.get_uniform_location(prog, "u_scene_linear") }.is_some(),
        "postprocess program optimized out u_scene_linear"
    );
    let render = |grayscale: i32, scene_linear: i32| {
        render_quad(gl, prog, input, W, H, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_1_f32(u("u_color_temp").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_saturation").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_brightness").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_contrast").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_invert").as_ref(), 0);
            gl.uniform_1_i32(u("u_grayscale").as_ref(), grayscale);
            gl.uniform_1_i32(u("u_magnifier_enabled").as_ref(), 0);
            gl.uniform_1_i32(u("u_colorblind_mode").as_ref(), 0);
            gl.uniform_1_i32(u("u_hdr_enabled").as_ref(), 0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
        })
    };
    let decode = |byte: u8| {
        let c = f32::from(byte) / 255.0;
        let linear = if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        };
        (linear * 255.0).round() as u8
    };
    for grayscale in [0, 1] {
        let encoded = render(grayscale, 0);
        if grayscale == 0 {
            assert_pixel(encoded, input, 2, "postprocess identity, encoded");
        } else {
            assert_pixel(
                encoded,
                [118, 118, 118, 255],
                2,
                "postprocess grayscale, encoded",
            );
        }
        assert_pixel(
            render(grayscale, 1),
            [
                decode(encoded[0]),
                decode(encoded[1]),
                decode(encoded[2]),
                255,
            ],
            1,
            "postprocess, linear target",
        );
    }
    unsafe { gl.delete_program(prog) };
}

/// The shadow shader must produce a gaussian penumbra: full coverage well
/// inside the window rect, half coverage exactly at the rect edge, a smooth
/// decay outward, and an exact zero before the expanded quad edge (where the
/// geometry clips). Probes the falloff along the horizontal midline by
/// sliding the quad so each probe point lands on the readback pixel.
fn assert_shadow_gaussian_falloff(api: GlApi, what: &str, vs: &'static str, fs: &'static str) {
    const W: i32 = 16;
    const H: i32 = 16;
    // Window 64x64, spread 24, sharp corners. In expanded-quad pixel
    // coordinates the quad spans [0, 112], the window [24, 88].
    const SIZE: f32 = 64.0;
    const SPREAD: f32 = 24.0;
    const EXPANDED: f32 = SIZE + 2.0 * SPREAD;

    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;

    let prog = link(gl, vs, fs).unwrap_or_else(|log| panic!("{what}: shadow must link:\n{log}"));

    // Alpha of the shadow field at horizontal quad coordinate qx (midline).
    let sample = |qx: f32| -> [u8; 4] {
        render_quad(gl, prog, [0, 0, 0, 0], W, H, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            // Land quad point (qx, EXPANDED/2) on the center pixel's center.
            let cx = W as f32 / 2.0 + 0.5;
            let cy = H as f32 / 2.0 + 0.5;
            gl.uniform_4_f32(
                u("u_rect").as_ref(),
                cx - qx,
                cy - EXPANDED * 0.5,
                EXPANDED,
                EXPANDED,
            );
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_4_f32(u("u_shadow_color").as_ref(), 0.0, 0.0, 0.0, 0.8);
            gl.uniform_2_f32(u("u_size").as_ref(), SIZE, SIZE);
            gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_spread").as_ref(), SPREAD);
        })
    };

    // Deep inside the window rect: full shadow color (0.8 * 255 = 204).
    assert_pixel(sample(56.0), [0, 0, 0, 204], 3, "shadow deep inside");
    // Exactly at the window edge (dist = 0): half coverage, the signature of
    // a blurred edge rather than a hard outline (0.5 * 0.8 * 255 = 102).
    assert_pixel(sample(88.0), [0, 0, 0, 102], 4, "shadow at window edge");
    // Mid penumbra (dist = spread/2 = 1.5 sigma): logistic decay ~0.072
    // (0.072 * 0.8 * 255 = 15).
    assert_pixel(sample(100.0), [0, 0, 0, 15], 4, "shadow mid penumbra");
    // One pixel before the quad edge: forced to (near) zero so the clipped
    // quad never shows a seam.
    assert_pixel(sample(111.0), [0, 0, 0, 0], 2, "shadow near quad edge");

    unsafe { gl.delete_program(prog) };
}

#[test]
fn wayland_shadow_shader_has_gaussian_penumbra() {
    use super::shaders as s;
    assert_shadow_gaussian_falloff(
        GlApi::Gles3,
        "wayland_shadow_shader_has_gaussian_penumbra",
        s::VERTEX_SHADER,
        s::SHADOW_FRAGMENT_SHADER,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_shadow_shader_has_gaussian_penumbra() {
    use crate::backend::x11::compositor::shaders as s;
    assert_shadow_gaussian_falloff(
        GlApi::GlCore33,
        "x11_shadow_shader_has_gaussian_penumbra",
        s::VERTEX_SHADER,
        s::SHADOW_FRAGMENT_SHADER,
    );
}

/// Compare the real strip with the original full client quad. A fully
/// transparent fragment can be skipped, but every other pixel (including
/// both sides of the AA band) must retain its premultiplied color.
fn check_client_ring(api: GlApi, quad: &str, strip: &str, border: &str, gradient: &str) {
    use crate::backend::compositor_common::client_edges::CLIENT_RING;
    let Some(h) = HeadlessGl::new(api) else {
        return;
    };
    let gl = &h.gl;
    let (w, h) = (321, 196);
    for (fs, width) in [(border, 2.0_f32), (border, -18.0), (gradient, 3.25)] {
        let reference = link(gl, quad, fs).unwrap();
        let candidate = link(gl, strip, fs).unwrap();
        for (x, y, rw, rh, top, bottom) in [
            (0., 0., 321., 196., 0., 0.),
            (3.125, 4.375, 305.25, 173.625, 13., 13.),
            (-12.5, 14., 201.25, 123., 0., 25.),
            (30., 5., 62., 57., 12., 12.),
        ] {
            let draw = |program, (first, count), solid| {
                render_program_frame(
                    gl,
                    program,
                    [0; 4],
                    w,
                    h,
                    [0.; 4],
                    |gl| unsafe {
                        let u = |name| gl.get_uniform_location(program, name);
                        gl.uniform_matrix_4_f32_slice(
                            u("u_projection").as_ref(),
                            false,
                            &ortho(w as f32, h as f32),
                        );
                        gl.uniform_4_f32(u("u_rect").as_ref(), x, y, rw, rh);
                        let expansion = 2.0 * (-width).max(0.);
                        gl.uniform_2_f32(u("u_size").as_ref(), rw - expansion, rh - expansion);
                        gl.uniform_1_f32(u("u_radius").as_ref(), bottom);
                        gl.uniform_1_f32(u("u_radius_top").as_ref(), top);
                        gl.uniform_1_f32(u("u_border_width").as_ref(), width);
                        gl.uniform_4_f32(u("u_border_color").as_ref(), 0.8, 0.4, 0.1, 0.77);
                        gl.uniform_4_f32(u("u_color_a").as_ref(), 0.1, 0.35, 1., 1.);
                        gl.uniform_4_f32(u("u_color_b").as_ref(), 1., 0.45, 0.2, 0.7);
                        gl.uniform_1_f32(u("u_gradient_angle").as_ref(), 0.88);
                        gl.uniform_1_i32(u("u_scene_linear").as_ref(), i32::from(top > 0.));
                        gl.uniform_1_i32(u("u_solid_fill").as_ref(), i32::from(solid));
                    },
                    |gl| unsafe { gl.draw_arrays(glow::TRIANGLE_STRIP, first, count) },
                )
            };
            let full = draw(reference, (0, 4), false);
            let ring = draw(candidate, CLIENT_RING, false);
            assert!(full.chunks_exact(4).any(|p| p[3] > 0));
            for (i, (a, b)) in full.iter().zip(&ring).enumerate() {
                assert!(
                    a.abs_diff(*b) <= 1,
                    "{api:?} width={width} rect={rw}x{rh} at ({}, {}) channel {} reference={a} strip={b}",
                    i / 4 % w as usize,
                    i / 4 / w as usize,
                    i % 4
                );
            }
            if width == 2.0 && x == 0.0 {
                // A solid fragment makes the geometry itself visible. The
                // normal scrim must stay filled and the strip must avoid work
                // over at least 85% of this 321x196 surface.
                let count = |frame: Vec<u8>| frame.chunks_exact(4).filter(|p| p[3] > 0).count();
                assert_eq!(count(draw(candidate, (0, 4), true)), (w * h) as usize);
                let covered = count(draw(candidate, CLIENT_RING, true));
                assert!(
                    covered > 0 && covered * 100 < (w * h) as usize * 15,
                    "covered={covered}"
                );
            }
            assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
        }
        unsafe {
            gl.delete_program(reference);
            gl.delete_program(candidate);
        }
    }
}

#[test]
fn wayland_client_ring_matches_full_quad() {
    use super::shaders as s;
    check_client_ring(
        GlApi::Gles3,
        s::VERTEX_SHADER,
        s::BORDER_VERTEX_SHADER,
        s::BORDER_FRAGMENT_SHADER,
        s::GRADIENT_BORDER_FRAGMENT_SHADER,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_client_ring_matches_full_quad() {
    use crate::backend::x11::compositor::{ShaderCache, shaders as s};
    for (api, es) in [(GlApi::GlCore33, false), (GlApi::Gles3, true)] {
        check_client_ring(
            api,
            &ShaderCache::prepare_source(s::VERTEX_SHADER, es),
            &ShaderCache::prepare_source(s::BORDER_VERTEX_SHADER, es),
            &ShaderCache::prepare_source(s::BORDER_FRAGMENT_SHADER, es),
            &ShaderCache::prepare_source(s::GRADIENT_BORDER_FRAGMENT_SHADER, es),
        );
    }
}

/// Unlike an outline, a shadow has nonzero coverage under the window.
/// Compare final composited frames with the real opaque client on top.
fn check_shadow_ring(api: GlApi, quad: &str, strip: &str, shadow: &str, client: &str) {
    use crate::backend::compositor_common::client_edges::{CLIENT_RING, QUAD, ShadowCaster};
    use crate::backend::compositor_common::window_animation::WindowAnimationFrame;

    let Some(h) = HeadlessGl::new(api) else {
        return;
    };
    let gl = &h.gl;
    let reference = link(gl, quad, shadow).unwrap();
    let candidate = link(gl, strip, shadow).unwrap();
    let body = link(gl, quad, client).unwrap();
    let (w, h) = (400, 270);
    let projection = ortho(w as f32, h as f32);
    let (x, y, cw, ch) = (51., 46., 286., 164.);
    for (offset, extra) in [([-22., 2.], 10.), ([22., -22.], 0.), ([4.25, 3.75], 4.)] {
        let caster = ShadowCaster {
            opaque_buffer: true,
            opacity: 1.0,
            animation: WindowAnimationFrame::REST,
            transformed: false,
            backdrop_sampled: false,
            corner_radius: 14.0,
            shadow_radius: 14.0,
            spread: 22.0,
            offset,
            bottom_extra: extra,
        };
        let draw = |program, (first, count), show_client| {
            render_program_frame(
                gl,
                program,
                [77, 151, 204, 255],
                w,
                h,
                [0.; 4],
                |gl| unsafe {
                    let u = |name| gl.get_uniform_location(program, name);
                    let spread = caster.spread;
                    gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &projection);
                    gl.uniform_4_f32(
                        u("u_rect").as_ref(),
                        x + offset[0] - spread,
                        y + offset[1] + extra - spread,
                        cw + 2. * spread,
                        ch + 2. * spread + extra,
                    );
                    gl.uniform_2_f32(u("u_size").as_ref(), cw, ch);
                    gl.uniform_1_f32(u("u_spread").as_ref(), spread);
                    gl.uniform_1_f32(u("u_radius").as_ref(), caster.shadow_radius);
                    gl.uniform_4_f32(u("u_shadow_color").as_ref(), 0.1, 0.2, 0.3, 0.75);
                },
                |gl| unsafe {
                    gl.enable(glow::BLEND);
                    gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                    gl.draw_arrays(glow::TRIANGLE_STRIP, first, count);
                    if show_client {
                        gl.use_program(Some(body));
                        let u = |name| gl.get_uniform_location(body, name);
                        gl.uniform_matrix_4_f32_slice(
                            u("u_projection").as_ref(),
                            false,
                            &projection,
                        );
                        gl.uniform_4_f32(u("u_rect").as_ref(), x, y, cw, ch);
                        gl.uniform_2_f32(u("u_size").as_ref(), cw, ch);
                        gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0., 0., 1., 1.);
                        gl.uniform_1_f32(u("u_opacity").as_ref(), 1.);
                        gl.uniform_1_f32(u("u_dim").as_ref(), 1.);
                        gl.uniform_1_f32(u("u_radius").as_ref(), caster.corner_radius);
                        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                    }
                },
            )
        };
        assert_eq!(caster.vertices(), CLIENT_RING);
        let full = draw(reference, QUAD, true);
        let trimmed = draw(candidate, caster.vertices(), true);
        let center = ((h / 2 * w + w / 2) * 4) as usize;
        assert_eq!(&trimmed[center..center + 4], &[77, 151, 204, 255]);
        assert!(full.chunks_exact(4).any(|p| p[3] > 4 && p[3] < 190));
        assert!(
            full.iter().zip(&trimmed).all(|(a, b)| a.abs_diff(*b) <= 1),
            "visible shadow changed for {api:?} offset={offset:?}"
        );
        // No optimization can pass just by drawing the old full quad in
        // both branches. The hole is observable until the client is drawn.
        assert_eq!(draw(candidate, CLIENT_RING, false)[center + 3], 0);
        assert!(draw(candidate, QUAD, false)[center + 3] > 150);
        assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
    }
    unsafe {
        gl.delete_program(reference);
        gl.delete_program(candidate);
        gl.delete_program(body);
    }
}

#[test]
fn wayland_shadow_ring_keeps_all_visible_penumbra() {
    use super::shaders as s;
    check_shadow_ring(
        GlApi::Gles3,
        s::VERTEX_SHADER,
        s::SHADOW_VERTEX_SHADER,
        s::SHADOW_FRAGMENT_SHADER,
        s::FRAGMENT_SHADER,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_shadow_ring_keeps_all_visible_penumbra() {
    use crate::backend::x11::compositor::{ShaderCache, shaders as s};
    for (api, es) in [(GlApi::GlCore33, false), (GlApi::Gles3, true)] {
        check_shadow_ring(
            api,
            &ShaderCache::prepare_source(s::VERTEX_SHADER, es),
            &ShaderCache::prepare_source(s::SHADOW_VERTEX_SHADER, es),
            &ShaderCache::prepare_source(s::SHADOW_FRAGMENT_SHADER, es),
            &ShaderCache::prepare_source(s::FRAGMENT_SHADER, es),
        );
    }
}

/// The gradient border shader must interpolate color A → color B along the
/// gradient direction, and must mask out the ring's interior. Uses a filled
/// quad (border width == quad size) to probe interior gradient values, and a
/// thin ring to check the center stays transparent.
fn assert_gradient_border_interpolates(api: GlApi, what: &str, vs: &'static str, fs: &'static str) {
    const W: i32 = 16;
    const H: i32 = 16;
    const SIZE: f32 = 100.0; // quad is SIZE x SIZE

    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;

    let prog = link(gl, vs, fs).unwrap_or_else(|log| panic!("{what}: gradient must link:\n{log}"));

    // Renders the quad so its local point (qx, qy) lands on the readback
    // pixel; angle in degrees, bw = ring thickness (SIZE = filled quad).
    let sample = |qx: f32, qy: f32, angle_deg: f32, bw: f32| -> [u8; 4] {
        render_quad(gl, prog, [0, 0, 0, 0], W, H, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            let cx = W as f32 / 2.0 + 0.5;
            let cy = H as f32 / 2.0 + 0.5;
            gl.uniform_4_f32(u("u_rect").as_ref(), cx - qx, cy - qy, SIZE, SIZE);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_4_f32(u("u_color_a").as_ref(), 1.0, 0.0, 0.0, 1.0);
            gl.uniform_4_f32(u("u_color_b").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_gradient_angle").as_ref(), angle_deg.to_radians());
            gl.uniform_2_f32(u("u_size").as_ref(), SIZE, SIZE);
            gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_border_width").as_ref(), bw);
            // Wayland variant only; ignored (None location) on the X11 one.
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), 0);
        })
    };

    // Horizontal gradient (angle 0): t == v_uv.x, red → blue.
    assert_pixel(
        sample(10.0, 50.0, 0.0, SIZE),
        [230, 0, 26, 255],
        3,
        "gradient left",
    );
    assert_pixel(
        sample(50.0, 50.0, 0.0, SIZE),
        [128, 0, 128, 255],
        3,
        "gradient middle",
    );
    assert_pixel(
        sample(90.0, 50.0, 0.0, SIZE),
        [26, 0, 230, 255],
        3,
        "gradient right",
    );
    // Vertical gradient (angle 90): t == v_uv.y.
    assert_pixel(
        sample(50.0, 10.0, 90.0, SIZE),
        [230, 0, 26, 255],
        3,
        "gradient top",
    );
    assert_pixel(
        sample(50.0, 90.0, 90.0, SIZE),
        [26, 0, 230, 255],
        3,
        "gradient bottom",
    );
    // Thin ring: the interior is masked out. Blending is disabled in
    // render_quad, so the fully transparent fragment lands as-is.
    assert_pixel(
        sample(50.0, 50.0, 0.0, 4.0),
        [0, 0, 0, 0],
        2,
        "ring interior",
    );

    unsafe { gl.delete_program(prog) };
}

/// The frosted-glass surface must behave like glass, not like a colored rect:
/// with no tint it hands the backdrop through untouched, the tint covers it in
/// proportion to its alpha, the rim lights the whole perimeter, and the mask is
/// a squircle rather than a circular rounded rect.
fn assert_glass_surface_frosts_its_backdrop(
    api: GlApi,
    what: &str,
    vs: &'static str,
    fs: &'static str,
) {
    const W: i32 = 16;
    const H: i32 = 16;
    const SIZE: f32 = 100.0; // sheet is SIZE x SIZE

    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;

    let prog = link(gl, vs, fs).unwrap_or_else(|log| panic!("{what}: glass must link:\n{log}"));

    // A flat backdrop, so any sampling position gives the same reading and the
    // assertions describe the shader's own arithmetic rather than the blur's.
    // It also makes the refraction a no-op, which is what lets the tint and
    // rim be measured in isolation.
    let backdrop = [40u8, 120, 200, 255];

    struct Glass {
        tint: [f32; 4],
        radius: f32,
        corner_exp: f32,
        rim: f32,
        bevel: f32,
    }
    const PLAIN: Glass = Glass {
        tint: [0.0, 0.0, 0.0, 0.0],
        radius: 0.0,
        corner_exp: 2.0,
        rim: 0.0,
        bevel: 0.0,
    };

    // Renders the sheet so its local point (qx, qy) lands on the readback pixel.
    let sample = |qx: f32, qy: f32, g: &Glass| -> [u8; 4] {
        render_quad(gl, prog, backdrop, W, H, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            let cx = W as f32 / 2.0 + 0.5;
            let cy = H as f32 / 2.0 + 0.5;
            gl.uniform_4_f32(u("u_rect").as_ref(), cx - qx, cy - qy, SIZE, SIZE);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_1_i32(u("u_backdrop").as_ref(), 0);
            gl.uniform_2_f32(u("u_screen_size").as_ref(), W as f32, H as f32);
            gl.uniform_4_f32(
                u("u_tint").as_ref(),
                g.tint[0],
                g.tint[1],
                g.tint[2],
                g.tint[3],
            );
            gl.uniform_2_f32(u("u_size").as_ref(), SIZE, SIZE);
            gl.uniform_1_f32(u("u_radius").as_ref(), g.radius);
            gl.uniform_1_f32(u("u_radius_top").as_ref(), g.radius);
            gl.uniform_1_f32(u("u_corner_exp").as_ref(), g.corner_exp);
            gl.uniform_1_f32(u("u_saturation").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_luminance").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_bevel_width").as_ref(), g.bevel);
            gl.uniform_1_f32(u("u_refraction").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_rim_width").as_ref(), 6.0);
            gl.uniform_1_f32(u("u_rim_intensity").as_ref(), g.rim);
            gl.uniform_3_f32(u("u_rim_tint").as_ref(), 1.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_sheen").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_edge_shade").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_grain").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_alpha").as_ref(), 1.0);
            // Wayland variant only; ignored (None location) on the X11 one.
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), 0);
        })
    };

    // No tint, no edge lighting: the sheet is a window onto its backdrop.
    assert_pixel(
        sample(50.0, 50.0, &PLAIN),
        backdrop,
        2,
        "untinted glass passes the backdrop through",
    );
    // Full coverage: the tint wins outright.
    assert_pixel(
        sample(
            50.0,
            50.0,
            &Glass {
                tint: [1.0, 0.0, 0.0, 1.0],
                ..PLAIN
            },
        ),
        [255, 0, 0, 255],
        2,
        "opaque tint hides the backdrop",
    );
    // Half coverage: the midpoint between backdrop and tint.
    assert_pixel(
        sample(
            50.0,
            50.0,
            &Glass {
                tint: [1.0, 0.0, 0.0, 0.5],
                ..PLAIN
            },
        ),
        [148, 60, 100, 255],
        3,
        "half-covered glass blends toward the tint",
    );

    // The rim lights the *whole* perimeter, not just one edge — that is what
    // separates a pane of glass from a card with a top highlight.
    let lit = Glass {
        rim: 0.5,
        bevel: 8.0,
        ..PLAIN
    };
    let middle = sample(50.0, 50.0, &lit);
    for (name, (qx, qy)) in [
        ("top", (50.0, 1.0)),
        ("bottom", (50.0, SIZE - 1.0)),
        ("left", (1.0, 50.0)),
        ("right", (SIZE - 1.0, 50.0)),
    ] {
        let edge = sample(qx, qy, &lit);
        assert!(
            edge[0] > middle[0] + 15,
            "{what}: the {name} edge must catch the rim light, got {edge:?} vs {middle:?}"
        );
    }
    assert_pixel(
        middle,
        backdrop,
        2,
        "rim lighting does not reach the middle",
    );

    // Continuous corners: a point that a circular radius clips away is still
    // inside the squircle, because the superellipse bulges toward the corner.
    // On the 45° diagonal of a 32px corner the circle turns back at 9.4px from
    // the corner and the n=4.2 squircle at 4.9px, so 7px falls between them.
    let probe = 7.0;
    let circular = sample(
        probe,
        probe,
        &Glass {
            tint: [1.0, 0.0, 0.0, 1.0],
            radius: 32.0,
            corner_exp: 2.0,
            ..PLAIN
        },
    );
    let squircle = sample(
        probe,
        probe,
        &Glass {
            tint: [1.0, 0.0, 0.0, 1.0],
            radius: 32.0,
            corner_exp: 4.2,
            ..PLAIN
        },
    );
    assert_pixel(
        circular,
        [0, 0, 0, 255],
        2,
        "circular corner clips the probe",
    );
    assert_pixel(
        squircle,
        [255, 0, 0, 255],
        2,
        "the squircle corner still covers the probe",
    );

    unsafe { gl.delete_program(prog) };
}

#[test]
fn wayland_glass_surface_frosts_its_backdrop() {
    use super::shaders as s;
    assert_glass_surface_frosts_its_backdrop(
        GlApi::Gles3,
        "wayland_glass_surface_frosts_its_backdrop",
        s::VERTEX_SHADER,
        s::GLASS_FRAGMENT_SHADER,
    );
}

/// The status bar's glass sheet samples the encoded client-blur seed even on
/// a scene-linear frame. The program must decode that backdrop itself when it
/// writes into the linear target: stored as it is, the encoded codes would be
/// read as linear light and the output OETF would wash the bar out. A linear
/// capture, or any backdrop drawn into an encoded target, passes through.
#[test]
fn wayland_glass_decodes_an_encoded_backdrop_for_a_linear_target() {
    use super::shaders as s;
    use crate::backend::wayland_udev::color_pipeline::TransferKind;
    const W: i32 = 16;
    const H: i32 = 16;
    const SIZE: f32 = 100.0;

    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping glass backdrop decode test");
        return;
    };
    let gl = &h.gl;
    let prog = link(gl, s::VERTEX_SHADER, s::GLASS_FRAGMENT_SHADER)
        .unwrap_or_else(|log| panic!("glass must link:\n{log}"));
    assert!(
        unsafe { gl.get_uniform_location(prog, "u_backdrop_encoded") }.is_some(),
        "glass program optimized out u_backdrop_encoded"
    );
    let backdrop = [40u8, 120, 200, 255];

    // An untinted, unlit sheet over a flat backdrop, so the center pixel is
    // the backdrop after the program's domain handling and nothing else.
    let sample = |scene_linear: i32, backdrop_encoded: i32| -> [u8; 4] {
        render_quad(gl, prog, backdrop, W, H, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            let c = W as f32 / 2.0 + 0.5;
            gl.uniform_4_f32(u("u_rect").as_ref(), c - 50.0, c - 50.0, SIZE, SIZE);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_1_i32(u("u_backdrop").as_ref(), 0);
            gl.uniform_2_f32(u("u_screen_size").as_ref(), W as f32, H as f32);
            gl.uniform_4_f32(u("u_tint").as_ref(), 0.0, 0.0, 0.0, 0.0);
            gl.uniform_2_f32(u("u_size").as_ref(), SIZE, SIZE);
            gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_corner_exp").as_ref(), 2.0);
            gl.uniform_1_f32(u("u_saturation").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_luminance").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_bevel_width").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_refraction").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_rim_width").as_ref(), 6.0);
            gl.uniform_1_f32(u("u_rim_intensity").as_ref(), 0.0);
            gl.uniform_3_f32(u("u_rim_tint").as_ref(), 1.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_sheen").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_edge_shade").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_grain").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_alpha").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
            gl.uniform_1_i32(u("u_backdrop_encoded").as_ref(), backdrop_encoded);
        })
    };

    let decode =
        |code: u8| (TransferKind::Srgb.inverse(f32::from(code) / 255.0) * 255.0).round() as u8;
    assert_pixel(
        sample(1, 1),
        [decode(40), decode(120), decode(200), 255],
        2,
        "an encoded backdrop under a linear sheet is decoded to linear light",
    );
    assert_pixel(
        sample(1, 0),
        backdrop,
        2,
        "a linear capture under a linear sheet is already in the target domain",
    );
    assert_pixel(
        sample(0, 1),
        backdrop,
        2,
        "an encoded backdrop under an encoded sheet passes through",
    );

    unsafe { gl.delete_program(prog) };
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_glass_surface_frosts_its_backdrop() {
    use crate::backend::x11::compositor::shaders as s;
    assert_glass_surface_frosts_its_backdrop(
        GlApi::GlCore33,
        "x11_glass_surface_frosts_its_backdrop",
        s::VERTEX_SHADER,
        s::GLASS_FRAGMENT_SHADER,
    );
}

/// Read the actual glass programs, not just palette constants: tint ingress,
/// face sheen and grain all affect the background a small glyph is drawn on.
/// The probes are inside the settled sheet, outside its decorative bevel. HDR
/// tone mapping, faded surfaces and antialiased glyph edges are not measured.
fn assert_glass_text_contrast(
    api: GlApi,
    vs: &'static str,
    fs: &'static str,
    linear_supported: bool,
) {
    use crate::backend::compositor_common::ui_theme::UiTheme;

    let Some(context) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping glass text contrast");
        return;
    };
    let gl = &context.gl;
    let program = link(gl, vs, fs).expect("glass contrast program must link");
    let decode = |value: f32| {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = |rgb: [f32; 3]| 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];

    for theme in [UiTheme::Glass, UiTheme::GlassDark, UiTheme::Aurora] {
        let palette = theme.palette();
        let params = palette.glass.expect("glass theme has optics");
        let surfaces = [
            (
                "panel",
                palette.panel,
                vec![palette.panel_title_ink, palette.item_ink, palette.hint_ink],
            ),
            (
                "card",
                palette.card,
                vec![palette.title_ink, palette.label_ink, palette.value_ink],
            ),
            (
                "toast",
                palette.toast,
                vec![palette.title_ink, palette.label_ink],
            ),
            ("osd", palette.osd, vec![palette.osd_ink]),
        ];
        for scene_linear in [false, true] {
            if scene_linear && !linear_supported {
                continue;
            }
            for (name, surface, inks) in &surfaces {
                let fill = palette.readable_surface_fill(*surface, scene_linear, true);
                for backdrop in [[0, 0, 0, 255], [255, 255, 255, 255]] {
                    for point in [24.0, 80.0, 136.0] {
                        let pixel = render_quad(gl, program, backdrop, 16, 16, |gl| unsafe {
                            let u = |name: &str| gl.get_uniform_location(program, name);
                            gl.uniform_4_f32(
                                u("u_rect").as_ref(),
                                8.5 - point,
                                8.5 - point,
                                160.0,
                                160.0,
                            );
                            gl.uniform_matrix_4_f32_slice(
                                u("u_projection").as_ref(),
                                false,
                                &ortho(16.0, 16.0),
                            );
                            gl.uniform_1_i32(u("u_backdrop").as_ref(), 0);
                            gl.uniform_2_f32(u("u_screen_size").as_ref(), 16.0, 16.0);
                            gl.uniform_4_f32(
                                u("u_tint").as_ref(),
                                fill[0],
                                fill[1],
                                fill[2],
                                fill[3],
                            );
                            gl.uniform_2_f32(u("u_size").as_ref(), 160.0, 160.0);
                            gl.uniform_1_f32(u("u_radius").as_ref(), 18.0);
                            gl.uniform_1_f32(u("u_radius_top").as_ref(), 18.0);
                            gl.uniform_1_f32(u("u_corner_exp").as_ref(), params.corner_exponent);
                            gl.uniform_1_f32(u("u_saturation").as_ref(), params.saturation);
                            gl.uniform_1_f32(u("u_luminance").as_ref(), params.luminance);
                            gl.uniform_1_f32(u("u_bevel_width").as_ref(), params.bevel_width);
                            gl.uniform_1_f32(u("u_refraction").as_ref(), params.refraction);
                            gl.uniform_1_f32(u("u_rim_width").as_ref(), params.rim_width);
                            gl.uniform_1_f32(u("u_rim_intensity").as_ref(), params.rim_intensity);
                            gl.uniform_3_f32(
                                u("u_rim_tint").as_ref(),
                                params.rim_tint[0],
                                params.rim_tint[1],
                                params.rim_tint[2],
                            );
                            gl.uniform_1_f32(u("u_sheen").as_ref(), params.sheen);
                            gl.uniform_1_f32(u("u_edge_shade").as_ref(), params.edge_shade);
                            gl.uniform_1_f32(u("u_grain").as_ref(), params.grain);
                            gl.uniform_1_f32(u("u_alpha").as_ref(), 1.0);
                            gl.uniform_1_i32(u("u_scene_linear").as_ref(), i32::from(scene_linear));
                            gl.uniform_1_i32(u("u_backdrop_encoded").as_ref(), 1);
                        });
                        assert_eq!(pixel[3], 255, "probe must be inside the settled sheet");
                        let background =
                            [pixel[0], pixel[1], pixel[2]].map(|v| f32::from(v) / 255.0);
                        let bg_luma = luminance(if scene_linear {
                            background
                        } else {
                            background.map(decode)
                        });
                        for ink in inks {
                            let alpha = f32::from(ink[3]) / 255.0;
                            let foreground = [ink[0], ink[1], ink[2]].map(|v| {
                                let code = f32::from(v) / 255.0;
                                if scene_linear { decode(code) } else { code }
                            });
                            let blended = std::array::from_fn(|i| {
                                foreground[i] * alpha + background[i] * (1.0 - alpha)
                            });
                            let fg_luma = luminance(if scene_linear {
                                blended
                            } else {
                                blended.map(decode)
                            });
                            let contrast =
                                (fg_luma.max(bg_luma) + 0.05) / (fg_luma.min(bg_luma) + 0.05);
                            assert!(
                                contrast >= 4.5,
                                "{api:?} {theme:?} {name} linear={scene_linear} backdrop={backdrop:?} point={point} ink={ink:?}: {contrast:.3}:1 on {pixel:?}"
                            );
                        }
                    }
                }
            }
        }
    }
    unsafe { gl.delete_program(program) };
}

#[test]
fn wayland_glass_small_text_is_readable_in_encoded_and_linear_frames() {
    use super::shaders as s;
    assert_glass_text_contrast(
        GlApi::Gles3,
        s::VERTEX_SHADER,
        s::GLASS_FRAGMENT_SHADER,
        true,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_glass_small_text_is_readable_over_bright_and_dark_backdrops() {
    use crate::backend::x11::compositor::shaders as s;
    assert_glass_text_contrast(
        GlApi::GlCore33,
        s::VERTEX_SHADER,
        s::GLASS_FRAGMENT_SHADER,
        false,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_status_bar_frost_covers_interior_edge_pixels() {
    use crate::backend::x11::compositor::shaders as s;
    assert_status_bar_frost(GlApi::GlCore33, s::VERTEX_SHADER, s::GLASS_FRAGMENT_SHADER);
}

#[test]
fn wayland_status_bar_frost_covers_interior_edge_pixels() {
    use super::shaders as s;
    assert_status_bar_frost(GlApi::Gles3, s::VERTEX_SHADER, s::GLASS_FRAGMENT_SHADER);
}

/// Read back both glass programs at the flat interior edges. Reduced alpha
/// would leak unblurred scene pixels through the already frosted backdrop.
fn assert_status_bar_frost(api: GlApi, vs: &'static str, fs: &'static str) {
    const W: i32 = 64;
    const H: i32 = 64;
    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping status bar edge coverage");
        return;
    };
    let gl = &h.gl;
    let prog = link(gl, vs, fs).unwrap_or_else(|log| panic!("glass must link: {log}"));
    assert!(unsafe { gl.get_uniform_location(prog, "u_bar_frost") }.is_some());
    let backdrop = [40u8, 120, 200, 255];
    for bar_height in [16, 32] {
        let draw = |bar: bool| {
            render_quad_frame(gl, prog, backdrop, W, H, |gl| unsafe {
                let u = |name: &str| gl.get_uniform_location(prog, name);
                gl.uniform_matrix_4_f32_slice(
                    u("u_projection").as_ref(),
                    false,
                    &ortho(W as f32, H as f32),
                );
                gl.uniform_4_f32(u("u_rect").as_ref(), 4.0, 12.0, 56.0, bar_height as f32);
                gl.uniform_2_f32(u("u_size").as_ref(), 56.0, bar_height as f32);
                gl.uniform_2_f32(u("u_screen_size").as_ref(), W as f32, H as f32);
                gl.uniform_1_i32(u("u_backdrop").as_ref(), 0);
                gl.uniform_4_f32(u("u_tint").as_ref(), 0.0, 0.0, 0.0, 0.0);
                gl.uniform_1_f32(u("u_radius").as_ref(), 4.0);
                gl.uniform_1_f32(u("u_radius_top").as_ref(), 4.0);
                gl.uniform_1_f32(u("u_corner_exp").as_ref(), 4.2);
                gl.uniform_1_f32(u("u_saturation").as_ref(), 1.0);
                gl.uniform_1_f32(u("u_luminance").as_ref(), 1.0);
                gl.uniform_1_f32(u("u_bevel_width").as_ref(), 0.0);
                gl.uniform_1_f32(u("u_refraction").as_ref(), 0.0);
                gl.uniform_1_f32(u("u_rim_width").as_ref(), 1.0);
                gl.uniform_1_f32(u("u_rim_intensity").as_ref(), 0.0);
                gl.uniform_3_f32(u("u_rim_tint").as_ref(), 0.0, 0.0, 0.0);
                gl.uniform_1_f32(u("u_sheen").as_ref(), 0.0);
                gl.uniform_1_f32(u("u_edge_shade").as_ref(), 0.0);
                gl.uniform_1_f32(u("u_grain").as_ref(), 0.0);
                gl.uniform_1_f32(u("u_alpha").as_ref(), 1.0);
                gl.uniform_1_f32(u("u_bar_frost").as_ref(), if bar { 1.0 } else { 0.0 });
            })
        };
        let broad = draw(false);
        let bar = draw(true);
        let pixel = |frame: &[u8], x: i32, y: i32| -> [u8; 4] {
            let at = (y * W + x) as usize * 4;
            frame[at..at + 4].try_into().unwrap()
        };
        for y in [12, 12 + bar_height - 1] {
            assert!(
                pixel(&broad, W / 2, y)[3] < 245,
                "old soft edge must reproduce the leak"
            );
            assert_pixel(
                pixel(&bar, W / 2, y),
                backdrop,
                2,
                "bar interior edge is fully frosted",
            );
        }
        for y in [11, 12 + bar_height] {
            assert_pixel(
                pixel(&bar, W / 2, y),
                [0, 0, 0, 255],
                0,
                "outside bar gap remains untouched",
            );
        }
        assert!(
            pixel(&bar, 4, 12)[3] < 255,
            "rounded corner retains its antialias coverage"
        );
    }
    unsafe { gl.delete_program(prog) };
}

#[test]
fn wayland_gradient_border_shader_interpolates() {
    use super::shaders as s;
    assert_gradient_border_interpolates(
        GlApi::Gles3,
        "wayland_gradient_border_shader_interpolates",
        s::VERTEX_SHADER,
        s::GRADIENT_BORDER_FRAGMENT_SHADER,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_gradient_border_shader_interpolates() {
    use crate::backend::x11::compositor::shaders as s;
    assert_gradient_border_interpolates(
        GlApi::GlCore33,
        "x11_gradient_border_shader_interpolates",
        s::VERTEX_SHADER,
        s::GRADIENT_BORDER_FRAGMENT_SHADER,
    );
}

/// The main window shader's inactive desaturation must be a pure luminance
/// mix: off at 0, full grayscale at 1, and a linear blend in between.
fn assert_window_shader_desaturates(api: GlApi, what: &str, vs: &'static str, fs: &'static str) {
    const W: i32 = 16;
    const H: i32 = 16;

    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;

    let prog = link(gl, vs, fs).unwrap_or_else(|log| panic!("{what}: window must link:\n{log}"));

    let input = [200u8, 100, 50, 255];
    let sample = |desat: f32| -> [u8; 4] {
        render_quad(gl, prog, input, W, H, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
            gl.uniform_2_f32(u("u_size").as_ref(), W as f32, H as f32);
            gl.uniform_1_f32(u("u_dim").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_desat").as_ref(), desat);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_ripple_amplitude").as_ref(), 0.0);
            // Wayland-only color-management uniforms; None (no-op) on X11.
            gl.uniform_1_i32(u("u_color_managed").as_ref(), 0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), 0);
        })
    };

    // Off: exact passthrough.
    assert_pixel(sample(0.0), input, 2, "desat off");
    // Full: rgb collapse to luminance dot(rgb, 0.2126/0.7152/0.0722) ≈ 118.
    assert_pixel(sample(1.0), [118, 118, 118, 255], 2, "desat full");
    // Half: linear midpoint between passthrough and grayscale.
    assert_pixel(sample(0.5), [159, 109, 84, 255], 2, "desat half");

    unsafe { gl.delete_program(prog) };
}

#[test]
fn wayland_window_shader_desaturates_inactive() {
    use super::shaders as s;
    assert_window_shader_desaturates(
        GlApi::Gles3,
        "wayland_window_shader_desaturates_inactive",
        s::VERTEX_SHADER,
        s::FRAGMENT_SHADER,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_window_shader_desaturates_inactive() {
    use crate::backend::x11::compositor::shaders as s;
    assert_window_shader_desaturates(
        GlApi::GlCore33,
        "x11_window_shader_desaturates_inactive",
        s::VERTEX_SHADER,
        s::FRAGMENT_SHADER,
    );
}

/// Routing an SDR desktop through the HDR pass must not change its brightness.
///
/// The pass scales SDR content to absolute nits, tone maps, then encodes back.
/// Every step of that round trip has to cancel: with no tone curve and an SDR
/// output EOTF it is by definition an identity. It was not — the encode divided
/// by the display peak instead of the SDR reference white it had multiplied by,
/// so turning HDR on dimmed the entire screen, wallpaper included, to
/// `(80/peak) ^ (1/2.2)` — about 47% at the default 400-nit peak — and no
/// brightness control could bring it back.
#[cfg(feature = "x11-backends")]
#[test]
fn x11_hdr_pass_does_not_dim_an_sdr_desktop() {
    use crate::backend::x11::compositor::shaders as s;

    const W: i32 = 8;
    const H: i32 = 8;
    let what = "x11_hdr_pass_does_not_dim_an_sdr_desktop";

    let Some(h) = HeadlessGl::new(GlApi::GlCore33) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;
    let prog = link(
        gl,
        s::BLUR_DOWN_VERTEX,
        s::ADVANCED_POSTPROCESS_FRAGMENT_SHADER,
    )
    .unwrap_or_else(|log| panic!("{what}: postprocess must link:\n{log}"));

    let sample = |input: [u8; 4], hdr: bool, tone_mapping: i32, mode: i32| -> [u8; 4] {
        render_quad(gl, prog, input, W, H, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_1_f32(u("u_color_temp").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_saturation").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_brightness").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_contrast").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_invert").as_ref(), 0);
            gl.uniform_1_i32(u("u_grayscale").as_ref(), 0);
            gl.uniform_1_i32(u("u_magnifier_enabled").as_ref(), 0);
            gl.uniform_2_f32(u("u_magnifier_center").as_ref(), 0.5, 0.5);
            gl.uniform_1_f32(u("u_magnifier_radius").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_magnifier_zoom").as_ref(), 1.0);
            gl.uniform_1_i32(u("u_colorblind_mode").as_ref(), mode);
            gl.uniform_1_i32(u("u_hdr_enabled").as_ref(), i32::from(hdr));
            gl.uniform_1_f32(u("u_hdr_peak_nits").as_ref(), 400.0);
            gl.uniform_1_i32(u("u_tone_mapping_method").as_ref(), tone_mapping);
            // SDR display: sRGB gamma out, BT.709 primaries — what the EDID
            // check falls back to when the panel advertises no HDR metadata.
            gl.uniform_1_i32(u("u_eotf_mode").as_ref(), 0);
            gl.uniform_1_i32(u("u_output_colorspace").as_ref(), 0);
        })
    };

    for input in [
        [64u8, 64, 64, 255],
        [128, 128, 128, 255],
        [255, 255, 255, 255],
    ] {
        let off = sample(input, false, 0, 0);
        assert_pixel(off, input, 2, "hdr off is a passthrough");
        // Tolerance covers the pow(2.2)/pow(1/2.2) round trip at 8 bits.
        assert_pixel(sample(input, true, 0, 0), off, 3, "hdr on, no tone curve");
        for mode in 1..=3 {
            assert_pixel(
                sample(input, false, 0, mode),
                off,
                1,
                "neutral color correction",
            );
        }
    }

    // Pin the desktop's full LMS projection against the same swatch
    // as the modal foreground's reduced transform.
    for (mode, expected) in [
        (1, [212, 65, 102, 255]),
        (2, [212, 112, 117, 255]),
        (3, [212, 43, 0, 255]),
    ] {
        assert_pixel(
            sample([212, 42, 18, 255], false, 0, mode),
            expected,
            1,
            "desktop color correction",
        );
    }

    // With a tone curve the midtones may move, but white must stay white:
    // an SDR desktop's peak is the display's peak.
    let white = sample([255, 255, 255, 255], true, 2, 0);
    assert!(
        white[0] >= 250,
        "{what}: ACES crushed white to {white:?}, the screen would read as grey"
    );
}

/// The wobbly mesh must sit exactly on the window rect at rest and follow the
/// spring grid's per-node offsets once a drag deforms it.
///
/// This is the only test that runs the vertex shader against offsets produced
/// by the real physics, so it pins the contract between `WobblyState`'s node
/// layout (`row * grid_n + col`, drag lag weighted by distance from the grabbed
/// node) and the `u_grid_offsets` lookup the shader performs.
fn assert_wobbly_mesh_follows_grid_offsets(
    api: GlApi,
    what: &str,
    vs: &'static str,
    fs: &'static str,
) {
    use crate::backend::compositor_common::effects::wobbly_node_count;
    use crate::backend::compositor_common::wobbly::WobblyState;

    const W: i32 = 64;
    const H: i32 = 64;
    // Centred rect, so lag has room to move the mesh without leaving the FBO.
    const RECT: [f32; 4] = [16.0, 16.0, 32.0, 32.0];
    const DRAG: f32 = 16.0;

    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;
    let prog = link(gl, vs, fs).unwrap_or_else(|log| panic!("{what}: wobbly must link:\n{log}"));

    let grid_n = wobbly_node_count(8);
    let mut wobbly = WobblyState::new(grid_n, grid_n / 2, grid_n / 2, RECT[2], RECT[3]);

    let render = |wobbly: &WobblyState| -> Vec<u8> {
        let mut flat = Vec::with_capacity(wobbly.offsets.len() * 2);
        for offset in &wobbly.offsets {
            flat.push(offset[0]);
            flat.push(offset[1]);
        }
        render_mesh(gl, prog, W, H, wobbly.grid_n as i32, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_4_f32(u("u_rect").as_ref(), RECT[0], RECT[1], RECT[2], RECT[3]);
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_1_f32(u("u_opacity").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
            gl.uniform_2_f32(u("u_size").as_ref(), RECT[2], RECT[3]);
            gl.uniform_1_f32(u("u_dim").as_ref(), 1.0);
            gl.uniform_1_f32(u("u_desat").as_ref(), 0.0);
            gl.uniform_4_f32(u("u_uv_rect").as_ref(), 0.0, 0.0, 1.0, 1.0);
            gl.uniform_1_f32(u("u_ripple_amplitude").as_ref(), 0.0);
            gl.uniform_1_i32(u("u_color_managed").as_ref(), 0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), 0);
            gl.uniform_2_f32_slice(u("u_grid_offsets").as_ref(), &flat);
            gl.uniform_1_i32(u("u_grid_n").as_ref(), wobbly.grid_n as i32);
        })
    };

    // Both probes sit on the rect's vertical middle and clear of every edge the
    // drag moves, so a covered/uncovered flip can only come from the offsets.
    let covered = |frame: &[u8], x: i32, y: i32| -> bool { frame[((y * W + x) * 4) as usize] > 8 };
    let inside_right = (44, 32);
    let outside_left = (10, 32);

    let at_rest = render(&wobbly);
    assert!(
        covered(&at_rest, inside_right.0, inside_right.1),
        "{what}: undeformed mesh must fill its rect"
    );
    assert!(
        !covered(&at_rest, outside_left.0, outside_left.1),
        "{what}: undeformed mesh must not spill outside its rect"
    );

    // Drag the window right: every node lags left, the grabbed centre least.
    wobbly.apply_window_move_delta(DRAG, 0.0);
    let dragged = render(&wobbly);
    assert!(
        !covered(&dragged, inside_right.0, inside_right.1),
        "{what}: trailing edge did not lag behind the drag"
    );
    assert!(
        covered(&dragged, outside_left.0, outside_left.1),
        "{what}: leading edge did not stretch out of the rect"
    );

    unsafe { gl.delete_program(prog) };
}

#[test]
fn wayland_wobbly_mesh_follows_grid_offsets() {
    use super::shaders as s;
    assert_wobbly_mesh_follows_grid_offsets(
        GlApi::Gles3,
        "wayland_wobbly_mesh_follows_grid_offsets",
        s::WOBBLY_VERTEX_SHADER,
        s::FRAGMENT_SHADER,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_wobbly_mesh_follows_grid_offsets() {
    use crate::backend::x11::compositor::shaders as s;
    assert_wobbly_mesh_follows_grid_offsets(
        GlApi::GlCore33,
        "x11_wobbly_mesh_follows_grid_offsets",
        s::WOBBLY_VERTEX_SHADER,
        s::FRAGMENT_SHADER,
    );
}

/// A docked panel's top corners must be square and its bottom corners round.
///
/// This is the whole shape of the Dynamic-Island effect: the panel merges with
/// the bar above it because the two meet along a straight edge, and reads as a
/// separate object below because it curves away. A single-radius mask cannot
/// express that, so the SDF picks its radius per half — and the halves have to
/// meet without a seam, which is what the mid-edge probes check.
fn assert_island_corners_are_asymmetric(
    api: GlApi,
    what: &str,
    vs: &'static str,
    fs: &'static str,
) {
    const W: i32 = 64;
    const H: i32 = 64;
    const RADIUS: f32 = 20.0;

    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;
    let prog = link(gl, vs, fs).unwrap_or_else(|log| panic!("{what}: border must link:\n{log}"));

    let frame = render_quad_frame(gl, prog, [255, 255, 255, 255], W, H, |gl| unsafe {
        let u = |n: &str| gl.get_uniform_location(prog, n);
        gl.uniform_matrix_4_f32_slice(
            u("u_projection").as_ref(),
            false,
            &ortho(W as f32, H as f32),
        );
        gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, W as f32, H as f32);
        gl.uniform_2_f32(u("u_size").as_ref(), W as f32, H as f32);
        gl.uniform_4_f32(u("u_border_color").as_ref(), 1.0, 1.0, 1.0, 1.0);
        // A border wider than the rect fills it, which is how every JWM panel
        // is drawn through this program.
        gl.uniform_1_f32(u("u_border_width").as_ref(), W as f32);
        gl.uniform_1_f32(u("u_radius").as_ref(), RADIUS);
        gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
        gl.uniform_1_i32(u("u_scene_linear").as_ref(), 0);
    });

    // The shader's own space is what the split is expressed in: `p.y < 0` — the
    // half nearer y = 0 — takes the top radius. `ortho` here maps y = 0 to NDC
    // -1 and read_pixels starts at NDC -1, so a readback row *is* a shader row.
    // (Production projects top-left-origin instead, which is why that half is
    // the screen's top there.)
    let covered =
        |x: i32, shader_row: i32| -> bool { frame[((shader_row * W + x) * 4) as usize] > 128 };

    // Two pixels into the top-left corner: square, so it is filled.
    assert!(covered(2, 2), "{what}: top-left corner was rounded off");
    assert!(
        covered(W - 3, 2),
        "{what}: top-right corner was rounded off"
    );
    // The same inset at the bottom sits outside a 20 px radius: cut away.
    assert!(
        !covered(2, H - 3),
        "{what}: bottom-left corner stayed square"
    );
    assert!(
        !covered(W - 3, H - 3),
        "{what}: bottom-right corner stayed square"
    );

    // The straight edges must not step where the two radii meet. Inside the
    // rect the radius cancels out of the SDF, so a seam here would mean the
    // split was done wrong.
    for row in [H / 2 - 1, H / 2, H / 2 + 1] {
        assert!(covered(1, row), "{what}: left edge broke at row {row}");
        assert!(covered(W - 2, row), "{what}: right edge broke at row {row}");
    }

    unsafe { gl.delete_program(prog) };
}

/// A locked monitor's shade must cover its own output completely — corners
/// included — and nothing beyond it.
///
/// Both are easy to lose. The compositors' other flat fill is the HUD panel
/// shader, which rounds every quad it draws by 4px: right for a card, and on
/// an output's shade four transparent notches in the corners of a screen that
/// is supposed to be showing nothing. And a fill that ignored its rectangle
/// would take the monitor beside it down with it, which is the whole point of
/// locking one and not the session.
#[cfg(test)]
fn assert_monitor_shade_covers_exactly_its_output(
    api: GlApi,
    what: &str,
    vs: &'static str,
    fs: &'static str,
) {
    const W: i32 = 64;
    const H: i32 = 32;
    // The shade covers the left "output" only.
    const SHADE_W: i32 = W / 2;

    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping {what}");
        return;
    };
    let gl = &h.gl;
    let prog = link(gl, vs, fs).unwrap_or_else(|log| panic!("{what}: border must link:\n{log}"));

    // A saturated clear stands in for the desktop under the shade, so a
    // pixel the shade did not cover is unmistakable.
    let frame = render_program_frame(
        gl,
        prog,
        [255, 255, 255, 255],
        W,
        H,
        [1.0, 0.0, 0.0, 1.0],
        |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            gl.uniform_matrix_4_f32_slice(
                u("u_projection").as_ref(),
                false,
                &ortho(W as f32, H as f32),
            );
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, SHADE_W as f32, H as f32);
            gl.uniform_2_f32(u("u_size").as_ref(), SHADE_W as f32, H as f32);
            gl.uniform_4_f32(u("u_border_color").as_ref(), 0.25, 0.5, 1.0, 1.0);
            // How `sysui_fill_rounded` fills: a border wider than the rect,
            // and no radius at all for a shade.
            gl.uniform_1_f32(u("u_border_width").as_ref(), SHADE_W.max(H) as f32);
            gl.uniform_1_f32(u("u_radius").as_ref(), 0.0);
            gl.uniform_1_f32(u("u_radius_top").as_ref(), 0.0);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), 0);
        },
        |gl| unsafe { gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4) },
    );

    let pixel = |x: i32, y: i32| -> [u8; 4] {
        let at = ((y * W + x) * 4) as usize;
        [frame[at], frame[at + 1], frame[at + 2], frame[at + 3]]
    };

    // The outermost pixel of every corner. A 4px-rounded fill leaves these
    // all but transparent; a square one keeps them covered (the last pixel
    // row is antialiased, never cut away).
    for (x, y) in [(0, 0), (SHADE_W - 1, 0), (0, H - 1), (SHADE_W - 1, H - 1)] {
        let [_, _, blue, alpha] = pixel(x, y);
        assert!(
            alpha > 128 && blue > 128,
            "{what}: the shade's corner at ({x}, {y}) was rounded off: {:?}",
            pixel(x, y)
        );
    }

    // Opaque in the middle, and within a quantization step of the colour it
    // was given: the fill is premultiplied by an alpha of exactly 1, so
    // nothing may dim it.
    let mid = pixel(SHADE_W / 2, H / 2);
    assert_eq!(mid[3], 255, "{what}: the shade is not opaque");
    for (channel, expected) in [(0, 64_i32), (1, 128), (2, 255)] {
        let got = i32::from(mid[channel]);
        assert!(
            (got - expected).abs() <= 1,
            "{what}: the shade did not keep its colour: channel {channel} was {got}, wanted {expected}"
        );
    }

    // And the output beside it is untouched: this is one monitor's lock, not
    // the session's.
    for y in [0, H / 2, H - 1] {
        assert_eq!(
            pixel(SHADE_W + 1, y),
            [255, 0, 0, 255],
            "{what}: the shade reached onto the next output at row {y}"
        );
    }

    unsafe { gl.delete_program(prog) };
}

#[test]
fn wayland_monitor_shade_covers_exactly_its_output() {
    use super::shaders as s;
    assert_monitor_shade_covers_exactly_its_output(
        GlApi::Gles3,
        "wayland_monitor_shade_covers_exactly_its_output",
        s::VERTEX_SHADER,
        s::BORDER_FRAGMENT_SHADER,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_monitor_shade_covers_exactly_its_output() {
    use crate::backend::x11::compositor::shaders as s;
    assert_monitor_shade_covers_exactly_its_output(
        GlApi::GlCore33,
        "x11_monitor_shade_covers_exactly_its_output",
        s::VERTEX_SHADER,
        s::BORDER_FRAGMENT_SHADER,
    );
}

#[test]
fn wayland_island_corners_are_asymmetric() {
    use super::shaders as s;
    assert_island_corners_are_asymmetric(
        GlApi::Gles3,
        "wayland_island_corners_are_asymmetric",
        s::VERTEX_SHADER,
        s::BORDER_FRAGMENT_SHADER,
    );
}

#[cfg(feature = "x11-backends")]
#[test]
fn x11_island_corners_are_asymmetric() {
    use crate::backend::x11::compositor::shaders as s;
    assert_island_corners_are_asymmetric(
        GlApi::GlCore33,
        "x11_island_corners_are_asymmetric",
        s::VERTEX_SHADER,
        s::BORDER_FRAGMENT_SHADER,
    );
}

/// Run the shared NV12 packing shader on real hardware and compare every byte
/// against an independent software conversion.
///
/// This is the check that the packing layout and the colour matrix are right.
/// Both backends share the shader body, so proving it once proves it for both;
/// the `api` argument covers the two version headers they compile it under.
///
/// The reference in `recording_nv12` is written from the BT.709 specification
/// rather than ported from the shader, so agreement between them is evidence
/// about the specification and not just about the two copies matching.
#[cfg(test)]
fn assert_nv12_pack_matches_reference(api: GlApi, version_header: &str) {
    use crate::backend::compositor_common::recording_nv12::{
        NV12_PACK_FRAGMENT_BODY, nv12_frame_bytes, nv12_packed_target_size, reference_nv12,
    };

    let Some(h) = HeadlessGl::new(api) else {
        eprintln!("headless GL unavailable - skipping NV12 packing test");
        return;
    };
    let gl = &h.gl;

    // Big enough to exercise several luma texels and chroma sites, and not a
    // flat colour: a gradient plus saturated patches catches a transposed axis
    // or an off-by-one in the layout that a uniform image would hide.
    const W: usize = 64;
    const H: usize = 32;
    let source: Vec<[u8; 3]> = (0..W * H)
        .map(|i| {
            let (x, y) = (i % W, i / W);
            match (x / 8 + y / 8) % 4 {
                0 => [(x * 4) as u8, (y * 8) as u8, 128],
                1 => [255, 0, 0],
                2 => [0, 255, 0],
                _ => [0, 0, 255],
            }
        })
        .collect();

    let vertex = format!(
        "{version_header}\nvoid main() {{\n    vec2 c = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));\n    gl_Position = vec4(c * 2.0 - 1.0, 0.0, 1.0);\n}}\n"
    );
    let fragment = format!("{version_header}\n{NV12_PACK_FRAGMENT_BODY}");
    let program = link(gl, &vertex, &fragment)
        .unwrap_or_else(|error| panic!("NV12 packing shader failed to link ({api:?}): {error}"));

    let (packed_w, packed_h) = nv12_packed_target_size(W as u32, H as u32);
    let packed = unsafe {
        // The scene the compositor would have captured, bottom-up like a real
        // capture target, since the shader flips it back on the way out.
        let mut rgba = vec![0u8; W * H * 4];
        for y in 0..H {
            for x in 0..W {
                let c = source[y * W + x];
                let dst = ((H - 1 - y) * W + x) * 4;
                rgba[dst..dst + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
            }
        }
        let src_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(src_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            W as i32,
            H as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&rgba)),
        );
        for (name, value) in [
            (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
            (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
        }

        let out_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(out_tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            packed_w as i32,
            packed_h as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        let fbo = gl.create_framebuffer().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(out_tex),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE,
            "packed NV12 FBO incomplete"
        );

        gl.viewport(0, 0, packed_w as i32, packed_h as i32);
        gl.disable(glow::BLEND);
        gl.use_program(Some(program));
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(src_tex));
        gl.uniform_1_i32(gl.get_uniform_location(program, "u_source").as_ref(), 0);
        gl.uniform_2_f32(
            gl.get_uniform_location(program, "u_video_size").as_ref(),
            W as f32,
            H as f32,
        );
        gl.uniform_1_f32(
            gl.get_uniform_location(program, "u_luma_rows").as_ref(),
            H as f32,
        );
        let (vao, vbo) = create_quad_vao(gl);
        gl.bind_vertex_array(Some(vao));
        gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        gl.finish();

        let mut packed = vec![0u8; nv12_frame_bytes(W as u32, H as u32)];
        gl.read_pixels(
            0,
            0,
            packed_w as i32,
            packed_h as i32,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut packed)),
        );

        gl.bind_vertex_array(None);
        gl.delete_buffer(vbo);
        gl.delete_vertex_array(vao);
        gl.delete_framebuffer(fbo);
        gl.delete_texture(out_tex);
        gl.delete_texture(src_tex);
        gl.delete_program(program);
        packed
    };

    let expected = reference_nv12(&source, W, H);
    assert_eq!(
        packed.len(),
        expected.len(),
        "packed frame is the wrong size"
    );

    // One code value of slack: the shader works in float and the reference in
    // double, so the two can land either side of a rounding boundary.
    let luma_end = W * H;
    let mut worst = 0i32;
    let mut worst_at = 0usize;
    for (i, (&got, &want)) in packed.iter().zip(expected.iter()).enumerate() {
        let delta = i32::from(got) - i32::from(want);
        if delta.abs() > worst {
            worst = delta.abs();
            worst_at = i;
        }
    }
    assert!(
        worst <= 1,
        "{api:?}: NV12 output differs from the reference by {worst} at byte {worst_at} \
         ({} plane, got {}, want {})",
        if worst_at < luma_end {
            "luma"
        } else {
            "chroma"
        },
        packed[worst_at],
        expected[worst_at]
    );
}

#[test]
fn nv12_packing_is_correct_on_gles3() {
    assert_nv12_pack_matches_reference(GlApi::Gles3, "#version 300 es\nprecision highp float;");
}

#[cfg(feature = "x11-backends")]
#[test]
fn nv12_packing_is_correct_on_desktop_gl() {
    assert_nv12_pack_matches_reference(GlApi::GlCore33, "#version 330 core");
}

/// Draw the Wayland recorder's synthesised pointer and check its shape.
///
/// That backend has no cursor image to sample — KMS scans the real pointer out
/// on its own plane — so the recorder draws an arrow of its own. Moving that
/// from a CPU loop into a shader is only safe if the shape survives, and this
/// backend cannot be run on a development machine, so the shape is asserted
/// here instead: the arrow's rows are 1, 2, 3 ... 11 pixels wide, then a
/// 3-wide stem, then a 5-wide tail, exactly as `SOFTWARE_CURSOR_RECTS` says.
#[cfg(test)]
#[test]
fn wayland_recording_cursor_draws_the_expected_arrow() {
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping recording cursor test");
        return;
    };
    let gl = &h.gl;
    const W: i32 = 48;
    const H: i32 = 40;
    const ORIGIN_X: f32 = 6.0;
    const ORIGIN_Y: f32 = 4.0;

    let program = link(
        gl,
        super::recording::RECORDING_QUAD_VERTEX,
        super::recording::RECORDING_CURSOR_FRAGMENT,
    )
    .unwrap_or_else(|error| panic!("recording cursor shader failed to link: {error}"));

    // Mid-grey so the opaque fill, the 55%-alpha shadow and untouched pixels
    // are three distinguishable values.
    let frame = render_program_frame(
        gl,
        program,
        [0, 0, 0, 255],
        W,
        H,
        [128.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0, 1.0],
        |gl| unsafe {
            gl.uniform_2_f32(
                gl.get_uniform_location(program, "u_origin").as_ref(),
                ORIGIN_X,
                ORIGIN_Y,
            );
            gl.uniform_2_f32(
                gl.get_uniform_location(program, "u_scale").as_ref(),
                1.0,
                1.0,
            );
            gl.uniform_2_f32(
                gl.get_uniform_location(program, "u_target_size").as_ref(),
                W as f32,
                H as f32,
            );
            // The same straight-alpha blend `draw_cursor` sets up, so the
            // shadow's 55% alpha is exercised rather than assumed.
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
        },
        |gl| unsafe { gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4) },
    );
    unsafe { gl.disable(glow::BLEND) };
    unsafe { gl.delete_program(program) };

    // The readback is bottom-up; the shader places the pointer top-down.
    let fill_width = |arrow_row: i32| -> usize {
        let readback_row = H - 1 - (ORIGIN_Y as i32 + arrow_row);
        (0..W)
            .filter(|x| {
                let p = ((readback_row * W + x) * 4) as usize;
                frame[p] > 200
            })
            .count()
    };

    let widths: Vec<usize> = (0..20).map(fill_width).collect();
    assert_eq!(
        widths,
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 3, 3, 3, 3, 3, 3, 3, 5, 5],
        "arrow outline does not match SOFTWARE_CURSOR_RECTS"
    );

    // The tip sits exactly at the pointer, and the shadow one pixel down-right.
    let at = |x: i32, y_top: i32| -> [u8; 3] {
        let p = (((H - 1 - y_top) * W + x) * 4) as usize;
        [frame[p], frame[p + 1], frame[p + 2]]
    };
    assert_eq!(at(ORIGIN_X as i32, ORIGIN_Y as i32), [250, 250, 250]);
    // The shadow is the same arrow offset by one pixel down and right, drawn
    // under the fill, so it is only visible past the fill's bottom edge — the
    // tail occupies rows 18 and 19, leaving row 20 to the shadow alone.
    let shadow = at(ORIGIN_X as i32 + 3, ORIGIN_Y as i32 + 20);
    assert!(
        shadow[0] < 100 && shadow[0] > 20,
        "expected the shadow to blend towards black, got {shadow:?}"
    );
    // Nothing is painted away from the arrow: the shader discards there.
    assert_eq!(at(W - 2, 1), [128, 128, 128]);
}

/// A settled OSD card must not re-blend over its own retained pixels when a
/// calm frame is repaired partially: chrome drawn after the scissored scene
/// passes covers the whole card every frame, so a partial frame would
/// thicken its antialiased corners and text edges a little more each time.
#[test]
fn wayland_settled_osd_survives_partial_damage_frames_unchanged() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping OSD partial-damage test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    const W: i32 = 640;
    const H: i32 = 240;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.set_partial_damage(true);
        compositor.show_osd(crate::backend::api::OsdKind::Volume, 40);

        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.render_frame(&gl, &[], None, false, false, false, None, false);
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        // Let the open spring and the fade-in settle inside the 1.4 s hold.
        let start = std::time::Instant::now();
        while compositor.has_active_animations() {
            assert!(
                start.elapsed() < std::time::Duration::from_millis(1000),
                "the OSD never settled"
            );
            compositor.force_full_redraw();
            render(&mut compositor);
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        // The scheduling settle tolerance permits subpixel spring travel.
        // This fixture compares a static card, so place its motion exactly at
        // the target before taking the baseline. Later enabled-motion ticks
        // retain that geometry because both spring velocities are now zero.
        let target_w = compositor.osd_slot.get().unwrap().card_width();
        compositor.osd_slot.motion_mut().advance_with_motion(
            std::time::Instant::now(),
            target_w,
            crate::backend::compositor_common::osd::OSD_CARD_HEIGHT,
            false,
        );
        compositor.force_full_redraw();
        let settled = render(&mut compositor);
        let card_pixels = settled
            .chunks_exact(4)
            .filter(|px| *px != &settled[..4])
            .count();
        assert!(
            card_pixels > 1000,
            "the OSD card did not draw ({card_pixels} px)"
        );

        // Calm frames with damage far from the card (bottom-left corner).
        for _ in 0..6 {
            compositor
                .dirty_region_tracker
                .mark_dirty(super::dirty_region::DirtyRect::new(0.0, 200.0, 16.0, 16.0));
            compositor.force_full_redraw();
            render(&mut compositor);
        }
        let repaired = render(&mut compositor);
        let drifted = settled
            .chunks_exact(4)
            .zip(repaired.chunks_exact(4))
            .filter(|(a, b)| {
                a.iter()
                    .zip(b.iter())
                    .any(|(x, y)| (*x as i32 - *y as i32).abs() > 2)
            })
            .count();
        assert_eq!(
            drifted, 0,
            "{drifted} OSD pixels drifted across partial frames"
        );

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// The shared UI text program writes straight encoded-sRGB ink; on a linear
/// target it must decode the ink before premultiplying, or grey text would
/// read darker than on the encoded routes.
#[test]
fn wayland_sysui_text_decodes_ink_for_a_linear_target() {
    use super::shaders as s;
    let Some(h) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping UI text domain test");
        return;
    };
    let gl = &h.gl;
    let prog = link(gl, s::VERTEX_SHADER, s::HUD_TEXT_FRAGMENT_SHADER)
        .unwrap_or_else(|log| panic!("UI text program must link:\n{log}"));
    let render = |scene_linear: i32| {
        render_quad(gl, prog, [128, 64, 200, 255], 8, 8, |gl| unsafe {
            let u = |n: &str| gl.get_uniform_location(prog, n);
            gl.uniform_4_f32(u("u_rect").as_ref(), 0.0, 0.0, 8.0, 8.0);
            gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &ortho(8.0, 8.0));
            gl.uniform_1_i32(u("u_texture").as_ref(), 0);
            gl.uniform_1_f32(u("u_opacity").as_ref(), 0.5);
            gl.uniform_1_i32(u("u_scene_linear").as_ref(), scene_linear);
        })
    };
    // Encoded: premultiplied by alpha 0.5.
    assert_pixel(render(0), [64, 32, 100, 128], 1, "UI text, encoded");
    // Linear: decode (0.502, 0.251, 0.784) -> (0.216, 0.0513, 0.578), then
    // premultiply by 0.5.
    assert_pixel(render(1), [28, 7, 74, 128], 1, "UI text, linear");
    unsafe { gl.delete_program(prog) };
}

/// A visible OSD no longer blocks the linear tail: the frame stays on the
/// deferred region route and the card reaches the delivered output.
#[test]
fn wayland_osd_rides_the_deferred_linear_route() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping deferred OSD test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    const W: i32 = 640;
    const H: i32 = 240;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        let region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };

        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &[],
            None,
            true,
            false,
            false,
            Some(std::slice::from_ref(&region)),
            false,
        ));
        let empty = read_fbo_frame(&gl, compositor.output_fbo, W, H);

        compositor.show_osd(crate::backend::api::OsdKind::Volume, 40);
        let status = compositor.linear_tail_status();
        assert!(
            status.linear_tail_safe(),
            "a visible OSD must not block the linear tail: {:?}",
            status.overlay_blockers
        );
        // Ride the open spring and fade-in to the settled hold.
        let start = std::time::Instant::now();
        loop {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(
                &gl,
                &[],
                None,
                compositor.linear_tail_status().linear_tail_safe(),
                false,
                false,
                Some(std::slice::from_ref(&region)),
                false,
            ));
            if !compositor.has_active_animations() {
                break;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_millis(1000),
                "the OSD never settled"
            );
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        let with_osd = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let card_pixels = empty
            .chunks_exact(4)
            .zip(with_osd.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            card_pixels > 1000,
            "the OSD card never reached the delivered output ({card_pixels} px)"
        );

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// A transparent edge panel and its sensor must leave the wallpaper unchanged.
/// On reveal only the panel artwork should appear, without a full-height frame.
#[test]
fn wayland_shell_layers_leave_transparent_pixels_undecorated() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping shell layer test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 160;
    const H: i32 = 120;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.border_enabled = true;
        compositor.border_width = 2.0;
        compositor.shadow_enabled = true;
        compositor.shadow_radius = 12.0;
        compositor.shadow_color = [0.0, 0.0, 0.0, 0.8];
        compositor.wallpaper_texture =
            Some(create_element_texture(&gl, 1, 1, &[180, 200, 220, 255]));
        compositor.wallpaper_img_w = 1;
        compositor.wallpaper_img_h = 1;
        let render = |comp: &mut super::WaylandCompositor, scene: &[(u64, i32, i32, u32, u32)]| {
            comp.force_full_redraw();
            assert!(comp.render_frame(&gl, scene, None, false, false, false, None, false));
            read_fbo_frame(&gl, comp.output_fbo, W, H)
        };
        let reference = render(&mut compositor, &[]);
        let transparent = create_element_texture(&gl, 1, 1, &[0; 4]);
        let scene = [
            (1, 0, 0, 30, H as u32),
            (2, 0, 0, 2, H as u32),
            (3, W - 30, 0, 30, H as u32),
            (4, 0, H - 24, W as u32, 24),
        ];
        for ((id, _, _, w, h), edge) in
            scene
                .into_iter()
                .zip(["left", "left-sensor", "right", "bottom"])
        {
            insert_opaque_test_window(&mut compositor, id, transparent, w, h);
            compositor.windows.get_mut(&id).unwrap().has_alpha = true;
            compositor.set_window_class(id, &format!("jwm-shell-{edge}"), true);
        }
        let hidden = render(&mut compositor, &scene);
        assert!(
            hidden == reference,
            "a hidden edge layer decorated the wallpaper"
        );
        let artwork = create_element_texture(&gl, 1, 1, &[0, 255, 0, 255]);
        compositor.windows.get_mut(&1).unwrap().gl_texture = Some(artwork);
        let shown = render(&mut compositor, &scene);
        assert!(frame_pixel(&shown, W as usize, H as usize, 15, 60)[1] > 220);
        for x in 30..W as usize {
            assert_eq!(
                frame_pixel(&shown, W as usize, H as usize, x, 60),
                frame_pixel(&reference, W as usize, H as usize, x, 60),
                "panel frame at x={x}"
            );
        }
        // A matching app ID on an ordinary toplevel still gets decorations.
        compositor.set_window_class(1, "jwm-shell-left", false);
        assert!(render(&mut compositor, &scene) != shown);
        gl.DeleteTextures(2, [transparent, artwork].as_ptr());
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// Wayland borders follow the shared table: a lone counted client still
/// gets all four sides; with two, the focused and the unfocused window
/// each get their configured colour. Unmanaged overlays never take a ring.
#[test]
fn wayland_smart_borders_ring_focused_and_unfocused_windows() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping smart border test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    const W: i32 = 200;
    const H: i32 = 80;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.border_enabled = true;
        compositor.border_width = 4.0;
        compositor.border_gradient_enabled = false;
        compositor.shadow_enabled = false;
        compositor.border_color_focused = [1.0, 0.0, 0.0, 1.0];
        compositor.border_color_unfocused = [0.0, 0.0, 1.0, 1.0];

        let pixels = [0u8, 255, 0, 255].repeat(40 * 30);
        let tex = create_element_texture(&gl, 40, 30, &pixels);
        insert_opaque_test_window(&mut compositor, 1, tex, 40, 30);
        insert_opaque_test_window(&mut compositor, 2, tex, 40, 30);
        for id in [1, 2] {
            compositor.windows.get_mut(&id).unwrap().class_name = format!("term-{id}");
        }

        let render = |compositor: &mut super::WaylandCompositor,
                      scene: &[(u64, i32, i32, u32, u32)]| {
            compositor.force_full_redraw();
            compositor.render_frame(&gl, scene, Some(1), false, false, false, None, false);
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        // The ring's middle: two pixels left of each window's left edge.
        let ring = |frame: &[u8], x: usize| frame_pixel(frame, W as usize, H as usize, x - 2, 35);

        compositor.border_enabled = false;
        let reference = render(&mut compositor, &[(1, 20, 20, 40, 30)]);
        compositor.border_enabled = true;
        let lone = render(&mut compositor, &[(1, 20, 20, 40, 30)]);
        assert_pixel(
            ring(&lone, 20),
            [255, 0, 0, 255],
            2,
            "a lone client still has a focused ring",
        );

        let pair = render(
            &mut compositor,
            &[(1, 20, 20, 40, 30), (2, 120, 20, 40, 30)],
        );
        assert_pixel(ring(&pair, 20), [255, 0, 0, 255], 2, "focused ring");
        assert_pixel(ring(&pair, 120), [0, 0, 255, 255], 2, "unfocused ring");

        // The calm damage pass need not scan for urgent windows. A pulse
        // forces a full redraw, including the frame that clears the signal,
        // even when only the other client commits.
        let scene = [(1, 20, 20, 40, 30), (2, 120, 20, 40, 30)];
        compositor.set_partial_damage(true);
        compositor.attention_animation_enabled = true;
        compositor.attention_color = [1.0, 0.0, 0.0, 1.0];
        render(&mut compositor, &scene);
        compositor.set_window_urgent(2, true);
        compositor.content_dirty_ids.insert(1);
        let pulsing = render(&mut compositor, &scene);
        assert_ne!(ring(&pulsing, 120), ring(&pair, 120));
        assert!(compositor.force_full_damage_next);
        compositor.set_window_urgent(2, false);
        compositor.content_dirty_ids.insert(1);
        let quiet = render(&mut compositor, &scene);
        assert_pixel(ring(&quiet, 120), ring(&pair, 120), 1, "pulse cleanup");
        compositor.set_partial_damage(false);

        // An override-redirect menu (or an xdg/IME popup) is an unmanaged
        // overlay: it neither drops the client's ring nor takes one of its own.
        insert_opaque_test_window(&mut compositor, 3, tex, 40, 30);
        compositor.windows.get_mut(&3).unwrap().class_name = "menu".into();
        compositor.set_window_unmanaged(3, true);
        let with_menu = render(
            &mut compositor,
            &[(1, 20, 20, 40, 30), (3, 120, 20, 40, 30)],
        );
        assert_pixel(
            ring(&with_menu, 20),
            [255, 0, 0, 255],
            2,
            "a popup does not drop the client's ring",
        );
        assert_pixel(
            ring(&with_menu, 120),
            ring(&reference, 120),
            1,
            "the popup itself takes no ring",
        );

        // Stacking: window 2 floats over window 1's left edge, so window 1's
        // ring there must be covered by window 2's content, not drawn on it.
        let stacked = render(&mut compositor, &[(1, 20, 20, 40, 30), (2, 10, 25, 40, 30)]);
        // Window 2's (unfocused, so slightly dimmed) green content, not
        // window 1's red ring.
        let covered = ring(&stacked, 20);
        assert!(
            covered[1] > 200 && covered[0] < 80,
            "a window stacked above covers the ring below it: {covered:?}"
        );

        gl.DeleteTextures(1, &tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// `--benchmark` on wayland-udev: the shared harness samples real frames,
/// completes after warm-up + target frames, and reports this GL context.
#[test]
fn wayland_benchmark_samples_rendered_frames_to_completion() {
    use smithay::backend::renderer::gles::ffi;

    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping Wayland benchmark test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 64, 48, false)
            .expect("headless Wayland compositor must initialize");
        assert!(
            !compositor.benchmark_start(0, 0),
            "an empty request is refused"
        );
        // A declined benchmark still has a live renderer. The recorder must
        // be able to identify it before any frames have been sampled.
        let live_system = compositor.benchmark_system();
        assert_eq!(live_system.gpu, super::gl_string(&gl, ffi::RENDERER));
        assert_eq!(live_system.driver, super::gl_string(&gl, ffi::VERSION));
        assert!(!live_system.driver.is_empty());
        compositor.pointer_latency.pending = Some(std::time::Instant::now());
        assert!(compositor.benchmark_start(3, 2));
        assert!(compositor.pointer_latency.pending.is_none());
        assert!(compositor.benchmark_report().is_none(), "not complete yet");

        for frame in 0..5 {
            assert!(!compositor.benchmark_is_complete());
            // The last warm-up event goes only to the rolling history.
            // The intervening frame without an event must not reuse one.
            if matches!(frame, 1 | 2 | 4) {
                compositor.pointer_latency.pending = Some(std::time::Instant::now());
            }
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            assert!(compositor.pointer_latency.pending.is_none());
        }
        assert!(compositor.benchmark_is_complete());

        let report: serde_json::Value =
            serde_json::from_str(&compositor.benchmark_report().expect("complete report"))
                .expect("the report is JSON");
        assert_eq!(report["frame_time"]["count"], 3);
        let kind = crate::backend::compositor_common::benchmark::WAYLAND_POINTER_TO_RENDER_END;
        assert_eq!(report["input_latency"]["measurement_kind"], kind);
        assert_eq!(report["input_latency"]["count"], 2);
        let metrics = compositor.get_metrics();
        assert_eq!(metrics.input_latency_measurement.as_deref(), Some(kind));
        assert_eq!(metrics.input_latency_samples, 3);
        assert!(metrics.input_latency_avg_ms > 0.0);
        assert!(report["frame_time"]["avg_ms"].as_f64().unwrap() > 0.0);
        assert_eq!(report["system"], serde_json::json!(live_system));
        assert_eq!(report["system"]["resolution"], "64x48");
        assert!(
            !report["system"]["gpu"].as_str().unwrap().is_empty(),
            "GL_RENDERER was captured"
        );
        assert!(
            report["zones"]
                .as_object()
                .is_some_and(|zones| !zones.is_empty()),
            "the profiler fed its zones"
        );

        // The run is over: the profiler the benchmark switched on goes off.
        compositor.force_full_redraw();
        compositor.render_frame(&gl, &[], None, false, false, false, None, false);
        assert!(!compositor.frame_profiler.is_enabled());

        // A rebuilt compositor (KMS reinit) adopts the run in progress.
        assert!(compositor.benchmark_start(4, 0));
        compositor.force_full_redraw();
        compositor.render_frame(&gl, &[], None, false, false, false, None, false);
        let carried = compositor.take_benchmark();
        let mut rebuilt = super::WaylandCompositor::new(&gl, 64, 48, false)
            .expect("second headless Wayland compositor must initialize");
        rebuilt.adopt_benchmark(carried);
        for _ in 0..3 {
            assert!(!rebuilt.benchmark_is_complete());
            rebuilt.force_full_redraw();
            rebuilt.render_frame(&gl, &[], None, false, false, false, None, false);
        }
        assert!(
            rebuilt.benchmark_is_complete(),
            "samples carried across the rebuild"
        );
        assert!(rebuilt.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// The debug HUD reports the HDR route, so being up must not change it: the
/// frame stays on the deferred region route and the card is delivered.
#[test]
fn wayland_debug_hud_rides_the_deferred_linear_route() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping deferred HUD test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    const W: i32 = 640;
    const H: i32 = 480;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        let region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(
                &gl,
                &[],
                None,
                compositor.linear_tail_status().linear_tail_safe(),
                false,
                false,
                Some(std::slice::from_ref(&region)),
                false,
            ));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        let empty = render(&mut compositor);

        compositor.debug_hud_enabled = true;
        let status = compositor.linear_tail_status();
        assert!(
            status.linear_tail_safe(),
            "the debug HUD must not block the linear tail: {:?}",
            status.overlay_blockers
        );
        // The first appearance frame intentionally has zero height. Prime the
        // text measurements, then settle this fixture's spring at its measured
        // target without sleeping or changing global animation configuration.
        let _ = render(&mut compositor);
        let dims = |slot: usize| {
            compositor.hud_textures[slot]
                .map(|(_, w, h)| (w as f32, h as f32))
                .unwrap_or((0.0, 0.0))
        };
        let dock = crate::backend::compositor_common::dynamic_island::IslandDock::for_bar(
            None,
            [0.0, 0.0, W as f32, H as f32],
        );
        let natural = crate::backend::compositor_common::debug_hud::HudLayout::docked(
            crate::backend::compositor_common::ui_theme::palette(),
            &dock,
            dims(0),
            dims(1),
            dims(2),
            dims(3),
            0.0,
        );
        compositor.hud_island.advance_with_motion(
            std::time::Instant::now(),
            natural.card.2,
            natural.card.3,
            false,
        );
        let with_hud = render(&mut compositor);
        let card_pixels = empty
            .chunks_exact(4)
            .zip(with_hud.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            card_pixels > 1000,
            "the HUD card never reached the delivered output ({card_pixels} px)"
        );

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// Footer focus is paint-only, including at fractional output scales.
unsafe fn assert_wayland_footer_focus(
    compositor: &mut super::WaylandCompositor,
    gl: &smithay::backend::renderer::gles::ffi::Gles2,
    overlay: &mut crate::backend::api::SystemUiOverlay,
    width: i32,
    height: i32,
) {
    use crate::backend::api::{PreviewAction, SystemUiHitTarget as Hit};
    let actions = PreviewAction::ALL;
    let mut regions = Vec::new();
    for action in actions {
        let mut bounds = (width, height, -1, -1);
        for y in 0..height {
            for x in 0..width {
                if compositor.system_ui_hit_test(x as f64, y as f64) == Hit::PreviewAction(action) {
                    bounds = (
                        bounds.0.min(x),
                        bounds.1.min(y),
                        bounds.2.max(x),
                        bounds.3.max(y),
                    );
                }
            }
        }
        assert!(
            bounds.0 < bounds.2 && bounds.1 < bounds.3,
            "missing {action:?} focus target"
        );
        // Include the ring outside the button without comparing the list or caret.
        regions.push((
            (bounds.0 - 4).max(0),
            (bounds.1 - 4).max(0),
            (bounds.2 + 4).min(width - 1),
            (bounds.3 + 4).min(height - 1),
        ));
    }
    let samples: Vec<_> = regions
        .iter()
        .flat_map(|&(x0, y0, x1, y1)| (y0..=y1).flat_map(move |y| (x0..=x1).map(move |x| (x, y))))
        .collect();
    let hits: Vec<_> = samples
        .iter()
        .map(|&(x, y)| compositor.system_ui_hit_test(x as f64, y as f64))
        .collect();
    let textures = compositor.sysui_textures;
    let rest = unsafe { read_fbo_frame(gl, compositor.output_fbo, width, height) };
    let changes = |before: &[u8], after: &[u8], region: (i32, i32, i32, i32)| {
        let (x0, y0, x1, y1) = region;
        (y0..=y1)
            .map(|y| {
                (x0..=x1)
                    .filter(|&x| {
                        frame_pixel(
                            before,
                            width as usize,
                            height as usize,
                            x as usize,
                            y as usize,
                        ) != frame_pixel(
                            after,
                            width as usize,
                            height as usize,
                            x as usize,
                            y as usize,
                        )
                    })
                    .count()
            })
            .sum::<usize>()
    };
    for focus in actions.into_iter().map(Some).chain(std::iter::once(None)) {
        overlay.preview_focus = focus;
        compositor.set_system_ui(Some(overlay.clone()));
        assert!(
            !compositor.sysui_text_dirty,
            "footer focus rerasterized labels"
        );
        // Updating focus must retain input ownership even before the next frame.
        for (&(x, y), expected) in samples.iter().zip(&hits) {
            assert_eq!(
                compositor.system_ui_hit_test(x as f64, y as f64),
                *expected,
                "focus invalidated footer geometry before rendering"
            );
        }
        compositor.force_full_redraw();
        assert!(compositor.render_frame(gl, &[], None, false, false, false, None, false));
        let frame = unsafe { read_fbo_frame(gl, compositor.output_fbo, width, height) };
        assert_eq!(
            compositor.sysui_textures, textures,
            "focus replaced cached labels"
        );
        for (index, action) in actions.iter().enumerate() {
            let changed = changes(&rest, &frame, regions[index]);
            if focus == Some(*action) {
                assert!(
                    changed > 20,
                    "{action:?} keyboard focus is invisible at 150%"
                );
            } else {
                assert_eq!(
                    changed, 0,
                    "{action:?} retained focus paint after focus moved or cleared"
                );
            }
        }
        for (&(x, y), expected) in samples.iter().zip(&hits) {
            assert_eq!(
                compositor.system_ui_hit_test(x as f64, y as f64),
                *expected,
                "focus moved a physical hit target"
            );
        }
    }
}

/// Resolve physical input against the actual 150% GLES frame, including
/// the transition back to a plain hint when preview ownership ends.
#[test]
fn wayland_appearance_actions_have_visible_labels_and_retire_their_targets() {
    use crate::backend::api::{
        PreviewAction, SystemUiButton, SystemUiButtonState, SystemUiHitTarget as Hit,
        SystemUiOverlay, SystemUiViewport,
    };
    use crate::backend::compositor_common::{panel_text, system_ui_panel as panel};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 960;
    const H: i32 = 720;
    const SCALE: f32 = 1.5;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let mut overlay = SystemUiOverlay {
            viewport: SystemUiViewport::fullscreen(W, H),
            content_scale: Some(SCALE),
            title: "APPEARANCE".into(),
            query: Some("motion".into()),
            query_prompt: Some("Search"),
            items: vec![
                "Motion · Reduced".into(),
                "Motion · Normal".into(),
                "Preview".into(),
            ],
            hint: "Enter choose".into(),
            preview_actions: true,
            ..Default::default()
        };
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
        };
        compositor.set_system_ui(Some(overlay.clone()));
        render(&mut compositor);
        let dims = |slot: usize| {
            let (_, w, h) = compositor.sysui_textures[slot].expect("missing panel label");
            (w as f32 / SCALE, h as f32 / SCALE)
        };
        let labels = std::array::from_fn(|i| dims(panel_text::BUTTON_START + i));
        let sizes = panel::SectionSizes {
            title: dims(0),
            query: (
                panel_text::field_width(&overlay, dims(1).0, dims(panel_text::TRAILING).0),
                dims(1).1,
            ),
            items: dims(2),
            hint: panel::FooterKind::Preview.size(labels).unwrap(),
            row_icons: 0.0,
        };
        let (width, height) = panel::target_size(&sizes, W as f32 / SCALE, 0.);
        compositor.system_ui_island.advance_with_motion(
            std::time::Instant::now(),
            width,
            height,
            false,
        );
        render(&mut compositor);
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        // Find each button through the public hit map, independent of theme
        // padding. A text-free rectangle has no contrast in its interior.
        let mut save = None;
        for (x, action) in [
            (230, PreviewAction::Revert),
            (480, PreviewAction::Keep),
            (730, PreviewAction::Save),
        ] {
            let ys: Vec<_> = (0..H)
                .filter(|&y| {
                    compositor.system_ui_hit_test(x as f64, y as f64) == Hit::PreviewAction(action)
                })
                .collect();
            assert!(
                ys.len() >= 40,
                "{action:?} has no full-size physical target"
            );
            let mut range = (u8::MAX, u8::MIN);
            for &y in &ys[8..ys.len() - 8] {
                for px in x - 72..x + 72 {
                    let [r, g, b, _] =
                        frame_pixel(&frame, W as usize, H as usize, px as usize, y as usize);
                    let light = ((r as u16 + g as u16 + b as u16) / 3) as u8;
                    range = (range.0.min(light), range.1.max(light));
                }
            }
            assert!(
                range.1 - range.0 > 40,
                "{action:?} label absent from its target"
            );
            if action == PreviewAction::Save {
                save = Some((x as f64, ys[ys.len() / 2] as f64));
            }
        }
        // Pointer affordances change delivery pixels while every text texture
        // remains owned by the same upload. Exercise fractional output scaling
        // through the actual physical hit map, including the query accessory.
        let cached_textures = compositor.sysui_textures;
        for (target, button) in [
            (Hit::QueryClear, SystemUiButton::QueryClear),
            (
                Hit::PreviewAction(PreviewAction::Revert),
                SystemUiButton::Preview(PreviewAction::Revert),
            ),
            (
                Hit::PreviewAction(PreviewAction::Keep),
                SystemUiButton::Preview(PreviewAction::Keep),
            ),
            (
                Hit::PreviewAction(PreviewAction::Save),
                SystemUiButton::Preview(PreviewAction::Save),
            ),
        ] {
            let mut bounds = (W, H, -1, -1);
            for py in 0..H {
                for px in 0..W {
                    if compositor.system_ui_hit_test(px as f64, py as f64) == target {
                        bounds.0 = bounds.0.min(px);
                        bounds.1 = bounds.1.min(py);
                        bounds.2 = bounds.2.max(px);
                        bounds.3 = bounds.3.max(py);
                    }
                }
            }
            assert!(
                bounds.0 < bounds.2 && bounds.1 < bounds.3,
                "missing {button:?} target at 150%"
            );
            let differences = |left: &[u8], right: &[u8]| {
                let mut changed = 0;
                for py in bounds.1..=bounds.3 {
                    for px in bounds.0..=bounds.2 {
                        let before =
                            frame_pixel(left, W as usize, H as usize, px as usize, py as usize);
                        let after =
                            frame_pixel(right, W as usize, H as usize, px as usize, py as usize);
                        changed += usize::from(before != after);
                    }
                }
                changed
            };
            let rest = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            let hovered = SystemUiButtonState {
                hovered: Some(button),
                pressed: None,
            };
            assert!(compositor.set_system_ui_buttons(hovered));
            assert!(
                !compositor.sysui_text_dirty,
                "hover rerasterized {button:?}"
            );
            render(&mut compositor);
            let hover = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            assert!(
                differences(&rest, &hover) > 20,
                "hover is invisible for {button:?}"
            );
            assert_eq!(compositor.sysui_textures, cached_textures);
            assert!(
                !compositor.set_system_ui_buttons(hovered),
                "identical hover requested another redraw"
            );
            let pressed = SystemUiButtonState {
                hovered: Some(button),
                pressed: Some(button),
            };
            assert!(compositor.set_system_ui_buttons(pressed));
            assert!(
                !compositor.sysui_text_dirty,
                "press rerasterized {button:?}"
            );
            render(&mut compositor);
            let press = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            assert!(
                differences(&hover, &press) > 20,
                "press is indistinguishable for {button:?}"
            );
            assert_eq!(compositor.sysui_textures, cached_textures);
            assert!(compositor.set_system_ui_buttons(SystemUiButtonState::default()));
            assert!(
                !compositor.sysui_text_dirty,
                "pointer exit rerasterized {button:?}"
            );
            render(&mut compositor);
            let returned = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            assert_eq!(
                differences(&rest, &returned),
                0,
                "{button:?} did not return to rest"
            );
            assert_eq!(compositor.sysui_textures, cached_textures);
            assert!(!compositor.set_system_ui_buttons(SystemUiButtonState::default()));
        }
        assert_wayland_footer_focus(&mut compositor, &gl, &mut overlay, W, H);
        let (x, y) = save.unwrap();
        overlay.preview_actions = false;
        compositor.set_system_ui(Some(overlay));
        assert_eq!(compositor.system_ui_hit_test(x, y), Hit::Unavailable);
        render(&mut compositor);
        assert!(
            compositor.sysui_textures[panel_text::BUTTON_START..]
                .iter()
                .all(Option::is_none)
        );
        assert!(!matches!(
            compositor.system_ui_hit_test(x, y),
            Hit::PreviewAction(_)
        ));
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

#[test]
fn wayland_picker_detail_updates_at_fractional_scale_without_replacing_list_texture() {
    use crate::backend::api::{
        ClipboardScope, PickerDetail, ScrollWindow, SearchScope, SearchTabs,
        SystemUiHitTarget as Hit, SystemUiOverlay, SystemUiPicker, SystemUiViewport,
    };
    use crate::backend::compositor_common::{
        dynamic_island::IslandDock, panel_text, system_ui_panel as panel,
    };
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 1440;
    const H: i32 = 1080;
    const SCALE: f32 = 1.5;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let tabs = SearchTabs::new(
            SearchScope::Clipboard(ClipboardScope::All),
            W as f32 / SCALE,
            font,
            crate::backend::compositor_font::ui_font_pixel_size(font),
        )
        .unwrap();
        let mut overlay = SystemUiOverlay {
            search_tabs: Some(tabs),
            title: "Clipboard".into(),
            query: Some(String::new()),
            query_prompt: Some("Search copies"),
            items: vec!["Red".into(), "Blue".into()],
            selected: Some(0),
            hint: "Enter copy".into(),
            picker: Some(SystemUiPicker::Clipboard),
            scroll: Some(ScrollWindow {
                first: 0,
                visible: 2,
                total: 2,
            }),
            viewport: SystemUiViewport::fullscreen(W, H),
            content_scale: Some(SCALE),
            picker_detail: Some(PickerDetail {
                category: "Color",
                title: "Red".into(),
                body: "#FF0000".into(),
                caption: "100% opacity".into(),
                clipboard: Some(Box::new(crate::backend::api::ClipboardPreview::color(
                    3,
                    [1., 0., 0., 1.],
                    [
                        "#FF0000".into(),
                        "rgb(255, 0, 0)".into(),
                        "hsl(0, 100%, 50%)".into(),
                    ],
                ))),
            }),
            ..Default::default()
        };
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        compositor.set_system_ui(Some(overlay.clone()));
        render(&mut compositor);
        let dims = |slot: usize| {
            compositor.sysui_textures[slot]
                .map_or((0., 0.), |(_, w, h)| (w as f32 / SCALE, h as f32 / SCALE))
        };
        let raw = panel::SectionSizes {
            title: dims(0),
            query: (
                panel_text::field_width(&overlay, dims(1).0, dims(panel_text::TRAILING).0),
                dims(1).1,
            ),
            items: dims(2),
            hint: dims(3),
            row_icons: 0.,
        };
        let viewport = [0., 0., W as f32 / SCALE, H as f32 / SCALE];
        let panes = panel::PickerPanes::new(&overlay, viewport);
        assert!(panes.detail_width().is_some());
        let (width, height) = panes.target_size(&raw, viewport[2], 0.);
        compositor.system_ui_island.advance_with_motion(
            std::time::Instant::now(),
            width,
            height,
            false,
        );
        let before = render(&mut compositor);
        let cached_list = compositor.sysui_textures[2];
        let card = IslandDock::for_bar(None, viewport).contained_rect(width, height, 0.);
        let layout = panes.layout(card, &raw, &overlay, overlay.selected);
        for (scope, _, [x, y, w, h]) in tabs.buttons(layout.title) {
            assert_eq!(
                compositor.system_ui_hit_test(
                    f64::from((x + w * 0.5) * SCALE),
                    f64::from((y + h * 0.5) * SCALE),
                ),
                Hit::SearchScope(scope)
            );
        }
        let detail = layout.detail_frame.expect("visible detail pane");
        let center_x = (detail[0] + detail[2] * 0.5) * SCALE;
        use crate::backend::api::{ClipboardAction, ClipboardPreview, ColorFormat};
        let clipboard_hits = |compositor: &super::WaylandCompositor, id| {
            let mut hits = Vec::new();
            for y in (detail[1] * SCALE) as i32..((detail[1] + detail[3]) * SCALE) as i32 {
                if let Hit::CopyClipboard(entry, format) =
                    compositor.system_ui_hit_test(center_x as f64, y as f64)
                {
                    assert_eq!(entry, id);
                    hits.push(format);
                }
            }
            hits.dedup();
            hits
        };
        let formats = ColorFormat::ALL.map(ClipboardAction::Color);
        assert_eq!(clipboard_hits(&compositor, 3), formats);
        let [ix, iy] = layout.items.unwrap();
        assert!(matches!(
            compositor.system_ui_hit_test(
                ((ix + 20.) * SCALE) as f64,
                ((iy + layout.row_height * 0.5) * SCALE) as f64,
            ),
            Hit::Item(0, _)
        ));
        overlay.selected = Some(1);
        overlay.picker_detail.as_mut().unwrap().clipboard =
            Some(Box::new(crate::backend::api::ClipboardPreview::color(
                4,
                [0., 0., 1., 1.],
                [
                    "#0000FF".into(),
                    "rgb(0, 0, 255)".into(),
                    "hsl(240, 100%, 50%)".into(),
                ],
            )));
        overlay.picker_detail.as_mut().unwrap().title = "Blue".into();
        overlay.picker_detail.as_mut().unwrap().body = "#0000FF".into();
        compositor.set_system_ui(Some(overlay.clone()));
        let after = render(&mut compositor);
        assert_eq!(clipboard_hits(&compositor, 4), formats);
        assert_eq!(compositor.sysui_textures[2], cached_list);

        // A protected link replaces the swatch and the three color hits with
        // a single host action. No stale F1 or F3 hit survives in the frame.
        overlay.picker_detail = Some(PickerDetail {
            category: "HTTPS link",
            title: "example.org".into(),
            body: "Query hidden in preview".into(),
            caption: "43 B".into(),
            clipboard: Some(Box::new(ClipboardPreview {
                id: 5,
                swatch: None,
                order: None,
                cleaned_link: None,
                json: [false; 2],
                actions: [
                    None,
                    Some((ClipboardAction::Host, "example.org".into())),
                    None,
                ],
                shortcuts: [false, true, false, false, false, false],
            })),
        });
        compositor.set_system_ui(Some(overlay));
        render(&mut compositor);
        assert_eq!(clipboard_hits(&compositor, 5), [ClipboardAction::Host]);
        assert_eq!(compositor.sysui_textures[2], cached_list);
        let mut changed = 0;
        for y in (detail[1] * SCALE) as usize..((detail[1] + detail[3]) * SCALE) as usize {
            for x in (detail[0] * SCALE) as usize..((detail[0] + detail[2]) * SCALE) as usize {
                changed += usize::from(
                    frame_pixel(&before, W as usize, H as usize, x, y)
                        != frame_pixel(&after, W as usize, H as usize, x, y),
                );
            }
        }
        assert!(
            changed > 100,
            "selected detail did not update in the GLES frame"
        );
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

#[test]
fn wayland_launcher_window_detail_updates_at_fractional_scale_without_replacing_list() {
    use crate::backend::compositor_common::{
        dynamic_island::IslandDock, panel_text, system_ui_panel as panel,
    };
    use crate::backend::{
        api::{
            LauncherScope, PickerDetail, ScrollWindow, SearchScope, SearchTabs,
            SystemUiHitTarget as Hit, SystemUiOverlay, SystemUiPicker, SystemUiViewport,
        },
        common_define::WindowId,
    };
    use smithay::backend::renderer::gles::ffi;
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 1440;
    const H: i32 = 1080;
    const SCALE: f32 = 1.5;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let red_texture =
            create_element_texture(&gl, 128, 96, &[240, 20, 30, 255].repeat(128 * 96));
        let blue_texture =
            create_element_texture(&gl, 128, 96, &[20, 30, 240, 255].repeat(128 * 96));
        for (id, texture) in [(1, red_texture), (2, blue_texture)] {
            compositor.install_minimized_snapshot_for_tests(id, texture, 128, 96);
            compositor.minimized_windows.insert(id);
        }
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let tabs = SearchTabs::new(
            SearchScope::Launcher(LauncherScope::Windows),
            W as f32 / SCALE,
            font,
            crate::backend::compositor_font::ui_font_pixel_size(font),
        )
        .unwrap();
        let mut overlay = SystemUiOverlay {
            search_tabs: Some(tabs),
            title: "Launcher".into(),
            query: Some("windows: preview".into()),
            query_prompt: Some("Search"),
            items: vec!["First preview".into(), "Second preview".into()],
            selected: Some(0),
            hint: "Enter focus".into(),
            picker: Some(SystemUiPicker::Launcher),
            scroll: Some(ScrollWindow {
                first: 0,
                visible: 2,
                total: 2,
            }),
            viewport: SystemUiViewport::fullscreen(W, H),
            content_scale: Some(SCALE),
            window_preview: Some(WindowId::from_raw(1)),
            picker_detail: Some(PickerDetail {
                category: "Window",
                title: "Preview".into(),
                body: "Live window content".into(),
                caption: "Workspace 1".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        compositor.set_system_ui(Some(overlay.clone()));
        render(&mut compositor);
        let dims = |slot: usize| {
            compositor.sysui_textures[slot]
                .map_or((0., 0.), |(_, w, h)| (w as f32 / SCALE, h as f32 / SCALE))
        };
        let raw = panel::SectionSizes {
            title: dims(0),
            query: (
                panel_text::field_width(&overlay, dims(1).0, dims(panel_text::TRAILING).0),
                dims(1).1,
            ),
            items: dims(2),
            hint: dims(3),
            row_icons: 0.,
        };
        let viewport = [0., 0., W as f32 / SCALE, H as f32 / SCALE];
        let panes = panel::PickerPanes::new(&overlay, viewport);
        let (width, height) = panes.target_size(&raw, viewport[2], 0.);
        compositor.system_ui_island.advance_with_motion(
            std::time::Instant::now(),
            width,
            height,
            false,
        );
        let first = render(&mut compositor);
        let list = compositor.sysui_textures[2];
        let card = IslandDock::for_bar(None, viewport).contained_rect(width, height, 0.);
        let layout = panes.layout(card, &raw, &overlay, overlay.selected);
        let detail = layout.detail_frame.expect("launcher detail pane");
        for (scope, _, [x, y, w, h]) in tabs.buttons(layout.title) {
            assert_eq!(
                compositor.system_ui_hit_test(
                    f64::from((x + w * 0.5) * SCALE),
                    f64::from((y + h * 0.5) * SCALE),
                ),
                Hit::SearchScope(scope)
            );
        }
        assert_eq!(
            compositor.system_ui_hit_test(
                f64::from((detail[0] + detail[2] * 0.5) * SCALE),
                f64::from((detail[1] + detail[3] * 0.5) * SCALE)
            ),
            Hit::Panel
        );
        let colors = |pixels: &[u8]| {
            let mut result = [0usize; 3];
            for y in (detail[1] * SCALE) as usize..((detail[1] + detail[3]) * SCALE) as usize {
                for x in (detail[0] * SCALE) as usize..((detail[0] + detail[2]) * SCALE) as usize {
                    let p = frame_pixel(pixels, W as usize, H as usize, x, y);
                    result[0] += usize::from(p[0] > 180 && p[1] < 80 && p[2] < 80);
                    result[1] += usize::from(p[1] > 180 && p[0] < 80 && p[2] < 80);
                    result[2] += usize::from(p[2] > 180 && p[0] < 80 && p[1] < 80);
                }
            }
            result
        };
        assert!(
            colors(&first)[0] > 1000,
            "selected window must appear inside detail"
        );
        gl.BindTexture(ffi::TEXTURE_2D, red_texture);
        gl.TexSubImage2D(
            ffi::TEXTURE_2D,
            0,
            0,
            0,
            128,
            96,
            ffi::RGBA,
            ffi::UNSIGNED_BYTE,
            [20u8, 240, 30, 255].repeat(128 * 96).as_ptr().cast(),
        );
        let updated = render(&mut compositor);
        assert!(colors(&updated)[1] > 1000 && colors(&updated)[0] < 100);
        assert_eq!(compositor.sysui_textures[2], list);
        overlay.selected = Some(1);
        overlay.window_preview = Some(WindowId::from_raw(2));
        compositor.set_system_ui(Some(overlay));
        let switched = render(&mut compositor);
        assert!(colors(&switched)[2] > 1000 && colors(&switched)[1] < 100);
        assert_eq!(compositor.sysui_textures[2], list);
        compositor.remove_window(2);
        let removed = render(&mut compositor);
        assert!(
            colors(&removed)[2] < 100,
            "destroyed preview must disappear"
        );
        assert_eq!(compositor.sysui_textures[2], list);
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

#[test]
fn wayland_notice_actions_keep_list_texture_at_fractional_scale() {
    use crate::backend::api::{
        ScrollWindow, SystemUiHitTarget as Hit, SystemUiListViewport, SystemUiOverlay,
        SystemUiViewport,
    };
    use crate::backend::compositor_common::{panel_text, system_ui_panel as panel};
    use panel::notices::{Metrics, NoticeBoard, NoticeButton, NoticeDetail, NoticeRow};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 1920;
    const H: i32 = 1200;
    const SCALE: f32 = 1.5;
    // Exercise the backend's typed overlay contract, independently of the
    // policy layer that builds it from notification history.
    let id = 1;
    let row = NoticeRow {
        id,
        app: "Build".into(),
        title: "Build complete".into(),
        age: "now".into(),
        urgency: 0,
        suppressed: false,
        count: 1,
    };
    let config = crate::config::CONFIG.load();
    let px = crate::backend::compositor_font::ui_font_pixel_size(config.system_ui_font());
    let board = NoticeBoard {
        rows: vec![row.clone()],
        current: Some(NoticeDetail {
            row,
            body: "The workspace is ready for review.".into(),
            actions: vec!["Open".into(), "Later".into()],
            cursor: 0,
            group_size: 1,
            expanded: false,
            quiet: None,
        }),
        metrics: Metrics::new([1280., 800.], px, false, 1).unwrap(),
        searching: false,
        scoped: false,
        grouped: false,
        confirming: false,
        urgent: 0,
        actionable: 1,
        message: String::new(),
    };
    let mut overlay = SystemUiOverlay {
        title: "!  NOTIFICATIONS".into(),
        items: vec!["[Build] Build complete — The workspace is ready for review.".into()],
        selected: Some(0),
        scroll: Some(ScrollWindow {
            first: 0,
            visible: 1,
            total: 1,
        }),
        list_viewport: Some(SystemUiListViewport {
            rows: 1,
            visible_rows: 1,
            fraction: 0.,
        }),
        hint: board.hint(),
        notice_board: Some(Box::new(board)),
        viewport: SystemUiViewport::fullscreen(W, H),
        content_scale: Some(SCALE),
        ..Default::default()
    };
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        compositor.set_system_ui(Some(overlay.clone()));
        render(&mut compositor);
        let dims = |i: usize| {
            compositor.sysui_textures[i]
                .map_or((0., 0.), |(_, w, h)| (w as f32 / SCALE, h as f32 / SCALE))
        };
        let raw = panel::SectionSizes {
            title: dims(0),
            query: (
                panel_text::field_width(&overlay, dims(1).0, dims(panel_text::TRAILING).0),
                dims(1).1,
            ),
            items: dims(2),
            hint: dims(3),
            row_icons: 0.,
        };
        let sizes = panel::visible_section_sizes(raw, overlay.items.len(), overlay.list_viewport);
        let panes = panel::PickerPanes::new(&overlay, [0., 0., 1280., 800.]);
        let (w, h) = panes.target_size(&sizes, 1280., 0.);
        compositor
            .system_ui_island
            .advance_with_motion(std::time::Instant::now(), w, h, false);
        let before = render(&mut compositor);
        let cached = compositor.sysui_textures[2];
        let mut targets = [None, None];
        let mut filter = false;
        let mut sender = false;
        for y in 0..H {
            for x in 0..W {
                match compositor.system_ui_hit_test(x as f64, y as f64) {
                    Hit::Notice(NoticeButton::Actionable) => filter = true,
                    Hit::Notice(NoticeButton::OnlySender(actual)) if actual == id => sender = true,
                    Hit::Notice(NoticeButton::Action(actual, index))
                        if actual == id && index < 2 =>
                    {
                        targets[index].get_or_insert((x, y));
                    }
                    _ => {}
                }
            }
        }
        assert!(filter, "the Actions filter has its own hit region");
        assert!(sender, "the sender filter has its own hit region");
        let (x, y) = targets[0].expect("first action target");
        let (other, _) = targets[1].expect("second action target");
        let mut gap = false;
        for px in x..other {
            gap |= compositor.system_ui_hit_test(px as f64, (y + 5) as f64) == Hit::Panel;
        }
        assert!(gap, "buttons have an inert gutter");
        overlay
            .notice_board
            .as_mut()
            .unwrap()
            .current
            .as_mut()
            .unwrap()
            .cursor = 1;
        compositor.set_system_ui(Some(overlay));
        let after = render(&mut compositor);
        assert_eq!(cached, compositor.sysui_textures[2]);
        assert!(
            before.iter().zip(&after).filter(|(a, b)| a != b).count() > 100,
            "action focus must change pixels"
        );
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Verify the full month texture and the submitted action map together.
#[test]
fn wayland_calendar_buttons_follow_the_submitted_fractional_grid() {
    for overview in [false, true] {
        check_calendar_grid(overview);
    }
}

fn check_calendar_grid(overview: bool) {
    use crate::backend::api::{
        CalendarAction, CalendarGrid, SystemUiHitTarget as Hit, SystemUiOverlay, SystemUiViewport,
    };
    use crate::backend::compositor_common::{dynamic_island::IslandDock, system_ui_panel as panel};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const SCALE: f32 = 1.5;
    let today = chrono::NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
    let anchor = chrono::NaiveDate::from_ymd_opt(2024, 2, 19).unwrap();
    let month = CalendarGrid::new([800., 600.], 18., today, today, Some(anchor), None).unwrap();
    let month = if overview {
        month.show_year([800., 600.], 18., today)
    } else {
        month
    };
    let overlay = SystemUiOverlay {
        items: vec!["Thursday, 29 February 2024 • 12:00".into()],
        calendar: Some(month),
        hint: "Enter  copy".into(),
        viewport: SystemUiViewport::fullscreen(1200, 900),
        content_scale: Some(SCALE),
        ..Default::default()
    };
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 1200, 900, false).unwrap();
        let draw = |c: &mut super::WaylandCompositor| {
            c.force_full_redraw();
            assert!(c.render_frame(&gl, &[], None, false, false, false, None, false));
        };
        compositor.set_system_ui(Some(overlay));
        draw(&mut compositor);
        let dims = |i: usize| {
            let (_, w, h) = compositor.sysui_textures[i].unwrap();
            (w as f32 / SCALE, h as f32 / SCALE)
        };
        let raw = panel::SectionSizes {
            items: dims(2),
            hint: dims(3),
            ..Default::default()
        };
        // Each texture dimension is rounded up to a physical pixel.
        let raster_size = |v: f32| (v * SCALE).ceil() / SCALE;
        assert_eq!(
            raw.items,
            (raster_size(month.width), raster_size(month.height()))
        );
        let (w, h) = panel::target_size(&raw, 800., 0.);
        compositor
            .system_ui_island
            .advance_with_motion(std::time::Instant::now(), w, h, false);
        draw(&mut compositor);
        let frame = IslandDock::for_bar(None, [0., 0., 800., 600.]).contained_rect(w, h, 0.);
        let [left, top] = panel::contents(frame, &raw, 1, None, None).items.unwrap();
        let targets: Vec<_> = if let Some(year) = month.year {
            year.nav()
                .into_iter()
                .chain(year.months(2024).map(|(date, [x, y, w, _])| {
                    (
                        CalendarAction::VisitMonth(date),
                        [x, y, w, year.title_height],
                    )
                }))
                .collect()
        } else {
            month.buttons().collect()
        };
        for (action, [x, y, width, height]) in targets {
            let hit = compositor.system_ui_hit_test(
                f64::from((left + x + width * 0.5) * SCALE),
                f64::from((top + y + height * 0.5) * SCALE),
            );
            assert_eq!(hit, Hit::Calendar(action));
        }
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

#[test]
fn wayland_wallpaper_timeline_uses_the_submitted_footer_at_fractional_scale() {
    use crate::backend::api::{
        SystemUiHitTarget as Hit, SystemUiOverlay, SystemUiViewport, TimelineAction,
        WallpaperTimeline,
    };
    use crate::backend::compositor_common::{dynamic_island::IslandDock, system_ui_panel as panel};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const SCALE: f32 = 1.5;
    let timeline = WallpaperTimeline::new([800., 600.], 18., 7, 420, true, 60).unwrap();
    let mut overlay = SystemUiOverlay {
        title: "Images".into(),
        items: vec!["day.heic".into()],
        wallpaper_timeline: Some(timeline),
        hint: "Preview".into(),
        viewport: SystemUiViewport::fullscreen(1200, 900),
        content_scale: Some(SCALE),
        ..Default::default()
    };
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 1200, 900, false).unwrap();
        let draw = |c: &mut super::WaylandCompositor| {
            c.force_full_redraw();
            assert!(c.render_frame(&gl, &[], None, false, false, false, None, false));
        };
        compositor.set_system_ui(Some(overlay.clone()));
        draw(&mut compositor);
        let dims = |i: usize| {
            let (_, w, h) = compositor.sysui_textures[i].unwrap();
            (w as f32 / SCALE, h as f32 / SCALE)
        };
        let raw = panel::SectionSizes {
            title: dims(0),
            items: dims(2),
            hint: dims(3),
            ..Default::default()
        };
        let (w, h) = panel::target_size(&raw, 800., 0.);
        compositor
            .system_ui_island
            .advance_with_motion(std::time::Instant::now(), w, h, false);
        draw(&mut compositor);
        let frame = IslandDock::for_bar(None, [0., 0., 800., 600.]).contained_rect(w, h, 0.);
        let [left, top] = panel::contents(frame, &raw, 1, None, None).hint.unwrap();
        let point = |action| {
            let [x, y, w, h] = timeline.button(action);
            (
                f64::from((left + x + w * 0.5) * SCALE),
                f64::from((top + y + h * 0.5) * SCALE),
            )
        };
        for action in (0..24)
            .map(TimelineAction::Hour)
            .chain([TimelineAction::Live, TimelineAction::Speed])
        {
            let (x, y) = point(action);
            assert_eq!(
                compositor.system_ui_hit_test(x, y),
                Hit::Timeline(7, action)
            );
        }
        overlay.wallpaper_timeline = None;
        compositor.set_system_ui(Some(overlay));
        draw(&mut compositor);
        let (x, y) = point(TimelineAction::Hour(9));
        assert!(!matches!(
            compositor.system_ui_hit_test(x, y),
            Hit::Timeline(..)
        ));
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Real GLES output uses the same logical tile map at fractional scale.
#[test]
fn wayland_hub_tiles_keep_hits_and_textures_at_fractional_scale() {
    use crate::backend::api::{SystemUiHitTarget as Hit, SystemUiOverlay, SystemUiViewport};
    use crate::backend::compositor_common::system_ui_panel::hub::{HubGrid, Role, Tile};
    use crate::backend::compositor_common::{dynamic_island::IslandDock, system_ui_panel as panel};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const SCALE: f32 = 1.5;
    const W: i32 = 1920;
    const H: i32 = 1200;
    let config = crate::config::CONFIG.load();
    let font = config.system_ui_font();
    let px = crate::backend::compositor_font::ui_font_pixel_size(font);
    // Keep the original shell fixture's full route/control mix and visual
    // indices, but start with the compositor-common data instead of policy.
    let tiles = vec![
        Tile::new(Role::Heading, "Shortcuts", ""),
        Tile::new(Role::Route('A'), "Applications", "search & run"),
        Tile::new(Role::Route('N'), "Notifications", "all clear"),
        Tile::new(Role::Route('D'), "Calendar", "month view"),
        Tile::new(Role::Route('W'), "Wallpaper", "choose image"),
        Tile::new(Role::Route('T'), "Theme", "choose theme"),
        Tile::new(Role::Route('R'), "Remote Control", "choose a computer"),
        Tile::new(Role::Route('U'), "Music", "browse & play"),
        Tile::new(Role::Route('V'), "Video", "browse & watch"),
        Tile::new(Role::Heading, "Quick settings", ""),
        Tile::new(Role::Switch(false), "Night Light", ""),
        Tile::new(Role::Switch(false), "Do Not Disturb", ""),
        Tile::new(Role::Switch(false), "Caffeine", ""),
        Tile::new(Role::Heading, "Sound & display", ""),
        Tile::new(Role::Slider, "Volume", "55%"),
        Tile::new(Role::Slider, "Brightness", "80%"),
        Tile::new(Role::Heading, "Session", ""),
        Tile::new(Role::Session, "Lock Screen", ""),
        Tile::new(Role::Session, "Session…", ""),
    ];
    let grid = HubGrid::build(tiles, [1280., 800.], SCALE, px).expect("room for the hub");
    let grid = std::sync::Arc::new(grid);
    let mut overlay = SystemUiOverlay {
        title: "\u{f1de}  JWM SHELL".into(),
        items: grid.tiles.iter().map(|tile| tile.title.clone()).collect(),
        selected: Some(1),
        hint: "Arrow keys navigate".into(),
        control_center: true,
        query: Some(String::new()),
        query_prompt: Some("Find a control"),
        hub_search_active: true,
        hub_grid: Some(grid.clone()),
        viewport: SystemUiViewport::fullscreen(W, H),
        content_scale: Some(SCALE),
        ..Default::default()
    };
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        compositor.set_system_ui(Some(overlay.clone()));
        render(&mut compositor);
        let dims = |slot: usize| {
            compositor.sysui_textures[slot]
                .map_or((0., 0.), |(_, w, h)| (w as f32 / SCALE, h as f32 / SCALE))
        };
        let raw = panel::SectionSizes {
            title: dims(0),
            query: dims(1),
            items: dims(2),
            hint: dims(3),
            ..Default::default()
        };
        let (width, height) = panel::target_size(&raw, 1280., 0.);
        compositor.system_ui_island.advance_with_motion(
            std::time::Instant::now(),
            width,
            height,
            false,
        );
        let before = render(&mut compositor);
        let cached = compositor.sysui_textures[2];
        let card =
            IslandDock::for_bar(None, [0., 0., 1280., 800.]).contained_rect(width, height, 0.);
        let layout = panel::contents(card, &raw, overlay.items.len(), overlay.selected, None);
        let [qx, qy, qw, qh] = layout.query_field.unwrap();
        assert_eq!(
            compositor.system_ui_hit_test(
                ((qx + qw * 0.5) * SCALE) as f64,
                ((qy + qh * 0.5) * SCALE) as f64,
            ),
            Hit::Query
        );
        let origin = layout.items.unwrap();
        let hit = |x: f32, y: f32| {
            compositor.system_ui_hit_test(
                ((origin[0] + x) * SCALE) as f64,
                ((origin[1] + y) * SCALE) as f64,
            )
        };
        let mut columns = [false; 2];
        let mut first = None;
        for (index, tile) in grid
            .tiles
            .iter()
            .enumerate()
            .filter(|(_, tile)| tile.role != Role::Heading)
        {
            let [x, y, w, h] = tile.rect;
            assert!(matches!(hit(x+w*0.5,y+h*0.5),Hit::Item(actual,_) if actual==index));
            columns[usize::from(x > 0.)] = true;
            if overlay.selected != Some(index) {
                first.get_or_insert(index);
            }
        }
        assert_eq!(columns, [true, true]);
        let left = grid
            .tiles
            .iter()
            .find(|tile| matches!(tile.role, Role::Route(_)))
            .unwrap()
            .rect;
        assert_eq!(
            hit(left[0] + left[2] + 10., left[1] + left[3] * 0.5),
            Hit::Panel
        );
        overlay.selected = first;
        compositor.set_system_ui(Some(overlay));
        let after = render(&mut compositor);
        assert_eq!(compositor.sysui_textures[2], cached);
        assert!(before.chunks_exact(4).any(|pixel| pixel[0] != pixel[2]));
        assert_eq!(before.len(), after.len());
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// A query owns a scheduled frame only while its caret blinks. Moving it
/// within the line reuses every texture. Scrolling retires only slot one.
#[test]
fn wayland_query_caret_wakes_a_settled_panel_and_preserves_fractional_hits() {
    use crate::backend::api::{
        SystemUiHitTarget as Hit, SystemUiOverlay, SystemUiQueryCursor, SystemUiViewport,
    };
    use crate::backend::compositor_common::{
        dynamic_island::IslandDock, panel_text, system_ui_panel as panel,
    };
    use std::time::{Duration, Instant};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const SCALE: f32 = 1.5;
    let query = "Report 中文 ".repeat(20);
    let mut overlay = SystemUiOverlay {
        query: Some(query.clone()),
        query_prompt: Some("Search"),
        items: vec!["Result one".into(), "Result two".into()],
        viewport: SystemUiViewport::fullscreen(900, 600),
        content_scale: Some(SCALE),
        ..Default::default()
    };
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 900, 600, false).unwrap();
        let draw = |c: &mut super::WaylandCompositor| {
            assert!(c.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, c.output_fbo, 900, 600)
        };
        compositor.set_system_ui(Some(overlay.clone()));
        draw(&mut compositor);
        let dims = |i: usize| {
            let (_, w, h) = compositor.sysui_textures[i].unwrap();
            (w as f32 / SCALE, h as f32 / SCALE)
        };
        let raw = panel::SectionSizes {
            query: (
                panel_text::field_width(&overlay, dims(1).0, dims(panel_text::TRAILING).0),
                dims(1).1,
            ),
            items: dims(2),
            ..Default::default()
        };
        let (w, h) = panel::target_size(&raw, 600., 0.);
        compositor
            .system_ui_island
            .advance_with_motion(Instant::now(), w, h, false);
        compositor.force_full_redraw();
        compositor.sysui_caret = Default::default();
        let visible = draw(&mut compositor);
        let cached = compositor.sysui_textures;
        let frame = IslandDock::for_bar(None, [0., 0., 600., 400.]).contained_rect(w, h, 0.);
        let layout = panel::contents(frame, &raw, 2, None, None);
        let [left, top, width, height] = layout.query_field.unwrap();
        let hit = |c: &super::WaylandCompositor, x: f32| {
            c.system_ui_hit_test(
                f64::from(x * SCALE),
                f64::from((top + height * 0.5) * SCALE),
            )
        };
        assert!(matches!(hit(&compositor, left + 4.), Hit::QueryAt(i) if i > 0));
        assert_eq!(
            hit(&compositor, left + width - panel::QUERY_CLEAR_SLOT * 0.5),
            Hit::QueryClear
        );
        assert!(compositor.sysui_caret.next_wakeup(Instant::now()).is_some());
        // Inject an expired first phase without sleeping while holding EGL.
        compositor.clear_needs_render();
        compositor.sysui_caret = Default::default();
        compositor.sysui_caret.paint(
            true,
            Instant::now() - Duration::from_millis(panel::QUERY_CARET_MS as u64 + 10),
        );
        assert!(compositor.needs_render());
        assert_eq!(compositor.next_wakeup(), Some(Duration::ZERO));
        let hidden = draw(&mut compositor);
        assert!(visible != hidden);
        assert!(!compositor.sysui_caret.due(Instant::now()));
        assert_eq!(compositor.sysui_textures, cached);

        overlay.query_cursor = Some(SystemUiQueryCursor {
            anchor: query.len(),
            caret: query.len() - 1,
        });
        compositor.set_system_ui(Some(overlay.clone()));
        draw(&mut compositor);
        assert_eq!(compositor.sysui_textures, cached);
        assert_eq!(compositor.sysui_caret.next_wakeup(Instant::now()), None);
        overlay.query_cursor = Some(SystemUiQueryCursor {
            anchor: query.len(),
            caret: 0,
        });
        compositor.set_system_ui(Some(overlay));
        draw(&mut compositor);
        assert_eq!(hit(&compositor, left + 4.), Hit::QueryAt(0));
        assert_eq!(
            hit(&compositor, left + width - panel::QUERY_CLEAR_SLOT * 0.5),
            Hit::QueryClear
        );
        assert_eq!(compositor.sysui_textures[2..], cached[2..]);
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Fractional list motion reuses the text bitmap, clips the moving rows, and
/// leaves the query, status row and footer at exactly the same screen pixels.
#[test]
fn wayland_fractional_list_moves_pixels_inside_its_viewport_only() {
    use crate::backend::api::{ScrollWindow, SystemUiListViewport, SystemUiOverlay};
    use crate::backend::compositor_common::{dynamic_island::IslandDock, system_ui_panel as panel};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping fractional list render test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 640;
    const H: i32 = 480;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        let mut overlay = SystemUiOverlay {
            title: "Fractional scrolling".into(),
            query: Some("Query stays still".into()),
            query_selected: true,
            items: vec![
                "AAA first row".into(),
                "BBB second row".into(),
                "CCC third row".into(),
                "DDD guard row".into(),
                "Pinned status".into(),
            ],
            selected: Some(0),
            hint: "Footer stays still".into(),
            scroll: Some(ScrollWindow {
                first: 0,
                visible: 3,
                total: 20,
            }),
            list_viewport: Some(SystemUiListViewport {
                rows: 4,
                visible_rows: 3,
                fraction: 0.25,
            }),
            ..Default::default()
        };
        compositor.set_system_ui(Some(overlay.clone()));
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        // Populate real font textures, then settle the opening spring without
        // sleeping or changing process-global animation configuration.
        let _ = render(&mut compositor);
        let dims = |slot: usize| {
            compositor.sysui_textures[slot]
                .map(|(_, w, h)| (w as f32, h as f32))
                .unwrap_or((0.0, 0.0))
        };
        let raw = panel::SectionSizes {
            title: dims(0),
            query: dims(1),
            items: dims(2),
            hint: dims(3),
            row_icons: 0.0,
        };
        let visible = panel::visible_section_sizes(raw, overlay.items.len(), overlay.list_viewport);
        let (width, height) = panel::target_size(&visible, W as f32, 0.0);
        compositor.system_ui_island.advance_with_motion(
            std::time::Instant::now(),
            width,
            height,
            false,
        );
        let viewport = [0.0, 0.0, W as f32, H as f32];
        let rect = IslandDock::for_bar(None, viewport).contained_rect(width, height, 0.0);
        let layout = panel::contents_scrolled(
            rect,
            &raw,
            overlay.items.len(),
            overlay.selected,
            Some(panel::Scroll {
                first: 0,
                visible: 3,
                total: 20,
            }),
            overlay.list_viewport,
        );
        let clip = layout.list_clip.expect("fractional list has a clip");
        let first = render(&mut compositor);
        let text_texture = compositor.sysui_textures[2];
        overlay.list_viewport.as_mut().unwrap().fraction = 0.75;
        compositor.set_system_ui(Some(overlay));
        assert!(
            !compositor.sysui_text_dirty,
            "fraction-only motion reuses rasterized text"
        );
        let second = render(&mut compositor);
        assert_eq!(compositor.sysui_textures[2], text_texture);
        let mut changed_inside = 0;
        let mut changed_outside = 0;
        for y in 0..H as usize {
            for x in clip[0].ceil() as usize..(clip[0] + clip[2]).floor() as usize {
                let changed = frame_pixel(&first, W as usize, H as usize, x, y)
                    != frame_pixel(&second, W as usize, H as usize, x, y);
                if y >= clip[1].floor() as usize && y < (clip[1] + clip[3]).ceil() as usize {
                    // The first row also carries a highlight. Require actual
                    // text motion below it, not only a changing pill height.
                    if y >= (clip[1] + layout.row_height + 2.0).ceil() as usize {
                        changed_inside += usize::from(changed);
                    }
                } else {
                    changed_outside += usize::from(changed);
                }
            }
        }
        assert!(
            changed_inside > 50,
            "fractional scrolling did not move the rendered list ({changed_inside} pixels)"
        );
        assert_eq!(
            changed_outside, 0,
            "scrolling escaped its clip or moved fixed panel sections"
        );
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Sample an actual theme swatch. The lens must not move a clickable card or
/// leave its original colour over the filtered desktop. The dedicated capture
/// view on a deferred route must agree with the sRGB scanout.
#[test]
fn wayland_modal_color_filters_reach_both_scanout_and_capture() {
    use crate::backend::api::{SystemUiOverlay, SystemUiThemeSwatch, SystemUiViewport};
    use crate::backend::compositor_common::system_ui_panel as panel;
    use crate::backend::wayland_udev::color_pipeline::{
        IDENTITY_CTM, OutputColorRegion, OutputToneMapPlan, TransferKind,
    };
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 640;
    const H: i32 = 400;
    let region = OutputColorRegion {
        rect: [0, 0, W, H],
        output_tf: TransferKind::Srgb,
        working_to_output_row_major: IDENTITY_CTM,
        tone_map: OutputToneMapPlan::IDENTITY,
    };
    for linear in [false, true] {
        unsafe {
            let mut c = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
            c.scene_linear_requested = linear;
            c.sync_scene_linear_target(&gl);
            // Even a translucent window must leave the composed lens opaque.
            let pixels = [12u8, 31, 56, 96].repeat((W * H) as usize);
            let tex = create_element_texture(&gl, W, H, &pixels);
            insert_opaque_test_window(&mut c, 1, tex, W as u32, H as u32);
            c.windows.get_mut(&1).unwrap().has_alpha = true;
            let scene = [(1u64, 0, 0, W as u32, H as u32)];
            let swatch = |row, color| SystemUiThemeSwatch {
                row,
                label_width: 46,
                surface: color,
                accent: color,
                ink: color,
                is_current: false,
                is_glass: false,
            };
            c.set_system_ui(Some(SystemUiOverlay {
                title: "Themes".into(),
                items: vec!["Vivid".into(), "Ember".into(), "Neutral".into()],
                theme_swatches: vec![
                    swatch(0, [1., 0., 1., 1.]),
                    swatch(1, [212. / 255., 42. / 255., 18. / 255., 1.]),
                    swatch(2, [128. / 255., 128. / 255., 128. / 255., 1.]),
                ],
                viewport: SystemUiViewport::fullscreen(W, H),
                ..Default::default()
            }));
            let draw = |c: &mut super::WaylandCompositor| {
                c.force_full_redraw();
                let regions = linear.then_some(std::slice::from_ref(&region));
                let safe = c.linear_tail_status().linear_tail_safe();
                assert_eq!(safe, linear);
                assert!(c.render_frame(&gl, &scene, Some(1), safe, false, false, regions, true));
                assert_eq!(
                    matches!(
                        c.capture_view(),
                        super::CompositorCaptureView::Dedicated { .. }
                    ),
                    linear
                );
            };
            draw(&mut c);
            // Settle the spring at the measured card size before sampling.
            let dims = |slot: usize| {
                let (_, w, h) = c.sysui_textures[slot].unwrap();
                (w as f32, h as f32)
            };
            let sizes = panel::SectionSizes {
                title: dims(0),
                items: dims(2),
                ..Default::default()
            };
            let (width, height) = panel::target_size(&sizes, W as f32, 0.);
            c.system_ui_island
                .advance_with_motion(std::time::Instant::now(), width, height, false);
            draw(&mut c);
            let frame = read_fbo_frame(&gl, c.output_fbo, W, H);
            // The linear route may round anti-aliased edges differently.
            // Require an interior pixel with the requested source colour.
            let solid = |rgb: [u8; 4]| {
                let hit = |x, y| frame_pixel(&frame, W as usize, H as usize, x, y) == rgb;
                (2..H as usize - 2)
                    .find_map(|y| {
                        (2..W as usize - 2).find_map(|x| {
                            (hit(x, y)
                                && (y - 2..=y + 2).all(|v| (x - 2..=x + 2).all(|u| hit(u, v))))
                            .then_some((x, y))
                        })
                    })
                    .unwrap_or_else(|| panic!("missing swatch {rgb:?}"))
            };
            let vivid = solid([255, 0, 255, 255]);
            let ember = solid([212, 42, 18, 255]);
            let (gx, gy) = solid([128, 128, 128, 255]);
            for (mode, lens, invert, grayscale, expected) in [
                ("", true, true, false, [0, 255, 0, 255]),
                ("", true, false, true, [73, 73, 73, 255]),
                ("", true, true, true, [182, 182, 182, 255]),
                ("", true, false, false, [255, 0, 255, 255]),
                ("deuteranopia", false, false, false, [212, 65, 102, 255]),
                ("protanopia", false, false, false, [212, 112, 117, 255]),
                ("tritanopia", false, false, false, [212, 43, 0, 255]),
                ("deuteranopia", true, false, false, [212, 65, 102, 255]),
                ("protanopia", true, false, false, [212, 112, 117, 255]),
                ("tritanopia", true, false, false, [212, 43, 0, 255]),
                ("deuteranopia", true, true, false, [43, 190, 153, 255]),
                ("protanopia", true, false, true, [133, 133, 133, 255]),
                ("tritanopia", true, true, true, [179, 179, 179, 255]),
                ("", false, false, false, [255, 0, 255, 255]),
            ] {
                let (x, y) = if mode.is_empty() { vivid } else { ember };
                c.set_mouse_position(x as f32 - 18., y as f32);
                c.set_magnifier(lens);
                c.set_colorblind_mode(mode);
                c.set_invert_colors(invert);
                c.set_grayscale(grayscale);
                draw(&mut c);
                for fbo in [c.output_fbo, c.capture_readback_fbo().unwrap()] {
                    let frame = read_fbo_frame(&gl, fbo, W, H);
                    assert!(frame.chunks_exact(4).all(|p| p[3] == 255));
                    assert_pixel(
                        frame_pixel(&frame, W as usize, H as usize, x, y),
                        expected,
                        2,
                        "accessible theme swatch",
                    );
                    let gray = if invert { 127 } else { 128 };
                    assert_pixel(
                        frame_pixel(&frame, W as usize, H as usize, gx, gy),
                        [gray, gray, gray, 255],
                        1,
                        "neutral theme swatch",
                    );
                }
            }
            assert!(c.release_gpu_resources(
                &gl,
                super::CompositorOutputTextureOwnership::RawCompositor
            ));
        }
    }
}

/// A locked session on the linear route: the system UI no longer forces the
/// exact-sRGB fallback, so the shield must land ahead of the capture view.
/// Neither the scanout nor a screenshot/recording may show the client, and
/// the shield keeps its themed colour on the linear target.
#[test]
fn wayland_lock_shield_hides_the_scene_from_capture_on_the_linear_route() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping lock capture test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });

    const W: i32 = 320;
    const H: i32 = 200;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        let region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };
        let pixels = [0u8, 255, 0, 255].repeat((W * H) as usize);
        let tex = create_element_texture(&gl, W, H, &pixels);
        insert_opaque_test_window(&mut compositor, 1, tex, W as u32, H as u32);
        let scene = [(1u64, 0, 0, W as u32, H as u32)];

        compositor.set_system_ui(Some(crate::backend::api::SystemUiOverlay {
            title: "Locked".into(),
            locked: true,
            ..Default::default()
        }));
        let status = compositor.linear_tail_status();
        assert!(
            status.linear_tail_safe(),
            "the system UI must not block the linear tail: {:?}",
            status.overlay_blockers
        );
        compositor.force_full_redraw();
        assert!(compositor.render_frame(
            &gl,
            &scene,
            Some(1),
            true,
            false,
            false,
            Some(std::slice::from_ref(&region)),
            true,
        ));
        assert!(matches!(
            compositor.capture_view(),
            super::CompositorCaptureView::Dedicated { .. }
        ));

        let backdrop = crate::backend::compositor_common::ui_theme::palette().lock_backdrop;
        let expected = [
            (backdrop[0] * 255.0).round() as u8,
            (backdrop[1] * 255.0).round() as u8,
            (backdrop[2] * 255.0).round() as u8,
            255,
        ];
        for (label, fbo) in [
            ("scanout", compositor.output_fbo),
            ("capture view", compositor.capture_view_fbo),
        ] {
            let frame = read_fbo_frame(&gl, fbo, W, H);
            let leaked = frame
                .chunks_exact(4)
                .filter(|px| px[1] > 200 && px[0] < 60 && px[2] < 60)
                .count();
            assert_eq!(
                leaked, 0,
                "{label}: {leaked} client pixels show through the lock"
            );
            // A corner, away from the lock card: the themed backdrop, decoded
            // on the way in and re-encoded on the way out.
            assert_pixel(
                frame_pixel(&frame, W as usize, H as usize, 2, 2),
                expected,
                2,
                label,
            );
        }

        gl.DeleteTextures(1, &tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// The DRM-free region-recording veil runs right after the recording capture,
/// which leaves GL_BLEND disabled, and after a scene-linear frame whose last
/// border draw left the border program at `u_scene_linear = 1`. The veil owns
/// both states: it must blend over the frame (not replace it with the scrim)
/// and draw in the encoded domain of output_fbo.
#[test]
fn wayland_recording_veil_blends_after_the_capture_disabled_blending() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping recording veil test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 32;
    const H: i32 = 24;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.recording_region_overlay = Some((8, 8, 16, 8));
        // A scene-linear frame's leftover border domain uniform.
        gl.UseProgram(compositor.border_program);
        gl.Uniform1i(compositor.border_uniforms.scene_linear, 1);
        gl.UseProgram(0);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Viewport(0, 0, W, H);
        gl.ClearColor(1.0, 1.0, 1.0, 1.0);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        // What the recording capture leaves behind.
        gl.Disable(ffi::BLEND);
        let projection = super::ortho(0.0, W as f32, H as f32, 0.0);
        compositor.render_recording_region_overlay(&gl, &projection, false);

        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let outside = frame_pixel(&frame, W as usize, H as usize, 2, 2);
        let inside = frame_pixel(&frame, W as usize, H as usize, 16, 12);
        assert!(
            outside[0] > 100,
            "the scrim replaced the frame outside the crop instead of dimming it: {outside:?}"
        );
        assert!(
            inside[0] > 200,
            "the crop must stay (almost) untouched: {inside:?}"
        );
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// An exposé thumbnail of a transparent `has_alpha` client must show the
/// scrim through it. Drawn with a positive (alpha-forcing) opacity, the
/// window program painted it as an opaque black card.
/// Transfer cues reuse labels while moving the live texture into the painted destination.
#[test]
fn wayland_expose_transfer_paints_shelf_without_rebuilding_labels() {
    use crate::backend::api::TagsGridCell;
    use crate::backend::compositor_common::expose::{TransferCue, shelf::Shelf};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 960;
    const H: i32 = 720;
    let cells = (0..4)
        .map(|i| TagsGridCell {
            tag_index: i,
            output_number: Some(0),
            summary: Default::default(),
            windows: Vec::new(),
            occupied: i == 0,
            urgent: false,
            active: i == 0,
        })
        .collect();
    let shelf =
        std::sync::Arc::new(Shelf::new([0., 0., W as f32, H as f32], cells, 4, 18.).unwrap());
    let destination = shelf.geometry.cells[1].frame;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        compositor.expose_enabled = true;
        compositor.inactive_dim = 1.;
        compositor.inactive_desaturate = 0.;
        compositor.border_enabled = false;
        compositor.shadow_enabled = false;
        let red = create_element_texture(&gl, 32, 24, &[220u8, 30, 40, 255].repeat(32 * 24));
        let blue = create_element_texture(&gl, 32, 24, &[30u8, 50, 220, 255].repeat(32 * 24));
        insert_opaque_test_window(&mut compositor, 1, red, 32, 24);
        insert_opaque_test_window(&mut compositor, 2, blue, 32, 24);
        compositor.set_expose_shelf(Some(shelf));
        compositor.set_expose_mode(
            true,
            vec![
                (1, 50, 50, 320, 240, "Red document".into()),
                (2, 400, 50, 320, 240, "Blue document".into()),
            ],
        );
        compositor.expose_opacity = 1.;
        for entry in &mut compositor.expose_entries {
            entry.current_x = entry.target_x;
            entry.current_y = entry.target_y;
            entry.current_w = entry.target_w;
            entry.current_h = entry.target_h;
        }
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        let before = render(&mut compositor);
        let titles = compositor.expose_title_textures.clone();
        assert_eq!(
            titles.len(),
            9,
            "two titles, four destinations and three interaction hints"
        );
        assert!(titles.iter().all(|slot| slot.0 != 0));
        compositor.set_expose_transfer(Some(TransferCue {
            source: 0,
            target: Some(1),
            pointer: None,
        }));
        let after = render(&mut compositor);
        assert_eq!(titles, compositor.expose_title_textures);
        let [x, y, w, h] = destination;
        let point = ((x + w * 0.5) as usize, (y + h * 0.5) as usize);
        let old = frame_pixel(&before, W as usize, H as usize, point.0, point.1);
        let new = frame_pixel(&after, W as usize, H as usize, point.0, point.1);
        assert_ne!(old, new, "destination receives the live proxy");
        assert!(
            new[0] > new[2] + 40,
            "red source must be visible at its target: {new:?}"
        );
        compositor.set_expose_mode(false, Vec::new());
        assert!(compositor.expose_transfer.is_none());
        assert!(compositor.expose_shelf.is_none());
        gl.DeleteTextures(1, &red);
        gl.DeleteTextures(1, &blue);
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

#[test]
fn wayland_expose_thumbnail_of_a_transparent_window_is_not_black() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping expose alpha test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.inactive_dim = 1.0;
        compositor.inactive_desaturate = 0.0;
        compositor.border_enabled = false;
        compositor.shadow_enabled = false;

        let clear_tex = create_element_texture(&gl, 8, 6, &[0u8, 0, 0, 0].repeat(8 * 6));
        insert_opaque_test_window(&mut compositor, 7, clear_tex, 8, 6);
        if let Some(window) = compositor.windows.get_mut(&7) {
            window.has_alpha = true;
        }
        let scene = [(7u64, 10i32, 20i32, 8u32, 6u32)];
        compositor.expose_active = true;
        compositor.expose_opacity = 1.0;
        compositor.expose_entries = vec![crate::backend::compositor_common::expose::ExposeEntry {
            cell_width: 0.,
            label_size: [0.; 2],
            id: 7,
            title: String::new(),
            orig_x: 10.0,
            orig_y: 20.0,
            orig_w: 8.0,
            orig_h: 6.0,
            target_x: 4.0,
            target_y: 30.0,
            target_w: 12.0,
            target_h: 9.0,
            current_x: 4.0,
            current_y: 30.0,
            current_w: 12.0,
            current_h: 9.0,
            is_hovered: false,
        }];
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &scene, None, false, false, false, None, false));

        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let thumb = frame_pixel(&frame, W as usize, H as usize, 8, 34);
        let (u, v) = (8.5 / W as f32, 34.5 / H as f32);
        let scrim = expose_scrim_pixel_oracle(u, v, 0.85, background_texel(), false);
        assert!(
            thumb[2] > 10 && thumb[2] <= scrim[2],
            "a transparent thumbnail must show the scrim, not black: {thumb:?} (scrim {scrim:?})"
        );

        gl.DeleteTextures(1, &clear_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// Peek spotlights the focused window. An xdg popup (a menu) stacked over it
/// and overlapping it belongs to that window and must stay lit on top, rather
/// than being left under the scrim or hidden behind its parent.
#[test]
fn wayland_peek_keeps_a_popup_over_the_spotlit_window() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping peek popup test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.inactive_dim = 1.0;
        compositor.inactive_desaturate = 0.0;
        compositor.border_enabled = false;
        compositor.shadow_enabled = false;

        let blue = create_element_texture(&gl, 32, 24, &[40u8, 40, 200, 255].repeat(32 * 24));
        let red = create_element_texture(&gl, 8, 8, &[200u8, 40, 40, 255].repeat(64));
        insert_opaque_test_window(&mut compositor, 1, blue, 32, 24);
        let popup = super::XDG_POPUP_WINDOW_ID_PREFIX | 7;
        insert_opaque_test_window(&mut compositor, popup, red, 8, 8);
        compositor.peek_active = true;
        compositor.peek_opacity = 1.0;
        let scene = [(1u64, 0i32, 0i32, 32u32, 24u32), (popup, 8, 8, 8, 8)];
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &scene, Some(1), false, false, false, None, false));

        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 12, 12),
            [200, 40, 40, 255],
            2,
            "the popup rides the spotlight on top of its parent",
        );
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 20, 20),
            [40, 40, 200, 255],
            2,
            "the focused window is spotlit",
        );

        gl.DeleteTextures(1, &blue);
        gl.DeleteTextures(1, &red);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// The monitor lock shade, the MIC chip and the capture hint are compositor
/// drawn and none of them is a KMS element, so each must keep a lone
/// fullscreen client off direct scanout, even with borders disabled (the
/// setting that otherwise leaves nothing else in the way).
#[test]
fn wayland_privacy_cues_block_direct_scanout() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping privacy cue scanout test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 32, 24, false)
            .expect("headless Wayland compositor must initialize");
        compositor.border_enabled = false;
        let rect = crate::backend::api::CompositorRect::new(0.0, 0.0, 32.0, 24.0);

        let shade =
            crate::backend::api::MonitorShade::new(1, 0, 0, 32, 24).expect("a positive-size shade");
        compositor.set_monitor_shades(&[shade]);
        assert_eq!(
            compositor.direct_scanout_block_reason(rect, None, None),
            Some("monitor lock shade requires composition")
        );
        compositor.set_monitor_shades(&[]);

        compositor.mic_indicator_active = true;
        assert_eq!(
            compositor.direct_scanout_block_reason(rect, None, None),
            Some("mic indicator requires composition")
        );
        compositor.mic_indicator_active = false;

        compositor.set_capture_hint(Some("hint".into()));
        assert_eq!(
            compositor.direct_scanout_block_reason(rect, None, None),
            Some("capture hint requires composition")
        );

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// Idle dim is a whole-frame layer. The first frame after it is lifted must
/// repaint everything, even when the only other damage that frame is a small
/// box far away; a partial frame left the dim baked in outside that box.
#[test]
fn wayland_lifting_the_dim_repaints_outside_a_small_damage_box() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping dim removal damage test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 96;
    const H: i32 = 64;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.set_partial_damage(true);
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
        let clean = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let clean_px = frame_pixel(&clean, W as usize, H as usize, 80, 50);

        compositor.set_brightness(0.5);
        assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
        let dimmed = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_ne!(
            frame_pixel(&dimmed, W as usize, H as usize, 80, 50),
            clean_px,
            "the dim frame must dim the probe pixel"
        );

        compositor.set_brightness(1.0);
        compositor
            .dirty_region_tracker
            .mark_dirty(super::dirty_region::DirtyRect::new(0.0, 0.0, 8.0, 8.0));
        assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
        let restored = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&restored, W as usize, H as usize, 80, 50),
            clean_px,
            1,
            "the dim must not survive outside the damage box",
        );

        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// An internalized KMS element (a cursor, a layer surface) that stays put is
/// re-drawn into the retained linear target every frame. A still element
/// stays out of the partial damage box (only a moved element or one with a
/// new content key damages its footprint), and its redraw is scissored to the
/// box. Outside the box the retained target keeps it composited exactly once,
/// so a translucent element is never blended again over its own pixels and
/// does not darken frame after frame. The 8x8 dirty box at the origin
/// deliberately misses the element at (60, 40): that is the case the scissor
/// has to protect.
#[test]
fn wayland_still_translucent_element_is_not_reblended_under_partial_damage() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping still element damage test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 96;
    const H: i32 = 64;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        compositor.set_partial_damage(true);
        let element_tex = create_element_texture(&gl, 4, 4, &[100u8, 20, 20, 128].repeat(16));
        let stage = |compositor: &mut super::WaylandCompositor| {
            compositor.set_external_elements(
                vec![super::ExternalElementVisual {
                    texture: element_tex,
                    owner: None,
                    rect: [60, 40, 4, 4],
                    content_key: 1,
                }],
                false,
            );
        };

        // DeferredHardware: output_fbo is a full blit of the linear target.
        stage(&mut compositor);
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &[], None, true, true, true, None, false));
        let first = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let first_px = frame_pixel(&first, W as usize, H as usize, 61, 41);
        for _ in 0..3 {
            stage(&mut compositor);
            compositor
                .dirty_region_tracker
                .mark_dirty(super::dirty_region::DirtyRect::new(0.0, 0.0, 8.0, 8.0));
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, true, true, true, None, false));
        }
        let later = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&later, W as usize, H as usize, 61, 41),
            first_px,
            1,
            "a still translucent element must not accumulate",
        );

        gl.DeleteTextures(1, &element_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// On the scene-linear routes the KMS planner internalizes the cursor
/// whenever the pointer is on the output. A resting cursor must stay out of
/// every partial box: it is scissored to the box instead, so damage far away
/// stays a small partial repair rather than stretching to the pointer (and
/// usually past the full-redraw cutoff). A moved cursor repaints its old and
/// new rects, and a new image at the same rect (a changed content key)
/// repaints its footprint.
#[test]
fn wayland_resting_cursor_stays_out_of_the_partial_box_and_a_move_repaints_both_rects() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping resting cursor damage test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 320;
    const H: i32 = 200;
    // Far from the content damage, from the resting cursor and from both
    // cursor positions, but inside the box the old code grew to the cursor.
    const SENTINEL: (i32, i32) = (150, 100);
    const RESTING: [i32; 4] = [296, 176, 8, 8];
    const MOVED: [i32; 4] = [296, 120, 8, 8];
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        compositor.set_partial_damage(true);
        // Translucent, so a second blend over retained pixels would show.
        let arrow_tex = create_element_texture(&gl, 8, 8, &[100u8, 20, 20, 128].repeat(64));
        let hand_tex = create_element_texture(&gl, 8, 8, &[20u8, 100, 20, 128].repeat(64));
        let stage = |compositor: &mut super::WaylandCompositor, texture, rect, content_key| {
            compositor.set_external_elements(
                vec![super::ExternalElementVisual {
                    texture,
                    owner: None,
                    rect,
                    content_key,
                }],
                true,
            );
        };
        // DeferredHardware: output_fbo is a full blit of the retained linear
        // target, so whatever the frame did not repaint there shows as is.
        let frame = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, true, true, true, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        let px = |frame: &[u8], x: i32, y: i32| {
            frame_pixel(frame, W as usize, H as usize, x as usize, y as usize)
        };
        // Paint a sentinel into the retained linear target. Only a pass that
        // repaints its pixels can remove it.
        let paint_sentinel = |compositor: &super::WaylandCompositor| {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.linear_fbo);
            gl.Enable(ffi::SCISSOR_TEST);
            gl.Scissor(SENTINEL.0, H - SENTINEL.1 - 4, 4, 4);
            gl.ClearColor(0.0, 1.0, 0.0, 1.0);
            gl.Clear(ffi::COLOR_BUFFER_BIT);
            gl.Disable(ffi::SCISSOR_TEST);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
        };
        let content_damage = |compositor: &mut super::WaylandCompositor, x: f32, y: f32| {
            compositor
                .dirty_region_tracker
                .mark_dirty(super::dirty_region::DirtyRect::new(x, y, 8.0, 8.0));
        };
        let sentinel = [0, 255, 0, 255];

        // Frame 1 is the full transition frame after enabling partial repair.
        stage(&mut compositor, arrow_tex, RESTING, 1);
        let first = frame(&mut compositor);
        let background = px(&first, MOVED[0] + 3, MOVED[1] + 3);
        let arrow = px(&first, RESTING[0] + 3, RESTING[1] + 3);
        assert_ne!(arrow, background, "the cursor must be drawn");

        // Frame 2: a caret blinks in the top-left corner while the cursor
        // rests in the bottom-right one. Before the fix the box spanned both
        // (past 70% of the screen, so a full redraw) and cleared the sentinel.
        paint_sentinel(&compositor);
        stage(&mut compositor, arrow_tex, RESTING, 1);
        content_damage(&mut compositor, 0.0, 0.0);
        let resting = frame(&mut compositor);
        assert_pixel(
            px(&resting, SENTINEL.0 + 1, SENTINEL.1 + 1),
            sentinel,
            0,
            "the partial box must not grow to the resting cursor",
        );
        assert_pixel(
            px(&resting, RESTING[0] + 3, RESTING[1] + 3),
            arrow,
            1,
            "a resting cursor outside the box is neither lost nor blended again",
        );

        // Frame 3: only the cursor moves. Its old rect shows the background
        // again, its new rect shows it exactly once, and nothing else is
        // repainted.
        stage(&mut compositor, arrow_tex, MOVED, 1);
        let moved = frame(&mut compositor);
        assert_pixel(
            px(&moved, RESTING[0] + 3, RESTING[1] + 3),
            background,
            1,
            "the old cursor rect must be repaired, not ghosted",
        );
        assert_pixel(
            px(&moved, MOVED[0] + 3, MOVED[1] + 3),
            arrow,
            1,
            "the cursor must be drawn once at its new rect",
        );
        assert_pixel(
            px(&moved, SENTINEL.0 + 1, SENTINEL.1 + 1),
            sentinel,
            0,
            "a cursor move repaints only the cursor's rects",
        );

        // Frame 4: the cursor changes shape at the same rect while unrelated
        // damage keeps the frame partial. The new content key damages the
        // footprint, so the new image replaces the old one.
        stage(&mut compositor, hand_tex, MOVED, 2);
        content_damage(&mut compositor, 280.0, 20.0);
        let reshaped = frame(&mut compositor);
        assert_pixel(
            px(&reshaped, SENTINEL.0 + 1, SENTINEL.1 + 1),
            sentinel,
            0,
            "the reshape frame must stay a partial one",
        );
        let hand = px(&reshaped, MOVED[0] + 3, MOVED[1] + 3);
        assert_ne!(hand, arrow, "a new cursor image must not leave the old one");
        // The same staging on a full frame is the reference.
        compositor.force_full_damage_next = true;
        stage(&mut compositor, hand_tex, MOVED, 2);
        let full = frame(&mut compositor);
        assert_pixel(
            hand,
            px(&full, MOVED[0] + 3, MOVED[1] + 3),
            1,
            "a partial reshape must draw what a full frame draws",
        );

        gl.DeleteTextures(1, &arrow_tex);
        gl.DeleteTextures(1, &hand_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// Raising a window without moving anything changes which pixels win where
/// two windows overlap. A partial frame must damage the restacked span, even
/// when the only content damage that frame is a commit far away.
#[test]
fn wayland_restack_without_moves_repaints_the_overlap() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping restack damage test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 200;
    const H: i32 = 120;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.shadow_enabled = false;
        compositor.border_enabled = false;
        compositor.inactive_opacity = 1.0;
        compositor.active_opacity = 1.0;
        compositor.inactive_dim = 1.0;
        compositor.set_partial_damage(true);
        let red = create_element_texture(&gl, 40, 40, &[255u8, 0, 0, 255].repeat(1600));
        let green = create_element_texture(&gl, 40, 40, &[0u8, 255, 0, 255].repeat(1600));
        let blue = create_element_texture(&gl, 10, 10, &[0u8, 0, 255, 255].repeat(100));
        insert_opaque_test_window(&mut compositor, 1, red, 40, 40);
        insert_opaque_test_window(&mut compositor, 2, green, 40, 40);
        insert_opaque_test_window(&mut compositor, 3, blue, 10, 10);
        let a = (1u64, 0i32, 0i32, 40u32, 40u32);
        let b = (2u64, 20i32, 20i32, 40u32, 40u32);
        let c = (3u64, 170i32, 100i32, 10u32, 10u32);

        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &[a, b, c], None, false, false, false, None, false));
        let before = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let px = frame_pixel(&before, W as usize, H as usize, 30, 30);
        assert!(px[1] > 200 && px[0] < 80, "B starts on top: {px:?}");

        // Raise A without moving anything; C commits far away.
        compositor.content_dirty_ids.insert(3);
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &[b, a, c], None, false, false, false, None, false));
        let after = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let px = frame_pixel(&after, W as usize, H as usize, 30, 30);
        assert!(
            px[0] > 200 && px[1] < 80,
            "the raised A must win the overlap: {px:?}"
        );

        for tex in [red, green, blue] {
            gl.DeleteTextures(1, &tex);
        }
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// Idle dim must darken by the same amount on every route. The legacy route
/// multiplies encoded sRGB; the deferred hardware route hands output_fbo to a
/// CRTC LUT as linear light, so it must hold the linear value of that same
/// encoded dim, and the capture view must be dimmed exactly once.
#[test]
fn wayland_deferred_hardware_dim_matches_the_encoded_dim() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping deferred dim test");
        return;
    };
    use crate::backend::wayland_udev::color_pipeline::TransferKind;
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.shadow_enabled = false;
        compositor.border_enabled = false;
        compositor.inactive_opacity = 1.0;
        compositor.inactive_dim = 1.0;
        let tex =
            create_element_texture(&gl, W, H, &[200u8, 200, 200, 255].repeat((W * H) as usize));
        insert_opaque_test_window(&mut compositor, 1, tex, W as u32, H as u32);
        let scene = [(1u64, 0i32, 0i32, W as u32, H as u32)];
        compositor.set_brightness(0.5);

        // Legacy encoded route: 200 * 0.5 = 100 encoded.
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &scene, None, false, false, false, None, false));
        let legacy = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&legacy, W as usize, H as usize, 32, 24),
            [100, 100, 100, 255],
            2,
            "legacy encoded dim",
        );

        // DeferredHardware: output_fbo holds linear light for the CRTC LUT.
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        compositor.force_full_redraw();
        assert!(compositor.render_frame(&gl, &scene, None, true, true, true, None, true));
        let deferred = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        let expected = (TransferKind::Srgb.inverse(100.0 / 255.0) * 255.0).round() as u8;
        assert_pixel(
            frame_pixel(&deferred, W as usize, H as usize, 32, 24),
            [expected, expected, expected, 255],
            2,
            "the LUT input carries the linear value of the encoded dim",
        );
        let view = read_fbo_frame(&gl, compositor.capture_view_fbo, W, H);
        assert_pixel(
            frame_pixel(&view, W as usize, H as usize, 32, 24),
            [100, 100, 100, 255],
            2,
            "the capture view is dimmed exactly once",
        );

        gl.DeleteTextures(1, &tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// The wallpaper lands in the encoded output_fbo ahead of the scene-linear
/// decode pass, so it must draw with the window program in the encoded
/// domain on every frame. The deferred route ends a frame with that program
/// still at `u_scene_linear = 1`; a wallpaper inheriting it was decoded twice
/// from the second frame on (a 0.5 grey fell to about 0.037 linear instead
/// of 0.214).
#[test]
fn wayland_wallpaper_keeps_its_value_on_the_second_scene_linear_frame() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping scene-linear wallpaper test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        compositor.inactive_dim = 1.0;
        compositor.inactive_desaturate = 0.0;
        compositor.shadow_enabled = false;
        compositor.border_enabled = false;
        let grey = create_element_texture(&gl, 4, 4, &[128u8, 128, 128, 255].repeat(16));
        compositor.wallpaper_texture = Some(grey);
        compositor.wallpaper_img_w = 4;
        compositor.wallpaper_img_h = 4;
        compositor.wallpaper_mode =
            crate::backend::compositor_common::wallpaper::WallpaperMode::Stretch;
        // A window drawn on the linear route leaves the window program in
        // the linear domain at the end of the frame.
        let win_tex = create_element_texture(&gl, 8, 6, &[40u8, 40, 200, 255].repeat(8 * 6));
        insert_opaque_test_window(&mut compositor, 7, win_tex, 8, 6);
        let scene = [(7u64, 10i32, 20i32, 8u32, 6u32)];

        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        let region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };
        let mut wallpaper_px = Vec::new();
        for _ in 0..2 {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(
                &gl,
                &scene,
                None,
                true,
                false,
                false,
                Some(std::slice::from_ref(&region)),
                false,
            ));
            let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            wallpaper_px.push(frame_pixel(&frame, W as usize, H as usize, 48, 8));
        }
        // sRGB region delivery re-encodes the decoded wallpaper: 128 in,
        // 128 out, on the first frame and every one after it.
        assert_pixel(wallpaper_px[0], [128, 128, 128, 255], 2, "first frame");
        assert_pixel(
            wallpaper_px[1],
            wallpaper_px[0],
            1,
            "the second frame must not decode the wallpaper twice",
        );

        compositor.wallpaper_texture = None;
        gl.DeleteTextures(1, &grey);
        gl.DeleteTextures(1, &win_tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

#[test]
fn wayland_class_exclusions_cover_late_identity_and_live_or_minimized_rule_reload() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    unsafe {
        let mut c = super::WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        c.fading_enabled = true;
        c.window_animation_enabled = true;
        c.window_animation_scale = 0.75;
        c.ripple_on_open_enabled = true;
        c.particle_effects_enabled = true;
        c.fade_exclude = crate::config::Config::default()
            .behavior()
            .fade_exclude
            .clone();

        let im = super::IME_POPUP_WINDOW_ID_PREFIX | 1;
        c.add_window(im);
        assert!(c.windows[&im].ripple_active);
        assert_eq!(c.windows[&im].fade_opacity, 0.0);
        c.set_window_class(im, "Fcitx5", false);
        let popup = &c.windows[&im];
        assert_eq!((popup.fade_opacity, popup.anim_scale), (1.0, 1.0));
        assert!(!popup.ripple_active);
        c.prev_scene.push((im, 0, 0, 20, 15));
        c.remove_window(im);
        assert!(c.particle_systems.is_empty());
        assert_eq!(c.windows[&im].anim_scale_target, 1.0);
        c.tick_fades(0.01);
        assert!(!c.windows.contains_key(&im));

        // An explicit empty list opts the same class back into effects.
        c.fade_exclude.clear();
        c.add_window(im);
        c.set_window_class(im, "Fcitx5", false);
        assert!(c.windows[&im].ripple_active);
        assert_eq!(c.windows[&im].anim_scale, 0.75);
        c.remove_window(im);
        assert_eq!(c.particle_systems.len(), 1);
        c.tick_fades(0.01);

        c.add_window(2);
        c.set_window_class(2, "jwm-shell-left", true);
        assert!(!c.windows[&2].ripple_active);
        for id in [3, 4] {
            c.add_window(id);
            c.set_window_class(id, "Editor", false);
        }
        assert!(c.take_live_window_preserving_metadata(4).is_some());
        c.fade_exclude = vec!["editor".into()];
        c.scale_rules = super::WaylandCompositor::parse_scale_rules(&["75:Editor".into()]);
        c.opacity_rules = super::WaylandCompositor::parse_opacity_rules(&["50:Editor".into()]);
        c.corner_radius_rules =
            super::WaylandCompositor::parse_corner_radius_rules(&["7:Editor".into()]);
        c.reapply_window_rules();
        c.add_window(4);
        for id in [3, 4] {
            let window = &c.windows[&id];
            assert_eq!((window.fade_opacity, window.anim_scale), (1.0, 1.0));
            assert!(!window.ripple_active);
            assert_eq!(window.scale, 0.75);
            assert_eq!(window.opacity_override, Some(0.5));
            assert_eq!(window.corner_radius_override, Some(7.0));
        }
        c.set_window_class(3, "", false);
        assert_eq!(c.windows[&3].scale, 1.0);
        assert_eq!(c.windows[&3].opacity_override, None);
        c.scale_rules.clear();
        c.opacity_rules.clear();
        c.corner_radius_rules.clear();
        c.reapply_window_rules();
        assert_eq!(c.windows[&4].scale, 1.0);
        assert_eq!(c.windows[&4].opacity_override, None);
        assert_eq!(c.windows[&4].corner_radius_override, None);

        // The native viewer can reach the scene first as read-only. Once
        // scoped, settle just the opening transition, including late identity.
        let viewer = 5;
        c.scale_rules =
            super::WaylandCompositor::parse_scale_rules(&["75:jwm-remote-pointer".into()]);
        c.opacity_rules =
            super::WaylandCompositor::parse_opacity_rules(&["50:jwm-remote-pointer".into()]);
        c.add_window(viewer);
        c.set_window_class(viewer, "jwm-remote-readonly", false);
        c.set_window_class(viewer, "jwm-remote-pointer", false);
        assert!(c.windows[&viewer].ripple_active);
        c.finish_window_open(viewer);
        let window = &c.windows[&viewer];
        assert_eq!((window.fade_opacity, window.anim_scale), (1.0, 1.0));
        assert!(!window.ripple_active);
        assert_eq!(window.scale, 0.75);
        assert_eq!(window.opacity_override, Some(0.5));
        c.remove_window(viewer);
        c.finish_window_open(viewer);
        assert!(c.windows[&viewer].fading_out);
        assert_eq!(c.windows[&viewer].anim_scale_target, 0.75);

        assert!(
            c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Closed windows must leave the subpixel manager when they are retired, on
/// the live path and on the path for an entry that is already gone. The
/// manager's size cap is only a backstop.
#[test]
fn wayland_retired_windows_leave_the_subpixel_manager() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping subpixel retirement test");
        return;
    };
    use super::subpixel_render::SubpixelMode;
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 32, 24, false)
            .expect("headless Wayland compositor must initialize");
        let tex = create_element_texture(&gl, 4, 4, &[40u8, 40, 200, 255].repeat(16));
        insert_opaque_test_window(&mut compositor, 7, tex, 4, 4);
        compositor.set_window_class(7, "kitty", false);
        assert_eq!(
            compositor.subpixel_mgr.get_subpixel_mode(7),
            SubpixelMode::RGB
        );

        // Live path: the WindowState stays for the close fade.
        compositor.remove_window(7);
        assert!(
            compositor
                .windows
                .get(&7)
                .is_some_and(|window| window.fading_out)
        );
        assert_eq!(
            compositor.subpixel_mgr.get_subpixel_mode(7),
            SubpixelMode::None
        );

        // Already-gone path: no WindowState left to retire.
        compositor.subpixel_mgr.register_window(9, "kitty");
        compositor.remove_window(9);
        assert_eq!(
            compositor.subpixel_mgr.get_subpixel_mode(9),
            SubpixelMode::None
        );

        compositor.windows.clear();
        gl.DeleteTextures(1, &tex);
        assert!(compositor.release_gpu_resources(
            &gl,
            super::CompositorOutputTextureOwnership::RawCompositor,
        ));
    }
}

/// On a HiDPI output the KMS planner stages a layer surface or a drag icon
/// into a texture of the tree's physical size. The composite must draw the
/// tree at the output scale it was built for: through a scale-1 damage
/// tracker Smithay drew each surface at its logical size, so at scale 2 a
/// bar filled only the top-left quarter of its texture, and the compositor
/// stretched that texture, mostly transparent, over the bar's whole strip.
#[cfg(feature = "backend-wayland-udev")]
#[test]
fn wayland_kms_staged_buffer_covers_its_texture_at_every_scale() {
    let Some(mut headless) = HeadlessSmithayGles::new() else {
        eprintln!("headless Smithay GLES unavailable - skipping KMS staging scale test");
        return;
    };
    // (output scale, client buffer scale): a scale-1 output, a scale-2 output
    // with a buffer_scale=2 client, and a fractional output downsampling it.
    for (scale, buffer_scale) in [(1.0, 1), (2.0, 2), (1.5, 2)] {
        let (size, rgba) =
            crate::backend::wayland_udev::backend::composite_scaled_buffer_for_tests(
                &mut headless.renderer,
                (20, 6),
                buffer_scale,
                scale,
            )
            .unwrap_or_else(|| panic!("staging at scale {scale} must composite"));
        assert_eq!(size, ((20.0 * scale) as i32, (6.0 * scale) as i32));
        assert_eq!(rgba.len(), (size.0 * size.1 * 4) as usize);
        for (texel, pixel) in rgba.chunks_exact(4).enumerate() {
            let (x, y) = (texel as i32 % size.0, texel as i32 / size.0);
            assert_eq!(
                pixel,
                [255, 0, 0, 255],
                "scale {scale}: texel ({x}, {y}) of the {size:?} texture must be covered"
            );
        }
    }
}

/// The synthesised recording pointer is clipped to the canvas. Once a region
/// reshaped mid-recording is letterboxed, a pointer outside the region maps
/// into a bar, and without the clip the arrow was painted there, tracking
/// pointer activity outside the recorded area. The part of an arrow reaching
/// into the canvas still shows, and the scene's scissor state, enabled or
/// not, is put back afterwards.
#[test]
fn wayland_recording_cursor_stays_out_of_the_letterbox_bars() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping recording cursor clip test");
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    // Recorded at 160x90, then the region was narrowed to 80x90: the canvas
    // stays 160x90 and shows the region between two 40-pixel bars.
    const W: i32 = 160;
    const H: i32 = 90;
    const CANVAS_LEFT: usize = 40;
    const GREY: [u8; 4] = [128, 128, 128, 255];
    const FILL: [u8; 4] = [250, 250, 250, 255];
    unsafe {
        let program = super::shader_cache::ShaderCache::compile_program(
            &gl,
            super::recording::RECORDING_QUAD_VERTEX,
            super::recording::RECORDING_CURSOR_FRAGMENT,
        )
        .unwrap_or_else(|error| panic!("recording cursor shader failed to link: {error}"));
        let recording = super::recording::RecordingState::letterboxed_for_tests(
            (W as u32, H as u32),
            (W as u32, H as u32),
            (0, 0, 80, 90),
            program,
        );
        let (fbo, texture) = super::create_fbo_texture(&gl, W as u32, H as u32);

        // Draw the arrow for `pointer` over a grey target, with the scene's
        // scissor `enabled` or not at `scissor_box`. Returns the frame and the
        // scissor state the draw left behind.
        let draw = |pointer: (f32, f32), enabled: bool, scissor_box: [i32; 4]| {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
            gl.Viewport(0, 0, W, H);
            gl.Disable(ffi::SCISSOR_TEST);
            gl.ClearColor(128.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0, 1.0);
            gl.Clear(ffi::COLOR_BUFFER_BIT);
            gl.Scissor(
                scissor_box[0],
                scissor_box[1],
                scissor_box[2],
                scissor_box[3],
            );
            if enabled {
                gl.Enable(ffi::SCISSOR_TEST);
            }
            recording.draw_cursor_for_tests(&gl, pointer);
            let still_enabled = gl.IsEnabled(ffi::SCISSOR_TEST) != ffi::FALSE;
            let mut box_after = [0; 4];
            gl.GetIntegerv(ffi::SCISSOR_BOX, box_after.as_mut_ptr());
            gl.Disable(ffi::SCISSOR_TEST);
            let frame = read_fbo_frame(&gl, fbo, W, H);
            (frame, still_enabled, box_after)
        };
        let px =
            |frame: &[u8], x: usize, y: usize| frame_pixel(frame, W as usize, H as usize, x, y);

        // Inside the region the arrow is drawn, its tip on the pointer's
        // canvas pixel (the region starts at the bar's edge).
        let unrelated_box = [5, 6, 7, 8];
        let (inside, enabled, scissor_box) = draw((10.0, 20.0), false, unrelated_box);
        assert_pixel(px(&inside, CANVAS_LEFT + 10, 20), FILL, 0, "arrow tip");
        assert!(!enabled, "a disabled scene scissor must stay disabled");
        assert_eq!(scissor_box, unrelated_box, "the scene's scissor box");

        // Left of the region the whole arrow maps into the left bar, which
        // must stay untouched. The scene's full-frame scissor would not stop
        // it; only the canvas clip does.
        let full_frame = [0, 0, W, H];
        let (outside, enabled, scissor_box) = draw((-30.0, 20.0), true, full_frame);
        for y in 0..H as usize {
            for x in 0..W as usize {
                assert_pixel(
                    px(&outside, x, y),
                    GREY,
                    0,
                    &format!("pixel ({x}, {y}) of an arrow in the bar"),
                );
            }
        }
        assert!(enabled, "an enabled scene scissor must stay enabled");
        assert_eq!(scissor_box, full_frame, "the scene's scissor box");

        // An arrow straddling the canvas edge keeps its part inside: its
        // eleven-pixel-wide row 10 is cut at the bar's edge.
        let (straddling, _, _) = draw((-5.0, 20.0), false, unrelated_box);
        for x in CANVAS_LEFT - 5..CANVAS_LEFT {
            assert_pixel(px(&straddling, x, 30), GREY, 0, "arrow row in the bar");
        }
        for x in CANVAS_LEFT..CANVAS_LEFT + 6 {
            assert_pixel(px(&straddling, x, 30), FILL, 0, "arrow row in the canvas");
        }

        gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
        gl.DeleteFramebuffers(1, &fbo);
        gl.DeleteTextures(1, &texture);
        gl.DeleteProgram(program);
    }
}

/// Exercise the production two-level blur with deliberately disjoint
/// uniform namespaces. Shader compilation/resource construction uses the
/// isolated EGL context; uniform queries/uploads are deterministic probes.
#[test]
fn wayland_blur_uploads_uniforms_owned_by_the_current_program() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    use std::cell::{Cell, RefCell};
    thread_local! {
        static CURRENT: Cell<u32> = const { Cell::new(0) };
        static WRONG: RefCell<Vec<(u32, i32)>> = const { RefCell::new(Vec::new()) };
    }
    fn record(location: i32) {
        CURRENT.with(|current| {
            let program = current.get();
            if location != program as i32 {
                WRONG.with(|wrong| wrong.borrow_mut().push((program, location)));
            }
        });
    }
    unsafe extern "system" fn get_uniform(program: u32, _: *const i8) -> i32 {
        program as i32
    }
    unsafe extern "system" fn use_program(program: u32) {
        CURRENT.with(|current| current.set(program));
    }
    unsafe extern "system" fn uniform4(location: i32, _: f32, _: f32, _: f32, _: f32) {
        record(location);
    }
    unsafe extern "system" fn uniform2(location: i32, _: f32, _: f32) {
        record(location);
    }
    unsafe extern "system" fn uniform1(location: i32, _: i32) {
        record(location);
    }
    unsafe extern "system" fn matrix4(location: i32, _: i32, _: u8, _: *const f32) {
        record(location);
    }
    unsafe extern "system" fn draw(_: u32, _: i32, _: i32) {}
    let gl = ffi::Gles2::load_with(|symbol| match symbol {
        "glGetUniformLocation" => get_uniform as *const c_void,
        "glUseProgram" => use_program as *const c_void,
        "glUniform4f" => uniform4 as *const c_void,
        "glUniform2f" => uniform2 as *const c_void,
        "glUniform1i" => uniform1 as *const c_void,
        "glUniformMatrix4fv" => matrix4 as *const c_void,
        "glDrawArrays" => draw as *const c_void,
        _ => egl::get_proc_address(symbol) as *const c_void,
    });
    WRONG.with(|wrong| wrong.borrow_mut().clear());
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 64, 48, false)
            .expect("synthetic compositor must initialize");
        assert!(compositor.blur_fbos.len() >= 2);
        compositor.run_blur_passes_levels(&gl, compositor.scene_texture, None, 2);
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
    WRONG.with(|wrong| {
        assert!(
            wrong.borrow().is_empty(),
            "uniform uploads crossed linked-program namespaces: {:?}",
            *wrong.borrow()
        )
    });
}

/// Exercise the production Kawase -> temporal mix -> history-copy chain with
/// an asymmetric synthetic image. Mixing identical current/history textures
/// must preserve every storage row, irrespective of the consumer's UV convention.
#[test]
fn wayland_temporal_mix_preserves_kawase_rows_and_history() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: u32 = 64;
    const H: u32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W, H, false)
            .expect("headless compositor initializes");
        let mut pixels = Vec::with_capacity((W * H * 4) as usize);
        for row in 0..H {
            let color = if row < H / 2 {
                [230u8, 20, 30, 255]
            } else {
                [10, 40, 220, 255]
            };
            for _ in 0..W {
                pixels.extend_from_slice(&color);
            }
        }
        let source = create_element_texture(&gl, W as i32, H as i32, &pixels);
        gl.Disable(ffi::SCISSOR_TEST);
        compositor.run_blur_passes_levels(&gl, source, None, 2);
        let level = &compositor.blur_fbos[0];
        let (fresh_fbo, fresh_tex, bw, bh) = (
            level.fbo,
            level.texture,
            level.width as i32,
            level.height as i32,
        );
        let expected = read_fbo_frame(&gl, fresh_fbo, bw, bh);
        // Guard against a blank/flat input accidentally making a flip invisible.
        assert_ne!(expected[..4], expected[expected.len() - 4..]);
        for ratio in [0.0, 0.5, 0.8, 1.0] {
            compositor.copy_blur_to_prev_fbo(&gl, fresh_tex);
            for iteration in 0..3 {
                let history = compositor.prev_blur_fbo.unwrap().1;
                let mixed = compositor.run_temporal_mix(&gl, fresh_tex, history, ratio);
                let got = read_fbo_frame(&gl, compositor.temporal_mix_fbo.unwrap().0, bw, bh);
                for (index, (actual, wanted)) in got
                    .chunks_exact(4)
                    .zip(expected.chunks_exact(4))
                    .enumerate()
                {
                    assert_pixel(
                        actual.try_into().unwrap(),
                        wanted.try_into().unwrap(),
                        2,
                        &format!("ratio={ratio} iteration={iteration} pixel={index}"),
                    );
                }
                compositor.copy_blur_to_prev_fbo(&gl, mixed);
            }
        }
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
        gl.DeleteTextures(1, &source);
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Compare the real focused-window tilt branch with the ordinary window
/// branch in a common-linear frame, using only synthetic premultiplied pixels.
#[test]
fn wayland_tilt_preserves_premultiplied_alpha_in_linear_frames() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        compositor.inactive_dim = 1.0;
        compositor.inactive_desaturate = 0.0;
        compositor.active_opacity = 1.0;
        compositor.shadow_enabled = false;
        compositor.border_enabled = false;
        compositor.blur_enabled = false;
        compositor.focus_highlight_enabled = false;
        compositor.scene_linear_requested = true;
        compositor.sync_scene_linear_target(&gl);
        assert_ne!(compositor.linear_fbo, 0);
        let region = crate::backend::wayland_udev::color_pipeline::OutputColorRegion {
            rect: [0, 0, W, H],
            output_tf: crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb,
            working_to_output_row_major: crate::backend::wayland_udev::color_pipeline::IDENTITY_CTM,
            tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
        };
        let scene = [(7u64, 16i32, 12i32, 32u32, 24u32)];
        for (has_alpha, input) in [
            (true, [0u8, 0, 0, 0]),
            (true, [51, 26, 13, 64]),
            (true, [102, 51, 26, 128]),
            (true, [204, 102, 51, 255]),
            (false, [204, 102, 51, 64]),
        ] {
            let texture = create_element_texture(&gl, 4, 4, &input.repeat(16));
            insert_opaque_test_window(&mut compositor, 7, texture, 4, 4);
            compositor.windows.get_mut(&7).unwrap().has_alpha = has_alpha;
            let mut samples = Vec::new();
            for tilted in [false, true] {
                compositor.window_tilt_enabled = tilted;
                compositor.tilt_amount = 0.004;
                compositor.tilt_x = if tilted { 0.002 } else { 0.0 };
                compositor.tilt_y = 0.0;
                // The production target calculation reproduces exactly 0.002.
                compositor.mouse_x = 32.0;
                compositor.mouse_y = 18.0;
                compositor.force_full_redraw();
                assert!(compositor.render_frame(
                    &gl,
                    &scene,
                    Some(7),
                    true,
                    false,
                    false,
                    Some(std::slice::from_ref(&region)),
                    false
                ));
                if tilted {
                    assert!(compositor.tilt_x > 0.001);
                }
                let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
                samples.push(frame_pixel(&frame, W as usize, H as usize, 32, 24));
            }
            // This shallow angle's intentional specular/darkening contribution
            // is below two RGBA8 steps. A transfer applied to premultiplied
            // source RGB produces a much larger discrepancy at partial alpha.
            assert_pixel(
                samples[1],
                samples[0],
                2,
                &format!("alpha={} meaningful={has_alpha}", input[3]),
            );
            compositor.windows.remove(&7);
            gl.DeleteTextures(1, &texture);
        }
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Exercise the real wallpaper draw pass: complementary weights must cover
/// letterbox margins as well as the region where both images overlap.
#[test]
fn wayland_wallpaper_crossfade_fades_fit_margins_and_retires_the_old_texture() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use crate::backend::compositor_common::wallpaper::WallpaperMode;
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let red = create_element_texture(&gl, 4, 4, &[255u8, 0, 0, 255].repeat(16));
        let blue = create_element_texture(&gl, 1, 2, &[0u8, 0, 255, 255].repeat(2));
        compositor.wallpaper_texture = Some(blue);
        compositor.wallpaper_img_w = 1;
        compositor.wallpaper_img_h = 2;
        compositor.wallpaper_mode = WallpaperMode::Fit;
        compositor.old_wallpaper_texture = Some(red);
        compositor.old_wallpaper_img_w = 4;
        compositor.old_wallpaper_img_h = 4;
        compositor.old_wallpaper_mode = WallpaperMode::Fill;
        compositor.wallpaper_crossfade_duration_ms = 20_000;
        compositor.wallpaper_transition_start =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(10));
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Viewport(0, 0, W, H);
        gl.Enable(ffi::BLEND);
        gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);
        gl.Disable(ffi::SCISSOR_TEST);
        gl.ClearColor(0.1, 0.15, 0.25, 1.0);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        let projection = super::ortho(0.0, W as f32, H as f32, 0.0);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        compositor.render_wallpaper(&gl, &projection, None);
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 2, 24),
            [128, 0, 0, 255],
            3,
            "Fit margin fades instead of retaining opaque old image",
        );
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 32, 24),
            [128, 0, 128, 255],
            3,
            "midpoint does not dim",
        );
        let mut dst = 0;
        gl.GetIntegerv(ffi::BLEND_DST_RGB, &mut dst);
        assert_eq!(dst, ffi::ONE_MINUS_SRC_ALPHA as i32);
        // RGBA8 clamps an incorrect additive alpha sum to one and would hide
        // the bug. Exercise the same production pass against a float target.
        let (mut float_texture, mut float_fbo) = (0, 0);
        gl.GenTextures(1, &mut float_texture);
        gl.BindTexture(ffi::TEXTURE_2D, float_texture);
        gl.TexImage2D(
            ffi::TEXTURE_2D,
            0,
            ffi::RGBA16F as i32,
            W,
            H,
            0,
            ffi::RGBA,
            ffi::FLOAT,
            std::ptr::null(),
        );
        gl.TexParameteri(
            ffi::TEXTURE_2D,
            ffi::TEXTURE_MIN_FILTER,
            ffi::NEAREST as i32,
        );
        gl.TexParameteri(
            ffi::TEXTURE_2D,
            ffi::TEXTURE_MAG_FILTER,
            ffi::NEAREST as i32,
        );
        gl.GenFramebuffers(1, &mut float_fbo);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, float_fbo);
        gl.FramebufferTexture2D(
            ffi::FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            float_texture,
            0,
        );
        assert_eq!(
            gl.CheckFramebufferStatus(ffi::FRAMEBUFFER),
            ffi::FRAMEBUFFER_COMPLETE
        );
        compositor.render_wallpaper(&gl, &projection, None);
        let mut float_pixel = [0.0f32; 4];
        gl.ReadPixels(
            W / 2,
            H / 2,
            1,
            1,
            ffi::RGBA,
            ffi::FLOAT,
            float_pixel.as_mut_ptr().cast(),
        );
        assert!((float_pixel[0] - 0.5).abs() < 0.02, "{float_pixel:?}");
        assert!((float_pixel[2] - 0.5).abs() < 0.02, "{float_pixel:?}");
        assert_eq!(
            float_pixel[3], 1.0,
            "wallpaper alpha stays opaque on RGBA16F"
        );
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
        gl.DeleteFramebuffers(1, &float_fbo);
        gl.DeleteTextures(1, &float_texture);
        compositor.wallpaper_transition_start =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(21));
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        compositor.render_wallpaper(&gl, &projection, None);
        assert!(compositor.wallpaper_transition_start.is_none());
        assert_eq!(gl.IsTexture(red), ffi::FALSE as u8);
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 2, 24),
            [0, 0, 0, 255],
            0,
            "finished Fit margin",
        );
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 32, 24),
            [0, 0, 255, 255],
            0,
            "finished image",
        );
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

#[test]
fn wayland_wallpaper_output_fade_is_independent_and_respects_damage_scissors() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use crate::backend::compositor_common::wallpaper::{WallpaperMode, WallpaperTransition};
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 64;
    const H: i32 = 48;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let red = create_element_texture(&gl, 1, 1, &[255u8, 0, 0, 255]);
        let blue = create_element_texture(&gl, 1, 1, &[0u8, 0, 255, 255]);
        let green = create_element_texture(&gl, 1, 1, &[0u8, 255, 0, 255]);
        compositor.wallpaper_crossfade_duration_ms = 20_000;
        let started = std::time::Instant::now() - std::time::Duration::from_secs(10);
        let monitor = |identity, x, texture, previous| super::MonitorWallpaper {
            identity: Some(identity),
            mon_x: x,
            mon_y: 0,
            mon_w: 32,
            mon_h: 48,
            texture: Some(texture),
            previous,
            mode: WallpaperMode::Stretch,
            requested_mode: WallpaperMode::Stretch,
            img_w: 1,
            img_h: 1,
            current_path: String::new(),
            load_failed: false,
        };
        compositor.monitor_wallpapers = vec![
            monitor(
                1,
                0,
                blue,
                Some(WallpaperTransition {
                    texture: red,
                    mode: WallpaperMode::Stretch,
                    width: 1,
                    height: 1,
                    started,
                }),
            ),
            monitor(2, 32, green, None),
        ];
        assert!(compositor.has_active_animations());
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Viewport(0, 0, W, H);
        gl.Enable(ffi::BLEND);
        gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);
        gl.Disable(ffi::SCISSOR_TEST);
        gl.ClearColor(0.0, 0.0, 0.0, 1.0);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        let projection = super::ortho(0.0, W as f32, H as f32, 0.0);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        compositor.render_wallpaper(&gl, &projection, None);
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 16, 24),
            [128, 0, 128, 255],
            3,
            "left output's independent midpoint",
        );
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 48, 24),
            [0, 255, 0, 255],
            0,
            "right output stays opaque",
        );

        compositor.monitor_wallpapers[1].mon_x = 16;
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        compositor.render_wallpaper(&gl, &projection, None);
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 24, 24),
            [0, 255, 0, 255],
            0,
            "overlapping outputs retain last-writer color without additive brightening",
        );
        compositor.monitor_wallpapers[1].mon_x = 32;

        // Existing pixels outside a tiny repair box must survive both clears
        // and wallpaper layers, including on the other monitor.
        gl.ClearColor(1.0, 1.0, 0.0, 1.0);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        compositor.render_wallpaper(&gl, &projection, Some([8, 8, 8, 8]));
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 12, 36),
            [128, 0, 128, 255],
            3,
            "damaged pixels are repaired",
        );
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 48, 24),
            [255, 255, 0, 255],
            0,
            "other output outside damage is untouched",
        );
        let mut scissor = [0; 4];
        gl.GetIntegerv(ffi::SCISSOR_BOX, scissor.as_mut_ptr());
        assert_eq!(scissor, [8, 8, 8, 8]);
        assert_ne!(gl.IsEnabled(ffi::SCISSOR_TEST), 0);

        // The local fade can target a global wallpaper that is also fading.
        // At p=g=0.5, red local old contributes 1/2, green global old 1/4,
        // and blue global current 1/4. Each texture still has one owner.
        compositor.wallpaper_texture = compositor.monitor_wallpapers[0].texture.take();
        compositor.wallpaper_img_w = 1;
        compositor.wallpaper_img_h = 1;
        compositor.wallpaper_mode = WallpaperMode::Stretch;
        let global_old = create_element_texture(&gl, 1, 1, &[0u8, 255, 0, 255]);
        compositor.old_wallpaper_texture = Some(global_old);
        compositor.old_wallpaper_img_w = 1;
        compositor.old_wallpaper_img_h = 1;
        compositor.old_wallpaper_mode = WallpaperMode::Stretch;
        compositor.wallpaper_transition_start =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(10));
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        compositor.render_wallpaper(&gl, &projection, None);
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 16, 24),
            [128, 64, 64, 255],
            3,
            "output transition targets the complete global transition",
        );
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 48, 24),
            [0, 255, 0, 255],
            0,
            "independent override ignores the global transition",
        );

        // A target without an image fades to the caller's plain background,
        // including its color, then stops scheduling wallpaper frames.
        assert_eq!(compositor.wallpaper_texture.take(), Some(blue));
        gl.DeleteTextures(1, &blue);
        assert_eq!(compositor.old_wallpaper_texture.take(), Some(global_old));
        gl.DeleteTextures(1, &global_old);
        compositor.wallpaper_transition_start = None;
        gl.Disable(ffi::SCISSOR_TEST);
        gl.ClearColor(0.1, 0.15, 0.25, 1.0);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        compositor.render_wallpaper(&gl, &projection, None);
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 16, 24),
            [140, 19, 32, 255],
            3,
            "empty target blends its plain desktop color",
        );
        compositor.monitor_wallpapers[0]
            .previous
            .as_mut()
            .unwrap()
            .started = std::time::Instant::now() - std::time::Duration::from_secs(21);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        gl.Clear(ffi::COLOR_BUFFER_BIT);
        gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
        compositor.render_wallpaper(&gl, &projection, None);
        let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, W as usize, H as usize, 16, 24),
            [26, 38, 64, 255],
            1,
            "empty target has no final-frame color jump",
        );
        assert!(compositor.monitor_wallpapers[0].previous.is_none());
        assert_eq!(gl.IsTexture(red), ffi::FALSE as u8);
        assert!(!compositor.has_active_animations());
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// A cropped live-window filter must match the full chain at the client
/// and leave distant texels untouched. Poison every intermediate level
/// between runs so no tap can silently borrow the previous full-frame result.
#[test]
fn wayland_blur_region_matches_full_passes_on_both_y_orientations() {
    use super::dirty_region::DirtyRect;
    use crate::backend::compositor_common::rules::blur_sampling_margin;
    use smithay::backend::renderer::gles::ffi;
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: u32 = 777;
    const H: u32 = 575;
    let image: Vec<u8> = (0..H)
        .flat_map(|y| {
            (0..W).flat_map(move |x| {
                [
                    (x % 127) as u8,
                    (y % 191) as u8,
                    ((x * 7 + y * 11) % 255) as u8,
                    255,
                ]
            })
        })
        .collect();
    unsafe {
        let mut c = super::WaylandCompositor::new(&gl, W, H, false).unwrap();
        let source = create_element_texture(&gl, W as i32, H as i32, &image);
        gl.Disable(ffi::SCISSOR_TEST);
        let first = &c.blur_fbos[0];
        let read = || read_fbo_frame(&gl, first.fbo, first.width as i32, first.height as i32);
        for depth in 1..=c.blur_fbos.len() {
            c.run_blur_passes_levels(&gl, source, None, depth);
            let full = read();
            for (x, y) in [(-15.5, 3.25), (388.1, 189.5), (711., 527.25)] {
                let rect = DirtyRect::new(x, y, 87.5, 56.75);
                gl.ClearColor(1., 0., 1., 0.);
                for level in &c.blur_fbos {
                    gl.BindFramebuffer(ffi::FRAMEBUFFER, level.fbo);
                    gl.Clear(ffi::COLOR_BUFFER_BIT);
                }
                let footprint = rect.expand(blur_sampling_margin(depth) as f32);
                c.run_blur_passes_levels(&gl, source, Some(footprint), depth);
                assert_eq!(gl.IsEnabled(ffi::SCISSOR_TEST), ffi::FALSE as u8);
                let cropped = read();
                let mut checked = 0;
                let mut untouched = 0;
                // The odd pass count leaves the top row at texture v=0.
                let required = rect.expand(2.);
                for (index, (a, b)) in cropped
                    .chunks_exact(4)
                    .zip(full.chunks_exact(4))
                    .enumerate()
                {
                    let u = (index as u32 % first.width) as f32 + 0.5;
                    let v = (index as u32 / first.width) as f32 + 0.5;
                    if required.contains_point(
                        u * W as f32 / first.width as f32,
                        v * H as f32 / first.height as f32,
                    ) {
                        assert_eq!(a, b, "at {u},{v} for {rect:?}, depth {depth}");
                        checked += 1;
                    }
                    untouched += usize::from(a[3] == 0);
                }
                assert!(checked > 500);
                assert!(
                    untouched > cropped.len() / 4 / 8,
                    "unbounded pass at depth {depth}"
                );
            }
        }
        gl.DeleteTextures(1, &source);
        c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor);
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
    }
}

/// Run X11's actual filter shaders over the same targets. Keeping the source
/// size independent of the destination catches a wrong half-texel offset that
/// a flat-color shader check cannot see.
#[cfg(feature = "x11-backends")]
#[test]
fn wayland_blur_samples_match_x11_at_every_depth() {
    use crate::backend::x11::compositor::{ShaderCache, shaders as x11};
    use smithay::backend::renderer::gles::ffi;
    let Some(headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    let context = &headless.gl;
    let program = |fragment: &str| {
        link(
            context,
            &ShaderCache::prepare_source(x11::BLUR_DOWN_VERTEX, true),
            &ShaderCache::prepare_source(fragment, true),
        )
        .unwrap()
    };
    let down = program(x11::BLUR_DOWN_FRAGMENT);
    let up = program(x11::BLUR_UP_FRAGMENT);
    const W: i32 = 263;
    const H: i32 = 197;
    let image: Vec<u8> = (0..H)
        .flat_map(|y| {
            (0..W).flat_map(move |x| {
                [
                    ((x / 7 % 2) * 255) as u8,
                    ((y / 11 % 2) * 255) as u8,
                    ((x + y) / 5 % 2 * 255) as u8,
                    255,
                ]
            })
        })
        .collect();
    unsafe {
        let mut c = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let source = create_element_texture(&gl, W, H, &image);
        gl.ActiveTexture(ffi::TEXTURE0);
        gl.BindTexture(ffi::TEXTURE_2D, source);
        for filter in [ffi::TEXTURE_MIN_FILTER, ffi::TEXTURE_MAG_FILTER] {
            gl.TexParameteri(ffi::TEXTURE_2D, filter, ffi::LINEAR as i32);
        }
        gl.Disable(ffi::SCISSOR_TEST);
        let read = || {
            let first = &c.blur_fbos[0];
            read_fbo_frame(&gl, first.fbo, first.width as i32, first.height as i32)
        };
        for depth in 1..=c.blur_fbos.len() {
            gl.Disable(ffi::BLEND);
            gl.BindVertexArray(c.quad_vao);
            let mut input = (source, W as f32, H as f32);
            for (index, pass) in (0..depth)
                .map(|i| (i, down))
                .chain((0..depth - 1).rev().map(|i| (i, up)))
            {
                let dst = &c.blur_fbos[index];
                let (w, h) = (dst.width as f32, dst.height as f32);
                gl.BindFramebuffer(ffi::FRAMEBUFFER, dst.fbo);
                gl.Viewport(0, 0, w as i32, h as i32);
                gl.BindTexture(ffi::TEXTURE_2D, input.0);
                context.use_program(Some(pass));
                let u = |name| context.get_uniform_location(pass, name);
                context.uniform_1_i32(u("u_texture").as_ref(), 0);
                context.uniform_4_f32(u("u_rect").as_ref(), 0., 0., w, h);
                context.uniform_matrix_4_f32_slice(
                    u("u_projection").as_ref(),
                    false,
                    &super::ortho(0., w, h, 0.),
                );
                context.uniform_2_f32(u("u_halfpixel").as_ref(), 0.5 / input.1, 0.5 / input.2);
                gl.DrawArrays(ffi::TRIANGLE_STRIP, 0, 4);
                input = (dst.texture, w, h);
            }
            let expected = read();
            assert!(expected.iter().copied().max().unwrap() > 200);
            assert!(expected.chunks_exact(4).any(|p| p[0] > 32 && p[2] > 32));
            c.run_blur_passes_levels(&gl, source, None, depth);
            let actual = read();
            let worst = actual
                .iter()
                .zip(expected)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap();
            assert!(
                worst <= 3,
                "filter depth {depth}, largest channel difference {worst}"
            );
        }
        context.delete_program(up);
        context.delete_program(down);
        gl.DeleteTextures(1, &source);
        c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor);
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
    }
}

#[test]
fn wayland_window_blur_follows_refresh_rate_overlap_and_quality() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use super::{BlurQuality, WaylandCompositor};
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut c = WaylandCompositor::new(&gl, 256, 96, false).unwrap();
        let texture = create_element_texture(&gl, 1, 1, &[20, 20, 20, 255]);
        insert_opaque_test_window(&mut c, 1, texture, 72, 48);
        c.monitors = vec![(0, 0, 0, 128, 96, 1), (1, 128, 0, 128, 96, 1)];
        c.blur_strength_by_hz = WaylandCompositor::parse_blur_strength_by_hz("60:2,120:3.5,144:4");
        c.apply_per_monitor_refresh_rates(&[(0, 120), (1, 180)]);
        c.blur_quality_auto = false;
        c.blur_quality = BlurQuality::Full;
        let levels = |c: &WaylandCompositor, x| {
            c.window_blur_levels(&c.windows[&1], (x, 0, 72, 48), true, false)
        };
        assert_eq!(levels(&c, 88), 3, "mostly on the 120Hz output");
        assert_eq!(levels(&c, 98), 4, "mostly on the 180Hz output");
        c.blur_quality_auto = true;
        c.blur_quality_by_monitor =
            WaylandCompositor::parse_blur_quality_by_monitor("secondary:Reduced");
        assert_eq!(levels(&c, 98), 2);
        c.apply_per_monitor_refresh_rates(&[(0, 60), (1, 120)]);
        assert_eq!(levels(&c, 88), 2, "new primary mode");
        assert_eq!(levels(&c, 98), 1, "new secondary mode and cap");
        c.windows.get_mut(&1).unwrap().is_frosted = true;
        c.frosted_glass_strength = 5;
        assert_eq!(levels(&c, 98), 5, "explicit frost stays stable");
        c.windows.clear();
        gl.DeleteTextures(1, &texture);
        c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor);
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
    }
}

/// Exercise the whole scene rather than just the fragment shader. The
/// striped client behind the glass makes a missing, inverted, stale or
/// over-wide backdrop distinguishable from the plain desktop.
#[test]
fn wayland_blur_shape_and_alpha_follow_the_live_window_stack() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use crate::backend::wayland::shape::Mask;
    use smithay::backend::renderer::gles::ffi;
    use smithay::utils::Rectangle;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut c = super::WaylandCompositor::new(&gl, 128, 96, false).unwrap();
        c.active_opacity = 1.;
        c.inactive_opacity = 1.;
        c.inactive_dim = 1.;
        c.inactive_desaturate = 0.;
        c.window_animation_enabled = false;
        c.border_enabled = false;
        c.shadow_enabled = false;
        c.edge_glow_enabled = false;
        c.temporal_blur_enabled = false;
        c.blur_enabled = false;
        c.blur_strength = 2;
        c.blur_quality_auto = false;
        c.blur_use_frame_extents = true;
        let stripes: Vec<u8> = (0..96)
            .flat_map(|y| {
                (0..128).flat_map(move |x| {
                    let intensity = if x % 2 == 0 { 224 } else { 0 };
                    if y < 48 {
                        [0, 0, intensity, 255]
                    } else {
                        [intensity, 0, 0, 255]
                    }
                })
            })
            .collect();
        let lower = create_element_texture(&gl, 128, 96, &stripes);
        let glass = create_element_texture(&gl, 1, 1, &[0, 0, 0, 0]);
        let marker = create_element_texture(&gl, 1, 1, &[0, 255, 0, 255]);
        let scene = [(1, 0, 0, 128, 96), (2, 8, 8, 112, 80), (3, 112, 72, 8, 8)];
        for ((id, _, _, w, h), tex) in scene.into_iter().zip([lower, glass, marker]) {
            insert_opaque_test_window(&mut c, id, tex, w, h);
        }
        let render_scene = |c: &mut super::WaylandCompositor,
                            scene: &[(u64, i32, i32, u32, u32)]| {
            c.force_full_redraw();
            assert!(c.render_frame(&gl, scene, Some(2), false, false, false, None, false));
            let frame = read_fbo_frame(&gl, c.output_fbo, 128, 96);
            move |x, y| frame_pixel(&frame, 128, 96, x, y)
        };
        let render = |c: &mut super::WaylandCompositor| render_scene(c, &scene);
        let blue = [0, 0, 224, 255];
        c.windows.get_mut(&2).unwrap().has_alpha = true;
        c.detect_client_opacity = true;
        assert_pixel(render(&mut c)(24, 24), blue, 2, "transparent client");
        c.detect_client_opacity = false;
        assert_pixel(render(&mut c)(24, 24), [0, 0, 0, 255], 2, "forced opaque");
        c.set_window_unmanaged(2, true);
        assert_pixel(render(&mut c)(24, 24), blue, 2, "transparent popup");
        c.set_window_unmanaged(2, false);

        c.blur_enabled = true;
        let win = c.windows.get_mut(&2).unwrap();
        win.is_frosted = true;
        win.frosted_strength = 1.;
        win.is_moving = true;
        let left = Mask::new(vec![Rectangle::new((0, 0).into(), (56, 80).into())]);
        c.set_bounding_shape(2, Some(&left));
        let at = render(&mut c);
        assert_pixel(at(24, 24), [0, 0, 112, 255], 4, "blur the lower client");
        assert_pixel(
            at(24, 72),
            [112, 0, 0, 255],
            4,
            "preserve backdrop orientation",
        );
        assert_pixel(at(88, 24), blue, 2, "hole remains sharp on drag");
        assert_pixel(at(116, 76), [0, 255, 0, 255], 2, "restore the scissor");

        let right = Mask::new(vec![Rectangle::new((56, 0).into(), (56, 80).into())]);
        c.clear_needs_render();
        c.set_bounding_shape(2, Some(&left));
        assert!(!c.needs_render);
        c.set_bounding_shape(2, Some(&right));
        assert!(c.needs_render && c.force_full_damage_next);
        c.set_terminal_slide_clip(Some((2, crate::core::types::Rect::new(0, 0, 96, 96))));
        let at = render(&mut c);
        assert_pixel(at(24, 24), blue, 2, "old mask removed");
        assert_pixel(at(88, 24), [0, 0, 112, 255], 4, "new mask");
        assert_pixel(at(104, 24), blue, 2, "slide intersects the mask");
        c.set_terminal_slide_clip(None);

        c.set_bounding_shape(2, None);
        let win = c.windows.get_mut(&2).unwrap();
        win.has_alpha = false;
        win.is_moving = false;
        win.is_frosted = false;
        win.opacity_override = Some(0.25);
        c.set_frame_extents(2, 32, 0, 0, 0);
        let at = render(&mut c);
        assert_pixel(at(24, 24), [0, 0, 168, 255], 3, "frame stays sharp");
        assert_pixel(at(88, 24), [0, 0, 84, 255], 4, "rule opacity over blur");
        c.clear_needs_render();
        c.set_frame_extents(2, 0, 0, 0, 0);
        assert!(c.needs_render && c.force_full_damage_next);
        assert_pixel(
            render(&mut c)(24, 24),
            [0, 0, 84, 255],
            4,
            "cleared frame hint",
        );
        // A scale rule still applies when opening effects are disabled.
        c.scale_rules = super::WaylandCompositor::parse_scale_rules(&["50:Glass".into()]);
        c.opacity_rules = super::WaylandCompositor::parse_opacity_rules(&["25:Glass".into()]);
        c.set_window_class(2, "Glass", false);
        let at = render(&mut c);
        assert_pixel(
            at(24, 24),
            blue,
            2,
            "reduced window leaves the desktop exposed",
        );
        assert_pixel(
            at(64, 32),
            [0, 0, 84, 255],
            4,
            "scaled client and blur share the same center",
        );
        let bounds = c.composited_window_bounds[&2];
        assert_eq!(
            (bounds.x, bounds.y, bounds.width, bounds.height),
            (36., 28., 56., 40.)
        );
        c.scale_rules.clear();
        c.reapply_window_rules();
        assert_pixel(
            render(&mut c)(24, 24),
            [0, 0, 84, 255],
            4,
            "scale reset on reload",
        );

        // The resident clock keeps its own alpha even when detection is
        // off. It frosts only in glass mode, including on a flat UI theme.
        use crate::backend::compositor_common::border_style::{CLOCK_CLEAR, CLOCK_GLASS};
        c.windows.get_mut(&2).unwrap().has_alpha = true;
        let saved_opacity = std::mem::take(&mut c.opacity_rules);
        c.set_window_class(2, CLOCK_CLEAR, false);
        assert_pixel(render(&mut c)(24, 24), blue, 2, "clear clock");
        assert!(c.is_unmanaged_overlay(2));
        c.set_window_class(2, CLOCK_GLASS, false);
        // Use a 1:1 corner. At quarter scale the first pixel already
        // straddles the antialiasing ramp of the continuous curve.
        let at = render_scene(&mut c, &[scene[0], (2, 8, 8, 460, 261), scene[2]]);
        let center = at(60, 32);
        assert!((50..190).contains(&center[2]), "clock frost: {center:?}");
        assert_pixel(at(61, 32), center, 8, "clock softens the stripes");
        assert_pixel(at(8, 8), blue, 3, "transparent clock corner");
        // With no lower client the glass can reuse the desktop blur.
        // The half-size cache must release the draw target before either
        // the glass or an ordinary window above it is drawn.
        for temporal in [false, true] {
            c.temporal_blur_enabled = temporal;
            let at = render_scene(&mut c, &scene[1..]);
            assert_pixel(
                at(116, 76),
                [0, 255, 0, 255],
                2,
                "client above cached desktop blur",
            );
            assert_ne!(
                at(60, 32),
                at(4, 4),
                "clock glass reaches the display target"
            );
        }
        c.temporal_blur_enabled = false;
        c.blur_exclude.push(CLOCK_GLASS.to_string());
        assert_pixel(render(&mut c)(24, 24), blue, 2, "explicit clock exclusion");
        c.blur_exclude.pop();
        c.opacity_rules = saved_opacity;
        c.set_window_class(2, "Glass", false);
        c.monitors = vec![(0, 0, 0, 128, 96, 60)];
        let strength = |c: &super::WaylandCompositor| {
            c.window_backdrop_blur_strength(2, &c.windows[&2], 112, 80)
        };
        assert!(!c.is_unmanaged_overlay(2));
        assert_eq!(strength(&c), Some(1.));
        c.set_window_unmanaged(2, true);
        assert_eq!(strength(&c), None);
        c.set_window_unmanaged(2, false);
        c.windows.get_mut(&2).unwrap().has_alpha = false;

        // In the linear target the blue channel is averaged and attenuated
        // before the one output encode. A second input decode darkens this.
        c.scene_linear_requested = true;
        c.sync_scene_linear_target(&gl);
        assert_ne!(c.linear_fbo, 0);
        assert_pixel(
            render(&mut c)(24, 24),
            [0, 0, 144, 255],
            5,
            "linear stack encoded once",
        );
        c.windows.clear();
        gl.DeleteTextures(3, [lower, glass, marker].as_ptr());
        c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor);
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
    }
}

#[test]
fn wayland_terminal_slide_clips_only_its_own_window_and_restores_full_scene() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 128;
    const H: i32 = 96;
    unsafe {
        let mut c = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        c.active_opacity = 1.0;
        c.inactive_opacity = 1.0;
        c.inactive_dim = 1.0;
        c.inactive_desaturate = 0.0;
        c.border_enabled = false;
        c.shadow_enabled = false;
        c.window_animation_enabled = false;
        let colors = [[0, 0, 255, 255], [255, 0, 0, 255], [0, 255, 0, 255]];
        let textures = colors.map(|color| create_element_texture(&gl, 1, 1, &color));
        let scene = [(1, 0, 0, 128, 96), (2, 0, 0, 128, 96), (3, 72, 8, 24, 24)];
        for ((id, _, _, w, h), tex) in scene.into_iter().zip(textures) {
            insert_opaque_test_window(&mut c, id, tex, w, h);
        }
        c.set_terminal_slide_clip(Some((2, crate::core::types::Rect::new(0, 0, 64, 96))));
        let output = crate::backend::api::CompositorRect::new(0.0, 0.0, 128.0, 96.0);
        assert_eq!(
            c.output_scanout_block_reason(output, Some(2)),
            Some("terminal slide clipping requires composition")
        );
        assert!(c.render_frame(&gl, &scene, Some(2), false, false, false, None, false));
        let frame = read_fbo_frame(&gl, c.output_fbo, W, H);
        let at = |x, y| frame_pixel(&frame, W as usize, H as usize, x, y);
        assert_pixel(at(32, 48), colors[1], 2, "terminal inside its output");
        assert_pixel(
            at(96, 48),
            colors[0],
            2,
            "lower client survives a clipped full-size quad",
        );
        assert_pixel(
            at(84, 20),
            colors[2],
            2,
            "next window inherits no slide scissor",
        );
        c.set_terminal_slide_clip(None);
        assert_ne!(
            c.output_scanout_block_reason(output, Some(2)),
            Some("terminal slide clipping requires composition")
        );
        assert!(c.render_frame(&gl, &scene, Some(2), false, false, false, None, false));
        let frame = read_fbo_frame(&gl, c.output_fbo, W, H);
        assert_pixel(
            frame_pixel(&frame, 128, 96, 96, 48),
            colors[1],
            2,
            "removing clip repairs the far output",
        );
        c.windows.clear();
        gl.DeleteTextures(3, textures.as_ptr());
        c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor);
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
    }
}

/// Exercise the real wake socket, reader, uploads and both frame-tail paths.
/// No global worker socket, environment override or desktop is used.
#[test]
fn wayland_waterlily_worker_delivers_frames_controls_and_disconnects() {
    use crate::backend::compositor_common::waterlily::tests::{header, volume_header};
    use smithay::backend::renderer::gles::ffi;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 96;
    const H: i32 = 64;
    let dir = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("worker.sock");
    let frame_file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    let publish = |depth: u32, sequence: u64, color: [u8; 4]| {
        let mut frame = if depth == 1 {
            header(4, 4, 16, 0, sequence).to_vec()
        } else {
            volume_header(4, 4, depth, 16, 0, sequence).to_vec()
        };
        frame.extend(color.repeat(2 * 16 * depth as usize));
        std::fs::write(frame_file.path(), frame).unwrap();
    };
    let wait_for = |condition: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "WaterLily worker did not wake");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    unsafe {
        let mut c = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        c.waterlily
            .bind_test_worker(socket.clone(), frame_file.path().to_owned());
        c.border_enabled = false;
        c.shadow_enabled = false;
        c.window_animation_enabled = false;
        c.active_opacity = 1.0;
        c.pointer_seen = true;
        c.mouse_x = 24.0;
        c.mouse_y = 32.0;
        let bg = [32, 210, 60, 255];
        let fg = [190, 46, 72, 255];
        let client = create_element_texture(&gl, 1, 1, &bg);
        insert_opaque_test_window(&mut c, 1, client, W as u32, H as u32);
        let scene = [(1, 0, 0, W as u32, H as u32)];
        let draw = |c: &mut super::WaylandCompositor, linear| {
            c.scene_linear_requested = linear;
            c.sync_scene_linear_target(&gl);
            c.force_full_redraw();
            assert!(c.render_frame(&gl, &scene, Some(1), linear, linear, false, None, true));
            let view = c.capture_readback_fbo().unwrap();
            let frame = read_fbo_frame(&gl, view, W, H);
            assert_eq!(gl.GetError(), ffi::NO_ERROR);
            frame_pixel(&frame, W as usize, H as usize, 48, 32)
        };
        assert_pixel(draw(&mut c, false), bg, 2, "before producer");
        assert!(!c.waterlily.gpu_ready());
        publish(1, 1, fg);
        let mut producer = UnixStream::connect(&socket).unwrap();
        producer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        wait_for(&|| c.waterlily.pending());
        assert!(c.needs_render());
        assert_pixel(draw(&mut c, false), fg, 2, "planar sRGB");
        assert_pixel(draw(&mut c, true), fg, 2, "planar linear");
        let status = c.waterlily.waterlily_status();
        assert!(status.active && status.worker_connected && status.enabled);
        assert_eq!(
            (
                status.frame_width,
                status.frame_height,
                status.frame_depth,
                status.frame_sequence
            ),
            (4, 4, 1, 1)
        );
        assert!(c.tail_overlay_visibility().waterlily);
        assert!(!c.waterlily.pending());
        assert!(c.waterlily.set_waterlily_case("dance"));
        assert!(c.waterlily.set_waterlily_palette("auto"));
        let mut lines = BufReader::new(&producer).lines().map(Result::unwrap);
        assert_eq!(lines.next().unwrap(), "capabilities jelly-pose-v0");
        let command = lines.next().unwrap();
        // Limited GPUs can decline the optional MSAA pose path.
        let pointer = if command == "capabilities jelly-pose-v1" {
            lines.next().unwrap()
        } else {
            command
        };
        assert_eq!(pointer, "pointer 0.2500 0.5000");
        assert_eq!(lines.next().unwrap(), "case dance");
        assert_eq!(lines.next().unwrap(), "palette auto");
        // A flat half-alpha field uses the private, encoded scene copy.
        publish(1, 2, [190, 46, 72, 128]);
        producer.write_all(b"f").unwrap();
        wait_for(&|| c.waterlily.pending());
        for linear in [true, false] {
            assert_pixel(
                draw(&mut c, linear),
                [111, 128, 66, 255],
                3,
                "frosted scene",
            );
        }
        c.external_session_locked = true;
        publish(4, 3, fg);
        producer.write_all(b"f").unwrap();
        wait_for(&|| c.waterlily.pending());
        assert_pixel(draw(&mut c, false), bg, 2, "locked");
        assert_eq!(c.waterlily.waterlily_status().frame_sequence, 2);
        c.external_session_locked = false;
        let volume = draw(&mut c, true);
        assert_ne!(volume, bg);
        assert_eq!(c.waterlily.waterlily_status().frame_depth, 4);
        drop(producer);
        wait_for(&|| !c.waterlily.waterlily_status().worker_connected && c.waterlily.pending());
        assert_pixel(draw(&mut c, true), bg, 2, "disconnected");
        assert!(!c.waterlily.visible());
        // Producers restart the sequence at one.
        publish(1, 1, fg);
        let _replacement = UnixStream::connect(&socket).unwrap();
        wait_for(&|| c.waterlily.pending());
        assert_pixel(draw(&mut c, false), fg, 2, "restarted");
        assert!(!c.waterlily.toggle_waterlily_effect());
        assert_pixel(draw(&mut c, false), bg, 2, "disabled");
        assert!(!c.waterlily.gpu_ready());
        assert!(!c.waterlily.pending());
        c.windows.clear();
        gl.DeleteTextures(1, &client);
        assert!(
            c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
        drop(c);
        assert!(!socket.exists());
    }
}

#[test]
fn wayland_screenshot_freeze_preserves_first_scene_until_cancel_in_both_color_domains() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 96;
    const H: i32 = 64;
    unsafe {
        for linear in [false, true] {
            let mut c = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
            c.scene_linear_requested = linear;
            c.sync_scene_linear_target(&gl);
            c.active_opacity = 1.0;
            c.border_enabled = false;
            c.shadow_enabled = false;
            c.window_animation_enabled = false;
            let colors = [[32, 210, 60, 255], [200, 40, 20, 255]];
            let textures = colors.map(|color| create_element_texture(&gl, 1, 1, &color));
            let scene = [(1, 0, 0, W as u32, H as u32)];
            let render = |c: &mut super::WaylandCompositor| {
                c.force_full_redraw();
                assert!(c.render_frame(&gl, &scene, Some(1), linear, linear, false, None, true));
                let fbo = c.capture_readback_fbo().unwrap();
                let frame = read_fbo_frame(&gl, fbo, W, H);
                frame_pixel(&frame, W as usize, H as usize, 48, 32)
            };
            insert_opaque_test_window(&mut c, 1, textures[0], W as u32, H as u32);
            c.set_screenshot_freeze(true);
            let output = crate::backend::api::CompositorRect::new(0.0, 0.0, W as f32, H as f32);
            assert_eq!(
                c.output_scanout_block_reason(output, Some(1)),
                Some("screenshot selection freeze requires composition")
            );
            assert_pixel(render(&mut c), colors[0], 2, "initial selector");
            c.windows.get_mut(&1).unwrap().gl_texture = Some(textures[1]);
            c.set_screenshot_freeze(true);
            assert_pixel(
                render(&mut c),
                colors[0],
                2,
                "config reload cannot renew the frozen scene",
            );
            c.set_screenshot_freeze(false);
            assert_ne!(
                c.output_scanout_block_reason(output, Some(1)),
                Some("screenshot selection freeze requires composition")
            );
            assert_pixel(render(&mut c), colors[1], 2, "cancel restores live scene");
            c.set_screenshot_freeze(true);
            assert_pixel(render(&mut c), colors[1], 2, "new selector");
            c.windows.get_mut(&1).unwrap().gl_texture = Some(textures[0]);
            c.set_screenshot_freeze(false);
            c.set_screenshot_freeze(true);
            assert_pixel(
                render(&mut c),
                colors[0],
                2,
                "close and reopen between frames",
            );
            c.set_system_ui(Some(crate::backend::api::SystemUiOverlay {
                title: "Locked".into(),
                locked: true,
                ..Default::default()
            }));
            assert!(!c.screenshot_freeze.active());
            c.windows.clear();
            gl.DeleteTextures(2, textures.as_ptr());
            c.release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor);
            assert_eq!(gl.GetError(), ffi::NO_ERROR);
        }
    }
}

#[test]
fn wayland_live_wallpapers_render_repair_occlude_and_release() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 128;
    const H: i32 = 96;
    const MARKER: [u8; 4] = [255, 0, 255, 255];
    let mut behavior = crate::config::Config::default().behavior().clone();
    behavior.wallpaper_astronomy_scene = "galaxy".into();
    behavior.wallpaper_astronomy_layout = "span".into();
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        compositor.window_animation_enabled = false;
        compositor.active_opacity = 1.0;
        let window = create_element_texture(&gl, 1, 1, &[255; 4]);
        insert_opaque_test_window(&mut compositor, 55, window, W as u32, H as u32);
        let covering = [(55, 0, 0, W as u32, H as u32)];
        let mut frames = Vec::new();
        for effect in ["astronomy", "solar-system"] {
            behavior.wallpaper_effect = effect.into();
            assert!(compositor.prepare_celestial_wallpaper(&behavior, &[], None));
            assert!(compositor.celestial_input_ready());
            gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
            gl.Viewport(0, 0, W, H);
            gl.Disable(ffi::SCISSOR_TEST);
            gl.ClearColor(1.0, 0.0, 1.0, 1.0);
            gl.Clear(ffi::COLOR_BUFFER_BIT);
            compositor.draw_celestial_wallpaper(None);
            assert_eq!(gl.GetError(), ffi::NO_ERROR, "{effect} draw");
            let frame = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            assert!(
                frame.chunks_exact(4).all(|px| px != MARKER),
                "{effect} must fill the canvas"
            );
            assert!(
                frame.chunks_exact(4).any(|px| px != &frame[..4]),
                "{effect} produced a solid fill"
            );
            frames.push(frame);

            // Replay against a cleared scene with a scissor, just as a cursor
            // or small client damage would repair a retained frame.
            gl.BindFramebuffer(ffi::FRAMEBUFFER, compositor.output_fbo);
            gl.Clear(ffi::COLOR_BUFFER_BIT);
            gl.Enable(ffi::SCISSOR_TEST);
            gl.Scissor(0, 0, W / 2, H);
            compositor.draw_celestial_wallpaper(Some([0, 0, W / 2, H]));
            gl.Disable(ffi::SCISSOR_TEST);
            let partial = read_fbo_frame(&gl, compositor.output_fbo, W, H);
            assert_eq!(gl.GetError(), ffi::NO_ERROR, "{effect} repair");
            for row in partial.chunks_exact(W as usize * 4) {
                let (left, right) = row.split_at(W as usize * 2);
                assert!(left.chunks_exact(4).all(|px| px != MARKER));
                assert!(right.chunks_exact(4).all(|px| px == MARKER));
            }

            compositor.prepare_celestial_wallpaper(&behavior, &covering, Some(55));
            assert!(
                !compositor.celestial.can_sample_wallpaper(),
                "covered {effect} must not enter bar sampling"
            );
            compositor.windows.get_mut(&55).unwrap().fading_out = true;
            assert!(compositor.prepare_celestial_wallpaper(&behavior, &covering, Some(55)));
            assert!(
                compositor.celestial.can_sample_wallpaper(),
                "a fade must resume {effect} before its first step"
            );
            compositor.windows.get_mut(&55).unwrap().fading_out = false;
        }
        assert_ne!(frames[0], frames[1]);
        behavior.wallpaper_effect = "off".into();
        assert!(compositor.prepare_celestial_wallpaper(&behavior, &[], None));
        compositor.draw_celestial_wallpaper(None);
        assert!(compositor.material_gl.is_none());
        assert!(!compositor.celestial_input_ready());
        assert_eq!(
            compositor.celestial.deadline(std::time::Instant::now()),
            None
        );
        assert!(!compositor.prepare_celestial_wallpaper(&behavior, &[], None));
        compositor.windows.remove(&55);
        gl.DeleteTextures(1, &window);
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
        assert_eq!(gl.GetError(), ffi::NO_ERROR, "live wallpaper teardown");
    }
}

#[test]
fn wayland_wallpaper_explicit_refresh_preserves_images_and_retries_same_path() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use crate::backend::compositor_common::wallpaper::WallpaperMode;
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("jwm-refresh-{}-{id}.png", std::process::id()));
    let requested = path.to_string_lossy().into_owned();
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 64, 48, false).unwrap();
        compositor.wallpaper_crossfade = false;
        let global = create_element_texture(&gl, 1, 1, &[255, 0, 0, 255]);
        let monitor = create_element_texture(&gl, 1, 1, &[0, 0, 255, 255]);
        let preview = create_element_texture(&gl, 1, 1, &[255, 255, 0, 255]);
        compositor.wallpaper_texture = Some(global);
        compositor.wallpaper_img_w = 1;
        compositor.wallpaper_img_h = 1;
        compositor.wallpaper_mode = WallpaperMode::Center;
        compositor.wallpaper_requested_mode = WallpaperMode::Fit;
        compositor.wallpaper_path = requested.clone();
        compositor.wallpaper_load_failed = true;
        compositor.monitor_wallpapers = vec![super::MonitorWallpaper {
            identity: Some(1),
            mon_x: 0,
            mon_y: 0,
            mon_w: 32,
            mon_h: 48,
            texture: Some(monitor),
            previous: None,
            mode: WallpaperMode::Fit,
            requested_mode: WallpaperMode::Stretch,
            img_w: 1,
            img_h: 1,
            current_path: requested.clone(),
            load_failed: true,
        }];
        compositor.system_ui_preview_path = requested.clone();
        compositor.system_ui_preview = Some((requested.clone(), preview, 1, 1));
        compositor.pending_wallpaper = None;
        compositor.pending_monitor_wallpapers.clear();
        compositor.pending_system_ui_preview = None;
        compositor.needs_render = false;

        let poll_until_complete = |compositor: &mut super::WaylandCompositor| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while compositor.pending_wallpaper.is_some()
                || !compositor.pending_monitor_wallpapers.is_empty()
                || compositor.pending_system_ui_preview.is_some()
            {
                compositor.poll_pending_wallpapers(&gl);
                assert!(
                    std::time::Instant::now() < deadline,
                    "wallpaper refresh timed out"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };

        compositor.refresh_wallpaper_images();
        assert!(compositor.pending_wallpaper.is_some());
        assert_eq!(compositor.pending_monitor_wallpapers.len(), 1);
        assert!(compositor.pending_system_ui_preview.is_some());
        assert!(compositor.needs_render);
        assert!(!compositor.wallpaper_load_failed);
        assert!(!compositor.monitor_wallpapers[0].load_failed);
        assert_eq!(compositor.wallpaper_texture, Some(global));
        assert_eq!(compositor.wallpaper_mode, WallpaperMode::Center);
        assert_eq!(compositor.monitor_wallpapers[0].texture, Some(monitor));
        assert_eq!(compositor.monitor_wallpapers[0].mode, WallpaperMode::Fit);
        assert_eq!(compositor.system_ui_preview.as_ref().unwrap().1, preview);

        // An unreadable replacement finishes all requests while retaining
        // every previously displayed image and its original layout.
        poll_until_complete(&mut compositor);
        assert!(compositor.wallpaper_load_failed);
        assert!(compositor.monitor_wallpapers[0].load_failed);
        assert_eq!(compositor.wallpaper_texture, Some(global));
        assert_eq!(compositor.wallpaper_mode, WallpaperMode::Center);
        assert_eq!(compositor.monitor_wallpapers[0].texture, Some(monitor));
        assert_eq!(compositor.monitor_wallpapers[0].mode, WallpaperMode::Fit);
        assert_eq!(compositor.system_ui_preview.as_ref().unwrap().1, preview);
        for texture in [global, monitor, preview] {
            assert_eq!(gl.IsTexture(texture), ffi::TRUE as u8);
        }

        // Repair the same path. Explicit refresh must requeue the failed
        // preview even though the picker highlight never moved away.
        image::RgbaImage::from_pixel(2, 3, image::Rgba([0, 200, 40, 255]))
            .save(&path)
            .unwrap();
        compositor.refresh_wallpaper_images();
        assert!(compositor.pending_system_ui_preview.is_some());
        assert_eq!(compositor.system_ui_preview.as_ref().unwrap().1, preview);
        poll_until_complete(&mut compositor);
        assert!(!compositor.wallpaper_load_failed);
        assert!(!compositor.monitor_wallpapers[0].load_failed);
        assert_ne!(compositor.wallpaper_texture, Some(global));
        assert_eq!(compositor.wallpaper_mode, WallpaperMode::Fit);
        assert_ne!(compositor.monitor_wallpapers[0].texture, Some(monitor));
        assert_eq!(
            compositor.monitor_wallpapers[0].mode,
            WallpaperMode::Stretch
        );
        let (preview_path, preview_texture, width, height) =
            compositor.system_ui_preview.as_ref().unwrap();
        assert_eq!(preview_path, &requested);
        assert_ne!(*preview_texture, preview);
        assert_eq!((*width, *height), (2, 3));
        assert_eq!(gl.GetError(), ffi::NO_ERROR);
        std::fs::remove_file(path).unwrap();
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Eva is a persistent compositor card, not a short-lived volume OSD. Its
/// pixels must survive quiet frames and disappear when the WM ends the lease.
#[test]
fn eva_overlay_renders_persists_and_releases_without_a_window() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping Eva overlay pixel test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 640;
    const H: i32 = 300;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false)
            .expect("headless Wayland compositor must initialize");
        let render = |c: &mut super::WaylandCompositor| {
            c.force_full_redraw();
            c.render_frame(&gl, &[], None, false, false, false, None, false);
            read_fbo_frame(&gl, c.output_fbo, W, H)
        };
        let baseline = render(&mut compositor);
        compositor.set_eva_overlay(serde_json::json!({
            "active":true,"state":"listening","text":"正在听","microphone_active":true,
            "level":0.65,"lease_remaining_ms":3000,"monitor_rect":[0,0,W,H]
        }));
        compositor
            .eva_overlay
            .settle_motion_for_test(std::time::Instant::now());
        let first = render(&mut compositor);
        let pixels_changed = baseline
            .chunks_exact(4)
            .zip(first.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            pixels_changed > 1000,
            "Eva card did not render: {pixels_changed} pixels changed"
        );
        assert!(compositor.eva_overlay.visible());
        assert_eq!(
            first,
            render(&mut compositor),
            "quiet frames changed the persistent card"
        );
        if let Ok(path) = std::env::var("JWM_EVA_TEST_SCREENSHOT") {
            // GL origin is bottom-left, PNG origin is top-left.
            let mut flipped = first.clone();
            let stride = W as usize * 4;
            for row in 0..H as usize {
                flipped[row * stride..(row + 1) * stride].copy_from_slice(
                    &first[(H as usize - 1 - row) * stride..(H as usize - row) * stride],
                );
            }
            let file = std::fs::File::create(path).unwrap();
            let mut encoder = png::Encoder::new(file, W as u32, H as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&flipped)
                .unwrap();
        }
        compositor.set_eva_overlay(serde_json::json!({"active":false}));
        compositor
            .eva_overlay
            .settle_motion_for_test(std::time::Instant::now());
        assert_eq!(
            baseline,
            render(&mut compositor),
            "cancelled Eva left stale pixels"
        );
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

#[test]
fn eva_microphone_level_and_verified_task_progress_have_separate_gpu_meters() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 640;
    const H: i32 = 360;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let render = |c: &mut super::WaylandCompositor| {
            c.force_full_redraw();
            c.render_frame(&gl, &[], None, false, false, false, None, false);
            read_fbo_frame(&gl, c.output_fbo, W, H)
        };
        let mut snapshot = serde_json::json!({"active":true,"state":"executing","text":"正在整理窗口","microphone_active":true,"level":0.0,"lease_remaining_ms":3000,"monitor_rect":[0,0,W,H],"task_progress":{"completed":1,"total":3,"current_step":2,"stage":"verifying","action":"move_window_to_tag"}});
        compositor.set_eva_overlay(snapshot.clone());
        compositor
            .eva_overlay
            .settle_motion_for_test(std::time::Instant::now());
        let quiet = render(&mut compositor);
        let now = std::time::Instant::now();
        let card = compositor.eva_overlay.rect([W as f32, H as f32]);
        let bars = compositor.eva_overlay.mic_bars(card, now);
        assert_eq!(bars.len(), 5);
        assert!(
            bars.iter().all(|(_, active)| !*active),
            "silence cannot create input activity"
        );
        let progress = compositor.eva_overlay.progress_fill(now).unwrap();
        assert!((progress - 1.0 / 3.0).abs() < 0.001);
        let [px, py, pw, ph] = compositor.eva_overlay.progress_rect(card).unwrap();
        let blue = frame_pixel(
            &quiet,
            W as usize,
            H as usize,
            (px + pw / 6.0) as usize,
            (py + ph / 2.0) as usize,
        );
        assert!(
            blue[2] > blue[1] && blue[2] > blue[0],
            "verified progress must have its blue rail: {blue:?}"
        );
        snapshot["level"] = serde_json::json!(0.8);
        compositor.set_eva_overlay(snapshot.clone());
        compositor.eva_overlay.settle_motion_for_test(now);
        let speaking = render(&mut compositor);
        let active = compositor
            .eva_overlay
            .mic_bars(card, std::time::Instant::now());
        let mut changed = 0;
        for ([x, y, w, h], active) in active {
            if !active {
                continue;
            }
            let (x, y) = ((x + w / 2.0) as usize, (y + h / 2.0) as usize);
            let green = frame_pixel(&speaking, W as usize, H as usize, x, y);
            assert!(
                green[1] > green[0] && green[1] > green[2],
                "microphone bars must remain distinct from progress: {green:?}"
            );
            changed += usize::from(green != frame_pixel(&quiet, W as usize, H as usize, x, y));
        }
        assert!(
            changed >= 3,
            "actual input updates did not reach the GPU meter"
        );
        assert_eq!(
            speaking,
            render(&mut compositor),
            "quiet paints must not invent meter activity or task completion"
        );
        snapshot["microphone_active"] = serde_json::json!(false);
        snapshot["state"] = serde_json::json!("unknown");
        snapshot["task_progress"]["stage"] = serde_json::json!("unknown");
        compositor.set_eva_overlay(snapshot);
        compositor.eva_overlay.settle_motion_for_test(now);
        render(&mut compositor);
        assert!(
            compositor
                .eva_overlay
                .mic_bars(card, std::time::Instant::now())
                .is_empty()
        );
        assert!(
            (compositor
                .eva_overlay
                .progress_fill(std::time::Instant::now())
                .unwrap()
                - progress)
                .abs()
                < 0.001,
            "an unknown result cannot advance verified completion"
        );
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// An opt-in visual artifact, captured by the real GLES compositor with
/// synthetic local status. It does not open audio, connect an API or run JWM.
#[test]
#[ignore = "writes a themed GPU preview gallery; set JWM_EVA_GALLERY_DIR and require surfaceless GL"]
fn eva_overlay_visual_gallery() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    let directory = std::env::var_os("JWM_EVA_GALLERY_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/jwm-eva-ui-preview"));
    std::fs::create_dir_all(&directory).unwrap();
    struct RestoreConfig(std::sync::Arc<crate::config::Config>);
    impl Drop for RestoreConfig {
        fn drop(&mut self) {
            crate::config::CONFIG.store(self.0.clone());
        }
    }
    let restore = RestoreConfig(crate::config::CONFIG.load_full());
    assert!(
        crate::backend::compositor_font::ui_glyphs_available_for_test(
            restore.0.system_ui_font(),
            "中文"
        ),
        "visual preview requires real CJK outlines, not ASCII question-mark substitutes"
    );
    const W: u32 = 640;
    const H: u32 = 360;
    let cases = vec![
        (
            "standby",
            serde_json::json!({"active":false,"visible":true,"state":"standby","text":"说 hi eva 开始对话","microphone_active":true,"level":0.0,"wake_requested":true}),
        ),
        (
            "listening",
            serde_json::json!({"active":true,"state":"listening","text":"想做什么，直接说就好","microphone_active":true,"level":0.68,"input_caption":{"text":"把浏览器放到右边，再把终端移到第三个工作区"}}),
        ),
        (
            "clarify",
            serde_json::json!({"active":true,"state":"follow_up","result_status":"clarify","text":"你想切换到哪个浏览器窗口？\n1. 工作文档　2. 个人浏览","microphone_active":true,"level":0.12,"followup_remaining_ms":12000}),
        ),
        (
            "executing",
            serde_json::json!({"active":true,"state":"executing","text":"正在整理窗口","microphone_active":true,"level":0.0,"task_progress":{"completed":1,"total":3,"current_step":2,"stage":"verifying","action":"move_window_to_tag"}}),
        ),
        (
            "confirmation",
            serde_json::json!({"active":true,"state":"confirming","microphone_active":false,"confirmation":{"total_actions":3,"display_items":[{"critical":"关闭窗口 w3@g42 · monitor m1","title":"工作文档 · 浏览器"},{"critical":"关闭窗口 w5@g42 · monitor m1","title":"终端 · 开发任务"},{"critical":"关闭窗口 w8@g42 · monitor m2","title":"笔记 · 本周计划"}]}}),
        ),
        (
            "completed",
            serde_json::json!({"active":true,"state":"follow_up","result_status":"succeeded","text":"浏览器已靠右，终端已移到第三个工作区。","microphone_active":true,"level":0.0,"followup_remaining_ms":15000,"undo_available":true,"task_progress":{"completed":2,"total":2,"current_step":2,"stage":"succeeded","action":"move_window_to_tag"}}),
        ),
        (
            "unknown",
            serde_json::json!({"active":true,"state":"follow_up","result_status":"unknown","text":"窗口已移动；播放器尚未回报结果，请先检查播放器。","microphone_active":true,"level":0.0,"followup_remaining_ms":15000,"task_progress":{"completed":1,"total":2,"current_step":2,"stage":"unknown","action":"media_control"}}),
        ),
        (
            "error",
            serde_json::json!({"active":true,"state":"error","error_code":"service_unavailable","retryable":true,"text":"语音连接已中断，请检查网络后重试。","microphone_active":false}),
        ),
    ];
    let mut board = image::RgbaImage::new(W * 4, H * 4);
    let mut manifest = Vec::new();
    let mut index = 0;
    for theme in ["glass", "glass-dark"] {
        let mut config = (*restore.0).clone();
        config
            .set_value("appearance.ui_theme", &serde_json::json!(theme))
            .unwrap();
        crate::config::CONFIG.store(std::sync::Arc::new(config));
        unsafe {
            let mut compositor = super::WaylandCompositor::new(&gl, W, H, false).unwrap();
            for (name, case) in &cases {
                let mut snapshot = case.clone();
                snapshot["lease_remaining_ms"] = serde_json::json!(3000);
                snapshot["monitor_rect"] = serde_json::json!([0, 0, W, H]);
                compositor.set_eva_overlay(snapshot);
                compositor
                    .eva_overlay
                    .settle_motion_for_test(std::time::Instant::now());
                compositor.force_full_redraw();
                compositor.render_frame(&gl, &[], None, false, false, false, None, false);
                let frame = read_fbo_frame(&gl, compositor.output_fbo, W as i32, H as i32);
                let mut pixels = frame.clone();
                let stride = W as usize * 4;
                for row in 0..H as usize {
                    pixels[row * stride..(row + 1) * stride].copy_from_slice(
                        &frame[(H as usize - 1 - row) * stride..(H as usize - row) * stride],
                    );
                }
                let screenshot = image::RgbaImage::from_raw(W, H, pixels).unwrap();
                let filename = format!("{index:02}-{theme}-{name}.png");
                screenshot.save(directory.join(&filename)).unwrap();
                image::imageops::replace(
                    &mut board,
                    &screenshot,
                    ((index % 4) as u32 * W) as i64,
                    ((index / 4) as u32 * H) as i64,
                );
                manifest.push(serde_json::json!({"theme":theme,"state":name,"file":filename,"card_rect":compositor.eva_overlay.rect([W as f32,H as f32]),"microphone_level":compositor.eva_overlay.level(std::time::Instant::now()),"verified_progress":compositor.eva_overlay.progress_fill(std::time::Instant::now())}));
                index += 1;
            }
            assert!(compositor.release_gpu_resources(
                &gl,
                super::CompositorOutputTextureOwnership::RawCompositor
            ));
            for (name, case) in cases.iter().filter(|(name, _)| {
                matches!(*name, "standby" | "listening" | "clarify" | "confirmation")
            }) {
                const SW: u32 = 320;
                const SH: u32 = 180;
                let mut small = super::WaylandCompositor::new(&gl, SW, SH, false).unwrap();
                let mut snapshot = case.clone();
                snapshot["lease_remaining_ms"] = serde_json::json!(3000);
                snapshot["monitor_rect"] = serde_json::json!([0, 0, SW, SH]);
                small.set_eva_overlay(snapshot);
                small
                    .eva_overlay
                    .settle_motion_for_test(std::time::Instant::now());
                small.force_full_redraw();
                small.render_frame(&gl, &[], None, false, false, false, None, false);
                let frame = read_fbo_frame(&gl, small.output_fbo, SW as i32, SH as i32);
                let mut pixels = frame.clone();
                let stride = SW as usize * 4;
                for row in 0..SH as usize {
                    pixels[row * stride..(row + 1) * stride].copy_from_slice(
                        &frame[(SH as usize - 1 - row) * stride..(SH as usize - row) * stride],
                    );
                }
                let filename = format!("small-{theme}-{name}.png");
                image::RgbaImage::from_raw(SW, SH, pixels)
                    .unwrap()
                    .save(directory.join(&filename))
                    .unwrap();
                let card = small.eva_overlay.rect([SW as f32, SH as f32]);
                assert!(
                    card[0] >= 0.
                        && card[1] >= 0.
                        && card[0] + card[2] <= SW as f32 + 0.1
                        && card[1] + card[3] <= SH as f32 + 0.1
                );
                manifest.push(serde_json::json!({"theme":theme,"state":name,"file":filename,"size":[SW,SH],"card_rect":card}));
                assert!(small.release_gpu_resources(
                    &gl,
                    super::CompositorOutputTextureOwnership::RawCompositor
                ));
            }
        }
    }
    board.save(directory.join("eva-gallery.png")).unwrap();
    std::fs::write(directory.join("manifest.json"),serde_json::to_vec_pretty(&serde_json::json!({"kind":"headless_gpu_eva_preview","renderer":"Wayland GLES3","real_audio":false,"real_api":false,"tile_size":[W,H],"cases":manifest})).unwrap()).unwrap();
}

#[test]
fn eva_confirmation_eight_targets_have_visible_rows_and_clear_on_cancel() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        eprintln!("headless GL unavailable - skipping Eva confirmation pixel test");
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 960;
    const H: i32 = 720;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let render = |c: &mut super::WaylandCompositor| {
            c.force_full_redraw();
            c.render_frame(&gl, &[], None, false, false, false, None, false);
            read_fbo_frame(&gl, c.output_fbo, W, H)
        };
        let baseline = render(&mut compositor);
        let items:Vec<_>=(1..=8).map(|n|serde_json::json!({"critical":format!("w{n}@g42 close_window → tag 8 · monitor m2"),"title":format!("本地窗口 {n}")})).collect();
        compositor.set_eva_overlay(serde_json::json!({"active":true,"state":"confirming","microphone_active":false,"lease_remaining_ms":3000,"monitor_rect":[0,0,W,H],"confirmation":{"total_actions":8,"display_items":items}}));
        compositor
            .eva_overlay
            .settle_motion_for_test(std::time::Instant::now());
        let frame = render(&mut compositor);
        let [x, y, w, h] = compositor.eva_overlay.rect([W as f32, H as f32]);
        let (_, _, tw, th) = compositor.eva_texture.as_ref().unwrap();
        assert!(*tw as f32 <= w - 40.0 && *th as f32 <= h - 24.0);
        let text_top = y + (h - *th as f32) * 0.5 - 3.0;
        let line_count = compositor
            .eva_overlay
            .label(std::time::Instant::now())
            .lines()
            .count();
        let line_h = (*th as f32 - 4.0) / line_count as f32;
        // Header + eight target rows. Choose the ink side of the theme's
        // contrast so a light glass background cannot satisfy the text test.
        let ink_color = crate::backend::compositor_common::ui_theme::palette().osd_ink;
        let dark_ink = ink_color[..3].iter().map(|v| *v as u32).sum::<u32>() < 384;
        for line in 0..=8 {
            let top = (text_top + line as f32 * line_h).floor().max(0.0) as usize;
            let bottom = (text_top + (line + 1) as f32 * line_h + 3.0)
                .ceil()
                .min(H as f32) as usize;
            let mut ink = 0;
            for yy in top..bottom {
                for xx in (x + 20.0) as usize..(x + w - 20.0) as usize {
                    let offset = ((H as usize - 1 - yy) * W as usize + xx) * 4;
                    if frame[offset..offset + 3]
                        .iter()
                        .all(|v| if dark_ink { *v < 100 } else { *v > 170 })
                    {
                        ink += 1;
                    }
                }
            }
            assert!(
                ink > 10,
                "confirmation row {line} has no readable GPU ink: {ink}"
            );
        }
        if let Ok(path) = std::env::var("JWM_EVA_CONFIRMATION_SCREENSHOT") {
            let stride = W as usize * 4;
            let mut flipped = frame.clone();
            for row in 0..H as usize {
                flipped[row * stride..(row + 1) * stride].copy_from_slice(
                    &frame[(H as usize - 1 - row) * stride..(H as usize - row) * stride],
                );
            }
            let mut encoder =
                png::Encoder::new(std::fs::File::create(path).unwrap(), W as u32, H as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&flipped)
                .unwrap();
        }
        compositor.set_eva_overlay(serde_json::json!({"active":false}));
        compositor
            .eva_overlay
            .settle_motion_for_test(std::time::Instant::now());
        assert_eq!(baseline, render(&mut compositor));
        assert!(
            compositor
                .release_gpu_resources(&gl, super::CompositorOutputTextureOwnership::RawCompositor)
        );
    }
}

/// Editor chrome shares the same linear scene as clients. Privacy cues take a
/// second delivery from scratch storage, after the canonical capture was made.
#[test]
fn wayland_hdr_editor_chrome_and_local_cues_preserve_capture_pixels() {
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    use crate::backend::compositor_common::{
        annotation_overlay::{AnnotationLabel, AnnotationQuad},
        screenshot_toolbar::{ScreenshotToolbar, ToolbarButton},
    };
    use crate::backend::wayland_udev::color_pipeline::{
        IDENTITY_CTM, OutputColorRegion, OutputToneMapPlan, TransferKind,
    };
    use smithay::backend::renderer::gles::ffi;
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    const W: i32 = 320;
    const H: i32 = 200;
    unsafe {
        for hardware in [false, true] {
            let mut c = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
            c.scene_linear_requested = true;
            c.sync_scene_linear_target(&gl);
            let tex =
                create_element_texture(&gl, W, H, &[64u8, 64, 64, 255].repeat((W * H) as usize));
            insert_opaque_test_window(&mut c, 1, tex, W as u32, H as u32);
            let scene = [(1u64, 0, 0, W as u32, H as u32)];
            let region = OutputColorRegion {
                rect: [0, 0, W, H],
                output_tf: TransferKind::Srgb,
                working_to_output_row_major: IDENTITY_CTM,
                tone_map: OutputToneMapPlan::IDENTITY,
            };
            let render = |c: &mut super::WaylandCompositor| {
                c.force_full_redraw();
                assert!(c.render_frame(
                    &gl,
                    &scene,
                    Some(1),
                    true,
                    hardware,
                    hardware,
                    if hardware {
                        None
                    } else {
                        Some(std::slice::from_ref(&region))
                    },
                    true
                ));
                let capture = c.capture_readback_fbo().expect("canonical capture exists");
                (
                    read_fbo_frame(&gl, c.output_fbo, W, H),
                    read_fbo_frame(&gl, capture, W, H),
                )
            };
            let (_, base_capture) = render(&mut c);
            c.annotation_active = true;
            c.annotation_add_quad(AnnotationQuad {
                x: 16.0,
                y: 16.0,
                w: 32.0,
                h: 32.0,
                radius: 0.0,
                color: [0.5, 0.5, 0.5, 1.0],
            });
            c.annotation_add_text(AnnotationLabel {
                x: 70.0,
                y: 20.0,
                size: 22.0,
                color: [1.0, 1.0, 1.0, 1.0],
                text: "HDR text".into(),
                anchor_center: false,
            });
            c.annotation_strokes.push(super::AnnotationStroke {
                points: vec![(18.0, 70.0), (48.0, 70.0)],
                color: [0.5, 0.5, 0.5, 1.0],
                width: 3.0,
            });
            c.set_screenshot_toolbar(Some(ScreenshotToolbar {
                crop: None,
                bar: [10.0, 130.0, 220.0, 44.0],
                button_size: 32.0,
                buttons: vec![ToolbarButton::label("Save HDR").available(true)],
                hover_ease: Default::default(),
            }));
            c.screenshot_toolbar_appear
                .advance(std::time::Instant::now(), true, false);
            assert!(c.linear_tail_status().linear_tail_safe());
            let (scanout, editor_capture) = render(&mut c);
            let shape = frame_pixel(&editor_capture, W as usize, H as usize, 30, 30);
            assert!(
                (shape[0] as i32 - 128).abs() <= 2,
                "hardware={hardware}: annotation shape {shape:?}"
            );
            let output_shape = frame_pixel(&scanout, W as usize, H as usize, 30, 30);
            let expected = if hardware { 55 } else { 128 };
            assert!(
                (output_shape[0] as i32 - expected).abs() <= 2,
                "hardware={hardware}: output shape {output_shape:?}"
            );
            let changed = |x0: usize, y0: usize, x1: usize, y1: usize| {
                (y0..y1)
                    .flat_map(|y| (x0..x1).map(move |x| (x, y)))
                    .filter(|&(x, y)| {
                        frame_pixel(&editor_capture, W as usize, H as usize, x, y)
                            != frame_pixel(&base_capture, W as usize, H as usize, x, y)
                    })
                    .count()
            };
            assert!(
                changed(70, 20, 200, 55) > 40,
                "annotation glyphs were absent"
            );
            assert!(changed(10, 130, 230, 174) > 300, "toolbar was absent");
            assert!(changed(18, 68, 49, 72) > 10, "annotation stroke was absent");
            c.recording_region_overlay = Some((80, 40, 160, 80));
            let (with_cue, cue_capture) = render(&mut c);
            assert!(
                cue_capture == editor_capture,
                "local-only veil leaked into canonical capture (hardware={hardware}); {} differing bytes",
                cue_capture
                    .iter()
                    .zip(&editor_capture)
                    .filter(|(a, b)| a != b)
                    .count()
            );
            assert_ne!(with_cue, scanout, "local-only veil absent from scanout");
            // The persistent linear scene stays clean for a subsequent partial
            // redraw; scratch contents must never become the capture source.
            gl.BindFramebuffer(ffi::FRAMEBUFFER, c.linear_fbo);
            let mut pixel = [0.0f32; 4];
            gl.ReadPixels(
                30,
                H - 31,
                1,
                1,
                ffi::RGBA,
                ffi::FLOAT,
                pixel.as_mut_ptr().cast(),
            );
            assert!(
                (pixel[0] - 0.214).abs() < 0.005,
                "local cue contaminated persistent scene: {pixel:?}"
            );
            c.recording_region_overlay = None;
            let (_, after_capture) = render(&mut c);
            assert!(
                after_capture == editor_capture,
                "capture changed after cue withdrawal"
            );
            // Crop edits clip existing labels, shapes and strokes together.
            // Expanding the crop must recover every original pixel. The bar
            // outside the crop must stay visible and keep its texture.
            let glyph = c.screenshot_toolbar_icons[0].unwrap();
            let crop = crate::backend::compositor_common::screenshot_toolbar::EditorCrop {
                rect: crate::core::types::Rect::new(32, 12, 30, 90),
                adjustable: true,
            };
            let mut strip = c.screenshot_toolbar.clone().unwrap();
            strip.crop = Some(crop);
            c.set_screenshot_toolbar(Some(strip.clone()));
            let (_, clipped) = render(&mut c);
            assert_eq!(c.screenshot_toolbar_icons[0], Some(glyph));
            for y in 0..H as usize {
                for x in 0..W as usize {
                    let source = if y >= 112 || (32..62).contains(&x) && (12..102).contains(&y) {
                        &editor_capture
                    } else {
                        &base_capture
                    };
                    assert_eq!(
                        frame_pixel(&clipped, W as usize, H as usize, x, y),
                        frame_pixel(source, W as usize, H as usize, x, y),
                        "crop clip at {x},{y}, hardware={hardware}",
                    );
                }
            }
            strip.crop = None;
            c.set_screenshot_toolbar(Some(strip));
            let (_, restored) = render(&mut c);
            assert!(restored == editor_capture, "re-expanding lost ink");

            // A disabled window-snap effect must not hide a capture.
            c.snap_preview_enabled = false;
            c.set_capture_selection_active(true);
            let area = (32., 12., 30., 90.);
            c.set_snap_preview(Some(area));
            assert_eq!(c.snap_preview, Some(area));
            c.set_capture_selection_active(false);
            c.set_snap_preview(Some(area));
            assert!(c.snap_preview.is_none());
            assert!(c.release_gpu_resources(
                &gl,
                super::CompositorOutputTextureOwnership::RawCompositor
            ));
        }
    }
}

#[path = "fbo_provenance_tests.rs"]
mod fbo_provenance_tests;

#[test]
fn wayland_dock_group_sources_and_retirement_draw_without_modal() {
    use crate::backend::api::{CompositorRect, DockGroupItem, DockGroupPreview};
    use crate::backend::common_define::WindowId;
    use smithay::backend::renderer::gles::ffi;
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 800, 600, false).unwrap();
        for (id, rgba) in [(1, [245, 10, 20, 255]), (2, [10, 20, 245, 255])] {
            let texture = create_element_texture(&gl, 128, 96, &rgba.repeat(128 * 96));
            compositor.install_minimized_snapshot_for_tests(id, texture, 128, 96);
            compositor.minimized_windows.insert(id);
        }
        let group = DockGroupPreview {
            anchor: CompositorRect::new(380., 560., 100., 40.),
            output: CompositorRect::new(0., 0., 800., 600.),
            windows: (1..=2)
                .map(|id| DockGroupItem {
                    window: WindowId::from_raw(id),
                    title: format!("Document {id}"),
                })
                .collect(),
            selected: 0,
        };
        let (_, cards) = crate::backend::compositor_common::dock_group::frames(&group).unwrap();
        compositor.set_dock_group(Some(group));
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, 800, 600)
        };
        let pixels = render(&mut compositor);
        let sample = |pixels: &[u8], r: [f32; 4]| {
            frame_pixel(
                pixels,
                800,
                600,
                (r[0] + r[2] * 0.5) as usize,
                (r[1] + r[3] * 0.4) as usize,
            )
        };
        let red = sample(&pixels, cards[0]);
        let blue = sample(&pixels, cards[1]);
        assert!(red[0] > 180 && red[2] < 80, "{red:?}");
        assert!(blue[2] > 180 && blue[0] < 80, "{blue:?}");
        let textures = compositor
            .dock_group_labels
            .iter()
            .map(|x| x.1)
            .collect::<Vec<_>>();
        render(&mut compositor);
        assert_eq!(
            textures,
            compositor
                .dock_group_labels
                .iter()
                .map(|x| x.1)
                .collect::<Vec<_>>()
        );
        compositor.set_dock_group(None);
        let retired = render(&mut compositor);
        assert!(compositor.dock_group_labels.is_empty());
        assert_ne!(sample(&retired, cards[0]), red);
    }
}

#[test]
fn wayland_live_activity_rows_keep_scaled_hits_when_content_refreshes() {
    use crate::backend::api::{
        ActivityRow, SystemUiHitTarget as Hit, SystemUiOverlay, SystemUiViewport,
    };
    use crate::backend::compositor_common::{dynamic_island::IslandDock, system_ui_panel as panel};
    use xbar_core::{LiveActivityKind as Kind, LiveActivityTone as Tone};
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|symbol| {
        egl::get_proc_address(symbol) as *const c_void
    });
    const W: i32 = 1440;
    const H: i32 = 1080;
    const SCALE: f32 = 1.5;
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, W as u32, H as u32, false).unwrap();
        let mut overlay = SystemUiOverlay {
            title: "Live activities".into(),
            items: vec!["Cloud Sea".into(), "Do Not Disturb".into()],
            selected: Some(1),
            hint: "Enter activate".into(),
            viewport: SystemUiViewport::fullscreen(W, H),
            content_scale: Some(SCALE),
            activity_rows: vec![
                ActivityRow {
                    kind: Kind::MediaPlaying,
                    tone: Tone::Active,
                    title: "Cloud Sea".into(),
                    detail: "Now playing".into(),
                    action: "Pause",
                },
                ActivityRow {
                    kind: Kind::FocusMode,
                    tone: Tone::Muted,
                    title: "Do Not Disturb".into(),
                    detail: "Notifications silenced".into(),
                    action: "Turn off",
                },
            ],
            ..Default::default()
        };
        let render = |compositor: &mut super::WaylandCompositor| {
            compositor.force_full_redraw();
            assert!(compositor.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, compositor.output_fbo, W, H)
        };
        compositor.set_system_ui(Some(overlay.clone()));
        render(&mut compositor);
        let dims = |slot: usize| {
            compositor.sysui_textures[slot]
                .map_or((0., 0.), |(_, w, h)| (w as f32 / SCALE, h as f32 / SCALE))
        };
        let sizes = panel::SectionSizes {
            title: dims(0),
            query: (0., 0.),
            items: dims(2),
            hint: dims(3),
            row_icons: 0.,
        };
        let viewport = [0., 0., W as f32 / SCALE, H as f32 / SCALE];
        let panes = panel::PickerPanes::new(&overlay, viewport);
        let (w, h) = panes.target_size(&sizes, viewport[2], 0.);
        compositor
            .system_ui_island
            .advance_with_motion(std::time::Instant::now(), w, h, false);
        let before = render(&mut compositor);
        let card = IslandDock::for_bar(None, viewport).contained_rect(w, h, 0.);
        let layout = panes.layout(card, &sizes, &overlay, overlay.selected);
        let [x, y, rw, rh] = layout.selection.expect("second activity is selected");
        let point = (
            ((x + rw * 0.5) * SCALE) as f64,
            ((y + rh * 0.5) * SCALE) as f64,
        );
        assert!(matches!(
            compositor.system_ui_hit_test(point.0, point.1),
            Hit::Item(1, _)
        ));
        let list_size = compositor.sysui_textures[2].map(|(_, w, h)| (w, h));
        overlay.activity_rows[1].detail = "Silent until tomorrow".into();
        compositor.set_system_ui(Some(overlay));
        let after = render(&mut compositor);
        assert_ne!(before, after, "updated detail must reach the framebuffer");
        assert_eq!(
            list_size,
            compositor.sysui_textures[2].map(|(_, w, h)| (w, h))
        );
        assert!(matches!(
            compositor.system_ui_hit_test(point.0, point.1),
            Hit::Item(1, _)
        ));
    }
}

#[test]
fn wayland_layout_preview_releases_badge_and_never_inherits_capture_or_lock() {
    use crate::backend::api::{CompositorRect, LayoutPreview, LayoutPreviewKind, MonitorShade};
    use smithay::backend::renderer::gles::ffi;
    let Some(_headless) = HeadlessGl::new(GlApi::Gles3) else {
        return;
    };
    let gl = ffi::Gles2::load_with(|symbol| egl::get_proc_address(symbol) as *const c_void);
    unsafe {
        let mut compositor = super::WaylandCompositor::new(&gl, 800, 600, false).unwrap();
        compositor.snap_preview_enabled = true;
        let preview = LayoutPreview {
            target: CompositorRect::new(30., 70., 340., 420.),
            kind: LayoutPreviewKind::Insert {
                slot: 2,
                total: 3,
                display: Some(0),
            },
            peers: vec![CompositorRect::new(400., 70., 330., 200.)],
        };
        let render = |c: &mut super::WaylandCompositor| {
            c.force_full_redraw();
            assert!(c.render_frame(&gl, &[], None, false, false, false, None, false));
            read_fbo_frame(&gl, c.output_fbo, 800, 600)
        };
        let baseline = render(&mut compositor);
        compositor.set_layout_preview(preview.clone());
        compositor.snap_preview_opacity = 1.;
        let painted = render(&mut compositor);
        assert_ne!(baseline, painted);
        let badge = compositor
            .layout_preview
            .badge([30., 70., 340., 420.])
            .expect("visible insert badge");
        assert!(gl.IsTexture(badge.0) != 0);
        render(&mut compositor);
        assert_eq!(
            compositor
                .layout_preview
                .badge([30., 70., 340., 420.])
                .unwrap()
                .0,
            badge.0
        );
        let mut other = preview.clone();
        other.target.x = 410.;
        other.target.width = 300.;
        other.kind = LayoutPreviewKind::Insert {
            slot: 1,
            total: 2,
            display: Some(1),
        };
        compositor.set_layout_preview(other);
        assert_eq!(
            compositor.snap_preview_spring.unwrap().current(),
            [410., 70., 300., 420.]
        );
        compositor.set_snap_preview(None);
        assert!(
            compositor.snap_preview.is_none(),
            "layout exit must leave no generic fade"
        );
        compositor.set_layout_preview(preview.clone());
        compositor.overview_active = true;
        compositor.tick_snap_preview(0.016);
        assert!(!compositor.layout_preview.active() && compositor.snap_preview.is_none());
        compositor.overview_active = false;
        compositor.clear_snap_preview_immediate();
        let cleared = render(&mut compositor);
        assert!(!compositor.layout_preview.active());
        assert_eq!(gl.IsTexture(badge.0), 0);
        assert_eq!(baseline, cleared);
        compositor.set_layout_preview(preview.clone());
        compositor.capture_selection_active = true;
        compositor.set_snap_preview(Some((50., 90., 180., 100.)));
        render(&mut compositor);
        assert!(!compositor.layout_preview.active());
        compositor.capture_selection_active = false;
        compositor.clear_snap_preview_immediate();
        compositor.set_layout_preview(preview.clone());
        let shade = MonitorShade::new(0, 0, 0, 800, 600).unwrap();
        compositor.set_monitor_shades(&[shade]);
        render(&mut compositor);
        assert!(!compositor.layout_preview.active());
        compositor.set_layout_preview(preview);
        assert!(!compositor.layout_preview.active());
    }
}

#[cfg(feature = "x11-backends")]
#[test]
#[ignore = "paired GL timer benchmark, requires JWM_OVERVIEW_SKY_BASELINE"]
fn overview_sky_paired_timer() {
    use crate::backend::x11::compositor::shaders as s;
    let h = HeadlessGl::new(GlApi::GlCore33).expect("desktop GL 3.3 required");
    let gl = &h.gl;
    let baseline = std::fs::read_to_string(
        std::env::var_os("JWM_OVERVIEW_SKY_BASELINE").expect("set JWM_OVERVIEW_SKY_BASELINE"),
    )
    .expect("read baseline shader");
    let current = include_str!("../../compositor_common/overview_sky.glsl");
    assert_ne!(baseline, current);
    let old = s::OVERVIEW_BG_FRAGMENT_SHADER.replace(current, &baseline);
    assert_ne!(old, s::OVERVIEW_BG_FRAGMENT_SHADER);
    let programs = [old.as_str(), s::OVERVIEW_BG_FRAGMENT_SHADER]
        .map(|source| link(gl, s::VERTEX_SHADER, source).unwrap());
    let (w, h) = (1280, 720);
    let projection = ortho(w as f32, h as f32);
    unsafe {
        eprintln!(
            "renderer={} version={}",
            gl.get_parameter_string(glow::RENDERER),
            gl.get_parameter_string(glow::VERSION)
        );
        let query = gl.create_query().unwrap();
        let draw = |index: usize, angle, spin| {
            let program = programs[index];
            let pixels = render_program_frame(
                gl,
                program,
                [0; 4],
                w,
                h,
                [0.; 4],
                |gl| {
                    let u = |name: &str| gl.get_uniform_location(program, name);
                    gl.uniform_4_f32(u("u_rect").as_ref(), 0., 0., w as f32, h as f32);
                    gl.uniform_matrix_4_f32_slice(u("u_projection").as_ref(), false, &projection);
                    gl.uniform_1_f32(u("u_opacity").as_ref(), 1.);
                    gl.uniform_1_i32(u("u_overview").as_ref(), 1);
                    gl.uniform_1_f32(u("u_angle").as_ref(), angle);
                    gl.uniform_1_f32(u("u_spin").as_ref(), spin);
                    gl.uniform_2_f32(u("u_ground").as_ref(), 0.14, 0.72);
                    gl.uniform_3_f32(u("u_accent").as_ref(), 0.75, 0.23, 0.49);
                },
                |gl| {
                    gl.begin_query(glow::TIME_ELAPSED, query);
                    gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                    gl.end_query(glow::TIME_ELAPSED);
                },
            );
            let ns = gl.get_query_parameter_u64(query, glow::QUERY_RESULT);
            assert_eq!(gl.get_error(), glow::NO_ERROR);
            assert!(ns > 0);
            (pixels, ns)
        };
        for i in 0..36 {
            let angle = i as f32 * 0.17;
            let spin = (angle * 2.).sin().abs();
            let first = i % 2;
            let (a, t1) = draw(first, angle, spin);
            let (b, t2) = draw(1 - first, angle, spin);
            let diff = a.iter().zip(&b).map(|(x, y)| x.abs_diff(*y)).max().unwrap();
            assert!(diff <= 1, "pair {i}, max RGBA8 difference {diff}");
            let (base, patch) = if first == 0 { (t1, t2) } else { (t2, t1) };
            eprintln!("sky_pair,{i},{first},{base},{patch},{diff}");
        }
        gl.delete_query(query);
        for program in programs {
            gl.delete_program(program);
        }
    }
}
