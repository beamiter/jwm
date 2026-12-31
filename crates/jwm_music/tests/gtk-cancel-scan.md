# Native Music cancel and queued scan acceptance

The SQLite cancel and playback checkpoint regressions passed at
`78589b3c40612ad21184f3b4d095f1b99e0a15f8` in the full GTK content
workflow. They did not exercise the actual Cancel button. This opt-in
test-only mode uses the existing private catalog, real pinned-file ffprobe
gate, DBus AT-SPI and X11 fixture. It never changes production deadlines,
source admission, queue behavior, or process handling.

Reproduce with the existing GTK content dependencies, locked binaries,
private X11 and fresh session bus:

```sh
cargo build --locked --manifest-path crates/jwm_music/Cargo.toml --features gtk-app
/usr/bin/python3 -m unittest discover -s crates/jwm_music/tests -p test_metadata_scan_gate.py -v
dbus-run-session -- xvfb-run -a /usr/bin/python3 crates/jwm_music/tests/gtk-unchanged-scan.py \
  --cancel-metadata-scan --tracks 10000 --bin-dir crates/jwm_music/target/debug
```

1. Seed 9,999 real owned files/catalog identities and one new unindexed
   file. Queue and play the known target, pause and retain its exact
   queue ID/session epoch/checkpoint.
2. Start the first scan, observe the actual metadata child holding the
   new file's descriptor (exact argv, inode, PID, age and no published
   row). Real keyboard input adds another queue entry while parked.
3. Witness the distinct queue acknowledgment followed by successful
   scan admission using XTEST click on the real Scan button. Verify the
   original child is still parked. Click the real Cancel button via
   XTEST; require explicit cancelled status and disappearance of that
   exact child before the unchanged 2.5-second fixture deadline, with no
   test release. Require exactly one real ffprobe preflight invocation,
   unchanged catalog, exact queue rows/epoch and paused playback.
4. Only after the original child is reaped, rearm the private gate for a
   fresh scan. Require a newer pinned metadata witness and precisely the
   second real preflight. Release that new child to real ffprobe and
   require the exact newly committed file identity, title, duration and
   unchanged earlier catalog rows, queue and pause checkpoint.
5. Require a third (and only third) real preflight for a full no-op scan
   with the exact success summary. This ordered worker barrier guards
   against an earlier queued, uncancelled scan passing through the gate
   unnoticed or stealing the retry. Require exact catalog digest, queue
   identity and stable paused checkpoint, then clean Quit.

The optional preflight receipt exists only in the fixture shim; it does
not fabricate metadata. Local gate tests verify real preflight, exact
descriptor/argv, expiry, rejected reuse and explicit rearm after child
exit. The new full driver is gated by CI; a Python contract or compiled
source is not a native acceptance result. XTEST in a private Xvfb is
not physical input. This scenario is cancellation during metadata
extraction and queued-job admission, not the SQLite commit interruption
benchmark or a physical user latency measurement.

## Independent two-child acceptance

On a runner with at least four available CPUs, the product selects its
bounded parallel extractor. `--dual-metadata-scan --tracks 10000` requires
9,998 seeded catalog identities and two distinct new WAV files. The driver
requires both exact descriptor/argv/PID witnesses simultaneously before
the additional queue input, accepted second scan and real Cancel click.
Both must disappear before the **earliest** original 2.5s gate deadline.
The canceled catalog and FTS remain unchanged; fresh retry must release
both distinct real ffprobe processes, index exactly two identities with
their exact metadata and FTS results, retain the prior catalog and paused
queue, then pass the third no-op barrier. The single-child and removal
scenarios remain enabled. No production code or deadlines change.

The independent local Python tests use actual child processes and real
ffprobe bytes, including wrong input, duplicate claims, both-child expiry,
cancel/rearm and release. They do not verify the GTK integration: the
new Xvfb/AT-SPI/XTEST CI step is required, and physical input is outside
its scope. Held shim lifetimes do not measure actual ffprobe peak RSS.
