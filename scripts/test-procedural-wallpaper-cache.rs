//! Standalone source-exact cache checks. Run test-procedural-wallpaper-cache.sh.
use glow::HasContext;
use std::ffi::{CString, c_char, c_void};
// Use the production body IDs for motion refinement, as in the compositor.
#[path = "../src/backend/compositor_common/animated_wallpaper.rs"]
#[allow(dead_code)]
pub(crate) mod animated_wallpaper;
mod backend {
    pub(crate) mod compositor_common {
        pub(crate) use crate::animated_wallpaper;
    }
}
#[path = "../src/backend/compositor_common/celestial/procedural_wallpaper_cache.rs"]
mod procedural_wallpaper_cache;
use procedural_wallpaper_cache as cache;
#[path = "../src/backend/compositor_common/celestial/sky_motion.rs"]
mod sky_motion;
unsafe extern "C" {
    fn eglGetPlatformDisplay(
        platform: u32,
        native: *mut c_void,
        attrs: *const isize,
    ) -> *mut c_void;
    fn eglInitialize(d: *mut c_void, major: *mut i32, minor: *mut i32) -> u32;
    fn eglBindAPI(api: u32) -> u32;
    fn eglChooseConfig(
        d: *mut c_void,
        attrs: *const i32,
        cfg: *mut *mut c_void,
        n: i32,
        count: *mut i32,
    ) -> u32;
    fn eglCreateContext(
        d: *mut c_void,
        cfg: *mut c_void,
        share: *mut c_void,
        attrs: *const i32,
    ) -> *mut c_void;
    fn eglMakeCurrent(
        d: *mut c_void,
        draw: *mut c_void,
        read: *mut c_void,
        ctx: *mut c_void,
    ) -> u32;
    fn eglDestroyContext(d: *mut c_void, ctx: *mut c_void) -> u32;
    fn eglTerminate(d: *mut c_void) -> u32;
    fn eglGetProcAddress(name: *const c_char) -> *const c_void;
}
fn unavailable(reason: &str) {
    assert_ne!(
        std::env::var("JWM_REQUIRE_HEADLESS_GL").as_deref(),
        Ok("1"),
        "required headless GL unavailable: {reason}"
    );
    eprintln!("SKIP: {reason}");
}

unsafe fn probe_program(gl: &glow::Context, es: bool, fragment: &str) -> glow::Program {
    unsafe {
        let prefix = if es {
            "#version 300 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2D;\n"
        } else {
            "#version 330 core\n"
        };
        let vertex = "void main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.-1.,0,1);}";
        let program = gl.create_program().unwrap();
        for (stage, source) in [
            (glow::VERTEX_SHADER, vertex),
            (glow::FRAGMENT_SHADER, fragment),
        ] {
            let shader = gl.create_shader(stage).unwrap();
            gl.shader_source(shader, &format!("{prefix}{source}"));
            gl.compile_shader(shader);
            assert!(
                gl.get_shader_compile_status(shader),
                "{}",
                gl.get_shader_info_log(shader)
            );
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        assert!(
            gl.get_program_link_status(program),
            "{}",
            gl.get_program_info_log(program)
        );
        gl.use_program(Some(program));
        program
    }
}

unsafe fn read_rgba(gl: &glow::Context, w: i32, h: i32) -> Vec<u8> {
    let mut pixels = vec![0; (w * h * 4) as usize];
    unsafe {
        gl.read_pixels(
            0,
            0,
            w,
            h,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut pixels)),
        );
    }
    pixels
}

/// Expand a 2x2 gradient into a non-square clip. Blue outside the grid stands
/// in for stale pixels from a previous output in the shared scratch texture.
unsafe fn motion_clip(gl: &glow::Context, es: bool, dst: glow::Framebuffer, ten_bit: bool) {
    unsafe {
        let program = probe_program(
            gl,
            es,
            r#"
            uniform int motion_pass;
            uniform vec4 motion_rect;
            uniform vec2 motion_grid;
            uniform sampler2D map;
            out vec4 color;
            void main() {
                if (motion_pass == 1) {
                    color = vec4(gl_FragCoord.xy - 0.5, 0., 1.);
                } else if (motion_pass == 2) {
                    vec2 p = (gl_FragCoord.xy - motion_rect.xy) * motion_grid / motion_rect.zw;
                    p = clamp(p, vec2(0.5), motion_grid - 0.5);
                    color = textureLod(map, p / vec2(textureSize(map, 0)), 0.);
                } else color = vec4(1.);
            }"#,
        );
        let motion = sky_motion::Program::new(gl, program);
        let mut scratch = cache::ProceduralFrameCache::default();
        let texture = scratch.motion_target(gl, [5, 4], ten_bit).unwrap();
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.viewport(0, 0, 8, 8);
        gl.disable(glow::SCISSOR_TEST);
        gl.clear_color(0., 0., 1., 1.);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.scissor(1, 2, 6, 4);
        gl.enable(glow::SCISSOR_TEST);
        gl.enable(glow::BLEND);
        {
            let _state = scratch.begin(gl);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        assert_eq!(scratch.motion_target(gl, [5, 4], ten_bit), Some(texture));
        motion.draw(gl, &scratch, texture, (1, 2, 6, 4), [2, 2]);
        assert!(gl.is_enabled(glow::SCISSOR_TEST) && gl.is_enabled(glow::BLEND));
        assert_eq!(
            gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING),
            Some(dst)
        );
        assert_eq!(gl.get_parameter_texture(glow::TEXTURE_BINDING_2D), None);
        let mut values = [0; 4];
        gl.get_parameter_i32_slice(glow::VIEWPORT, &mut values);
        assert_eq!(values, [0, 0, 8, 8]);
        gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut values);
        assert_eq!(values, [1, 2, 6, 4]);
        gl.get_uniform_i32(
            program,
            &gl.get_uniform_location(program, "motion_pass").unwrap(),
            &mut values,
        );
        assert_eq!(values[0], 0);
        for (i, pixel) in read_rgba(gl, 8, 8).chunks_exact(4).enumerate() {
            let (x, y) = (i % 8, i / 8);
            if (1..7).contains(&x) && (2..6).contains(&y) {
                assert_eq!(&pixel[2..], &[0, 255], "stale pixels at {x},{y}");
                assert!(pixel[0].abs_diff([0, 0, 85, 170, 255, 255][x - 1]) <= 1);
                assert!(pixel[1].abs_diff([0, 64, 191, 255][y - 2]) <= 1);
            } else {
                assert_eq!(pixel, &[0, 0, 255, 255], "escaped clip at {x},{y}");
            }
        }
        scratch.cleanup(gl);
        gl.use_program(None);
        gl.delete_program(program);
        eprintln!(
            "PASS: sky motion clip and reuse, software={}, ten-bit={ten_bit}",
            motion.software
        );
    }
}

/// Exercise the exact production mipmap adoption on both APIs. A high-frequency
/// source must converge to its area average; the conservative error fallback
/// must still expose the intact base image and restore the caller's binding.
unsafe fn equirectangular_mipmaps_preserve_state_and_base_fallback(gl: &glow::Context, es: bool) {
    unsafe {
        let source = gl.create_texture().unwrap();
        let sentinel = gl.create_texture().unwrap();
        let output = gl.create_texture().unwrap();
        let target = gl.create_framebuffer().unwrap();
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(output));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            8,
            4,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(target));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(output),
            0,
        );
        assert_eq!(
            gl.check_framebuffer_status(glow::FRAMEBUFFER),
            glow::FRAMEBUFFER_COMPLETE
        );
        gl.active_texture(glow::TEXTURE3);
        gl.bind_texture(glow::TEXTURE_2D, Some(source));
        let pixels: Vec<_> = (0..64 * 32)
            .flat_map(|index| {
                let value = if index % 2 == 0 { 0 } else { 255 };
                [value, value, value, 255]
            })
            .collect();
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            64,
            32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&pixels)),
        );
        gl.bind_texture(glow::TEXTURE_2D, Some(sentinel));
        assert!(cache::prepare_equirectangular_texture(gl, source));
        assert_eq!(
            gl.get_parameter_i32(glow::ACTIVE_TEXTURE),
            glow::TEXTURE3 as i32
        );
        assert_eq!(
            gl.get_parameter_texture(glow::TEXTURE_BINDING_2D),
            Some(sentinel)
        );
        assert_eq!(
            gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING),
            Some(target)
        );
        gl.bind_texture(glow::TEXTURE_2D, Some(source));
        for (parameter, expected) in [
            (glow::TEXTURE_WRAP_S, glow::REPEAT),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR_MIPMAP_LINEAR),
        ] {
            assert_eq!(
                gl.get_tex_parameter_i32(glow::TEXTURE_2D, parameter),
                expected as i32
            );
        }

        let program = probe_program(
            gl,
            es,
            "uniform sampler2D map;out vec4 color;void main(){vec2 uv=vec2((floor(gl_FragCoord.x)*8.+.5)/64.+1.,-.5);color=textureLod(map,uv,2.);}",
        );
        gl.uniform_1_i32(gl.get_uniform_location(program, "map").as_ref(), 3);
        gl.viewport(0, 0, 8, 4);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::BLEND);
        for fallback in [false, true] {
            if fallback {
                // A reported GL error must conservatively keep the original
                // image usable. This injects an error, not a simulated OOM.
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, -1);
                gl.bind_texture(glow::TEXTURE_2D, Some(sentinel));
                assert!(!cache::prepare_equirectangular_texture(gl, source));
                assert_eq!(
                    gl.get_parameter_texture(glow::TEXTURE_BINDING_2D),
                    Some(sentinel)
                );
                gl.bind_texture(glow::TEXTURE_2D, Some(source));
                assert_eq!(
                    gl.get_tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER),
                    glow::LINEAR as i32
                );
                assert_eq!(
                    gl.get_tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAX_LEVEL),
                    0
                );
            }
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            for pixel in read_rgba(gl, 8, 4).chunks_exact(4) {
                assert_eq!(pixel[3], 255);
                if fallback {
                    assert_eq!(
                        &pixel[..3],
                        &[0, 0, 0],
                        "base image survives error fallback"
                    );
                } else {
                    assert!(
                        pixel[..3].iter().all(|v| (127..=128).contains(v)),
                        "mipmaps must average alternating texels: {pixel:?}"
                    );
                }
            }
            assert_eq!(gl.get_error(), glow::NO_ERROR);
        }
        gl.use_program(None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.delete_program(program);
        gl.delete_framebuffer(target);
        for texture in [source, sentinel, output] {
            gl.delete_texture(texture);
        }
        eprintln!("PASS: equirectangular mipmap pixels, state, repeat, and base fallback");
    }
}

#[test]
fn surfaceless_frame_cache_state_pixels_precision_and_resize() {
    unsafe {
        for es in [false, true] {
            let null = std::ptr::null_mut();
            let d = eglGetPlatformDisplay(0x31DD, null, std::ptr::null());
            if d.is_null() || eglInitialize(d, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
                unavailable("surfaceless EGL unavailable");
                return;
            }
            if eglBindAPI(if es { 0x30A0 } else { 0x30A2 }) == 0 {
                eglTerminate(d);
                unavailable("requested GL API unavailable");
                return;
            }
            let mut cfg = null;
            let mut count = 0;
            if eglChooseConfig(
                d,
                [0x3033, 1, 0x3040, if es { 0x40 } else { 8 }, 0x3038].as_ptr(),
                &mut cfg,
                1,
                &mut count,
            ) == 0
                || count == 0
            {
                eglTerminate(d);
                unavailable("requested EGL config unavailable");
                return;
            }
            let ctx = eglCreateContext(d, cfg, null, [0x3098, 3, 0x3038].as_ptr());
            if ctx.is_null() || eglMakeCurrent(d, null, null, ctx) == 0 {
                if !ctx.is_null() {
                    eglDestroyContext(d, ctx);
                }
                eglTerminate(d);
                unavailable("surfaceless GL context unavailable");
                return;
            }
            let gl = glow::Context::from_loader_function(|name| {
                eglGetProcAddress(CString::new(name).unwrap().as_ptr())
            });
            eprintln!(
                "Renderer {} / {}",
                gl.get_parameter_string(glow::RENDERER),
                gl.get_parameter_string(glow::VERSION)
            );
            let vao = gl.create_vertex_array().unwrap();
            gl.bind_vertex_array(Some(vao));
            equirectangular_mipmaps_preserve_state_and_base_fallback(&gl, es);
            // Include SDR postprocessing: both HDR flags are false, but the
            // scene destination is RGB10_A2 and must retain all ten bits.
            for (hdr, output_ten_bit, postprocess_active) in [
                (false, false, false),
                (true, true, false),
                (false, false, true),
            ] {
                let ten_bit = cache::uses_ten_bit(hdr, output_ten_bit, postprocess_active);
                assert_eq!(ten_bit, hdr || output_ten_bit || postprocess_active);
                let dst = gl.create_framebuffer().unwrap();
                let tex = gl.create_texture().unwrap();
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    if ten_bit { glow::RGB10_A2 } else { glow::RGBA8 } as i32,
                    8,
                    8,
                    0,
                    glow::RGBA,
                    if ten_bit {
                        glow::UNSIGNED_INT_2_10_10_10_REV
                    } else {
                        glow::UNSIGNED_BYTE
                    },
                    glow::PixelUnpackData::Slice(None),
                );
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(dst));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(tex),
                    0,
                );
                assert_eq!(
                    gl.check_framebuffer_status(glow::FRAMEBUFFER),
                    glow::FRAMEBUFFER_COMPLETE
                );
                gl.disable(glow::SCISSOR_TEST);
                gl.clear_color(0.0, 0.0, 1.0, 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
                gl.viewport(1, 2, 3, 4);
                gl.scissor(2, 2, 2, 2);
                gl.enable(glow::SCISSOR_TEST);
                gl.enable(glow::BLEND);
                let mut c = cache::ProceduralFrameCache::default();
                assert!(c.ensure(&gl, 8, 8, ten_bit));
                assert!(!c.valid());
                assert_eq!(
                    gl.get_parameter_texture(glow::TEXTURE_BINDING_2D),
                    Some(tex)
                );
                assert_eq!(
                    gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING),
                    Some(dst)
                );
                {
                    let _state = c.begin(&gl);
                    assert!(!gl.is_enabled(glow::SCISSOR_TEST));
                    assert!(!gl.is_enabled(glow::BLEND));
                    gl.clear_color(if ten_bit { 513.0 / 1023.0 } else { 1.0 }, 0.0, 0.0, 1.0);
                    gl.clear(glow::COLOR_BUFFER_BIT);
                }
                c.finish();
                assert!(c.valid());
                assert!(gl.is_enabled(glow::SCISSOR_TEST));
                assert!(gl.is_enabled(glow::BLEND));
                let mut v = [0; 4];
                gl.get_parameter_i32_slice(glow::VIEWPORT, &mut v);
                assert_eq!(v, [1, 2, 3, 4]);
                c.present(&gl, [(0, 0, 4, 8)]);
                assert_eq!(
                    gl.get_parameter_framebuffer(glow::READ_FRAMEBUFFER_BINDING),
                    Some(dst)
                );
                let pixels = read_rgba(&gl, 8, 8);
                for y in 0..8 {
                    for x in 0..8 {
                        let i = (y * 8 + x) * 4;
                        assert_eq!(
                            &pixels[i..i + 4],
                            if (2..4).contains(&x) && (2..4).contains(&y) {
                                if ten_bit {
                                    &[128, 0, 0, 255]
                                } else {
                                    &[255, 0, 0, 255]
                                }
                            } else {
                                &[0, 0, 255, 255]
                            }
                        );
                    }
                }
                if ten_bit {
                    let mut packed = [0u8; 4];
                    gl.read_pixels(
                        2,
                        2,
                        1,
                        1,
                        glow::RGBA,
                        glow::UNSIGNED_INT_2_10_10_10_REV,
                        glow::PixelPackData::Slice(Some(&mut packed)),
                    );
                    assert_eq!(
                        u32::from_ne_bytes(packed) & 1023,
                        513,
                        "10-bit detail survives caching"
                    );
                }
                for _ in 0..120 {
                    assert!(c.ensure(&gl, 8, 8, ten_bit));
                    assert!(c.valid(), "unrelated repairs must not request regeneration");
                    c.present(&gl, [(0, 0, 4, 8)]);
                }
                assert!(c.ensure(&gl, 8, 8, ten_bit));
                assert!(c.valid());
                c.invalidate();
                assert!(!c.valid());
                assert!(c.ensure(&gl, 4, 4, ten_bit));
                assert!(!c.valid());
                assert!(!c.ensure(&gl, u32::MAX, 4, ten_bit));
                assert!(!c.valid());
                assert!(!c.ensure(&gl, u32::MAX, 4, ten_bit));
                assert!(c.ensure(&gl, 8, 8, ten_bit));
                c.cleanup(&gl);
                c.cleanup(&gl);
                assert!(!c.valid());
                if !postprocess_active {
                    motion_clip(&gl, es, dst, ten_bit);
                }
                // Verify FP16 scene-linear HDR cache preserves >1.0 values when supported.
                if !ten_bit && !postprocess_active {
                    assert!(sky_motion::hardware_volume_grid((0, 0, 3840, 2160), true).is_some());
                    let mut hdr_cache = cache::ProceduralFrameCache::default();
                    if hdr_cache.ensure_precision(&gl, 8, 8, cache::CachePrecision::Rgba16f)
                        == Some(cache::CachePrecision::Rgba16f)
                    {
                        assert_eq!(hdr_cache.precision(), cache::CachePrecision::Rgba16f);
                        assert_eq!(hdr_cache.precision().as_str(), "rgba16f");
                        let hdr_prog = probe_program(
                            &gl,
                            es,
                            "out vec4 o; void main(){ o = vec4(2.25, 1.5, 0.5, 1.0); }",
                        );
                        {
                            let _s = hdr_cache.begin(&gl);
                            gl.draw_arrays(glow::TRIANGLES, 0, 3);
                        }
                        hdr_cache.finish();
                        let hdr_dst = gl.create_framebuffer().unwrap();
                        let hdr_tex = gl.create_texture().unwrap();
                        gl.bind_texture(glow::TEXTURE_2D, Some(hdr_tex));
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::RGBA16F as i32,
                            8,
                            8,
                            0,
                            glow::RGBA,
                            glow::HALF_FLOAT,
                            glow::PixelUnpackData::Slice(None),
                        );
                        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(hdr_dst));
                        gl.framebuffer_texture_2d(
                            glow::FRAMEBUFFER,
                            glow::COLOR_ATTACHMENT0,
                            glow::TEXTURE_2D,
                            Some(hdr_tex),
                            0,
                        );
                        if gl.check_framebuffer_status(glow::FRAMEBUFFER)
                            == glow::FRAMEBUFFER_COMPLETE
                        {
                            hdr_cache.present(&gl, [(0, 0, 8, 8)]);
                            let mut fpx = [0f32; 4];
                            let bytes: &mut [u8] = std::slice::from_raw_parts_mut(
                                fpx.as_mut_ptr().cast(),
                                std::mem::size_of_val(&fpx),
                            );
                            gl.read_pixels(
                                4,
                                4,
                                1,
                                1,
                                glow::RGBA,
                                glow::FLOAT,
                                glow::PixelPackData::Slice(Some(bytes)),
                            );
                            if gl.get_error() == glow::NO_ERROR {
                                assert!(
                                    (fpx[0] - 2.25).abs() < 0.02 && (fpx[1] - 1.5).abs() < 0.02,
                                    "FP16 HDR >1.0 channel retention failed: {fpx:?}"
                                );
                            }
                        }
                        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(dst));
                        gl.delete_framebuffer(hdr_dst);
                        gl.delete_texture(hdr_tex);
                        gl.delete_program(hdr_prog);
                    }
                    hdr_cache.cleanup(&gl);
                }
                assert_eq!(gl.get_error(), glow::NO_ERROR);
                gl.delete_framebuffer(dst);
                gl.delete_texture(tex);
            }
            gl.bind_vertex_array(None);
            gl.delete_vertex_array(vao);
            eglMakeCurrent(d, null, null, null);
            eglDestroyContext(d, ctx);
            eglTerminate(d);
        }
    }
}
