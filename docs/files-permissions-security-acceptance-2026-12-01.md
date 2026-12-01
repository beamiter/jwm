# JWM Files permission editor: identity safety acceptance

Date: 2026-12-01. Baseline: `2f5ba5b00e0b81225f373a0f3bf578d408f05c64`.

## Confirmed defect and minimal correction

The baseline `set_permissions_at` ACCESS fallback reopened the selected parent,
checked `statat(parent, leaf, SYMLINK_NOFOLLOW)`, and then called
`chmodat(parent, leaf, mode, empty)`. A concurrent replacement after that check
redirected the mutation. The final `fstat(pin)` still observed the original
inode, so it could return `Ok(0)` while a different object had been chmod'ed.

This was reproduced with actual files and permission syscalls as UID 1000 with
`CapEff=0000000000000000`, Linux 6.18.64, Rust 1.92.0. The baseline production
logic was unchanged; a `cfg(test)` scheduling probe paused immediately before
the chmod syscall and a second thread replaced the entry. Both threads used
bounded channel handshakes. The test does not depend on a sleep winning a race.

| Case at the ACCESS syscall boundary | Baseline observation | Fixed observation |
| --- | --- | --- |
| Regular file replaced by another file | Original stays `0000`; replacement `0644 -> 0600`; returns `Ok(0)` | Original `0000 -> 0600`; replacement stays `0644`; returns `Ok(0600)` |
| Directory replaced by another directory | Original stays `0000`; replacement `0750 -> 0700`; returns `Ok(0)` | Original `0000 -> 0700`; replacement stays `0750`; returns `Ok(0700)` |
| Regular file replaced by a symlink | Original stays `0000`; link target `0644 -> 0600`; returns `Ok(0)` | Original `0000 -> 0600`; link target stays `0644`; returns `Ok(0600)` |

Only the ACCESS mutation is changed. It now calls
`chmodat(CWD, fd_path(&pin), mode, empty)` while the validated `O_PATH` descriptor
is still alive. `/proc/self/fd/N` resolves that held descriptor, so the original
parent and leaf are never looked up again. Its target was already checked to be
an owned regular file or directory. A user-supplied final symlink is still
rejected before mutation. The readable-file `fchmod` route, ownership checks,
special-bit handling, return type, and GTK production code are unchanged.

The existing `/proc/self/fd` dependency is retained. No dependency update or new
syscall requirement is added. In the pinned rustix 1.1.5 Linux backend,
`chmodat` rejects nonempty flags; simply requesting `AT_EMPTY_PATH` through that
API would not implement a descriptor-only chmod. This fix does not require
`fchmodat2(AT_EMPTY_PATH)` support. If the procfs operation fails, the function
returns the I/O error and does not fall back to the selected pathname.

### Identity semantics

Before opening, a stale device/inode observation is rejected. After a verified
descriptor is held, a concurrent rename may cause the operation to complete on
the original, now-renamed inode; the replacement is never modified. This is the
same identity behavior as the existing readable-file `fchmod` path. The success
receipt reports the mode observed on the held inode after mutation. The task
does not introduce a stronger durable identity than the existing `FileIdentity`
device/inode observation, and does not claim to serialize unrelated chmod calls.

## Executable checks

Run the permission checks as an ordinary Linux user with no effective
capabilities:

```bash
bash crates/jwm_file_core/tests/permissions-unprivileged.sh
```

The script fails on root/capabilities rather than allowing DAC bypass to hide
the ACCESS branch. It checks that all ten intended tests are selected, uses
private temporary/XDG directories, and runs the actual implementation. All
scheduling probes are compiled out of production builds.

Coverage includes `0000` file and directory recovery; preservation of existing
special bits; regular, directory, dangling and chained symlinks; stale identity;
regular, symlink and directory replacement at the ACCESS boundary; parent
replacement; and readable-descriptor replacement as a control.

For native Properties, with GTK4, Xvfb, xauth and DBus installed:

```bash
bash crates/jwm_files/tests/permissions-x11.sh
```

This uses a private X11 display, a private DBus session, local GIO, in-memory
GSettings, and disposable XDG directories. The real Properties widget tree and
GIO worker are exercised, including execute shortcuts (`0644 -> 0744 -> 0755 ->
0644`), `0000 -> 0600` file recovery, `0000 -> 0700` directory recovery, stale
identity error presentation, a hidden editor for symlinks, and window closure
before the asynchronous result is delivered. Closing must still complete the
device-release receipt without repainting the closed panel.

The dedicated [Files permission safety workflow](../.github/workflows/files-permissions.yml)
runs format/Clippy checks plus both acceptance scripts. It runs on relevant
master/PR changes and the `work/files-permissions-*` validation branches.

## Recorded results and release boundary

| Validation | Actual result |
| --- | --- |
| Baseline permission acceptance | **7 passed, 3 failed**; all three wrong-target mutations reproduced |
| Fixed permission acceptance | **10 passed, 0 failed, 0 ignored** |
| Core and GTK Clippy, all targets, warnings denied | Passed on Rust 1.92.0 |
| Core unfiltered unit suite | 234 passed, 1 environment failure, 13 ignored |
| Same blocked test on baseline | Same `UnixListener::bind -> EPERM` failure |
| Core suite excluding that one host-blocked test | **285 passed, 17 ignored, 1 filtered out**, across unit/integration/doc tests |
| Native GTK test binary build | Passed, Rust 1.92.0 and GTK 4.18.6 |
| Native GTK execution on this local host | Blocked: the host rejects AF_UNIX sockets required by private Xvfb/DBus |
| Native GTK execution in CI | **Not executed**: [run 46594336903](https://github.com/beamiter/jwm/actions/runs/46594336903), job `142459600862`, remained queued with no steps at 2026-12-01 15:10:58 (UTC+8) |

The validation branch source commit is `66f49c839556ab9ef26558f8817d6db74bc26ce9`.
The verified core correction is published under the requested master update;
native GTK runtime acceptance remains **pending**, not passed. Local GTK
compilation and Clippy establish build compatibility, not GUI runtime behavior.
The queued CI is configured to run the private native interaction test when a
runner is allocated. No other repository runs were canceled to obtain capacity.

The 17 ignored tests include the nine new unprivileged tests, which were run
explicitly and passed in the ten-test permission acceptance above. The one
host-blocked existing test creates a Unix socket as a special-file fixture;
neither that test nor the host restrictions were changed. No current desktop
settings, default handlers, mounts, or user files were modified.

Machine-readable results and raw logs are under
[`validation/files-permissions-2026-12-01`](validation/files-permissions-2026-12-01/results.json).
`baseline-probes.patch` records the test-only baseline instrumentation. To
repeat the baseline, export the baseline core crate into a disposable checkout,
copy the current `src/permissions/acceptance.rs` there, apply that probe patch with `git apply --unidiff-zero` at
the checkout root, and run `cargo test --locked --lib permissions:: --
--include-ignored --nocapture` using that checkout's core manifest. Three failures
are expected on that deliberately unfixed baseline.

Older kernels and procfs-unavailable systems were not executed in this task;
compatibility statements above describe the syscall/dependency choice, not an
unperformed platform matrix.
