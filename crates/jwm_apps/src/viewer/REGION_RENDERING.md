# Visible source regions

Large (>16 Mi pixels) canonical binary P5/P6 PNM (maxval 255) and uncompressed
Windows BMP (DIB40, BI_RGB24/32) use a positioned-read path. Other formats,
compressed/paletted/bitfield BMP and unsupported headers keep the existing
bounded decoder. No TIFF/JPEG region-decode claim is made.

A bounded sampled overview seeds navigation. The inverse current viewport,
including rotation/mirrors/pan and backing scale, selects source-space cells.
512-sample cells at power-of-two LOD are requested center first. At actual size
step1 returns original source pixels; it does not decode the full image and then
crop. Each request reads only its selected row intervals with pread. A one-sample
halo plus non-overlapping source clips preserves bilinear seams. The overview
remains underneath pending cells; the status reports actual visible cell counts.

The cache holds at most48 cells (<51 MiB including halos), plus the bounded
1024-edge overview. Extremely large viewports exceeding48 cells retain overview
at uncached edges and explicitly show the center-priority cache limit. This is
not a claim of full-resolution coverage for arbitrarily large displays.
Each isolated codec request emits at most1024×1024 pixels, inherits a pinned
regular descriptor and uses the existing memfd/cancellation/deadline/syscall
fence. Descriptor/path FileVersion is checked before and after each region.
Cached source identity is periodically revalidated off the UI thread. Obsolete
viewport work is cancelled, and selecting a new source drops its region state.
Maximum supported raster dimensions are65536 per axis; lengths/offsets are
checked before allocation. Region worker address space is256 MiB with2s CPU.

Crop coordinates remain in original source pixels. A bounded selection reads
its exact source region before the existing rotation/mirror/atomic PNG export,
with the existing16 Mi-pixel export cap. Other codecs keep their full-resolution
crop path. BMP bottom-up/top-down storage and reserved RGB32 bytes are normalized;
PNM consumes exactly one post-maxval delimiter, matching the ordinary decoder.

Verification: run `python3 crates/jwm_apps/src/viewer/tests/region_native.py
--binary /path/to/jwm-image-viewer --evidence /tmp/region-evidence`. It generates
and cleans owned16000×12000 (192MP,576MB) PPM/BMP fixtures on tmpfs, hashes them,
compares2304 exact pixels per actual-size/pan/rotate/mirror stage, pauses only an
owned obsolete decoder and proves pan cancellation/reaping, then replaces the
source path and witnesses invalidation. Parent VmHWM and sampled worker VmHWM
are recorded separately; workflow elapsed time is not an open-latency benchmark.
`viewer::region`/`viewer::tiles` unit tests additionally cover real sparse-region
reads, source bounds/cancellation, storage orientation, literal delimiter pixels,
large-source crop export, center-first admission and sharp fractional tile seams.
