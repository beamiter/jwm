# Native follow-up: unprofiled 4K Gray and GrayAlpha

The earlier conversion-only measurements compare canonical sRGB input buffers.
The profiled-gray native suite is independent: ICC normalization can produce
RGB/RGBA before Cairo. This new test uses unprofiled 3840×2160 PNG inputs,
not ICC conversion, and does not modify production or prior acceptance gates.

- Independent, pinned pre-change Release baseline b26140a701a6a734d73668e2076cdd99854cf6fd versus the exact workflow SHA; separate locked builds and recorded binary hashes.
- Actual isolated full Display worker, file descriptor input, disk cache
  disabled in the user-facing run. Verify IMG1 geometry and every byte
  against independently constructed native-endian premultiplied ARGB32
  including fully transparent, partial-alpha and opaque strips. A separate
  cache-samples worker verifies exact RAW1/RAW2 layout and full raster bytes
  on a 1000×500 fixture within the existing 4 MiB cache cap:
  evidence of real packed decoder behavior for the smaller inputs, not a
  direct trace of the window's worker.
- Private Xvfb, fresh home per trial, ABBA twice for each mode. The visible
  owned Picture window is resized to 960×680 and focused. One XGetImage
  captures five 9×9 interior patches in one backing frame. Opaque pixels
  exact, alpha composite checked against the transparent band (one code for
  rounding), all 405 pixels exact across arms and source SHA unchanged.
  Record artifacts and raw launch-to-correct-backing-pixel timings.
- This is a warm-filesystem, new-process observation including window
  creation, resize and polling, not isolated preparation time, physical
  scanout or Wayland. Four observations per arm/mode are diagnostic; do not
  assert a performance improvement without actual matched evidence.

Local fixture/negative tests are offscreen only. Native results pending CI.
