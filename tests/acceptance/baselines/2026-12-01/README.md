# Isolated baseline recorded on 2026-12-01

`summary.json` links the actual observed reports and per-suite counts. The final
Core/Index and Preview/Permissions reports use Rust 1.92.0 and record unchanged
selected source hashes across execution. The independent defaults report owns
its exact source hashes and confirms no changes during its private-profile run.
The harness tests cover evidence parsing, empty-suite rejection and atomic report
publication.

`before-fix-preview-driver.json` and its log preserve the failures found before
the Python 3.10 hash compatibility fix and reuse of the close/reopen trace fixture
from PR #459. These observations prompted the test-helper changes in this work.

Each retained log replaces the repository's absolute path with `<repository>`.
Reports store both the original capture hash and retained log hash. Runtime
reports retain the actual command and compile/toolchain evidence. The invocation
in the parent README reproduces the suites with fresh disposable data.

The baseline establishes the stated isolated checks. Product release gates and
the required fault/stability scales remain unverified in each report.
