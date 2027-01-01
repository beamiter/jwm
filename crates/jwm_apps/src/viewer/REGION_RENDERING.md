# Visible source regions

Canonical binary P5/P6 PNM with maxval 255 and uncompressed Windows BMP
(DIB40, BI_RGB24/32) use positioned reads above 16 Mi pixels. The bounded
whole-image decoder handles other supported encodings.

A bounded sampled overview seeds navigation. The inverse current viewport,
including rotation/mirrors/pan and backing scale, selects source-space cells.
The viewer requests 512-sample cells center first at power-of-two levels of
detail. Actual size uses step 1 and returns original source pixels. Each
request reads its selected row intervals with pread. A one-sample
halo plus non-overlapping source clips preserves bilinear seams. The overview
remains underneath pending cells; the status reports actual visible cell counts.

The cache holds up to 48 cells, under 51 MiB including halos, plus an overview
with a maximum edge of 1,024 pixels. Viewports spanning more than 48 cells show
the overview at uncached edges and display the cache limit in the status area.
Each isolated codec request emits up to 1,024×1,024 pixels, inherits a pinned
regular descriptor and uses the existing memfd/cancellation/deadline/syscall
fence. Descriptor/path FileVersion is checked before and after each region.
Cached source identity is periodically revalidated off the UI thread. Obsolete
viewport work is cancelled, and selecting a new source drops its region state.
The region decoder accepts up to 65,536 pixels per axis and checks lengths
and offsets before allocating. The worker has 256 MiB of address space and
two seconds of CPU time.

Crop coordinates remain in original source pixels. A bounded selection reads
its exact source region before the existing rotation/mirror/atomic PNG export,
with a 16 Mi-pixel export cap. Other codecs use the full-resolution crop path.
The region decoder normalizes bottom-up and top-down BMP storage and reserved
RGB32 bytes. It consumes one delimiter after the PNM maxval, matching the
ordinary decoder.

Run the native probe with the Viewer binary.

```sh
python3 crates/jwm_apps/src/viewer/tests/region_native.py \
  --binary /path/to/jwm-image-viewer --evidence /tmp/region-evidence
```

The probe generates, hashes and cleans private 16,000×12,000 PPM and BMP
fixtures on tmpfs. It compares 2,304 exact pixels per stage for actual size,
pan, rotation and mirror. It holds an owned obsolete decoder to verify pan
cancellation and reaping, then replaces the source path and checks invalidation.
The report records parent VmHWM, sampled worker VmHWM and whole-workflow time.
`viewer::region`/`viewer::tiles` unit tests additionally cover real sparse-region
reads, source bounds/cancellation, storage orientation, literal delimiter pixels,
large-source crop export, center-first admission and sharp fractional tile seams.

## Recorded BMP/PNM revalidation

[Native acceptance at a93d30f](https://github.com/beamiter/jwm/actions/runs/46805171190/job/143201249630)
passed on 2026-12-02 and retained the probe's full JSON in its job log.

| Source | Viewer VmHWM | Sampled worker VmHWM |
| --- | ---: | ---: |
| 16,000×12,000 PPM | 52,144 KiB (50.92 MiB) | 16,388 KiB (16.00 MiB) |
| 16,000×12,000 BMP | 54,988 KiB (53.70 MiB) | 16,016 KiB (15.64 MiB) |

These measurements use the debug Viewer and freshly generated warm tmpfs
fixtures. Actual-size, pan, rotation and mirror patches each compare 2,304
exact pixels; obsolete worker cancellation and reaping passed. The worker is
sampled every 5 ms, so these peaks are not a simultaneous process-tree peak.
The receipt records binary, probe and fixture hashes. These results exercise
the existing BMP/PNM path; the TIFF/JPEG plan below defines future acceptance.

## Large TIFF and JPEG design

The [large TIFF/JPEG technical plan](../../../../docs/content-suite/viewer-tiff-jpeg-region-design.md)
compares source-native random access, scaled decoding, bounded block caches and
pyramids. It specifies capability-based interfaces, worker protocol changes,
dependency choices, proposed resource budgets and a real-pixel acceptance
protocol. Its new TIFF/JPEG capabilities and performance targets are design
work, not results of the BMP/PNM probe above.

The proposed planner distinguishes independently decoded TIFF tiles/strips from
JPEG's sequential entropy prefix. Reduced IDCT bounds output dimensions, while
progressive coefficient storage still requires separate memory admission. A
cache hit or generated pyramid does not change the source format's access model.

The publication candidate
[`6d062f512ba4d359f48ba518e1dae7f4100797f6`](https://github.com/beamiter/jwm/commit/6d062f512ba4d359f48ba518e1dae7f4100797f6)
passed all five required `ci/rust-preflight` push workflows on their first
attempts: [CI](https://github.com/beamiter/jwm/actions/runs/46807118493),
[File Workspace](https://github.com/beamiter/jwm/actions/runs/46807118519),
[Native Wayland terminal exit acceptance](https://github.com/beamiter/jwm/actions/runs/46807118476),
[Remote window safety](https://github.com/beamiter/jwm/actions/runs/46807118498), and
[Remote Wayland source safety](https://github.com/beamiter/jwm/actions/runs/46807118489).
These receipts establish the existing implementation's integration baseline;
they are not TIFF/JPEG decoder acceptance results.

### TIFF worker protocol and navigation-only fallback

The existing isolated executable accepts explicit `tiff-probe` and
`tiff-region x,y,width,height,step` requests on its inherited regular-file
descriptor. Both use the existing seccomp filter, 256 MiB address-space and
2-second CPU caps; parent requests use the original 3-second region deadline.
The fixed 20-byte `TIF1` reply carries validated source and native block
geometry, never pixels. A region reply is existing native-endian Cairo
`IMG1` pixels at exactly the requested output geometry, or a bounded error
(including separate unsupported, bounds, budget and decode errors). A probe
is not a complete-file integrity check. No extra assessment is needed before
ordinary decoding because the backend rechecks admission.

Successful ordinary image opens, thumbnail, crop, capture, prefetch and
current PPM/BMP navigation retain their prior path. An ordinary .tif/.tiff
open whose full decode fails may recover a supported classic TIFF larger
than 16 Mi pixels as a verified navigation-only source. No overview pixels
are fabricated; the initial viewport is 1:1, zoom-in/pan/rotation/mirror
remain available. Fit and zoom below 1:1 initially have no sampled surface;
the explicit Fit path below can generate one. Crop and capture remain unavailable. The collection status
explicitly identifies this limited display. The original pinned file and
path version must match before and after probe and every tile; old work is
cancelled on generation changes. The TIFF tile edge is reduced as needed
for the worst native block work including its halo. Busy shared credit
does not become a permanent decoding error. The normal 8,003 × 4,001 example's
1,001 × 501 fit exceeds the backend's 64 MiB native-work budget, while exact
1:1 edge and center requests remain admissible. The worker regression checks these separate results on one pinned descriptor;
it is not a GUI navigation test. The navigation-only offscreen regression
uses a 16,001 × 4,501 sparse TIFF and checks every painted pixel at center
and an odd right/bottom edge, same version, unavailable fit and refusal
after same-name/same-size replacement. The native X11 CI adds a separate
72 MP sparse TIFF center and pan gate; it must actually pass before claiming
native acceptance. The existing ordinary full decoder is attempted first,
so this stage does not claim lower cold-open latency. Do not silently
substitute a coarsened overview or unbounded full decode.

Parent dispatch now charges the complete TIFF child address-space ceiling
(256 MiB), allowing at most one TIFF probe or region child per Viewer process
in addition to the existing global worker-slot limit. The output packet,
including the worst-case bounded error, uses the existing shared 128 MiB
tile credit. This is conservative admission, not a measured RSS cap across
separate Viewer processes. Both leases survive detached cleanup until reap;
a successful mapped Cairo surface retains its exact packet credit until its
last owner releases it. Ordinary PPM/BMP and other decoder limits are unchanged.

### Explicit TIFF Fit

The navigation fallback does not block the first 1:1 view on an overview.
An explicit Fit request uses the original sample lattice and bounded
partition planner, waits for the current tile job to finish without
admitting another tile, and collects exact native-endian Cairo pixels from
successive existing isolated region children. One six-second absolute
deadline covers the request, including any outstanding tile; each child
keeps its original three-second parent and two-second CPU caps. The
assembled surface and child packets share the existing 128 MiB resident
credit; the codec's 256 MiB lease still admits only one TIFF child. A failed
or cancelled request retains navigation and never publishes partial pixels.
The pinned descriptor and path version are checked before and after every
region and before publication. No original or capture/crop path is enabled
by a sampled surface. Returning to 1:1 paints exact tiles rather than
enlarging sampled pixels. Native CI checks distant exact fit tile interiors,
the original center/pan gate, 1:1 return, and the unchanged replacement
refusal gate. Local offscreen tests compare every assembled sample, not
physical display output. Native acceptance remains dependent on the actual
workflow result.

### Sequential JPEG navigation

An explicit ordinary .jpg/.jpeg open whose existing full decoder fails may
recover a navigation-only source larger than 64 Mi pixels. This uses the
optional native libjpeg-turbo bridge and admits only a first ordinary JFIF
APP0, baseline 8-bit single-scan grayscale/RGB/YCbCr, explicit Huffman tables,
and no other application or comment segments. Progressive, orientation,
ICC, other metadata and unsupported layouts retain the prior behavior.
Geometry admission alone is not a complete entropy witness. Every batch
rechecks geometry, complete scan, final EOI, file identity and cancellation
before accepting any pixels. No old successful ordinary decode, crop,
capture, thumbnail, preview, or prefetch route is replaced.

The viewport retains actual-size/pan/zoom-in/rotation/mirror. Explicit
Fit requests may build a whole 1/8 DCT overview if the complete reduced
raster fits the existing 32 MiB per-packet limit. Only that one scaled
full-image plan is admitted; arbitrary scaled regions and crop remain
unavailable. The overview uses the same pinned descriptor, strict complete
entropy validation, shared codec/output credit and cancellation; the
initial open remains actual size. The sampled surface never substitutes
for actual-size pixels after returning to 1:1. The viewport batches up to 24 center-first
512-pixel cells including their halo, at most 32 MiB of pixels, in one
sequential scan. The JRB1 worker packet contains exact ordered geometry
and opaque Cairo ARGB32 pixels; the fixed JPS1 reply is dimensions only.
The old 2-second CPU and 3-second parent deadline, 256 MiB codec ceiling,
shared 128 MiB packet/resident credit, child success, sealed memfd and source
version requirements apply. JPEG shares the existing TIFF codec lease;
packet credit includes the sealed file, read buffer and resident copies.
The native bridge uses raw descriptor-only fstat before and after decoding.
Only JPEG child mode permits that syscall on inherited fd 0: pathname-capable
metadata, new descriptors, process creation and sockets remain forbidden,
and other decoder modes retain the original filter.

A changed viewport retires the entire prior batch; the current visible
batch becomes usable only after all packet records and Cairo surfaces are
validated. Offscreen tests check all viewport pixels across center/pan/return
and same-name replacement; the executable worker test checks its real
sandbox and complete packet. The separate native X11 test requires the
visible viewport to match an independently decoded fixture, real window
input, same-name replacement refusal and close. Those tests do not imply
physical-device, Wayland or broad performance acceptance. Since the ordinary
full decode is attempted first and failed before fallback, this is additional
bounded navigation capability, not a speed comparison to an existing
successful full decode.
