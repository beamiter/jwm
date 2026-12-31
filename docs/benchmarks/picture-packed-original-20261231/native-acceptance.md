# Native Original acceptance

The shared PNG conversion optimized in f083b273 is used by Files Quick
Preview when the user requests Original size. The Picture Viewer wraps packed
PNG samples directly rather than invoking the same packed-to-RGBA expansion.
The existing fractional and square Fit comparisons therefore cannot be used as
proof of this exact original-size path or its process memory improvement.

This independent test-only workflow compares the pre-optimization 6022cd78
release with the exact candidate revision using separately built Rust 1.92
binaries. For each 4K Gray, GrayAlpha and RGB fixture, it opens the first
source through the real Files listing and Space, observes the Fit marker,
locates the visible original-size button using AT-SPI, then sends real XTEST
mouse input. It requires a new uncached full-resolution PNG decode receipt,
ordered paint receipt and 81 exact backing pixels from a distinct left-hand
marker. Toggling back must restore Fit pixels; native Ctrl+Page Down must
show the next file, Escape must close Preview, and both source digests must
remain unchanged. ABBA comparisons require identical sampled pixels and
source bytes in all four sessions. The alpha fixture also carries hidden and
partial-alpha source pixels outside the sampled opaque marker; the previous
decoder comparison, not these opaque X11 samples, proves their full
straight-alpha bytes.

Per-process kernel VmHWM before/after Original and input-to-observed-pixel
timing are diagnostic only. Two observations per arm per layout cannot
establish a robust latency distribution or isolate decoder allocation from
GTK textures. No physical screen, GPU or Wayland claim. Local fixture and
receipt negative-control tests can run without GTK or X11; native results
must come from the dedicated CI job.
