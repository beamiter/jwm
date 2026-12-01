# JWM Video

Native GTK4 video entry using a GStreamer `playbin` pipeline. Open a local
file from the chooser or pass it on the command line. The player provides
play/pause, timeline seeking, decoded video presentation, audio output,
end-of-stream replay and visible decoder errors. Native track selectors support
multiple audio streams, embedded subtitle selection and subtitles Off. The
subtitle chooser loads external local subtitles while restoring playback position,
audio selection and pause state.

```sh
cargo +1.92.0 run --locked --manifest-path crates/jwm_video/Cargo.toml -- /path/to/video.mp4
```

Build dependencies include GTK4 ≥4.6 and GStreamer ≥1.20 development packages,
including the GL, X11 and Wayland development interfaces. GStreamer's GL runtime
plugin supplies `glsinkbin`, `glupload` and `glcolorconvert`.
Playback formats depend on the installed GStreamer plugins. Normal playback
uses the system audio sink. The isolated test uses a synchronized fake audio
sink and generates its own H.264/AAC fixture with ffmpeg.

```sh
xvfb-run -a cargo +1.92.0 test --locked \
  --manifest-path crates/jwm_video/Cargo.toml \
  --test native_playback -- --ignored --nocapture
cargo +1.92.0 clippy --locked --manifest-path crates/jwm_video/Cargo.toml \
  --all-targets -- -D warnings
```

The native test presents decoded pixels through a GTK MemoryTexture, checks
pause and seek against the actual playback clock, observes EOS and replay,
and verifies malformed-media errors. A multi-track fixture checks audio selection,
embedded subtitles, external SRT loading, retained playback state and subtitle
pixels against the same video frame with subtitles disabled. A small SRT typefind
fallback handles valid short cues that GStreamer 1.20's default detector misses. It requires ffmpeg and H.264/AAC decoder
plugins, plus X11/Wayland. Run this gate explicitly in a desktop-capable job.

The GTK entry uses the statically registered `gtk4paintablesink`. On a compatible
GDK GL context, `glsinkbin` negotiates GLMemory and GTK shares the resulting GL
textures. A GL presentation error retries once with native system-memory frames.
The mapped RGBA fallback retains its GstVideoFrame in GBytes until GTK releases
the texture, avoiding an application-side full-frame allocation and memcpy.
Both native paths cap negotiated dimensions at 3840×2160. The native sink enables
QoS with a 20 ms lateness budget, one replaceable pending frame and at most three
frame-change notifications. GTK frame presentation follows its frame clock.

The upstream GTK sink is vendored under `vendor/gst-plugin-gtk4` with its MPL-2.0
license. One narrow RenderWidget interface cfg patch supports GTK4.6 with the
current Rust GTK bindings. See its PATCHES.md. DMA-BUF import requires newer GTK
and remains outside this GTK4.6 build. Format/HDR coverage, advanced subtitle
styling and physical desktop/performance acceptance remain open.

The desktop entry is `dist/org.jwm.Video.desktop`, with local-file opening through
GApplication's open handler and a New Window action. Installers can stage it next
to the `jwm-video` binary. This crate keeps an independent Cargo workspace and lock.

Playback history uses `$XDG_STATE_HOME/jwm-video/resume.sqlite3`, falling back to
`$HOME/.local/state/jwm-video`. The application creates a private owner-only
state directory and database, validates existing files and ancestors, and keeps
at most 128 records and 512 database pages. SQLite commits use full synchronous
transactions and a monotonic commit sequence for recency. Filename bytes, device/inode, size, modification/change timestamps,
position and pause state are recorded. Failed writes retain the previous state.

The GTK entry checkpoints every five seconds, before opening another video and
on close. Reopening an unchanged video restores position and pause state after
preroll. “Resume last video” provides an explicit restart action. Replacements
are rejected by that action. Explicitly opening a changed file starts fresh and
reports that the old position was ignored. Playback pins its opened descriptor,
so renaming or replacing the pathname cannot redirect an active decoder.

“Playback information” reports actual active decoder factory classes and
negotiated output caps separately from registered hardware decoder factories.
“Software decoding on next open” sets GStreamer's `force-sw-decoders` flag.
A registered hardware plugin does not establish a successful hardware decode.
The native gate verifies forced software decoding and RGBA caps on this host.
It also verifies saved pause/playing state in separate processes, namespace
replacement during decoding, and replacement refusal on restart.

The GTK application reuses `jwm_mpris` and exports
`org.mpris.MediaPlayer2.jwm_video`. One service follows the active video window.
Metadata retains the selected file's original URI and a per-process/open track
identity. Playback status, position, volume, seeking capability and signals use
observed GStreamer state. Play/Pause/Stop/Seek/SetPosition/Volume/Raise/Quit map
to the same engine and native window lifecycle as the GTK controls.

The normal CLI/GTK entry, native pause and information controls, MPRIS, normal
close checkpoint and GUI restart action have a private-session integration gate.
The script creates its own D-Bus and Xvfb session and temporary XDG state. It
requires Python GI/AT-SPI bindings, ffmpeg, Xvfb and dbus-run-session.

```sh
cargo +1.92.0 build --locked --manifest-path crates/jwm_video/Cargo.toml
/usr/bin/python3 crates/jwm_video/tests/gtk-mpris.py \
  --binary crates/jwm_video/target/debug/jwm-video
```

An opt-in hardware gate requires an exact expected decoder factory. It raises
that factory's rank inside the test process, runs an owned H.264 clip through
the real Engine with fake audio output, and rejects software fallback. It
checks active negotiated decoder caps, GTK pixels, paused seeking and EOS.

```sh
video_hw_runtime=$(mktemp -d)
GDK_BACKEND=x11 XDG_RUNTIME_DIR="$video_hw_runtime" \
JWM_VIDEO_EXPECT_DECODER=nvh264dec xvfb-run -a \
  cargo +1.92.0 test --locked --manifest-path crates/jwm_video/Cargo.toml \
  --test hardware_playback -- --ignored --nocapture
rm -rf -- "$video_hw_runtime"
```

On 2026-12-01, this gate passed with `nvh264dec` from GStreamer 1.20.3 on an
NVIDIA GeForce RTX 4090 D, driver 570.153.02. The owned clip was H.264 320×180
at 20 fps. Decoder output negotiated NV12, the appsink negotiated RGBA, and
GTK downloaded an opaque red center pixel. This proves that small-clip hardware
path, including pause/seek/EOS. That small gate exercises retained mapped
system-memory RGBA. The native shared-GL 4K60 gate is described below.

The opt-in native presentation gate creates an owned headless Sway compositor
on the chosen DRM render node and a private D-Bus/XDG session. It checks the
actual GDK GL vendor/renderer, exact decoder, GLMemory decoder/sink negotiation,
4K rendered pixels, all 360 source frames, sink QoS, GTK paintable updates and
actual GTK snapshots. Its owned six-second H.264 clip has explicit BT.709
conversion and metadata. The report includes startup time, snapshot cadence,
process CPU, peak playback RSS and diagnostics. One verification readback occurs
after the playback measurements. Additional scaled readbacks verify visible
native subtitle glyphs and GLMemory overlay composition after playback timing.
The wrapper requires Sway, a C compiler,
Python, ffmpeg and the development/runtime dependencies listed above.

```sh
/usr/bin/python3 crates/jwm_video/tests/wayland-presentation.py \
  --decoder nvh264dec --expect-renderer NVIDIA \
  --render-device /dev/dri/renderD128 \
  --evidence-dir /tmp/jwm-video-owned-gpu-evidence
```

On 2026-12-01, the owned NVIDIA RTX 4090 D/570.153.02 Wayland GLES2 session
negotiated NV12 GLMemory from nvh264dec and RGBA GLMemory into GTK. The six-second
3840×2160/60 fps clip delivered 360 sink frames with zero drops and 361 GTK
snapshots. Peak playback RSS was approximately 356 MB and process CPU time was
1.51 seconds. The snapshot interval P95 was approximately 17 ms. These are
headless GPU pipeline/rendering measurements. Physical refresh, long-duration
playback and the remaining codecs/HDR targets require independent evidence.
The Xvfb llvmpipe measurements fall below the 60 fps delivery target, with their
software GL renderer and dropped/coalesced frames recorded explicitly.

To reproduce automatic GL-error recovery on an owned Xvfb display, run the
presentation target with `GST_GL_WINDOW=invalid`,
`JWM_VIDEO_REQUIRE_FALLBACK=1`, and `JWM_VIDEO_EXPECT_DECODER=nvh264dec`.
The gate requires an explicit retry diagnostic, negotiated system-memory output,
decoded pixels and EOS. Host-memory presentation can also be measured directly
with `JWM_VIDEO_PRESENTATION=system`. Neither software-display run establishes
physical 4K60 refresh.
