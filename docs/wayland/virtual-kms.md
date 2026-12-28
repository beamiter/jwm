# Virtual KMS regression check

Use this opt-in check to exercise `wayland-udev` without taking over a login
session. By default it boots Linux in KVM with a virtio GPU, virtual tablet and keyboard.
The guest runs real seatd, udev, libinput, DRM/KMS, Mesa software rendering,
JWM and a native Wayland client. No host disk, GPU, input device or network is
assigned to the VM. The host runner uses a private session bus, temporary home
and initramfs. Never run the guest `init` script on the host.

## Run

The runner targets an x86-64 Ubuntu 24.04 compatible userspace. It needs
read/write access to `/dev/kvm`, a readable `/boot/vmlinuz-RELEASE`, matching
modules in `/lib/modules/RELEASE`, and about 3 GiB of available RAM plus space
for a temporary initramfs. Use a kernel configured for virtio PCI, DRM, input,
virtual terminals and zstd initramfs. The builder reads module dependencies with
`modprobe --show-depends`. Only guest PID 1 inserts modules.

The tested setup used Linux 6.14, QEMU 8.2 with the D-Bus display module,
SeaBIOS, seatd 0.8, wlr-randr 0.3, a static BusyBox, udev, Xwayland, xkbcomp,
libinput, DejaVu fonts, Mesa EGL/GBM and the software DRI drivers. Host tools
include Python 3.10+ with Pillow, Bash, base64, cpio, zstd, kmod, dbus-daemon
and gdbus. Use trusted builds and system libraries, as the initramfs builder
resolves dynamic dependencies with `ldd`.

```sh
cargo build --locked --release --bin jwm --bin jwm-tool
cargo build --locked --manifest-path crates/jwm_shell/Cargo.toml --example native_shell_client
python3 scripts/test-virtual-kms.py --kernel-release 6.14.0-37-generic \
  --evidence-dir artifacts/kms-$(date +%s)
```

Select a locally available kernel release. It defaults to `uname -r`.
The evidence directory must be new. Use `--bin-dir` and `--client` for custom
targets. If QEMU, SeaBIOS, seatd and wlr-randr were extracted from distribution
packages into a temporary directory, pass its root via `--tools-prefix`.
The runner expects the standard `usr/bin`, `usr/sbin`, `usr/share` and
`usr/lib/x86_64-linux-gnu` layout beneath that directory. It installs nothing.
Use `--topology single` to skip the second boot.

## Remote desktop

Build `jwm-remote` from the same checkout as the compositor, with default
features. In addition to the dependencies above the desktop fixtures use
`wl-copy` and `wl-paste`. The two mixed-backend fixtures need Xvfb, xdotool,
xclip, xev, xwininfo, xsetroot, OpenSSL and curl. The `remote` cursor probe
also needs a C compiler and the Xlib development headers. The separate
`remote-resize` fixture uses Xvfb, xev, xwininfo and xcompmgr.

```sh
cargo build --locked --release --bin jwm --bin jwm-tool --bin jwm-remote
cargo build --locked --manifest-path crates/jwm_shell/Cargo.toml --example native_shell_client
for topology in remote remote-dual remote-pair remote-resize; do
  python3 scripts/test-virtual-kms.py --topology "$topology" \
    --evidence-dir "artifacts/$topology-$(date +%s)"
done
```

- `remote` opens the native hub without `DISPLAY` from the command line
  and with **Super+R**, filters it, checks
  keyboard focus after dismissal and closes a phone invitation without
  taking screenshots of the invitation. It shares a fixed desktop from the
  native menu at 200% scale through a loopback relay. One wheel notch
  must advance the selection from Input to Clipboard. A physical click in
  the centered picker must select the fixed view. The test checks the size
  and position of the permission prompt and stop control, negotiates file drag
  and checks a real X11 viewer presentation. Local typing must still reach
  the application. Clicking **Stop sharing** must close the viewer and
  remove the relay registration. It also exercises local refusal
  and approval, release of held input,
  HTTPS phone control, Unicode text through a test input method, clipboard
  in both directions and stopping on VT switch. An isolated Xvfb runs the
  X11 half of each test. The reverse direction checks the native viewer's
  grab, release, reacquisition, clipboard restrictions and toggle shortcuts.
  On a stationary red desktop capped at one frame per second, the guest
  compares cursor intervals with received frames. The runner checks the
  crosshair, switching to an arrow over an input-only child, absence of
  trails, hiding outside the shared crop and reappearance on return.
  In the other direction a Wayland application supplies a magenta cursor,
  hides it and offsets its surface. The test samples the X11 viewer at
  the old position, the hotspot and both sides of the changed bounds.
  At 30 FPS it also samples the compositor's completed image-copy counter
  after the sharing notice disappears. Both idle and cursor-only activity
  must avoid repeated full readbacks. A new green window and the return to
  blue verify that real changes still update the remote view.
  A letterboxed region tests a shallow crossing, a timed edge release,
  dragging across a deep edge, and hover reentry with a local modifier
  held. The runner checks the resulting key and button order at the host.
  A native Wayland file source and an XDND recipient verify the mapped
  drop point, staged path and file contents. The source checks that hover,
  a move-only offer, a private offer, a black bar and a revoked file grant
  never request a URI list.
  It also opens a saved profile in reduced-permission mode and checks
  the SSH launcher's viewer and duplicate handling with a test transport
  confined to guest loopback. This test makes no real SSH login.
  An interactive connection loses the test server before a grab. Its
  replacement window must show the new pixels and wait for a fresh
  click before forwarding keys. Disconnects during a grab, after the
  release shortcut or after a clipboard restriction must stop retries.
  A managed read-only connection loses its test server twice. The guest
  checks for two distinct authenticated session IDs and closes during the
  second backoff. The runner compares window identity, placement, title
  and sampled pixels before, during and after recovery. It also leaves the
  recovered viewer on another workspace for 18 seconds, checks that no
  presentation is acknowledged while hidden and verifies the changed
  desktop pixels in the same window on return.
- `remote-dual` starts with adjacent 125% and 100% monitors. The test
  verifies that approval stays entirely on the local pointer's original
  monitor for requests started on either head. After unplugging an
  unshared head, the pending prompt must move to the remaining output
  and a local refusal must still prevent listening. It samples the part of
  the first monitor beyond its logical right edge.
  A click near its bottom right must agree with the application's input
  and the scanout cursor. A 60-frame DMA-BUF client then updates beside
  a static magenta window. The viewer must show the unique final green
  frame, a red replacement on the second screen and the original colors
  after closing both. The test compares SHM bytes against reading both
  screens for every capture and checks that idle refresh covers both.
  The test changes the first output to 200%
  and verifies both scales before cycling. Each switch waits for a frame
  acknowledgement from the selected source before sampling Xvfb.
  The fixture checks both monitors, the combined view, cursor placement,
  return to the original source, revocation on output change and a cropped
  share with translated pointer coordinates. After unplugging the second
  output, it starts separate 125% and 200% shares. Both must acknowledge
  the full 1024×768 source. An off-center click in
  the letterboxed X11 viewer must reach the same application pixel as the
  virtual tablet, within rounding error. The test also checks the actual
  scanout cursor.
  Finally it rotates the remaining output by 90°, checks the full 768×1024
  desktop on the physical 1024×768 scanout and clicks below the old bottom
  edge. The fullscreen surface, cursor and input event must agree.
- `remote-resize` connects to x11rb and xcb in turn. It keeps one native
  control window open through local 100%, 125% and 200% scale, rotation
  to portrait and a return to landscape. An X11 test client must receive
  matching button presses and releases at the expected root coordinates.
  A click below the portrait picture must stay local.
  Separate view-only sessions use a 1280×960 root at one frame per second
  to check that the first frame fits the tile at 100%, 125% and 200%
  in landscape and at 100% and 150% in portrait. At higher scales the
  compositor must present the smaller shared buffer via a viewport. The
  portrait scanout must show the X11 test window between two black bars.
  Back in landscape, it checks one-shot sizing, refusal without resize
  permission and the actual X window dimensions before and after a native
  viewer resize drag.
- `remote-pair` runs **two** KVM guests. Allow about 6 GiB of free RAM and
  include virtio-net in the guest kernel. QEMU passes Ethernet frames over
  a private socket pair between the guests. There is no host interface,
  default route, port forwarding or external peer. A fresh key is shared
  only through the temporary initramfs. Both ends run JWM Wayland without
  `DISPLAY`. The runner checks automatic desktop selection in `doctor`
  and `connect`, actual viewer pixels, input edges before
  and after six source changes, clipboard delivery and local revocation.
  It requires an acknowledged, compositor-upscaled 512×384 frame from the
  1024×768 primary monitor. The file-drop session also checks that explicitly
  selecting CPU scaling keeps the native viewer.
  A fullscreen application covers the viewer during a prolonged wait
  with read-ahead enabled. Its keystroke must stay local. The remote
  picture and click-to-control mode must return when the cover closes.
  It selects non-adjacent displays by keyboard and mouse in the local
  chooser and checks that those events never reach the other guest.
  At 125% and 200% it measures the chooser on the viewer's scanout. A
  click at the same physical position must select the second output at
  125% and the first at 200%, including across a viewer surface replacement.
  It also moves the remote application cursor across the edge of the open
  chooser, checks that only an overlapping sprite is hidden and verifies
  that the sprite returns before the local Escape key dismisses the menu.
  A separate fixed whole-desktop session tests native file delivery at a
  point near the right edge of a 125% display beside a 100% display.
  Both the accepting and rejecting targets must receive the desktop
  pixel position of the release. A Wayland data device verifies
  the staged contents. A second application rejects the same offer and
  must see cancellation without a drop.

Add `--remote-audio` to `--topology remote-pair` to include sound. Install
`pulseaudio` and `pulseaudio-utils` in the build environment for this test.
Each guest runs a private PulseAudio server with only a null sink and its
monitor. The host plays a deterministic 24 kHz mono test pattern. The viewer
must receive at least 100 matching 20 ms blocks, then silence after local
revocation. In the next session the viewer requests sound again and the
host does not grant it. The output must stay silent while file drops still
work. The runner checks that neither JWM sound stream remains open and
records the sample counts in `summary.json`. No host sound server is used.

These tests provide software-rendered KMS evidence. They do not exercise
a physical GPU, real Wi-Fi, the public relay or an actual phone browser.

## Dual-output recovery without KVM

Use this shorter fixture on an x86-64 host without access to KVM. It boots
Linux under QEMU TCG, requires only the two JWM binaries from the build
above and skips wall-clock performance checks. The host dependencies above
still apply. The guest also needs the evdev input driver, built in or
available in the matching modules directory.

```sh
python3 scripts/test-virtual-kms.py --topology recovery --accel tcg \
  --kernel-release 6.12.117+deb13-amd64 --kernel-root /path/to/kernel-tree \
  --evidence-dir artifacts/kms-recovery-$(date +%s)
```

For a trusted extracted kernel package, point `--kernel-root` at the tree
containing `boot/vmlinuz-RELEASE` and `lib/modules/RELEASE` or
`usr/lib/modules/RELEASE`. Make sure the matching module dependency indexes
are present. Omit the option to use the installed kernel tree. A tools prefix
can also provide BusyBox, Xwayland, libGLESv2 and build tools.

This fixture arranges the preferred 1280×720 secondary at 125% scale
below the 1024×768 primary. After unplugging and reconnecting it, the
guest changes only the secondary mode to 1280×768. The primary stays at
about 75 Hz while the secondary switches to about 60 Hz and must present
a fresh frame on the same output generation. The checks compare each
head's scheduling interval with its own mode and require both rates,
placement and scale to survive the VT handoff.

The host sends `Ctrl+Alt+F2` through the guest keyboard. After checking
suspended input on tty2 it switches back to tty1 and moves the virtual pointer. A fresh
pointer timing sample must appear. The guest then disables and re-enables
the secondary. Its submission counter must stop while dark and advance on
wake. The dark head must withdraw its scanout path, pixel format and
modifier. The primary must keep its output generation. Evidence includes WM and
KMS geometry, the session clock, input device identities, per-head flip
counters, SDR and fixed-rate status. The guest fails on a rejected DRM
frame even if a later VT return resets the counters. QEMU captures both
consoles after arranging the displays, before and after the VT switch,
and after waking the secondary in its 1280×768 mode. Its entire desktop
background must be visible again. The primary check allows space for the cursor.

On TCG, a read-only status request can hit the five-second IPC read
deadline during software rendering. The guest logs and retries this
specific error up to three times per snapshot, then requires two new idle
samples. Other errors and exhausted retries fail the run. KVM checks keep
their original deadlines.

The recovery fixtures try to turn on VRR on the fixed-rate primary. The
command must fail with an explicit unsupported-output response. Both
outputs must retain automatic policy and report VRR inactive. Physical HDR
signals and variable scanout intervals still require the
[hardware checks](../hardware-validation.md).

## Two virtual GPUs

```sh
python3 scripts/test-virtual-kms.py --topology multi-gpu --accel tcg \
  --kernel-release 6.12.117+deb13-amd64 --kernel-root /path/to/kernel-tree \
  --evidence-dir artifacts/kms-multi-gpu-$(date +%s)
```

This variant boots two independent PCI virtio GPUs, each with a single
connected head. The guest selects `card0` for rendering and records the
two kernel connector names in `connectors.json`. The second output keeps
its card prefix. For example, Linux 6.12 can assign `card1-Virtual-2`.
QMP captures head zero on each device separately. The test checks both
desktops at startup, after layout changes, before and after the VT switch,
after waking the secondary, and after reconnecting the card. The primary
must use local buffers. The secondary must scan out on `card1` using
PRIME import or a CPU copy from `card0` and report the HDR refusal
`scanout_chain_cross_device`.

Each active secondary must also report the matching `scanout_sync`.
For a composited PRIME frame, expect `in_fence_fd` or `render_complete`.
For a copied frame, expect `cpu_copy`. These desktop fixtures have no
direct client, so client acquire signals fail validation. A dark output
must drop the synchronization field along with its framebuffer details.

The same mixed-mode, fractional-scale and input checks apply. While the
secondary is disabled, the guest moves the pointer on the primary. Only
the primary completion counter may advance. Both cards must retain their
presentation identities during that motion.

Finally the guest verifies the auxiliary PCI slot on its private Q35 bus
and detaches its virtio driver. The secondary must disappear from policy
and KMS. The primary must present another pointer update without restarting
the session or changing generation. Rebinding the driver must produce a new
secondary generation with the same monitor identity, mode, placement and
scale. The guest makes no layout request during this cycle. The single-GPU
recovery fixture covers connector hotplug separately. Neither virtual setup
measures physical GPU throughput.

## Cross-device PRIME scanout

```sh
python3 scripts/test-virtual-kms.py --topology prime --accel tcg \
  --kernel-release 6.12.117+deb13-amd64 --kernel-root /path/to/kernel-tree \
  --evidence-dir artifacts/kms-prime-$(date +%s)
```

This fixture uses one virtio GPU and a Cirrus VGA adapter on the guest's
private PCI bus. It needs the Linux `cirrus` DRM module
(`CONFIG_DRM_CIRRUS_QEMU=m`), guest debugfs support, QEMU's `cirrus-vga`
device and `vgabios-cirrus.bin` in `usr/share/seabios` or `usr/share/qemu`
under the tools prefix. The VGA option ROM initializes the emulated display.
The guest loads virtio first so its render device stays on `card0`.

The 74.993 Hz primary renders for both cards. The secondary starts at
1024×768 and 60.004 Hz, then switches to 1280×768 and 59.870 Hz below
the primary at 125% scale. Both fixed-rate outputs must reject a VRR
override. The VT switch, power cycle and PCI rebind follow the two-GPU
test above. After rebind the pointer must cross to the lower display and
back. QMP captures both devices on each crossing. The old cursor must
disappear and both completion counters must advance.

For every active secondary snapshot, `prime_*.json` preserves the lines
from the guest's `/sys/kernel/debug/dri/1/state` and
`/sys/kernel/debug/dma_buf/bufinfo`. The active Cirrus plane must use an
imported JWM framebuffer, and the DMA-BUF records must show a matching
virtio export attached to the Cirrus PCI device. The check compares the
linear XR24 format with JWM's reported storage and requires the `prime`
path. A compositor CPU copy fails this fixture. The Cirrus kernel driver
can still copy pixels to emulated video memory, so this test does not
establish end-to-end zero-copy performance. Its debugfs parser targets
the Linux 6.12 output format. The ordinary virtio fixtures do not need
debugfs or the Cirrus module.

## Three simultaneous scanout paths

```sh
python3 scripts/test-virtual-kms.py --topology triple --accel tcg \
  --kernel-release 6.12.117+deb13-amd64 --kernel-root /path/to/kernel-tree \
  --evidence-dir artifacts/kms-triple-$(date +%s)
```

This fixture adds a second virtio GPU to the Cirrus setup above. It needs
the same option ROM, DRM modules and debugfs support. A single JWM session
renders all three outputs on `card0`. Each snapshot checks the route in
`wayland_status` against the active kernel framebuffer on each card.

| Guest card | Desktop x | Mode and rate | JWM path | Imported framebuffer |
| --- | ---: | --- | --- | --- |
| virtio `card0` | 0 | 1024×768 at 74.993 Hz | `local` | No |
| virtio `card1` | 1024 | 1280×720 at 74.998 Hz, then 1280×768 at 59.870 Hz | `cpu_copy` | No |
| Cirrus `card2` | 2304 | 1024×768 at 60.004 Hz | `prime` | Yes |

Only the middle card may modeset. After crossing all three displays with
the pointer, the guest unbinds the middle card from its virtual PCI driver.
The two remaining displays must retain their positions and generations,
including the gap at x=1024. Both must complete new frames as the pointer
crosses that gap in each direction. After rebind, the middle card must
recover its identity and mode with a fresh generation. The test moves the
pointer onto it again without issuing another layout request.

The summary tracks `watchdog_repolls` by output through removal and rebind.
Between two idle samples at most one extra dispatch per new submission is
allowed. Each queued frame must still have its own measured completion.
Cancelled frames, blocking repaints and stale timestamps fail this fixture.
The SDR delivery timestamp on every active head must match its most recent
vblank, even after the order of the cards changes.

QMP captures each present device at ten stages. The 27 PNGs must show a
single cursor on the expected display and no stale cursor on another.
The `-third.png` suffix always denotes the Cirrus card, even while only
two devices are present. All three displays use linear XR24 in SDR with
VRR disabled. Use the two-card fixtures for VT and power-cycle coverage.

## Full KVM coverage

- The single-output guest uses the default presentation policy. The dual
  guest uses QEMU's [D-Bus display interface](https://www.qemu.org/docs/master/interop/dbus-display.html)
  to attach a second console. It opts into mixed refresh, async flip attempts
  and modesetting only in its own generated configuration. The mode fixture expects a primary
  1024×768 at 74.993 Hz and a secondary 1280×768 at 59.870 Hz on virtio.
- Two idle windows of two seconds each produce no submissions, first on an
  empty desktop and then with a fullscreen client. A four-second sample
  includes 75 injected motions over that client. The active head must complete
  flips while reusing the desktop. The other head must do neither. Coalescing
  can cause fewer than 75 completions. The fixture checks queue accounting,
  stale events, errors, refresh units and timings in all three windows.
- Pointer motion followed by a workspace change must produce a fresh
  `wayland_pointer_to_render_end` sample. The check rejects missing samples,
  incorrect timing labels and invalid percentiles.
- Both guests open the overview with Ctrl+Alt+Tab, click over the native
  client, and cancel with Escape. Neither button edge may reach the client.
  A guest-only F9 then A binding opens it again. QMP sends F9 and A in
  one burst, then Return and B in another. The test checks the overview
  state at each transition and the native client's actual key events.
  Only X, the two pre-held modifiers and B should reach the client, each
  with a matching release.
- After the dual guest finishes the retained-buffer checks, virtual keyboard
  input drives the display layout panel. Swapping the heads, restoring their
  order and placing one below the other must update both WM and KMS geometry
  while preserving modes and scales. Cancelling an edit keeps the vertical
  arrangement.
- The client commits a real asynchronous presentation hint on its shared
  memory surface. It must appear on the correct head and be removed on
  disconnect. On this fixture flips must stay synchronous. The
  `perf kms --require-async` process must return a nonzero status, a reason
  and a complete machine-readable report.
- QMP screenshots independently verify the 24×18 client cursor, its hotspot,
  hiding, tag changes, inactive monitor and cursor ownership across a seam.
  The compositor screenshot is checked against the restored solid client.
- In the dual guest, wlr-randr shrinks and grows the secondary, moves it as
  the primary changes size, restores both heads and disables and re-enables
  the secondary. Each transaction must succeed with the expected layout and
  pixels.
- The dual guest holds the primary at a non-preferred 800×600 while the
  host disconnects and reconnects the secondary via `SetUIInfo`. This
  exercises a kernel connector event. The primary must keep its generation
  and continue presenting. The secondary must leave both the output list
  and the timing report, then return with a new generation. With modesetting
  enabled the [saved mode](../output-layout.md#connecting-and-disconnecting-displays)
  of 1280×768 at 59.870 Hz must be back before the next layout request.
  Captures from both consoles verify the sizes and every pixel before and
  after restoring the original layout. A `perf kms` sample spanning the
  unplug must refuse the changed output set.
- In both guests the VT-bound seat switches from tty1 to tty2 and back.
  The serial test driver checks the guest kernel's active terminal, the new
  KMS session clock, mode and generation of each head, refusal of a timing
  sample spanning the switch, and successful delivery of fresh frames after
  returning. The guest queries the suspended input session from its serial
  console and checks that all input devices are rediscovered before any
  further QMP input. The client must still cover the primary when returning
  to its tag. Both the client and compositor must exit cleanly.
- After the VT switch both guests resize and move a floating window with
  Alt+right and Alt+left. Each drag has just one motion. On the move Alt
  is released first. The test checks the opposite resize edges, the saved
  floating rectangle, the client's resized buffer and a subsequent normal
  click. The two drags must produce no application button events.
- With three native windows open and the pointer above a client, the test
  confirms a wheel selection in Ctrl+Alt+Tab, holds Alt while the Alt+Tab
  panel is visible, releases Alt to commit, then sends Alt+Shift+Tab in a
  single burst. Forward must return to the previous focus. Reverse must
  then select the third, least recently used window.
- The dual guest enables DMA-BUF import and feedback in its own environment.
  The client rotates three immutable XRGB8888 buffers from the guest DRM
  node and reserves a fourth color for the final commit. Each stream pauses
  after 24 warmup commits while the guest waits for both output queues to
  settle. In the first run the pointer stays visible. All 24 subsequent
  commits must receive composited presentation feedback, with at least
  24 matching primary completions. No commit may claim zero-copy in this
  run. A second client hides the pointer. Once the primary is
  confirmed, the guest resumes the stream for exactly 120 more commits.
  All 120 must receive zero-copy feedback, complete on the primary and skip
  desktop redraw. The secondary must make no submissions in this interval.
  Each commit, including warmup, must have exactly one terminal callback.
  The initial resize and focus transitions can discard buffers.
- The final buffer color must match both QMP and JWM screenshots. Moving
  focus to the other display and back must retire and restore direct
  presentation. A screenshot notification can temporarily hold the scene
  in composition during that transition. The fixed six-second timing sample
  is separate from the count-based check and may capture part of the stream.
- A third client holds one of its DMA-BUFs across a VT switch and a secondary
  unplug and replug. The primary framebuffer must remain visible and the
  output lifetimes must match the hardware transitions. That same client
  must then advance another 60 direct frames without touching the secondary.
  Disconnecting it must retire the active scanout.

The guest changes the secondary's mode three times and returns to the
original resolution and refresh rate. A concurrent measurement filtered to
the primary must reject that interval. Only the secondary's `modesets`
counter may advance.

After a transition, status snapshots require two consecutive samples with
no outstanding or deferred frames and unchanged per-head queue counts.
The host checks that every queued frame completed on the expected output.
Inspect `summary.json`, `inputs.json`, the per-boot PNGs, IPC snapshots and
`serial.log`. A timeout, broken guest or unexpected pixel fails the run.
Virtual results provide regression evidence only. They cannot establish
physical panel behavior, hardware cursor use, async acceptance, VRR, HDR,
hardware VT recovery or input-to-photon latency. See the [hardware gate](../hardware-validation.md)
and [presentation diagnostics](frame-pacing.md).
