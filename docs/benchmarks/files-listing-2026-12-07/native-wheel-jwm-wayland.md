# Files list wheel input, nested JWM Wayland

This is a test and evidence baseline. It does not change the Files runtime.
The separate [direct X11 comparison](native-wheel-x11.md) does not measure the
same input path or use the same runner; do not treat the numbers as a cross-backend ranking.

## Method

The test injects a vertical wheel detent with XTEST into a private Xvfb window
hosting the real JWM Winit compositor. JWM forwards the Winit axis event to
the native Wayland Files client. The client has no X11 display in its
environment. Before injecting, the test checks the outer window's owning PID
and X11 focus, the Files PID and title in JWM, and a real GTK hover over the list.
An idle control must leave the adjustment unchanged and emit no wheel event.

One private JWM session ran 32 pairs, with a fresh Files process for each
directory size in each pair. The 100K and 1M zero-byte-file fixtures were created
once and reused. The launch order alternates. Before each measured block the
first correct row and the committed list must both have painted. Each block then
receives 12 discrete wheel operations. Each operation must deliver exactly one
positive GTK scroll event and move the list by 93 logical pixels before the
client's next qualifying paint in the pinned fixture.

The measured intervals are dispatch of the XTEST helper to GTK client paint
and GTK scroll receipt to GTK client paint. Percentiles below use the 32
process-block medians per size (nearest-rank P95); individual detents within a
process are not independent. These are not display scanout, sustained FPS,
cold-listing, physical touchpad, comparative SOTA, or equivalence results.

## Observed result

| Entries | Correct detents | Request → client paint P50 / P95 | GTK event → client paint P50 / P95 |
| ---: | ---: | ---: | ---: |
| 100,000 | 384 / 384 | 14.145 / 14.651 ms | 10.168 / 11.727 ms |
| 1,000,000 | 384 / 384 | 14.164 / 14.765 ms | 10.426 / 11.641 ms |

The median paired 1M-minus-100K change was +0.008 ms for request-to-paint
and +0.087 ms after the GTK event. Across individual detents, descriptive
request-to-paint P95 was 22.810 / 24.789 ms; GTK-event-to-paint P95 was
11.863 / 12.124 ms. Tail values across individual detents are not the
process-level P95. Both size groups passed all first/full paint and
quiet-before-injection controls.

## Evidence and rerun

- [Run 47809247188](https://github.com/beamiter/jwm/actions/runs/47809247188),
  checkout `ae6c5479079ac6e8cd3bef15604fad99e150683b`, tree `283e9108b99287eb4749274d1fda8e168c2678c9`.
- GTK 4.14.5, software rendering, 4 logical CPUs, Linux 7.0.0-1018-aws;
  fixture filesystem as reported by `stat -f`: `ext2/ext3`.
- [Step-level data](native-wheel-jwm-wayland.csv), one row per input. The
  [archived raw evidence](https://github.com/beamiter/jwm/actions/runs/47809247188/artifacts/16054429219)
  includes both logs, checkout, environment, and executable hashes. Archive
  SHA-256: `4f143cc91c2917cc6002b341b3e7c7d9e66b86d290860daa4f468da7b3145390`.
- Dispatch **Files native JWM wheel paired directory comparison** for another
  private run. A mismatch in focus, input, displacement, controls or completion
  fails the job; it is not omitted from the results.
