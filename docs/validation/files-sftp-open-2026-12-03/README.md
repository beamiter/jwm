# SFTP document lifecycle validation — 2026-12-03

## Baseline

- Repository: `beamiter/jwm`.
- Starting master: `8d19665f53587811dc3520f620b57edebe686e61`.
- Candidate integration base: `7d9adb0adada14e5b74d746a203ad050653b6429`; includes
  the subsequently merged #502 search-focus changes.
- Original Docker mechanism: [PR #497](https://github.com/beamiter/jwm/pull/497),
  merged at `209308121d52e27c4a9d90ab1de8c607c2c4e216`.
- Starting master already passed the basic real SFTP open and no-overwrite upload
  checks in [run 47091636377](https://github.com/beamiter/jwm/actions/runs/47091636377),
  job `144201826632`.
- Baseline open receipt: 229,376 bytes, mode `0400`, SHA-256
  `30e0ae8967a50de43638ec35c19e6b9cb3ff1737eba3335f6c46e5ef43855e09`.

That historical receipt proves the baseline only. It is not a result for the new
cancellation/disconnect/cleanup cases.

## Validation plan and reporting

The new executable is `crates/jwm_files/tests/sftp-native-open.py`. The complete
acceptance contract, isolation requirements and commands are in
[`docs/file-workspace-sftp-open-acceptance.md`](../../file-workspace-sftp-open-acceptance.md).

The authoring environment has system Python and OpenSSH, but lacks GTK4, AT-SPI,
Xvfb and a complete Rust/Cargo build environment. Native SFTP results must come
from the disposable hosted runner; local syntax/validator tests must not be
reported as native end-to-end success. An official SHA-256-verified Rust 1.92.0
rustfmt component was used for the changed Rust test file.

## First candidate: real failure preserved

Candidate `1e44b5b903ebebc215f5150b5566a238e74862b3` ran in
[run 47100868452](https://github.com/beamiter/jwm/actions/runs/47100868452), job
`144233957406`. Rustfmt/Clippy, 19 Python oracle tests, 8 TCP proxy tests, all
7 `remote_open_storage` Rust tests, and the pre-existing native SFTP open/upload
checks passed. The three new cases failed before document activation. Their
original JSON and diagnostic logs are retained under `attempt-1/`; these are
failures, not cancellation/disconnect passes.

The ordinary open case listed the target correctly. The test expected a literal
combining U+0301 character in its AT-SPI label, but JWM intentionally displays
that character as `\\u{301}`. The corrected oracle keeps the displayed label
separate from the raw filename required in the default-app receipt. A literal
backslash filename is now also present as a decoy, and must remain distinct.

The other two cases authenticated successfully, then failed to mount. The
artifact paths and upstream implementation identify an overlong SSH multiplex
socket as the leading diagnosis:

| First-attempt case | Expanded control path | With OpenSSH's temporary suffix | Observed result |
| --- | ---: | ---: | --- |
| open | 90 bytes | 107 bytes | Listing succeeded |
| cancel | 92 bytes | 109 bytes | Connection failed after authentication |
| disconnect | 96 bytes | 113 bytes | Connection failed after authentication |

[GVfs 1.54](https://github.com/GNOME/gvfs/blob/1.54.0/daemon/gvfsbackendsftp.c)
passes `ControlMaster auto` and a runtime-relative `ControlPath` on the SSH
command line, overriding the fixture's SSH configuration file.
[OpenSSH 9.6 mux.c](https://github.com/openssh/openssh-portable/blob/V_9_6_P1/mux.c)
adds a dot and 16 random characters before binding;
[misc.c](https://github.com/openssh/openssh-portable/blob/V_9_6_P1/misc.c)
rejects paths that do not fit the Unix socket field including the terminating
NUL. Linux's 108-byte field permits at most 107 pathname bytes.

The fixture now uses short `/tmp/jwmsftp-XXXXXXXX` roots for every case and checks
the byte budget including that suffix. It records private SSH diagnostics and
preserves the inner native error instead of replacing it with a generic runner
exit message. The original 512 KiB/s TCP rate limit remains unchanged, isolating
the path/display corrections from an unproven transport-policy change.

## Second candidate: open/disconnect pass; cancel input blocked

Candidate `0fa5d9e2c8886c264af334c1f33ba9d3e1db697d` incorporates master
`a007d17d80bd59048ea73c38eed19c09ce5ad22e`, including the concurrently completed
search-preview update. It ran in
[run 47105352394](https://github.com/beamiter/jwm/actions/runs/47105352394), job
`144249586732`. Its original receipts are retained under `attempt-2/`.

All three cases now authenticated and selected the exact row. The control-socket
budget was 94 bytes, confirming that the short runtime paths removed the earlier
mount failure while the original TCP throttling remained in use.

- **Open passed:** native selection took two Down keys among the decoys. The
  handler received 241,664 bytes with SHA-256
  `16fe30bcea1b62c7d252ed9911bce49855e95a28f95b16ef1d75aa8080dd5534`, raw Unicode
  basename, file mode `0400`, owner-only `0700` slot and a single regular inode.
  One application invocation matched one complete content receipt. Files exited
  normally after WM_DELETE_WINDOW, and the accepted copy remained readable.
- **Disconnect passed:** 65,536 real partial bytes were observed before the TCP
  connection was closed. The native UI reported that the underlying SSH process
  exited. No application was invoked, no completed handoff appeared, and the
  failed slot and open staging descriptors were gone. Both ports and all tracked
  fixture processes were cleaned up.
- **Cancel did not pass:** 65,536 partial bytes and the visible cancel button were
  observed, but AT-SPI `Component.GrabFocus` returned an error before the native
  cancellation key was sent. This is a failed test-input step, not evidence that
  the product rejected cancellation. Fixture teardown still completed.

The next correction uses real Tab navigation, bounded by 40 keys and six seconds.
AT-SPI still independently requires the exact visible cancel button to be focused
before Space is sent. Lookup failures, wrong controls and exhausted bounds fail
closed. The offline suite now has 26 passing tests. Native cancellation and the
same-session retry remain **not yet verified** until the third candidate runs.
