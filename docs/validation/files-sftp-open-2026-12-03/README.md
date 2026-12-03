# SFTP document lifecycle validation — 2026-12-03

## Verified result

All three lifecycle cases passed at implementation commit
[`18b5b0e1cae74608c0fd8388746e79cffb66ab36`](https://github.com/beamiter/jwm/commit/18b5b0e1cae74608c0fd8388746e79cffb66ab36)
in [run 47109952136](https://github.com/beamiter/jwm/actions/runs/47109952136),
job `144265736209`. This commit includes master
`a007d17d80bd59048ea73c38eed19c09ce5ad22e`. The final evidence commit changes only
documentation and captured receipts; it leaves the tested implementation,
workflow and test programs unchanged.

The original successful artifact is retained under [`attempt-3/`](attempt-3/).
Its [`summary.json`](attempt-3/summary.json), individual case receipts,
[`ci-job.json`](attempt-3/ci-job.json) and
[`build-test.log`](attempt-3/build-test.log) distinguish the native observations
from build and contract-test results. Earlier failures remain recorded below.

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
that character as `\u{301}`. The corrected oracle keeps the displayed label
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

The third candidate uses real Tab navigation, bounded by 40 keys and six seconds.
AT-SPI still independently requires the exact visible cancel button to be focused
before Space is sent. Lookup failures, wrong controls and exhausted bounds fail
closed. The offline suite has 26 passing tests. The successful native cancellation
and same-session retry are recorded in the third attempt below.

## Third candidate: all native cases passed

The hosted Ubuntu 24.04 runner executed the real GTK4 X11 / GVfs / OpenSSH path
with Rust 1.92.0. Rustfmt, Clippy (`--all-targets -- -D warnings`), 26 Python
oracle tests, 8 TCP proxy tests, 7 targeted `remote_open_storage` Rust tests and
the locked Files build passed. The pre-existing native SFTP open and
no-overwrite upload cases also passed. These are targeted acceptance results,
not a claim that every repository test or every display backend was exercised.

| Case | Observed result |
| --- | --- |
| Exact Unicode open | Two native Down keys reached the exact independently focused row among four decoys; the default handler received all 241,664 bytes and the unchanged raw basename. One launch matched one receipt. |
| Cancel during download | A real anonymous staging inode contained 65,536 bytes before input. Three native Tab keys focused the visible cancel button; Space produced `已取消打开远程文件。`. The cancelled operation had zero launches/receipts, no remaining slot and no open staging descriptor. A 1,000 ms quiet period preceded retry. |
| Retry after cancel | The same Files/GVfs session reopened the same exact row and handed off all 8,388,608 bytes exactly once, with the complete expected SHA-256. |
| Disconnect during download | After observing 65,536 real staging bytes, the relay closed the live TCP connection. The UI reported the underlying SSH process exited. Zero launches/receipts appeared, including a 2,000 ms quiet period; no slot or staging descriptor remained. |
| Permissions and lifetime | Both successful handoffs were owned regular non-symlink files, with one hardlink, file mode `0400` and parent mode `0700`. Each remained readable after normal Files exit 0. |
| Fixture cleanup | All three cases preserved the remote source, removed the private runtime, closed both listeners and left no tracked native, proxy, SSH or adopted fixture processes. |

The target name is `JWM SFTP 文档 % café.txt`, with an original decomposed U+0301.
The GTK display escape and a literal-backslash decoy remained distinct; the
handler's raw basename was checked separately. The observed staging inode had
`nlink = 0` and mode `0600`; it was not mistaken for a published `0400` copy.

| Complete payload | Bytes | SHA-256 |
| --- | ---: | --- |
| Ordinary open | 241,664 | `16fe30bcea1b62c7d252ed9911bce49855e95a28f95b16ef1d75aa8080dd5534` |
| Cancel/retry and disconnect fixture | 8,388,608 | `3c120d9b15e8d3f43ff02429452da64abcf985cbc6a8d46e78518b56f62b7183` |

The large-file hash was verified by a completed handler read only in the
cancel/retry case. The disconnect case deliberately never produced a complete
copy or a default-application handoff.

Provenance recorded in the original summary and
[`ci-metadata.json`](attempt-3/ci-metadata.json):

- Test-tool SHA-256:
  `470cdbfb8290a868a328eac4a934c7924c41a82c9d5733184f7fec3cd18cc981`.
- Built Files binary SHA-256:
  `40ac83f9d2cf64ee4ce703d12221b05aa339eecbf4b5c0e6b1683f4ede5253ae`.
- Artifact `15724240257`, 17,040 bytes, downloaded and verified against SHA-256
  `293430e8106fa0f7e3cee015fa636113fe5931522c02b6fd224514ca016828df`.

The sub-millisecond/millisecond cleanup fields time only the observer after the
terminal status has appeared; they are not end-to-end cancellation or disconnect
latency measurements. Successful copies intentionally survived normal Files
shutdown and were removed only by the isolated session's final teardown. No
working-desktop process, MIME association or account SSH configuration was used
or modified.
