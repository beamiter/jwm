# Native SFTP document-open acceptance

## Scope and baseline

This acceptance extends the real GTK/default-application mechanism introduced in
[#497](https://github.com/beamiter/jwm/pull/497). The implementation started from
master `8d19665f53587811dc3520f620b57edebe686e61` (2026-12-03), which already had a
basic SFTP open case and a no-overwrite clipboard-upload case. Their baseline
[SFTP run 47091636377](https://github.com/beamiter/jwm/actions/runs/47091636377)
passed. This work adds a stricter document-open lifecycle gate; it retains those
existing cases. Before the candidate run, the patch was rebased onto
master `7d9adb0adada14e5b74d746a203ad050653b6429` (the unrelated #502 search-focus
fix), so that work is preserved.
The corrected candidate also incorporates the subsequent search-preview commit
`a007d17d80bd59048ea73c38eed19c09ce5ad22e`.

The executable is `crates/jwm_files/tests/sftp-native-open.py`. It launches the
ordinary `jwm-files` binary against an ephemeral real OpenSSH SFTP server. Native
keyboard events perform selection and activation (XTEST in Xvfb by default;
Wayland virtual-keyboard input in a separate headless Sway session with
`--display wayland`). AT-SPI independently observes the exact GTK row and controls, and a private GIO default text handler
records the actual local document it receives. No product-only test opening
route or fake SFTP provider is used.

## Acceptance contract

| Case | Required positive evidence | Required failure protection |
| --- | --- | --- |
| Exact document open | Target Unicode/percent basename is visible and focused before Return; private default handler receives every expected byte; SHA-256 covers the entire file | A nearby decoy or a truncated/same-length altered copy must fail |
| Read-only local copy | Handler receives a runtime-local, owned, single-link regular file at the original basename; file mode exactly `0400`; containing slot mode `0700` | Reject symlinks, hardlinks, path escape, wrong mode and wrong slot |
| Default application | Local `gio open` positive control succeeds in the same private MIME environment; exactly one remote-document receipt follows native activation | Invocation is recorded before reading; a failed late handler read cannot hide an erroneous launch |
| Cancel during transfer | Real incomplete bytes are observed in a private open-slot file descriptor before the native cancel button is activated; cancellation status is visible | Zero handler invocations and zero completed handoffs; abandoned slot and staging bytes disappear; a subsequent open can succeed |
| Disconnect during transfer | A real TCP relay is closed after incomplete staging is observed; the UI exposes an open failure | Zero handler invocations and zero completed handoffs; no partial published copy; abandoned slot disappears |
| Same-tab recovery after disconnect | Wait until the initial failure hands off nothing. Restart the TCP relay on the same port; a native F5 on the same Files tab shows a new remote sentinel. Opening the original basename must deliver the replacement payload’s full SHA-256. | Reject stale listings, the old file’s bytes, an automatic reopen or a duplicate launch. |
| Successful-copy lifetime | Complete sealed copy remains readable after Files closes | Do not delete a successfully handed-off file before a delayed default application can read it |
| Fixture teardown | Private processes/listeners and temporary session data are gone after the run | Cleanup failures fail the run; fixture credentials are never uploaded as evidence |

The network fixture reuses `scripts/remote-fault-proxy.py`. Its loopback relay
forwards actual encrypted OpenSSH traffic; throttling makes an incomplete read
observable without changing production code. The test requires positive partial
transfer evidence before injecting a failure. Merely clicking Cancel immediately
after Return, or stopping an unused server, does not satisfy the contract.

Cancellation uses native Tab navigation (at most 40 keys and six seconds),
independent AT-SPI observation of the exact visible cancel button's focus, and
then native Space. It does not depend on the runner implementing AT-SPI's
programmatic GrabFocus method. Wrong controls, stale objects and navigation
timeouts cannot count as a cancellation.

## Isolation and prerequisites

Run the native command only on a disposable GitHub Actions runner. It deliberately
requires `GITHUB_ACTIONS=true` and an unprivileged test account with the runner's
existing noninteractive sudo support for its ephemeral OpenSSH daemon. Do not set
that variable to bypass the guard on a working desktop.

Each case uses separate temporary HOME and XDG config/data/cache/state/runtime
directories, a fresh D-Bus session and an owned Xvfb or headless Sway display. The text/plain association is
written only inside that private configuration. The fixture generates fresh SSH
host and client keys, writes an isolated known-hosts file for that host key,
disables interactive credentials and forwarding, and binds only loopback. GVfs
supplies its own localhost host-authentication option; rejection of an incorrect
host key is outside this suite. It never uses account SSH identities or an
installed desktop's MIME settings. The existing SFTP upload fixture remains a
separate test with its own writable chroot.

The fixture roots are deliberately short and fixed under `/tmp`. GVfs supplies
an SSH multiplex control-socket path under the runtime directory, and OpenSSH
adds a temporary suffix before binding it. The tool checks the full pathname
byte budget against Linux's Unix-socket limit before starting a case. Long
case names belong in the evidence filenames, not in the temporary runtime path.

Native dependencies match `.github/workflows/files-sftp-native.yml`: GTK4 build
dependencies, OpenSSH client/server, GVfs SFTP support, Xvfb, xauth, xdotool, D-Bus,
AT-SPI, system Python GI bindings, and desktop-file-utils. The locked Rust build
uses toolchain 1.92.0. The Wayland case also requires Sway and wtype. It disables
XWayland, rejects inherited display sockets, validates the private socket peer,
checks the exact GTK process and focused Wayland window, and requires genuine
`wl_keyboard` presses and an `xdg_toplevel.close` event in the Files client trace.
The separate upload and original compatibility checks still exercise X11 only.

## Commands

From the repository root, the Python contract tests need no GTK session or SFTP
daemon:

```sh
/usr/bin/python3 scripts/test-remote-fault-proxy.py -v
/usr/bin/python3 crates/jwm_files/tests/test-sftp-native-open.py -v
```

On the disposable runner, build and run from `crates/jwm_files`:

```sh
cargo test --locked remote_open_storage::tests
cargo build --locked
/usr/bin/python3 tests/sftp-native-open.py \
  --binary "$PWD/target/debug/jwm-files" \
  --output "$RUNNER_TEMP/files-sftp-lifecycle"
/usr/bin/python3 tests/sftp-native-open.py \
  --binary "$PWD/target/debug/jwm-files" --display wayland \
  --output "$RUNNER_TEMP/files-sftp-lifecycle-wayland"
```

The existing compatibility checks remain executable:

```sh
/usr/bin/python3 tests/docker-native-open.py --sftp "$PWD/target/debug/jwm-files"
/usr/bin/python3 tests/docker-native-open.py --sftp-upload "$PWD/target/debug/jwm-files"
```

Use `--case reconnect` to run just the same-tab recovery case. Without a case
filter, the suite runs open, cancel, disconnect and reconnect. The reconnect
fixture deliberately replaces the remote file while the relay is stopped; it
keeps the original OpenSSH server and identity unchanged. F5 and Return are
explicit user actions, not claims of automatic network recovery. If GVfs is
still unregistering the old mount, directory enumeration retries only typed
`NotMounted` at most three times, with 100 / 250 / 500 ms waits. Cancellation
stops retrying; permission, network, and other errors still surface normally.
Document opens and mutations are never replayed by this mechanism.

Use a fresh or empty `--output` directory. Reusing an output containing old results
is rejected so a previous pass cannot masquerade as a current result. `--preflight`
checks prerequisites without opening a display and exits 2 when blocked.

The workflow runs on relevant master changes, pull requests, manual dispatch, and
`ci/files-sftp-lifecycle-*` candidate branches. Candidate branches allow the exact
commit to earn its native receipt before master advances. Evidence and diagnostic
logs are uploaded as `files-sftp-lifecycle` (X11) and
`files-sftp-lifecycle-wayland`, including when a native case fails.
The artifact has a 14-day retention window; the repository validation record
preserves the observed outcome and immutable run/commit links.

## Cleanup semantics and runtime changes

Production code intentionally keeps a successfully accepted copy under
`XDG_RUNTIME_DIR/jwm-files-remote-open-NNN/` until session cleanup. The default
application may open the URI after acknowledging the launch, or after Files has
closed. At most 128 retained slots are allowed. Removing an accepted copy at
handoff completion would break that contract.

Cancelled, failed, rejected and stale preparations have a different lifetime:
their `Snapshot` and `StagedRegularFile` owners must release the unpublished
staging inode and the temporary slot. Two focused Rust regression tests cover an
interrupted stage, a cancelled publication through the GIO/core cancellation
bridge, and a dropped sealed copy alongside a previously accepted copy. Existing
identity, symlink, hardlink and slot-replacement tests remain in force.

Code review found no confirmed production defect requiring a behavior change.
This patch therefore strengthens the executable acceptance and regression tests
without adding speculative cancellation hooks or weakening file-identity checks.

## Evidence and limits

The dated validation record is in
[`docs/validation/files-sftp-open-2026-12-03/`](validation/files-sftp-open-2026-12-03/).
All three cases passed at implementation commit
`18b5b0e1cae74608c0fd8388746e79cffb66ab36` in
[run 47109952136](https://github.com/beamiter/jwm/actions/runs/47109952136).
The record preserves the two earlier failures and the successful artifact,
including exact byte counts, complete hashes, launch/receipt correlation,
positive partial-stage observations and teardown results. It distinguishes local
Python checks, hosted Rust checks, and actual native SFTP outcomes. An absent
prerequisite or an unexecuted native case is never counted as a pass.

These cases validate the actual GTK4 X11/GVfs/OpenSSH path on the named CI runner.
This cited X11 run does not establish Wayland behavior. Inspect the separate
Wayland artifact for that backend. Neither isolated path demonstrates
interoperability with every SFTP server,
internet packet-loss performance, desktop-application rendering, or crash/reboot
recovery. The receipt handler proves default-app dispatch and file contents; it is
not a full editor. No performance claim is inferred from the deliberately
throttled cancellation/disconnect fixture.
