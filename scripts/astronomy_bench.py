"""Native Earth and Moon comparisons for test-astronomy-shader.py.

Both programs draw every pixel of the same EGL pbuffer. The only inputs from
the reference commit are the shader sources. No compositor cache, motion
grid, frame export or program compilation runs inside the timed region.
"""

import ctypes as C
import hashlib
import json
import os
import statistics
import subprocess
import time

from PIL import Image, ImageChops, ImageStat


# Name, body, magnification, latitude, longitude, roll and hours from epoch.
SCENES = (
    ("earth-full", "earth", 1, 27, 110, -16, 21.6),
    ("earth", "earth", 1.5, 27, 110, -16, 21.6),
    ("earth-close", "earth", 8, 27, 110, -16, 21.6),
    ("cloud", "earth", 2, -35, 45, -42, 6.11),
    ("cloud-close", "earth", 8, -35, 45, -42, 6.11),
    ("ocean", "earth", 8, -8, -153, 26, 22),
    ("moon-full", "moon", 1, -32, -10, 0, 106.32),
    ("lunar", "moon", 1.5, -32, -10, 0, 106.32),
    ("tycho", "moon", 8, -43.3, -11.36, 0, 106.32),
    ("highlands", "moon", 8, -69, 0, 0, 106.32),
    ("dark", "moon", 8, -43.3, -87, 0, -104 - 1 / 6),
    ("sunlit", "moon", 8, -43.3, -11.36, 0, 268.2),
)


def reference_source(repo, path, revision, assemble):
    def git(*args):
        return subprocess.check_output(["git", "-C", repo, *args], text=True)

    revision = git("rev-parse", "--verify", "--end-of-options", revision + "^{commit}").strip()

    def read(filename):
        return git("show", revision + ":" + (path.parent / filename).relative_to(repo).as_posix())

    return revision, assemble(read)


def measure(gl, compiler, vertex, textures, sources, size, radius, epoch, pose, panorama, pairs, report, path):
    u, i, f = C.c_uint, C.c_int, C.c_float
    create = gl("glCreateProgram", u, [])
    attach = gl("glAttachShader", None, [u, u])
    link = gl("glLinkProgram", None, [u])
    status = gl("glGetProgramiv", None, [u, u, C.POINTER(i)])
    use = gl("glUseProgram", None, [u])
    location = gl("glGetUniformLocation", i, [u, C.c_char_p])
    integer = gl("glUniform1i", None, [i, i])
    scalar = gl("glUniform1f", None, [i, f])
    pair = gl("glUniform2f", None, [i, f, f])
    vector = gl("glUniform3f", None, [i, f, f, f])
    matrix = gl("glUniformMatrix3fv", None, [i, i, C.c_ubyte, C.POINTER(f)])
    draw = gl("glDrawArrays", None, [u, i, i])
    finish = gl("glFinish", None, [])
    error = gl("glGetError", u, [])
    read = gl("glReadPixels", None, [i, i, i, i, u, u, C.c_void_p])
    width, height = size
    pixels = (C.c_ubyte * (4 * width * height))()
    programs = {}
    for body, code in (("earth", 4), ("moon", 10)):
        programs[body] = []
        for source in sources:
            variant = source.replace("\n", f"\n#define JWM_GLOBE {code}\n", 1)
            shader = compiler(variant, 0x8B30)
            program = create()
            attach(program, vertex)
            attach(program, shader)
            link(program)
            ok = i()
            status(program, 0x8B82, C.byref(ok))
            assert ok.value and location(program, b"celestial_body") == -1, body
            programs[body].append(program)

    report.update(
        size=size, pairs=pairs, warmups=2, lp_num_threads=os.getenv("LP_NUM_THREADS"),
        shader_sha256=[hashlib.sha256(s.encode()).hexdigest() for s in sources],
        order=["reference", "candidate"], timing="process CPU ms for glDrawArrays + glFinish",
        scenes={},
    )
    # Fixed sweep length at any pair count. The two untimed poses at the
    # beginning also warm both programs. The timed draws then follow a
    # short arcball drag with an independently moving sky.
    sweep = [0., 0.] + [j / (pairs - 1) for j in range(pairs)]
    views = [panorama(0, t * 68.25, t * 6.09, width, height) for t in sweep]
    for name, body, zoom, lat, lon, roll, hour in SCENES:
        gl("glBindTexture", None, [u, u])(0x0DE1, textures[body])
        frames = [pose(epoch + hour * 3600, body=body, latitude=lat, longitude=lon,
                       roll=roll, end=(.012 * t, -.004 * t)) for t in sweep]
        assert frames[0][1] != frames[-1][1]
        cameras = []
        for p in programs[body]:
            use(p)
            for key, value in ((b"sky_map", 2), (b"cloud_map", 1), (b"earth_map", 0),
                               (b"sky_enabled", 1), (b"clouds_enabled", 1), (b"cosmic_scientific", 1)):
                integer(location(p, key), value)
            pair(location(p, b"resolution"), width, height)
            scalar(location(p, b"sphere_radius"), radius * zoom)
            scalar(location(p, b"surface_detail"), 1)
            cameras.append([location(p, key) for key in (
                b"panorama_fov", b"panorama_view", b"sun_direction", b"view_to_body")])

        def render(side, j):
            use(programs[body][side])
            angle, view, light, orientation = cameras[side]
            fov, sky = views[j]
            sun, basis = frames[j]
            scalar(angle, fov)
            matrix(view, 1, 0, (f * 9)(*sky))
            vector(light, *sun)
            matrix(orientation, 1, 0, (f * 9)(*basis))
            finish()
            start = time.process_time_ns()
            draw(4, 0, 3)
            finish()
            elapsed = (time.process_time_ns() - start) / 1e6
            assert error() == 0, (name, j, side)
            return elapsed

        samples = [[], []]
        for j in range(len(sweep)):
            for side in (j % 2, 1 - j % 2):
                ms = render(side, j)
                if j >= 2:
                    samples[side].append(ms)

        # Re-render a few poses after timing so that neither half of a pair
        # is interrupted by a readback or Python image conversion.
        quality = []
        for j in sorted({2, 2 + pairs // 2, pairs + 1}):
            images = []
            for side in (0, 1):
                render(side, j)
                read(0, 0, width, height, 0x1908, 0x1401, pixels)
                assert error() == 0, (name, j, side, "read")
                image = Image.frombytes("RGBA", size, bytes(pixels))
                assert image.getchannel("A").getextrema() == (255, 255)
                images.append(image.convert("RGB"))
            assert images[0].getbbox() and images[1].getbbox(), name
            delta = ImageStat.Stat(ImageChops.difference(*images))
            quality.append(dict(frame=j - 2, mean_rgb=delta.mean, peak=max(b for a, b in delta.extrema)))
        gains = [1 - new / old for old, new in zip(*samples)]
        old, new = map(statistics.median, samples)
        q = statistics.quantiles(gains, n=4, method="inclusive")
        report["scenes"][name] = dict(body=body, zoom=zoom, latitude=lat, longitude=lon, roll=roll,
                                       hours=hour, samples_ms=samples, medians_ms=[old, new],
                                       paired_quartiles=q, quality=quality)
        print(f"{name:12} {old:8.2f} {new:8.2f} ms  {q[1]:+7.2%}  peak {max(s['peak'] for s in quality)}", flush=True)
    path.write_text(json.dumps(report, indent=2) + "\n")
    print(path)
