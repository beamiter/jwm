# JWM Files acceptance

Run the existing isolated regression suites from one entry point. The runner
writes a versioned JSON report and keeps command logs beside that report.

```sh
python3 tests/acceptance/jwm-files-acceptance --list
python3 tests/acceptance/jwm-files-acceptance --profile quick \
  --json-report /tmp/files-quick.json
python3 tests/acceptance/jwm-files-acceptance --profile isolated \
  --toolchain stable --json-report /tmp/files-isolated.json
python3 tests/acceptance/jwm-files-acceptance --profile security \
  --suite permissions-owner --json-report /tmp/files-permissions.json
```

`isolated` selects Core, Index, the durable operation store, default association
lifecycle, preview driver regressions and the ten permission owner acceptance
tests. `security` selects Core, the durable operation store, owner permissions
and default association recovery. `quick` selects the
two Python suites. Repeat `--suite` to select a subset of a profile. An installed
Rust toolchain supporting the Files MSRV of 1.92 is required for Rust suites.

The owner permission suite requires an ordinary owner with zero effective
capabilities. Every Rust command uses `scripts/test.sh`. Child commands use the recorded
`0022` umask, matching CI and the existing private-parent fixtures. Test temporary files
and XDG roots live in a private fixture. Display and session bus variables point
to unavailable endpoints. The default association suite supplies its own private
HOME and XDG environment and retains its complete individual test/subtest report.

The JSON records the commit, tracked source hashes before execution, changed
source paths, commands, toolchain, platform, effective uid, scopes, test counts,
exit codes, timestamps and log hashes. A skipped Python check, missing executed
test count, failed command or source change prevents an aggregate pass. Rust
ignored counts remain visible, and each suite's coverage describes its scope.
A successful isolated report leaves `release_outcome` as `unverified`.

Cross-device Core tests can return early when their temporary root and `/dev/shm`
are unavailable or reside on the same device. Their test counts alone provide
insufficient proof of cross-device acceptance. The disposable mounted-volume
lifecycle tests have separate guarded launchers in `crates/jwm_file_core/tests`
and the File Workspace workflow. The native GTK tests also use the workflow's
private X11/Wayland fixtures. Execute those launchers within their documented
environments and retain their reports separately.

`tests/acceptance/jwm-files-block-fault` takes `regular-unlink`,
`symlink-unlink`, or `folder-hardlink-unlink`. It runs the selected move
recovery case in a private mount namespace, builds the Ops test on Rust 1.92.0
and requires Linux device mapper and non-interactive sudo. It unmounts a
disposable ext4 loop target and uses a device
mapper error target to confirm a direct block read fails. It verifies that
the interrupted operation stays open and that explicit recovery succeeds
after remounting the same image. It writes the logs and JSON report under
the printed temporary evidence directory.

The opt-in case `sticky_tree_transfer_acceptance::root_owned_sticky_copy_resumes_with_an_ordinary_worker`
uses `JWM_FILES_STICKY_FIXTURE` for an empty disposable directory owned by root
with mode `01777`. Run the Ops test as an ordinary user. The standard Ops
suite covers sticky-mode changes and unsafe published tree permissions without
requiring privileges.

The report keeps the shared plan's 10,000 random fault injections, 1,000 races,
1,000 recovery cycles, desktop matrix and 24/72 hour stability gates unverified.
The deterministic unit regressions exercise specific fault points but supply
no evidence for those scale or physical storage disconnect requirements.
