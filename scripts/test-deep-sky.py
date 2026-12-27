#!/usr/bin/env python3
"""Render 3D nebulae, constellation guides and instanced labels on GL and GLES."""

import argparse
import ctypes as C
import hashlib
import json
import math
import os
import statistics
import subprocess
import time
from pathlib import Path

from PIL import Image, ImageChops, ImageStat

import importlib.util

os.environ.setdefault("LIBGL_ALWAYS_SOFTWARE", "1")
ROOT = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--output", type=Path, default=Path("/tmp/jwm-deep-sky-render"))
args = parser.parse_args()
args.output.mkdir(parents=True, exist_ok=True)
helper = args.output / "galaxy_shader_id.rs"
helper.write_text(
    "".join('#[path=' + json.dumps(str(ROOT / "src/backend/compositor_common" / (name + ".rs")))
            + '] mod ' + name + ';\n' for name in ("animated_wallpaper", "panorama", "deep_sky"))
    + '''
fn main() {
    let size: Vec<f64> = std::env::args().skip(1).map(|s| s.parse().unwrap()).collect();
    if let [w, h] = size[..] {
        let view = panorama::PanoramaView::default();
        let points = [1, 3].map(|i| {
            let direction = deep_sky::galactic_to_world(deep_sky::DEEP_SKY_TARGETS[i].direction());
            view.project(direction, [w, h]).unwrap()
        });
        let omitted = deep_sky::omitted_fields(view, [w as f32, h as f32], 5.5);
        println!("[{:?}, {}]", points, omitted);
        return;
    }
    let distances: Vec<_> = deep_sky::DEEP_SKY_TARGETS.iter()
        .map(|t| deep_sky::NebulaView::fitted(*t, 4.0/3.0).distance).collect();
'''
    + 'println!("[{}, {:?}]", animated_wallpaper::CelestialBody::Galaxy.shader_id() + 1, distances); }\n'
)
subprocess.run(["rustc", "--edition=2024", "-Awarnings", str(helper), "-o", str(args.output / "galaxy_shader_id")], check=True)
GALAXY_SHADER_ID, CAMERA_DISTANCES = json.loads(subprocess.check_output([str(args.output / "galaxy_shader_id")]))
spec = importlib.util.spec_from_file_location("nebula_assets", ROOT / "scripts/prepare-astronomy-nebulae.py")
prepare = importlib.util.module_from_spec(spec)
spec.loader.exec_module(prepare)


def credit_rows(atlas, target, width, height):
    """Read continuous source runs, in order, at the expected native positions."""
    entry = prepare.geometry(target)
    (title, main, tail, tail_split), (left, centre, right) = prepare.credit_layout(atlas, entry)
    capacity = width - 32
    cuts = [0, main]
    if main > capacity:
        cuts[1:1] = [centre] if max(centre, main - centre) <= capacity else [left, right]
    runs = [(0, 0, title)] + [(1, a, b) for a, b in zip(cuts, cuts[1:])]
    if tail:
        runs += [(2, 0, tail)] if tail <= capacity else [(2, 0, tail_split), (2, tail_split, tail)]
    longest = max(b - a for _, a, b in runs)
    x, y = [round(a * n) for a, n in zip(entry["credit_rect"], atlas.size)]
    left = (width - longest) // 2
    top = height - 20 - len(runs) * 17
    assert left >= 6 and top >= 0
    for i, (row, a, b) in enumerate(runs):
        src = (x + 6 + a, y + 8 + row*17, x + 6 + b, y + 8 + (row+1)*17)
        dst = (left, top + i*17, left + b - a, top + (i+1)*17)
        yield dst, atlas.crop(src)


def encoded_credit(channel):
    v = channel / 255
    linear = v * (v * (v * .305306011 + .682171111) + .012522878)
    return round(255 * (.65 * linear)**(1 / 2.2))


def disc_ripple(frame):
    # Looking along the long axis, depth bands trace ellipses with the
    # volume's 0.78 depth/height ratio. Average around each ellipse to
    # suppress stars, then reject broad gradients by second differencing.
    pixels = frame.convert("L").load()
    w, h = frame.size
    arc = [(math.cos(i * math.tau / 768), 0.78 * math.sin(i * math.tau / 768))
           for i in range(768)]
    profile = [statistics.mean(pixels[int(w/2 + r*x), int(h/2 + r*y)] for x, y in arc)
               for r in range(24, 230)]
    return statistics.pstdev(a + c - 2*b for a, b, c in zip(profile, profile[4:], profile[8:]))


def stellar_profile(core, floor):
    """Approximate excess light above the gas, horizontal centroid and RMS width."""
    background = (floor / 255)**2.2
    light = [max(0, (v / 255)**2.2 - background) for v in core.convert("L").tobytes()]
    flux = sum(light)
    assert flux > 22 and max(light) > 0.2, ("lost stellar core", flux, max(light))
    columns = [sum(light[x::core.width]) / flux for x in range(core.width)]
    centre = sum(x*p for x, p in enumerate(columns))
    width = math.sqrt(sum((x-centre)**2*p for x, p in enumerate(columns)))
    return flux, centre, width


targets = json.loads((ROOT / "assets/astronomy/deep-sky-catalog.json").read_text())
shaders = ROOT / "src/backend/compositor_common/celestial/shaders"
source = (shaders / "animated_wallpaper.frag").read_text()
for marker, filename in (("COSMIC_SKY", "cosmic_sky.glsl"), ("DEEP_SKY_CATALOG", "deep_sky_catalog.glsl"), ("PLANET_SURFACE", "planet_surface.glsl"), ("EARTH_LAYERS", "earth_layers.glsl"), ("SOLAR_OPTICS", "solar_optics.glsl")):
    source = source.replace("// JWM_" + marker + "_INCLUDE", (shaders / filename).read_text())
assert "// JWM_" not in source

E = C.CDLL("libEGL.so.1")
P, I, U, F = C.c_void_p, C.c_int, C.c_uint, C.c_float
E.eglGetProcAddress.argtypes = [C.c_char_p]
E.eglGetProcAddress.restype = P


def egl(name, result, types):
    fn = getattr(E, name)
    fn.restype, fn.argtypes = result, types
    return fn


def gl(name, result, types):
    address = E.eglGetProcAddress(name.encode())
    assert address, name
    return C.CFUNCTYPE(result, *types)(address)


def attrs(*values):
    return (I * len(values))(*values)


platform = C.CFUNCTYPE(P, U, P, C.POINTER(I))(E.eglGetProcAddress(b"eglGetPlatformDisplayEXT"))
display = platform(0x31DD, None, None)
major, minor = I(), I()
assert egl("eglInitialize", U, [P, C.POINTER(I), C.POINTER(I)])(display, C.byref(major), C.byref(minor))
W, H = 800, 600
metrics = {}
for es in (False, True):
    api = "gles300" if es else "gl330"
    assert egl("eglBindAPI", U, [U])(0x30A0 if es else 0x30A2)
    config, count = P(), I()
    assert egl("eglChooseConfig", U, [P, C.POINTER(I), C.POINTER(P), I, C.POINTER(I)])(
        display, attrs(0x3033, 1, 0x3040, 0x40 if es else 8, 0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3038), C.byref(config), 1, C.byref(count)
    ) and count.value
    context = egl("eglCreateContext", P, [P, P, P, C.POINTER(I)])(
        display, config, None, attrs(0x3098, 3, 0x3038) if es else attrs(0x3098, 3, 0x30FB, 3, 0x30FD, 1, 0x3038)
    )
    surface = egl("eglCreatePbufferSurface", P, [P, P, C.POINTER(I)])(display, config, attrs(0x3057, W, 0x3056, H, 0x3038))
    assert context and surface
    assert egl("eglMakeCurrent", U, [P, P, P, P])(display, surface, surface, context)

    def compile_shader(text, kind):
        if es:
            text = "#version 300 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2D;\n" + text.split("\n", 1)[1]
        shader = gl("glCreateShader", U, [U])(kind)
        string = C.c_char_p(text.encode())
        gl("glShaderSource", None, [U, I, C.POINTER(C.c_char_p), C.POINTER(I)])(shader, 1, C.byref(string), None)
        gl("glCompileShader", None, [U])(shader)
        good = I()
        gl("glGetShaderiv", None, [U, U, C.POINTER(I)])(shader, 0x8B81, C.byref(good))
        log = C.create_string_buffer(8192)
        gl("glGetShaderInfoLog", None, [U, I, C.POINTER(I), P])(shader, 8192, None, log)
        assert good.value, log.value.decode()
        return shader

    vertex = compile_shader("#version 330 core\nvoid main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.0-1.0,0,1);}", 0x8B31)
    fragment = compile_shader(source, 0x8B30)
    program = gl("glCreateProgram", U, [])()
    for shader in (vertex, fragment):
        gl("glAttachShader", None, [U, U])(program, shader)
    gl("glLinkProgram", None, [U])(program)
    good = I()
    gl("glGetProgramiv", None, [U, U, C.POINTER(I)])(program, 0x8B82, C.byref(good))
    assert good.value, "deep sky shader link failed"
    gl("glUseProgram", None, [U])(program)
    vao = U()
    gl("glGenVertexArrays", None, [I, C.POINTER(U)])(1, C.byref(vao))
    gl("glBindVertexArray", None, [U])(vao)
    gl("glViewport", None, [I, I, I, I])(0, 0, W, H)

    def location(name):
        return gl("glGetUniformLocation", I, [U, C.c_char_p])(program, name.encode())

    def integer(name, value):
        gl("glUniform1i", None, [I, I])(location(name), value)

    def number(name, value):
        gl("glUniform1f", None, [I, F])(location(name), value)

    def upload(path, unit):
        image = Image.open(path).convert("RGBA")
        texture = U()
        gl("glGenTextures", None, [I, C.POINTER(U)])(1, C.byref(texture))
        gl("glActiveTexture", None, [U])(0x84C0 + unit)
        gl("glBindTexture", None, [U, U])(0x0DE1, texture)
        data = C.create_string_buffer(image.tobytes())
        gl("glTexImage2D", None, [U, I, I, I, I, I, U, U, P])(0x0DE1, 0, 0x8058, image.width, image.height, 0, 0x1908, 0x1401, data)
        # Match prepare_equirectangular_texture. Clamping longitude made
        # a catalogue star blink as the seam crossed an Orion camera ray.
        for key, value in ((0x2800, 0x2601), (0x2801, 0x2703), (0x2802, 0x2901), (0x2803, 0x812F)):
            gl("glTexParameteri", None, [U, U, I])(0x0DE1, key, value)
        gl("glGenerateMipmap", None, [U])(0x0DE1)
        return texture

    sky = upload(ROOT / "assets/astronomy/galaxy-nasa-4k.png", 2)
    atlas = upload(ROOT / "assets/astronomy/deep-sky-atlas.jpg", 3)
    integer("sky_map", 2)
    integer("sky_enabled", 1)
    integer("deep_sky_map", 3)
    integer("panorama_enabled", 1)
    integer("celestial_body", GALAXY_SHADER_ID)
    integer("cosmic_scientific", 1)
    gl("glUniform2f", None, [I, F, F])(location("resolution"), W, H)
    gl("glUniform2f", None, [I, F, F])(location("canvas_origin"), 0, 0)

    def world(q):
        return [-0.3746065934 * q[1] - 0.9271838546 * q[2], 0.9271838546 * q[1] - 0.3746065934 * q[2], q[0]]

    timings = []

    def render(index, fov, mapped=True, overview=False, back=False, orbit=0, distance=None, blend=None, markers=True):
        geometry = prepare.geometry(targets[index])
        catalog_distance = math.sqrt(sum(v * v for v in geometry["position_ly"]))
        direction = [v / catalog_distance for v in geometry["position_ly"]]
        matrix = world(geometry["right"]) + world(geometry["up"]) + world(direction)
        if back:
            matrix = [-v if i < 3 or i >= 6 else v for i, v in enumerate(matrix)]
        gl("glUniformMatrix3fv", None, [I, I, C.c_ubyte, C.POINTER(F)])(location("panorama_view"), 1, 0, (F * 9)(*matrix))
        number("panorama_fov", fov)
        integer("cosmic_focus_target", 0 if overview else index + 1)
        integer("deep_sky_mapped", int(mapped))
        number("deep_sky_locator_radius", min(H * 0.42, max(5.5, 5.5 * math.tan(math.radians(30)) / math.tan(math.radians(fov / 2)))) if markers else -1)
        number("nebula_blend", (0 if overview else 1) if blend is None else blend)
        number("nebula_distance", CAMERA_DISTANCES[index] if distance is None else distance)
        c, t = math.cos(orbit), math.sin(orbit)
        gl("glUniformMatrix3fv", None, [I, I, C.c_ubyte, C.POINTER(F)])(location("nebula_orbit"), 1, 0, (F * 9)(c, 0, -t, 0, 1, 0, t, 0, c))
        started = time.perf_counter()
        gl("glDrawArrays", None, [U, I, I])(4, 0, 3)
        pixels = (C.c_ubyte * (W * H * 4))()
        gl("glReadPixels", None, [I, I, I, I, U, U, P])(0, 0, W, H, 0x1908, 0x1401, pixels)
        timings.append((time.perf_counter() - started) * 1000)
        assert gl("glGetError", U, [])() == 0
        return Image.frombytes("RGBA", (W, H), bytes(pixels)).transpose(Image.FLIP_TOP_BOTTOM).convert("RGB")

    def volume_difference(a, b):
        # Exclude the source-credit strip: only actual cloud pixels count.
        difference = ImageChops.difference(a, b).crop((0, 0, W, H - 120))
        return sum(ImageStat.Stat(difference).mean) / 3

    eye = location("sky_observer")
    local_eye = location("nebula_observer")
    assert eye >= 0 and local_eye >= 0, (api, "missing observer controls")
    shift_sky = gl("glUniform3f", None, [I, F, F, F])
    shift_local = gl("glUniform2f", None, [I, F, F])
    # Unit 3 still contains the source atlas. Hide its finest three levels
    # without changing its palette samples, sky, stars or camera. A shader
    # using only broad colour swatches must fail this comparison.
    set_texture = gl("glTexParameteri", None, [U, U, I])
    rows = []
    for index, target in enumerate(targets):
        geometry = prepare.geometry(target)
        distance = target["distance_ly"]
        fov = math.degrees(2 * math.atan(max(geometry["half_size_ly"][1], geometry["half_size_ly"][0] / (W / H)) * 1.12 / distance))
        focus = render(index, fov)
        set_texture(0x0DE1, 0x813A, 3)  # GL_TEXTURE_MIN_LOD
        coarse = render(index, fov)
        set_texture(0x0DE1, 0x813A, -1000)
        detail = volume_difference(focus, coarse)
        assert detail > 0.20, (api, target["id"], "source filaments unresolved", detail)
        empty = render(index, fov, mapped=False)
        difference = volume_difference(focus, empty)
        assert difference > 2, (api, target["id"], "observed source palette absent", difference)
        zoomed = render(index, fov, distance=CAMERA_DISTANCES[index] / 2)
        assert sum(ImageStat.Stat(ImageChops.difference(focus, zoomed)).mean) / 3 > 3, (api, target["id"], "camera dolly did not change the volume")
        assert ImageChops.difference(render(index, fov, back=True, overview=True), render(index, fov, mapped=False, back=True, overview=True)).getbbox() is None, "image rendered behind observer"
        side = render(index, fov, orbit=math.pi / 2)
        side_empty = render(index, fov, orbit=math.pi / 2, mapped=False)
        assert sum(ImageStat.Stat(ImageChops.difference(focus, side)).mean) / 3 > 2, (api, target["id"], "orbit did not reveal 3D depth")
        assert volume_difference(side, side_empty) > 0.25, (api, target["id"], "volume collapsed side-on")
        side.save(args.output / f"{api}-{target['id']}-side.png")
        focus.save(args.output / f"{api}-{target['id']}.png")
        zoomed.save(args.output / f"{api}-{target['id']}-zoom.png")
        # Geometry must exist independently of a photograph. Comparing with
        # an empty distant view excludes the invariant source-credit strip.
        distant_empty = render(index, fov, mapped=False, distance=30)
        assert volume_difference(empty, distant_empty) > 0.3, (api, target["id"], "density depended on source photograph")
        reverse = render(index, fov, orbit=math.pi)
        full_orbit = render(index, fov, orbit=math.tau)
        assert volume_difference(focus, full_orbit) < 0.02, (api, target["id"], "full orbit did not return to stable geometry")
        assert volume_difference(focus, reverse) > 0.25, (api, target["id"], "front and rear did not reveal distinct geometry")
        reverse.save(args.output / f"{api}-{target['id']}-rear.png")
        if index in (0, 3, 4, 9, 11):
            render(index, fov, orbit=math.pi / 4).save(args.output / f"{api}-{target['id']}-diagonal.png")
        # Keep the orientation fixed. The camera must be able to look around
        # foreground filaments without rotating the model or its credit.
        shift_local(local_eye, 0.6, -0.2)
        shifted = render(index, fov)
        shift_local(local_eye, 0, 0)
        depth = volume_difference(focus, shifted)
        assert depth > 0.15, (api, target["id"], "no off-axis depth", depth)
        assert ImageChops.difference(focus, render(index, fov)).getbbox() is None, "return drift"
        if index == 0:
            credit = (W // 3, H - 36, 2 * W // 3, H - 21)
            assert ImageChops.difference(focus, shifted).crop(credit).getbbox() is None, "credit moved"
            shifted.save(args.output / f"{api}-orion-shift.png")
        rows.append({"target": target["id"], "fov_degrees": fov, "distance_ly": distance,
                     "mean_source_detail_difference": detail,
                     "mean_source_palette_difference": difference, "observer_difference": depth})
        # The fitted side views stay outside the discs. Fly into each one
        # before looking across it. A flat or black frame has no ripples
        # either, so also require a luminous centre and visible structure.
        if target["id"] in ("andromeda", "triangulum"):
            eye_distance = 2.12 if target["id"] == "andromeda" else 1.30
            interior = render(index, fov, orbit=math.pi / 2, distance=eye_distance)
            interior.save(args.output / f"{api}-{target['id']}-inside.png")
            centre = ImageStat.Stat(interior.crop((W//4, H//5, 3*W//4, 4*H//5)).convert("L"))
            assert 40 < centre.mean[0] < 115 and centre.stddev[0] > 15, (api, target["id"], "flat disc")
            ripple = disc_ripple(interior)
            assert ripple < 0.95, (api, target["id"], "concentric dust bands", ripple)
            rows[-1]["disc_ripple"] = ripple
        if target["id"] == "triangulum":
            # Move two isolated M33 cores by a pixel in eighths. Fixed camera
            # poses exclude real changes in distance and dust transmission.
            origin = location("canvas_origin")
            for angle, box, floor, flux_limit, width_limit in (
                (85, (503, 450, 517, 482), 55, 0.012, 1.53),
                (95, (260, 110, 291, 149), 135, 0.025, 1.19),
            ):
                profiles = []
                for step in range(9):
                    shift_local(origin, step / 8, 0)
                    frame = render(index, fov, orbit=math.radians(angle), distance=eye_distance)
                    if step == 0:
                        frame.save(args.output / f"{api}-triangulum-{angle}.png")
                    profiles.append(stellar_profile(frame.crop(box), floor))
                shift_local(origin, 0, 0)
                flux, centres, widths = zip(*profiles)
                error = max(abs(x - centres[0] - i/8) for i, x in enumerate(centres))
                variation = (max(flux) - min(flux)) / statistics.mean(flux)
                assert variation < flux_limit and error < 0.045, (api, angle, variation, error)
                assert max(widths) < width_limit, (api, angle, "blurred core", widths)
                rows[-1][f"core_{angle}"] = {
                    "mean_flux": statistics.mean(flux), "flux_variation": variation,
                    "max_error_px": error, "mean_sigma_px": statistics.mean(widths),
                }
    # Turn each credit strip white. The gas must never sample a letter
    # or its backing, even in Andromeda's very short image rectangle.
    patch = gl("glTexSubImage2D", None, [U, I, I, I, I, I, U, U, P])
    with Image.open(ROOT / "assets/astronomy/deep-sky-atlas.jpg") as original:
        for blank in (True, False):
            for target in targets:
                rect = prepare.geometry(target)["credit_rect"]
                x, y, w, h = [round(a*b) for a, b in zip(rect, original.size * 2)]
                data = (b"\xff" * (w*h*4) if blank else
                        original.crop((x, y, x + w, y + h)).convert("RGBA").tobytes())
                patch(0x0DE1, 0, x, y, w, h, 0x1908, 0x1401, C.create_string_buffer(data))
            gl("glGenerateMipmap", None, [U])(0x0DE1)
            if blank:
                for index, target in enumerate(targets):
                    image = render(index, rows[index]["fov_degrees"])
                    with Image.open(args.output / f"{api}-{target['id']}.png") as focus:
                        difference = ImageChops.difference(image, focus).getbbox()
                        assert difference and difference[1] >= H - 90, (
                            api, target["id"], "credit leaked into gas", difference)
    overview = render(1, 60, overview=True)
    overview.save(args.output / f"{api}-overview.png")
    # In a wide view this Hubble field is subpixel. Its centre must still have
    # a visible locator, using the actual scene ID uploaded by the compositor.
    pixel = overview.getpixel((W // 2, H // 2))
    assert pixel[2] > pixel[0] + 10, (api, "missing blue target locator", pixel)
    enlarged = render(1, 2, overview=True)
    unmarked = render(1, 2, overview=True, markers=False)
    # Inspect the catalogue to the right of M8, outside the cloud itself.
    # At maximum magnification the bright stars should still have cores,
    # without spreading their light across hundreds of adjacent pixels.
    stars = unmarked.crop((5 * W // 8, 0, W, H)).convert("L")
    bright_pixels = sum(stars.histogram()[120:])
    assert 0 < bright_pixels < 300, (api, "unresolved or bloated star cores", bright_pixels)
    ring_difference = ImageChops.difference(enlarged, unmarked)
    radius = 5.5 * math.tan(math.radians(30)) / math.tan(math.radians(1))
    ring_x = W // 2 + int(round(radius))
    assert max(ring_difference.getpixel((ring_x, H // 2))) > 15, (api, "locator did not grow with the lens")
    enlarged.save(args.output / f"{api}-enlarged-locator.png")
    start = render(0, 4, blend=0)
    half = render(0, 4, blend=0.5)
    end = render(0, 4, blend=1)
    assert ImageChops.difference(start, half).getbbox() and ImageChops.difference(half, end).getbbox(), "crossfade endpoint jumped"
    half.save(args.output / f"{api}-transition.png")
    near = render(0, 4, distance=0.7, orbit=2.1)
    assert sum(ImageStat.Stat(near).mean) > 1, "camera inside volume rendered black"
    # Driver JIT may defer compilation to the first draw. Report it separately
    # from steady draws; timings still include synchronous framebuffer readback.
    steady = timings[1:]
    metrics[api] = {"renderer": gl("glGetString", C.c_char_p, [U])(0x1F01).decode(),
                    "version": gl("glGetString", C.c_char_p, [U])(0x1F02).decode(),
                    "source_sha256": hashlib.sha256(source.encode()).hexdigest(),
                    "targets": rows, "first_frame_ms": timings[0],
                    "magnified_star_pixels": bright_pixels,
                    "mean_frame_ms": sum(steady) / len(steady),
                    "p95_frame_ms": sorted(steady)[int(len(steady) * 0.95)]}

    # Reassemble the ordered title, credit and continuation pixels from
    # every source. Native 13px glyphs must survive every wrap without
    # clipping, reordering, fading or subpixel resampling. Restrict draws
    # to the lower strip to keep this inexpensive on software GLES.
    peak = lines = 0
    lut = list(map(encoded_credit, range(256))) * 3
    with Image.open(ROOT / "assets/astronomy/deep-sky-atlas.jpg") as original:
        gl("glEnable", None, [U])(0x0C11)
        for width, height in ((640, 360), (360, 600), (320, 240)):
            gl("glViewport", None, [I, I, I, I])(0, 0, width, height)
            gl("glScissor", None, [I, I, I, I])(0, 0, width, 146)
            gl("glUniform2f", None, [I, F, F])(location("resolution"), width, height)
            for i, target in enumerate(targets):
                frame = render(i, rows[i]["fov_degrees"]).crop((0, H - height, width, H))
                for box, source_run in credit_rows(original, target, width, height):
                    expected = source_run.point(lut)
                    delta = ImageChops.difference(frame.crop(box), expected)
                    peak = max(peak, max(v for _, v in delta.getextrema()))
                    assert peak <= 1, (api, target["id"], width, box, "credit changed", peak)
                    lines += 1
        # The longest strip on a 180px preview must leave its centre clear.
        gl("glViewport", None, [I, I, I, I])(0, 0, 320, 180)
        gl("glUniform2f", None, [I, F, F])(location("resolution"), 320, 180)
        compact = render(4, rows[4]["fov_degrees"])
        integer("motion_pass", 1)
        gl("glUniform4f", None, [I, F, F, F, F])(location("motion_rect"), 0, 0, 320, 180)
        gl("glUniform2f", None, [I, F, F])(location("motion_grid"), 320, 180)
        clean = render(4, rows[4]["fov_degrees"])
        integer("motion_pass", 0)
        changed = ImageChops.difference(compact, clean).getbbox()
        assert changed and changed[1] >= H - 84, (api, "credit obscured M31", changed)
        for j in range(5):
            y = H - 5 - (j+1)*14
            ink = compact.crop((15, y, 305, y+14)).convert("L")
            assert sum(ink.histogram()[100:]) > 50, (api, "missing compact credit", j)
        gl("glDisable", None, [U])(0x0C11)
        gl("glViewport", None, [I, I, I, I])(0, 0, W, H)
        gl("glUniform2f", None, [I, F, F])(location("resolution"), W, H)
    metrics[api]["credit"] = {"native_lines": lines, "max_channel_error": peak, "compact_bounds": changed}

    # A foreground screen must redden the distant sky itself. Inject a
    # uniform density inside a known slab, keeping the production integrator,
    # ray bounds, partial first cell and embedded source kernel.
    probe_source = source.split("void main() {", 1)[0]
    field = "vec4 cosmic_nebula_field(vec3 q, int target, float visibility) {"
    assert field in probe_source
    probe_source = probe_source.replace(field, field + """
    if (target==0) return vec4(0.,abs(q.z)<.5 ? .4 : 0.,0.,0.);
    if (target>=3) {
        // Adjacent columns cross the old 1.2% cutoff in different cells.
        // Identical physical widths must still yield almost identical light.
        float rho=-log(.012)/(.39*2.25)+(target==3 ? -.005 : .005);
        return vec4(0.,abs(q.z)<.5 ? rho : 0.,0.,0.);
    }
    float sheet_density=target==1 ? 1. : 24.;
    return vec4(0.,q.z>0. && q.z<1./12. ? sheet_density : 0.,0.,0.);
""") + """
void main() {
    int i=int(gl_FragCoord.x);
    vec3 light;
    if(i>=17) {
        // The middle of M42's second line has no title above it. Walk
        // from the opaque backing to the untouched sky in four-pixel steps.
        vec2 p=vec2(640.,37.+4.*float(i-17));
        light=vec3(cosmic_nebula_credit(p,vec2(1280.,800.),0).a);
    } else if(i>=12) {
        // A neutral core on a red field, a blue point on a still bluer
        // field, a flat disc, the wing of a star and a coloured filament.
        // Per-channel high-pass filters invent complementary colours here.
        vec3 rgb=i==13 ? vec3(.23,.33,.72) : i==16 ? vec3(.22,.44,.55) : vec3(.45);
        vec3 local=i==13 ? vec3(.18,.15,.78) : i>=14 && i<=15 ? rgb : vec3(.63,.19,.16);
        light=nebula_detail(rgb,local,i==15 ? vec3(.56) : rgb,i!=16);
    } else if(i<3) {
        // A full chord, a ray starting inside and a grazing miss.
        vec3 eye=vec3(i==2 ? 1.1 : 0.,0.,i==1 ? 0.78*.23 : 2.);
        light=nebula_march(eye,vec3(0.,0.,-1.),0,vec3(1.),false);
    } else if(i>=10) {
        vec3 sky=nebula_march(vec3(0.,0.,2.),vec3(0.,0.,-1.),i-7,vec3(1.),false);
        light=pow(sky,vec3(1./2.2));
    } else if(i>=7) {
        // A single dust cell against a dark sky. Compare the two sides
        // of the illuminated sheet, then make the same cell opaque.
        float side=i==8 ? -1. : 1.;
        light=16.*nebula_march(vec3(0.,0.,side*2.),vec3(0.,0.,-side),
                               i==9 ? 2 : 1,vec3(0.),false);
    } else {
        // One bright procedural source in Orion. Compare angular profiles
        // on the same ray at two depths, then add dust within its own cell.
        vec3 cell=vec3(-2.,0.,0.);
        vec4 rnd=nebula_random(nebula_cell(cell));
        float depth=i==4 ? .2 : 1.;
        vec3 p=(cell+.34+.32*rnd.xyz)/7.;
        p.x+=depth*(i==5 ? .01 : .0021);
        vec3 extinction=i==6 ? vec3(5.,10.,20.) : vec3(0.);
        light=nebula_stars(p,vec3(1.,1.,.78),vec3(0.,0.,-1.),.08,
                           depth,.0008,extinction,0)*.25;
    }
    frag_color=vec4(light,1.);
}
"""
    probe = gl("glCreateProgram", U, [])()
    probe_fragment = compile_shader(probe_source, 0x8B30)
    for shader in (vertex, probe_fragment):
        gl("glAttachShader", None, [U, U])(probe, shader)
    gl("glLinkProgram", None, [U])(probe)
    gl("glGetProgramiv", None, [U, U, C.POINTER(I)])(probe, 0x8B82, C.byref(good))
    assert good.value
    gl("glUseProgram", None, [U])(probe)
    columns = 24
    gl("glViewport", None, [I, I, I, I])(0, 0, columns, 1)

    def screen(mapped):
        uniform = gl("glGetUniformLocation", I, [U, C.c_char_p])(probe, b"deep_sky_mapped")
        gl("glUniform1i", None, [I, I])(uniform, int(mapped))
        blend = gl("glGetUniformLocation", I, [U, C.c_char_p])(probe, b"nebula_blend")
        gl("glUniform1f", None, [I, F])(blend, 1)
        gl("glDrawArrays", None, [U, I, I])(4, 0, 3)
        data = (C.c_ubyte * (4 * columns))()
        gl("glReadPixels", None, [I, I, I, I, U, U, P])(0, 0, columns, 1, 0x1908, 0x1401, data)
        return [data[i:i+3] for i in range(0, 4 * columns, 4)]

    rgb = screen(False)
    assert rgb[7:10] == [[0, 0, 0]] * 3, (api, "unexpected reflection without map", rgb)
    neutral, blue, flat, wing, filament = rgb[12:17]
    assert 100 < min(neutral) and max(neutral) - min(neutral) <= 1, (api, "false colour", neutral)
    assert blue[2] > blue[1] > blue[0] > 0, (api, "stellar hue", blue)
    assert max(flat) == 0 and 0 < min(wing) <= max(wing) < min(neutral), (api, "stellar wing", flat, wing)
    assert abs(filament[1] - 2*filament[0]) <= 1 and abs(filament[2] - 2.5*filament[0]) <= 2, (
        api, "filament hue", filament)
    metrics[api]["telescope_detail"] = {"neutral": neutral, "blue": blue, "flat": flat,
                                        "wing": wing, "filament": filament}
    # Check display values because even one percent of linear light
    # causes a conspicuous jump in a dark silhouette during an orbit.
    for sample, delta in zip(rgb[10:12], (-.005, .005)):
        rho = -math.log(.012) / (.39 * 2.25) + delta
        for value, cross in zip(sample, (2.25, 3.3, 4.7)):
            expected = 255 * math.exp(-.78 * rho * cross / 2.2)
            assert abs(value - expected) <= 1, (api, "opaque column", rgb[10:12])
    for sample, path in zip(rgb[:3], [1, .73, 0]):
        for value, extinction in zip(sample, (2.25, 3.3, 4.7)):
            assert abs(value - 255 * math.exp(-.4 * extinction * .78 * path)) <= 1, (api, "dust column", rgb)
    assert max(rgb[5]) == 0 and 15 < min(rgb[3]) <= max(rgb[3]) < 254, (api, "star extent", rgb)
    for far, near, behind, coeff in zip(rgb[3], rgb[4], rgb[6], (5, 10, 20)):
        assert abs(near - far) <= 1, (api, "near star expanded", rgb)
        assert abs(behind - far * math.exp(-.04 * coeff)) <= 1, (api, "stellar extinction", rgb)
    # Integrate one 1/12-wide cell independently. The cluster is offset
    # from the line of sight, so reversing the ray changes only the phase.
    mapped = screen(True)
    opacity = [v[0] for v in mapped[17:]]
    assert not any(v[0] for v in rgb[17:]), (api, "credit without atlas")
    assert opacity[0] == 255 and opacity[-1] == 0 and all(
        a > b for a, b in zip(opacity, opacity[1:])), (api, "hard credit edge", opacity)
    metrics[api]["credit"]["edge_opacity"] = opacity
    reflection = mapped[7:10]
    # The light at z=.10 is in front of z=1/24 for a +z observer.
    # Looking from -z instead puts the sheet between the light and eye.
    back, forward, shielded = reflection
    assert all(dense < rear < front for dense, rear, front in zip(shielded, back, forward)), reflection
    dz = .10 - 1 / 24
    distance2 = .17**2 + .11**2 + dz**2 + 1 / 18
    g = .52
    for sample, side, dust in zip(reflection, (1, -1, 1), (1, 1, 24)):
        mu = -side * dz / math.sqrt(distance2)
        phase = (1 - g*g) / (1 + g*g - 2*g*mu)**1.5
        for value, cross, colour in zip(sample, (2.25, 3.3, 4.7), (.30, .39, .54)):
            incoming = colour * phase * math.exp(-.16 * dust * cross) / (18 * distance2)
            radiance = incoming * (1 - math.exp(-dust * cross * .78 / 12))
            assert abs(value - 16 * 255 * radiance / (1 + radiance)) <= 1, (api, "dust reflection", reflection)
    metrics[api]["dust_and_stars"] = {"transmission": rgb[:3], "stellar_profile": rgb[3:7],
                                       "dust_reflection_x16": reflection, "dense_columns": rgb[10:12]}
    gl("glUseProgram", None, [U])(program)
    gl("glDeleteProgram", None, [U])(probe)
    gl("glDeleteShader", None, [U])(probe_fragment)
    gl("glViewport", None, [I, I, I, I])(0, 0, W, H)

    # A direct draw can skip the rays behind an opaque credit. The last
    # blended frame still traces those rays. The two images should join
    # continuously, even with the camera inside the Horsehead.
    inside = render(10, 0.5, distance=.7, orbit=.3)
    approach = render(10, 0.5, distance=.7, orbit=.3, blend=1 - 1e-6)
    joined = ImageChops.difference(inside, approach)
    peak = max(hi for _, hi in joined.getextrema())
    assert peak <= 1, (api, "credit transition discontinuity", peak)
    # At identical grid spacing only the credit should change. The motion
    # pass shades behind the text for filtering before the final overlay.
    gl("glUniform4f", None, [I, F, F, F, F])(location("motion_rect"), 0, 0, W, H)
    gl("glUniform2f", None, [I, F, F])(location("motion_grid"), W, H)
    integer("motion_pass", 1)
    uncovered = render(10, 0.5, distance=.7, orbit=.3)
    integer("motion_pass", 0)
    credit = (W // 3, H - 36, 2 * W // 3, H - 21)
    assert sum(ImageStat.Stat(uncovered.crop(credit)).mean) > 1, (api, "empty motion rays under credit")
    assert ImageChops.difference(inside, uncovered).crop(credit).getbbox(), (api, "credit baked into motion")
    assert volume_difference(inside, uncovered) < 0.01, (api, "credit affected visible gas")
    metrics[api]["horsehead_transition_peak"] = peak

    # Isolate motion-induced changes from the final upsampling pass.
    # Shift the half-resolution lattice by half a pixel so all its taps
    # exactly coincide with even native pixel centres in GL coordinates.
    integer("omitted_fields", (1 << len(targets)) - 1)
    gl("glUniform4f", None, [I, F, F, F, F])(location("motion_rect"), -0.5, -0.5, W, H)
    gl("glUniform2f", None, [I, F, F])(location("motion_grid"), W/2, H/2)
    reference = render(0, 12, overview=True, markers=False)
    integer("motion_pass", 1)
    moving = render(0, 12, overview=True, markers=False)
    integer("motion_pass", 0)
    integer("omitted_fields", 0)
    matched = reference.transform((W//2, H//2), Image.Transform.AFFINE, (2, 0, -0.5, 0, 2, 0.5))
    delta = ImageChops.difference(matched, moving.crop((0, H//2, W//2, H)))
    settle = sum(ImageStat.Stat(delta).mean) / 3
    assert settle < 0.12, (api, "motion changed sky exposure", settle)
    metrics[api]["sky_exposure_matching_rays"] = settle

    # Compare the local sky against an independent perspective projection.
    # Whole-quad derivatives are a reference here because every ray runs
    # through this branch. Production cannot take them inside ray-hit tests.
    sky_source = source.split("void main() {", 1)[0] + """
void main() {
    vec2 plane=(gl_FragCoord.xy-.5*resolution)*(0.932615316/resolution.y);
    vec3 ray=normalize(nebula_orbit*vec3(plane+vec2(.06,-.03),-1.));
    vec3 q=ray.x*DEEP_SKY_RIGHT[0]+ray.y*DEEP_SKY_UP[0]
           -ray.z*normalize(DEEP_SKY_POSITION_LY[0]);
    vec2 uv=cosmic_uv(q);
    vec2 px=uv*vec2(textureSize(sky_map,0));
    float span=max(length(dFdx(px)),length(dFdy(px)));
    vec3 sky=cosmic_map_radiance(texture(sky_map,uv).rgb);
    vec3 surround=cosmic_map_radiance(textureLod(sky_map,uv,log2(max(8.0,span))).rgb);
    vec3 stars=sky*(vec3(0.31,0.45,0.73)+sky*4.7)+cosmic_star_wings(uv,surround,span);
    vec3 expected=vec3(0.00026,0.00042,0.00086)+stars/(1.0+0.55*stars);
    vec3 actual=nebula_sky(ray,0,vec3(0.));
    frag_color=vec4(min(vec3(1.),64.*abs(actual-expected)),1.);
}
"""
    probe = gl("glCreateProgram", U, [])()
    sky_fragment = compile_shader(sky_source, 0x8B30)
    for shader in (vertex, sky_fragment):
        gl("glAttachShader", None, [U, U])(probe, shader)
    gl("glLinkProgram", None, [U])(probe)
    gl("glGetProgramiv", None, [U, U, C.POINTER(I)])(probe, 0x8B82, C.byref(good))
    assert good.value
    gl("glUseProgram", None, [U])(probe)

    def sky_location(name):
        return gl("glGetUniformLocation", I, [U, C.c_char_p])(probe, name.encode())

    for uniform, value in (("sky_enabled", 1), ("sky_map", 2)):
        gl("glUniform1i", None, [I, I])(sky_location(uniform), value)
    gl("glUniform2f", None, [I, F, F])(sky_location("resolution"), W, H)
    c, t = math.cos(.45), math.sin(.45)
    orbit = (F * 9)(c, 0, -t, 0, 1, 0, t, 0, c)
    gl("glUniformMatrix3fv", None, [I, I, C.c_ubyte, C.POINTER(F)])(sky_location("nebula_orbit"), 1, 0, orbit)
    gl("glDrawArrays", None, [U, I, I])(4, 0, 3)
    data = (C.c_ubyte * (4 * W * H))()
    gl("glReadPixels", None, [I, I, I, I, U, U, P])(0, 0, W, H, 0x1908, 0x1401, data)
    error = sum(ImageStat.Stat(Image.frombytes("RGBA", (W, H), bytes(data))).mean[:3]) / 3
    assert error < 0.10, (api, "off-axis sky filtering", error)
    metrics[api]["sky_orbit_gradient_error_x64"] = error
    gl("glUseProgram", None, [U])(program)
    gl("glDeleteProgram", None, [U])(probe)
    gl("glDeleteShader", None, [U])(sky_fragment)


    # Compare the same catalogue rays with only the independent alpha guide
    # toggled. Do not depend on a particular line colour or exposure.
    assert location("hide_figures") >= 0
    guides = render(0, 60, overview=True, markers=False)
    integer("hide_figures", 1)
    plain = render(0, 60, overview=True, markers=False)
    red, green, blue = ImageChops.difference(guides, plain).split()
    mask = ImageChops.lighter(ImageChops.lighter(red, green), blue)
    changed = W * H - mask.histogram()[0]
    assert 0 < changed < W * H // 3, (api, "missing or full-frame constellation overlay", changed)
    plain.save(args.output / f"{api}-guide-off.png")
    guides.save(args.output / f"{api}-guide-on.png")
    identity = (F * 9)(1, 0, 0, 0, 1, 0, 0, 0, 1)
    matrix = gl("glUniformMatrix3fv", None, [I, I, C.c_ubyte, C.POINTER(F)])
    integer("celestial_body", 1)  # Sun with the same panorama behind it
    number("sphere_radius", H * 0.21)
    matrix(location("view_to_body"), 1, 0, identity)
    gl("glUniform3f", None, [I, F, F, F])(location("sun_direction"), 0, 0, 1)
    sun = render(0, 60, overview=True)
    integer("hide_figures", 0)
    assert ImageChops.difference(sun, render(0, 60, overview=True)).getbbox() is None, (api, "guide leaked into Sun")
    assert ImageChops.difference(plain, sun).getbbox(), (api, "missing non-galaxy control")
    shift_sky(eye, 0.5, 0, 0)
    assert ImageChops.difference(sun, render(0, 60, overview=True)).getbbox() is None, "parallax leaked into Sun"
    shift_sky(eye, 0, 0, 0)
    integer("celestial_body", GALAXY_SHADER_ID)

    # Coordinates stay in GL's lower-left convention for both the viewport
    # and the scissor. Check Rust's actual projection against the GLSL rings.
    def read_rgb():
        pixels = (C.c_ubyte * (W * H * 4))()
        gl("glReadPixels", None, [I, I, I, I, U, U, P])(0, 0, W, H, 0x1908, 0x1401, pixels)
        assert gl("glGetError", U, [])() == 0, (api, "sky guide render error")
        return Image.frombytes("RGBA", (W, H), bytes(pixels)).convert("RGB")

    projected, omitted = json.loads(subprocess.check_output([str(args.output / "galaxy_shader_id"), str(W), str(H)]))
    anchors = [(round(x), round(y)) for x, y in projected]
    matrix(location("panorama_view"), 1, 0, identity)
    sky_frames = []
    for radius in (-1, 5.5):
        number("deep_sky_locator_radius", radius)
        gl("glDrawArrays", None, [U, I, I])(4, 0, 3)
        sky_frames.append(read_rgb())
    locators = ImageChops.difference(*sky_frames)
    for x, y in anchors:
        assert max(locators.getpixel((x, y))) > 0, (api, "CPU/GPU projection mismatch", x, y)

    # Correlate successive signed differences. Fixed catalogue light cancels
    # out, and the two depths should produce distinct horizontal displacements.
    def from_eye(x):
        shift_sky(eye, x, 0, 0)
        gl("glDrawArrays", None, [U, I, I])(4, 0, 3)
        return read_rgb()

    left, right, centre = from_eye(-0.55), from_eye(0.55), from_eye(0)
    assert ImageChops.difference(centre, sky_frames[1]).getbbox() is None, "observer drift"
    for x, y in anchors:
        assert right.getpixel((x, y))[2] > right.getpixel((x, y))[0], "locator drift"
    region = (W // 3, H // 4, W - W // 3, H - H // 4)
    samples = [im.crop(region).convert("L").tobytes() for im in (left, centre, right)]
    first, second = ([v - u for u, v in zip(a, b)] for a, b in zip(samples, samples[1:]))
    width = region[2] - region[0]
    # Same interior columns for every lag. Exclude row boundaries.
    points = [i for i in range(len(first)) if i % width < width - 40]
    scores = [sum(first[i + lag] * second[i] for i in points) / len(points) for lag in range(40)]
    peaks = [i for i in range(1, 39) if scores[i] > max(0., scores[i-1], scores[i+1])]
    assert any(4 <= p <= 13 for p in peaks) and any(22 <= p <= 34 for p in peaks), (api, peaks, scores)
    metrics[api]["parallax_peaks_px"] = peaks
    number("panorama_fov", 2)
    assert ImageChops.difference(from_eye(0.55), from_eye(0)).getbbox() is None, "narrow-field obstruction"
    number("panorama_fov", 60)

    # Omitting fields outside the frustum must produce the same pixels,
    # including the outer edge of each locator ring.
    assert 0 < omitted < (1 << len(targets)) - 1 and location("omitted_fields") >= 0
    integer("omitted_fields", omitted)
    gl("glDrawArrays", None, [U, I, I])(4, 0, 3)
    assert ImageChops.difference(sky_frames[1], read_rgb()).getbbox() is None, (api, "visible field culled")
    integer("omitted_fields", 0)

    # Force the software motion path. Use a grid with unequal scale factors
    # inside a larger scratch texture. Only the initialized region is valid.
    shift_local(local_eye, -0.32, 0.27)
    native = render(0, 0.56)
    cols, lines = 343, 257
    texture, scratch = U(), U()
    gl("glActiveTexture", None, [U])(0x84C0)
    gl("glGenTextures", None, [I, C.POINTER(U)])(1, C.byref(texture))
    bind = gl("glBindTexture", None, [U, U])
    bind(0x0DE1, texture)
    gl("glTexImage2D", None, [U, I, I, I, I, I, U, U, P])(0x0DE1, 0, 0x8058, 448, 310, 0, 0x1908, 0x1401, None)
    for prop in (0x2800, 0x2801):
        gl("glTexParameteri", None, [U, U, I])(0x0DE1, prop, 0x2601)
    bind(0x0DE1, 0)
    gl("glGenFramebuffers", None, [I, C.POINTER(U)])(1, C.byref(scratch))
    framebuffer = gl("glBindFramebuffer", None, [U, U])
    framebuffer(0x8D40, scratch)
    gl("glFramebufferTexture2D", None, [U, U, U, U, I])(0x8D40, 0x8CE0, 0x0DE1, texture, 0)
    assert gl("glCheckFramebufferStatus", U, [U])(0x8D40) == 0x8CD5
    gl("glClearColor", None, [F, F, F, F])(1, 0, 1, 1)
    gl("glClear", None, [U])(0x4000)
    viewport = gl("glViewport", None, [I, I, I, I])
    viewport(0, 0, cols, lines)
    gl("glUniform4f", None, [I, F, F, F, F])(location("motion_rect"), 0, 0, W, H)
    gl("glUniform2f", None, [I, F, F])(location("motion_grid"), cols, lines)
    integer("motion_pass", 1)
    gl("glDrawArrays", None, [U, I, I])(4, 0, 3)
    framebuffer(0x8D40, 0)
    viewport(0, 0, W, H)
    integer("motion_pass", 2)
    bind(0x0DE1, texture)
    gl("glDrawArrays", None, [U, I, I])(4, 0, 3)
    motion = read_rgb().transpose(Image.FLIP_TOP_BOTTOM)
    bind(0x0DE1, 0)
    integer("motion_pass", 0)
    gl("glDeleteFramebuffers", None, [I, C.POINTER(U)])(1, C.byref(scratch))
    gl("glDeleteTextures", None, [I, C.POINTER(U)])(1, C.byref(texture))
    motion.save(args.output / f"{api}-motion.png")
    mean = volume_difference(native, motion)
    assert 0.01 < mean < 8, (api, "motion changed framing", mean)
    assert max(motion.getpixel((W - 1, 0))) < 64, (api, "uninitialized texture edge")
    credit = ImageChops.difference(native, motion).crop((W // 3, H - 36, 2 * W // 3, H - 21))
    assert max(high for _, high in credit.getextrema()) <= 1, (api, "credit resampled")
    assert ImageChops.difference(native, render(0, 0.56)).getbbox() is None, (api, "native frame not restored")
    shift_local(local_eye, 0, 0)
    metrics[api]["motion"] = {"grid": [cols, lines], "mean_channel_difference": mean,
                              "native_credit": True, "omitted_mask": omitted, "settled_exactly": True}

    # Render two asymmetric coverage masks in different atlas rows. Their
    # ink lies in opposite quadrants so a UV flip or duplicate instance fails.
    label_program = gl("glCreateProgram", U, [])()
    for filename, stage in (("sky_labels.vert", 0x8B31), ("sky_labels.frag", 0x8B30)):
        shader = compile_shader((shaders / filename).read_text(), stage)
        gl("glAttachShader", None, [U, U])(label_program, shader)
    gl("glLinkProgram", None, [U])(label_program)
    gl("glGetProgramiv", None, [U, U, C.POINTER(I)])(label_program, 0x8B82, C.byref(good))
    assert good.value, (api, "sky label link failure")
    gl("glUseProgram", None, [U])(label_program)

    def label_uniform(name):
        loc = gl("glGetUniformLocation", I, [U, C.c_char_p])(label_program, name.encode())
        assert loc >= 0, (api, "missing sky label uniform", name)
        return loc

    tile = len(targets) * 2 + 1
    glyphs = Image.new("RGBA", (4 * 64, (tile // 4 + 1) * 32))
    glyphs.paste("white", (8, 4, 32, 16))
    u, v = tile % 4 * 64, tile // 4 * 32
    glyphs.paste("white", (u + 32, v + 16, u + 56, v + 28))
    probe = args.output / "glyph-coverage.png"
    glyphs.save(probe)
    upload(probe, 0)
    origin = (43, 27)
    for name, pair in (("screen", (W, H)), ("tile_size", (64, 32)), ("canvas_origin", origin)):
        gl("glUniform2f", None, [I, F, F])(label_uniform(name), *pair)
    gl("glUniform1i", None, [I, I])(label_uniform("atlas"), 0)
    gl("glUniform1i", None, [I, I])(label_uniform("field_count"), len(targets))
    gl("glUniform1f", None, [I, F])(label_uniform("scale"), 0.5)
    instances = (F * 8)(*anchors[0], 0, 1, *anchors[1], tile, 0.75)
    gl("glUniform4fv", None, [I, I, C.POINTER(F)])(label_uniform("labels[0]"), 2, instances)
    gl("glEnable", None, [U])(0x0BE2)  # premultiplied blending
    gl("glBlendFunc", None, [U, U])(1, 0x0303)
    draw = gl("glDrawArraysInstanced", None, [U, I, I, I])
    clear = gl("glClear", None, [U])
    gl("glClearColor", None, [F, F, F, F])(0.08, 0.12, 0.16, 1)
    clear(0x4000)
    untouched = read_rgb()
    draw(0x0005, 0, 4, 2)
    labels = read_rgb()
    ink = ImageChops.difference(untouched, labels)
    (x, y), (a, b) = [(x + origin[0], y + origin[1]) for x, y in anchors]
    for hit, miss in (((x - 6, y + 3), (x + 6, y - 3)), ((a + 6, b - 3), (a - 6, b + 3))):
        assert max(ink.getpixel(hit)) > 32 and not any(ink.getpixel(miss)), (api, "misplaced sky label", hit)
    # A damage repair crosses the first glyph and excludes the second.
    clear(0x4000)
    clip = (x - 6, y - 8, x + 6, y + 8)
    gl("glEnable", None, [U])(0x0C11)
    gl("glScissor", None, [I, I, I, I])(clip[0], clip[1], 12, 16)
    draw(0x0005, 0, 4, 2)
    repaired = read_rgb()
    expected = untouched.copy()
    expected.paste(labels.crop(clip), clip)
    assert ImageChops.difference(repaired, expected).getbbox() is None, (api, "label repair exceeded scissor")
    metrics[api]["guides"] = {"figure_pixels": changed, "projected_anchors": anchors, "instances": 2,
                              "non_galaxy_unchanged": True, "scissor_preserved": True}
    assert egl("eglMakeCurrent", U, [P, P, P, P])(display, None, None, None)
    egl("eglDestroySurface", U, [P, P])(display, surface)
    egl("eglDestroyContext", U, [P, P])(display, context)

for target in targets:
    a = Image.open(args.output / f"gl330-{target['id']}.png")
    b = Image.open(args.output / f"gles300-{target['id']}.png")
    difference = sum(ImageStat.Stat(ImageChops.difference(a, b)).mean) / 3
    assert difference < 0.1, (target["id"], "GL/GLES disagreement", difference)
(args.output / "metrics.json").write_text(json.dumps(metrics, indent=2) + "\n")
print(f"PASS: 12 source-independent 3D volumes, layered parallax, orbit/dolly, locators, crossfade, back-facing rejection, constellation guides and instanced label repairs on GL330/GLES300; {args.output}")
