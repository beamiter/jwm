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

Candidate CI receipts and the final observed outcome are recorded below after
execution. Until those receipts exist, the new native lifecycle cases are
**not yet verified**.
