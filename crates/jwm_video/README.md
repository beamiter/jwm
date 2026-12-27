# JWM Video

Native GTK4 video entry using a GStreamer `playbin` pipeline. Open a local
file from the chooser or pass it on the command line. The player provides
play/pause, timeline seeking, decoded video presentation, audio output,
end-of-stream replay and visible decoder errors. Native track selectors support
multiple audio streams, embedded subtitle selection and subtitles Off. The
subtitle chooser loads external local subtitles while restoring playback position,
audio selection and pause state. The native speed control accepts 0.25×–4×,
and Set A / Set B / Clear A–B control segment repeat.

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
position, pause state and speed are recorded. Failed writes retain the previous state.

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
checks active negotiated decoder caps, GTK pixels and EOS. It verifies paused
seeking when the selected decoder reports safe timeline capability, and prints
the explicit capability limitation otherwise.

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
  --decoder nvh264sldec --expect-renderer NVIDIA \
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
presentation target with `GST_GL_PLATFORM=invalid`,
`JWM_VIDEO_REQUIRE_FALLBACK=1`, and `JWM_VIDEO_EXPECT_DECODER=nvh264sldec`.
The gate requires an explicit retry diagnostic, negotiated system-memory output,
decoded pixels and EOS. Host-memory presentation can also be measured directly
with `JWM_VIDEO_PRESENTATION=system`. Neither software-display run establishes
physical 4K60 refresh.

Speed changes use real GStreamer rate seeks. When available, scaletempo preserves
audio pitch with a 10 ms stride and 3 ms overlap search. Playback information
shows the actual installed filter. Its processed-output evidence is described
below. A/B repeat uses sequenced segment seeks and
SEGMENT_DONE, with non-flushing rearm and bounded bus processing. Pausing inside
a segment resumes from that position. Clear, Stop and source changes remove the
loop, and an explicit seek outside the marked range honors the requested target.
A/B markers are current-file controls. Saved speed resumes with the same file
version alongside position/pause state.

The five-column `playback` table remains compatible with the previous release.
The additive `playback_rates` table binds speed to path and logical update
sequence. Old five-value writes invalidate stale side-table speed and restore
1×. New base/rate writes share one transaction. Provisional six-column databases
are normalized transactionally without losing valid rates. Unit tests execute an
actual legacy five-value insert after a new write and inject a side-write failure.

The controlled seek gate uses a 320×180/20 fps H.264/AAC fixture with a visible
binary index in every frame. It verifies target frame index against GPU-rendered
pixels and Gst sink PTS/stream time, separately recording first observed matching
sink sample and command-entry-to-verified-GSK-pixels latency. A frame-clock paint
must follow the command. These are conservative observation/readback endpoints,
and include polling and verification overhead. They establish neither physical
input latency nor panel presentation. The same fixture verifies 0.25×/4× rate
boundaries, the actual 2× media-clock ratio, three visible A/B wraps, mid-segment
pause/resume, and continued seeking after Clear. Audio output is a fake sink.

```sh
/usr/bin/python3 crates/jwm_video/tests/wayland-presentation.py \
  --test-target playback_controls --decoder nvh264sldec --expect-renderer NVIDIA \
  --evidence-dir /tmp/jwm-video-control-evidence
```

The private GTK/MPRIS gate exercises the native speed value control, A/B/Clear
buttons, Rate bounds/readback and saved-speed process restart. MPRIS exposes
0.25–4× for Video through additive shared controls. Other clients retain the
1× default until they opt in. Physical panel/acoustic A/V sync and broader perceptual pitch quality remain
separate acceptance work.

GStreamer 1.20's legacy GstNvDec adapter can deliver queued CUVID frames during
flush after its decoder segment has reset. The captured failing stack traversed
libnvcuvid → legacy nvh264dec → gst_video_decoder_finish_frame → gst_segment_clip
with an UNDEFINED segment and a TIME frame. Interactive stress runs treat such
criticals as fatal. On this runtime the application prefers nvh264sldec when
installed and when nvh264dec retains its ordinary rank. Explicit higher-rank
user/test overrides are preserved.

The stateless adapter retains NVDEC GLMemory decoding and shared-GL GTK output.
It passed the 4K60 zero-drop gate and indexed-frame speed/A/B/seek gate. An
active legacy GstNvDec 1.20 adapter exposes linear playback with timeline/track
controls unavailable, and the UI/MPRIS capabilities report this boundary.
If the stateless factory is absent, inherited ordinary NVDEC playback remains
available and the software-decoding action provides the interactive recovery
path. Failed resume attempts preserve the previous history record. The exact
legacy hardware gate verifies forced-factory decode/pixels/EOS without invoking
the known-unsafe timeline operation.

“Next frame” sends a single-buffer GStreamer STEP while the video is settled and
paused. Completion is bound to the source ID and event sequence, with a bounded
pending request and explicit unsupported/busy/end feedback. Stepping retains the
current playback rate and A/B markers. Normal Play can interrupt the pending
step. The known legacy GstNvDec 1.20 timeline restriction also applies to stepping.

“Save screenshot…” freezes the currently drawable video paintable through GTK/GSK,
including native subtitle composition, and opens an explicit GTK Save As dialog.
The capture performs one GTK-thread readback into an immutable CPU texture. PNG
encoding and publication run on a worker. This avoids requiring the GTK GL
context on a worker under X11/Mesa. Each window allows one outstanding capture.
The image budget is 3840×2160 pixels, with orientation-aware dimensions, and the
encoded PNG limit is 64 MiB. Capture and verification readbacks are explicit
operations and do not change the playback frame-sharing path.

Cancellation publishes no file. PNG saves use a synced anonymous O_TMPFILE and
an atomic no-replace link in the selected directory. Existing files, symlinks and
their targets are preserved. Local filesystems must support anonymous temporary
files and hard links for this safe publication path. Unsupported staging and
post-publication directory-sync uncertainty are reported explicitly.

The controlled native gate verifies consecutive visible frame IDs 14/15/16 at
1×, 26/27 at 2×, and frame 31 while A/B remains active. It decodes the saved PNG
back to frame 16, verifies that later playback leaves the frozen capture at that
frame, and checks file/symlink no-clobber behavior. The normal GTK/CLI gate drives
Next frame and the Save As save/cancel paths in its owned session and checks PNG
dimensions. Existing software/native media gates remain independent checks.

The opt-in native A/V gate owns a private PulseAudio instance with only the
explicit protocol and ALSA sink modules. It requires an available ALSA playback
device and never reuses a running user audio server. The default `hw:0,1` device
on the measured host is the ALC897 digital output. The gate sends a low-level
stereo test signal, records the sink monitor after rate handling, and retains
actual HARDWARE sink/device evidence. It does not establish electrical/acoustic
or physical-panel alignment.

```sh
/usr/bin/python3 crates/jwm_video/tests/wayland-presentation.py \
  --test-target av_sync --decoder nvh264sldec --expect-renderer NVIDIA \
  --audio-device hw:0,1 --evidence-dir /tmp/jwm-video-av-evidence
```

The fixture combines visible 60 fps binary frame indices/flash markers with
48 kHz stereo PCM. The left channel carries a 440 Hz tone. The right channel
carries timed pulses aligned with the video flash source times. The monitor uses
an independent system clock. Its sample timestamps are paired with rendered
GSK marker observations, bracketing each flash transition between preceding and
following frame observations. The report retains per-pulse conservative timing
intervals, native GstPulseSinkClock/position witnesses, the selected pipeline
clock, startup clock errors and the declared steady-clock settling period.
Steady sink-clock/GSK skew and content timing bounds must both stay within 40 ms.
Pitch validation counts actual monitor PCM zero crossings and requires at least
one second of samples for each measured rate. A bypass calibration uses
`JWM_VIDEO_PITCH_BYPASS=1` and expects the corresponding shifted frequencies.

On 2026-12-02, 0.5×/1×/2× yielded 440.00/440.08/440.00 Hz with the filter, versus
220.00/440.00/882.08 Hz with bypass. The real pulse/rendered-flash conservative
bounds were 19.79/20.79/25.36 ms across 2/5/9 paired events. Native audio-clock/GSK
wall-time skew maxima were 33.23/31.46/21.88 ms. These are controlled native
sink/monitor and GPU-rendering observations on the owned hardware-backed session.
The raw report explicitly leaves physical display and acoustic synchronization
unverified. Long-duration, other devices/codecs and broader signal/perceptual
quality require independent acceptance.

Video queue and playback history are available through native GTK controls.
Opening multiple local videos plays the first using its saved resume state and
queues the remainder in order. **Enqueue videos…** adds upcoming files without
interrupting playback; **Play next queued video** and MPRIS Next explicitly
advance. Natural EOS advances once to the next clip at zero, retaining the
selected playback speed and clearing the previous clip's A/B markers. Pausing
or seeking does not consume the queue. A changed or missing upcoming file stops
advancement with visible feedback; remove it and enqueue the intended file again.

Upcoming selections are bounded to 128 regular local files, with owned file
descriptors and identity stamps. **Restore queue** explicitly reopens the saved
upcoming list after restart, validating every file before replacing the current
list. Queue state uses an additive table in the existing private, bounded XDG
state database; the legacy five-column playback table remains unchanged.
Each window has its own live queue; the most recently modified queue is the one
available for restoration. **Playback history** shows up to 128 saved videos;
activating a row restores its saved position, pause state and rate, and refuses
a replaced file. Merely viewing history does not open a source.

Owned display regression checks:

```sh
GIO_USE_VFS=local GTK_USE_PORTAL=0 dbus-run-session -- xvfb-run -a \
  cargo +1.92.0 test --locked --manifest-path crates/jwm_video/Cargo.toml \
  --test queue_playback -- --ignored --nocapture
python3 crates/jwm_video/tests/gtk-queue.py --binary /path/to/jwm-video
```

The Rust gate verifies actual GTK/GSK red → green → blue pixels across EOS,
pause/seek behavior, queue restoration and changed-file refusal. The isolated
GTK gate drives normal multi-file Open, restore/next, native history activation,
saved pause and clean Quit. These checks do not establish physical display timing.

Press **Ctrl+K** in a Video window to search its command palette. Commands use
English titles matching the app, with English and Chinese search aliases for
playback, queue/history, opening files, screenshots, subtitles and A/B repeat.
Only currently enabled controls are offered, and their enabled state is checked
again before activation. Commands invoke the same GTK controls as direct clicks;
file identity, decoder timeline and screenshot guards remain in force. Existing
modal dialogs keep their keyboard context. Up/Down selects a result, Return
activates it, and Escape closes the palette without acting.

Use **Ctrl+O** to open a local video, **Ctrl+L** to enter a network URL or
**Ctrl+P** to play or pause. The URL dialog waits for **Open** before connecting.
These shortcuts follow the same availability rules as the buttons and leave
text fields, menus and modal dialogs in control of the keyboard. In the palette,
try `key:any` to list available shortcuts, `快捷键：有 暂停视频` to find play/pause
or `key:none next frame` while paused to find the frame-step command.

```sh
python3 crates/jwm_video/tests/gtk-palette.py --binary /path/to/jwm-video
```

The owned-display gate uses real keyboard shortcuts, typed queries, Return and
Escape. It checks pause and native frame-step results, unavailable frame commands
during playback, text editing, both open dialogs, history and clean Quit.

Native subtitle timing uses **Subtitle delay (s)**, with a validated −60 to +60
second range and millisecond display precision. Positive values show cues later.
Negative values show them earlier. **Reset subtitle delay** also appears in
Ctrl+K when enabled. Changing the delay refreshes the displayed cue while
preserving media position, subtitle selection, pause/play state and playback rate.
The delay is in media seconds, so its wall-clock duration scales with playback
speed. The delay is scoped to the open source and resets when another video
is opened, including queue/history opens. Cue retiming stays in the playback
pipeline. Uncommitted signed edits
are preserved during the periodic UI refresh.

GStreamer 1.20's `playbin.text-offset` can be ineffective for raw embedded text.
Video instead retimes the actual renderer's subtitle segment. For external
`subparse` streams it also adjusts only absolute subtitle seek coordinates before
cue clipping, leaving video/audio seeks untouched. Segment tags prevent duplicate
application. Source resets and existing timeline guards remain authoritative.

```sh
GIO_USE_VFS=local GTK_USE_PORTAL=0 dbus-run-session -- xvfb-run -a \
  cargo +1.92.0 test --locked --manifest-path crates/jwm_video/Cargo.toml \
  --test subtitle_delay -- --ignored --nocapture
python3 crates/jwm_video/tests/gtk-subtitle-delay.py --binary /path/to/jwm-video
```

The default Rust probe explicitly uses software decoding/system-memory output.
It checks actual cue pixels at zero/positive/negative delay for embedded and
external SRT, short GOPs and adjacent cues, at 1× and 2×, plus selection-off,
external reload, source reset, pause/play and rate preservation. An opt-in
`JWM_VIDEO_EXPECT_DECODER` requires that exact active decoder. `JWM_VIDEO_REQUIRE_GL`
also requires actual decoder/output GLMemory. The owned GTK smoke uses xdotool,
xclip, AT-SPI, ImageMagick and GdkPixbuf to verify signed typing, native subtitle
loading, actual window cue pixels and palette reset without invoking Save As.

Native GTK GL playback constrains NVIDIA decoder capability queries to GLMemory
and host-memory alternatives, preserving codec/format fields and overlay metadata.
CUDA-memory offers are excluded only while the native GL presenter is active.
GStreamer 1.20 can otherwise select a CUDA pool during playbin assembly, expose
subsequent GL caps while CUDA buffers still escape, and make `glupload` choose its
CPU Raw Data path. This filter acts before allocation. Negotiated CAPS events and
video buffers are unchanged, and the existing upload/system-memory fallbacks and
decoder preferences remain available.

**Playback information** includes actual decoder allocator types and the count
of non-GL buffers observed in the open source. The witness checks buffer memory
on the streaming path without mapping pixel data. This distinguishes negotiated
caps from the buffers actually delivered. Native GL tests require both advertised
GLMemory NV12 and actual `GLMemoryPBO` allocations with zero non-GL buffers across
embedded/external subtitle selection, signed timing, seeking and reload.

```sh
python3 crates/jwm_video/tests/wayland-presentation.py \
  --test-target subtitle_delay --decoder nvh264sldec \
  --expect-renderer NVIDIA --evidence-dir /tmp/video-signed-gpu
```

This opt-in probe requires a working private GPU Wayland context and fails if the
expected decoder, allocator memory or rendered cue pixels differ. It establishes
GPU-resident decode/presentation for the fixture, rather than physical scanout or
refresh behavior.

The software SRT probe remains the default `subtitle_delay` test. Explicit GL
error recovery can be checked on an owned X11 display:

```sh
GST_GL_PLATFORM=invalid GIO_USE_VFS=local GTK_USE_PORTAL=0 \
  dbus-run-session -- xvfb-run -a cargo +1.92.0 test --locked \
  --manifest-path crates/jwm_video/Cargo.toml --test native_fallback \
  -- --ignored --nocapture
```

It requires an observable recovery diagnostic, negotiated host output, preserved
playing state and actual green GTK/GSK pixels.

Hover over the seek bar to preview an independently decoded 160×90 video frame.
The popover shows the decoded media time. Hovering preserves the active player's
position, rate, audio, subtitle selection and MPRIS identity. Preview tiles show
raw video without subtitle overlays. Clicking the bar continues to use the normal
seek action, bound to the source generation whose range was displayed.

Each window has one extraction child, one latest queued request and one result.
The same loaded Linux executable is launched through `/proc/self/exe`, so replacing
its installation path does not substitute a different worker. The selected file
is inherited as a descriptor. Its stored version and path are checked in the
child before and after decoding. Source setup rejects a redirect away from that
descriptor. Results carry generation/version tags, and a held tile is revalidated
asynchronously. GTK request and delivery perform memory-only checks rather than
filesystem metadata operations.

Extraction is software-only and disables audio and subtitles. Output is bounded
to 57,600 RGBA bytes, with a two-second deadline, two CPU seconds, 512 MiB data and
2 GiB address limits. Cancellation keeps an exiting child in its slot until it
retires. Window shutdown cancels and detaches the supervisor rather than waiting
for filesystem I/O. The child has a private process group and parent-death signal.
No thumbnail files or playback-history records are created by this feature.

```sh
GIO_USE_VFS=local cargo +1.92.0 test --locked \
  --manifest-path crates/jwm_video/Cargo.toml --test thumbnails \
  -- --ignored --nocapture
python3 crates/jwm_video/tests/gtk-thumbnails.py --binary /path/to/jwm-video
JWM_VIDEO_THUMBNAIL_PROBE=1 python3 crates/jwm_video/tests/wayland-presentation.py \
  --test-target presentation --decoder nvh264sldec --expect-renderer NVIDIA \
  --evidence-dir /tmp/video-thumbnail-4k
```

The owned GUI probe checks actual popover pixels separately from the paused
background, executable replacement, changed-file invalidation and child-slot
retirement. The optional 4K gate extracts a real thumbnail during native playback
and retains the 360-frame, zero-drop and actual GL allocator requirements.

**Open URL…** and the native command-line entry accept direct HTTP or HTTPS
media. A request starts on confirmation. Enter a URL with a valid host,
without embedded credentials or a fragment. HTTPS uses strict certificate
validation. Authorization covers the selected resource. To follow a redirect
or an indirect reference, open the destination explicitly. Adaptive playlists
fall outside this direct-media scope.

The player validates uridecodebin URI assignment before creating a source.
Local playback authorizes the selected descriptor and an explicitly selected
subtitle file. The thumbnail worker applies the same source check.

Remote sources have their own source identity and URI in MPRIS. Seeking requires
both demuxer time seeking and the HTTP source's byte-range capability. Streams
with indefinite length show **Length unavailable** and omit MPRIS duration.
Nonseekable streams disable timeline/rate actions. **Cancel network video** stops
the current request, and explicit replay after stop/error creates a new activation.
HTTP operations have a five-second source timeout with automatic retries disabled.

The queue, saved resume points, history, recent-file entries, descriptor
thumbnails and external subtitle files apply to local sources. Embedded track
controls follow the current source's timeline capabilities.

```sh
GIO_USE_VFS=local cargo +1.92.0 test --locked \
  --manifest-path crates/jwm_video/Cargo.toml --test network_playback \
  -- --ignored --nocapture
python3 crates/jwm_video/tests/gtk-network.py --binary /path/to/jwm-video
```

These owned loopback fixtures exercise range MP4, chunked indefinite MPEG-TS,
strict trusted/untrusted HTTPS, 404 errors, stalled cancellation, redirect/playlist
suppression, local and remote reference checks, stop, replay and local recovery.
The native GTK probe verifies consent, actual red and blue video pixels, MPRIS
URI and capabilities, local-control availability, normal URI entry and clean
quit. The TLS fixture CA is scoped to the test process's GIO database.
