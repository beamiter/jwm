# Contributing to JWM

JWM spans window-management policy, native X11 transports, Wayland protocols,
DRM/KMS, input, and GPU rendering. Small, independently verifiable changes are
much easier to review and backport than broad rewrites.

## Before changing code

1. Read `docs/architecture.md` and preserve its dependency direction.
2. Search existing pull requests and issues for overlapping work.
3. For rendering or latency changes, record the backend, renderer API, driver,
   monitor topology, refresh rates, and benchmark command before editing code.
4. Keep behavior changes separate from file moves unless tests cover the result.

Security-sensitive findings must follow `SECURITY.md` rather than a public issue.

## UI changes

Use the [component ownership guide](docs/architecture.md#shared-ui-components)
to find the existing implementation. Extend it when the behavior is shared.
If a control needs a local implementation, explain the specific interaction
or toolkit constraint in the change description.

Test shared behavior once at its source, then check the affected consumers.
For example, after changing a search field, verify that clearing it keeps
focus and that the visible clear icon and its click target move together.
For appearance changes, check light and dark themes, a compact or scaled
layout, and explicit user overrides. Exercise keyboard and pointer paths
where supported.

Focused checks for shell changes can start with the following commands.

```bash
scripts/test.sh -p xbar_core --lib -- components:: presentation:: tag_contrast::
scripts/test.sh --lib -- system_ui_panel:: panel_text::
```

For shared GTK controls, run the palette, menu and form regressions on a
private display. The Files, Music and Video workflows also exercise their
own keyboard paths, confirmation dialogs and media actions.

```bash
GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=test dbus-run-session -- xvfb-run -a \
  scripts/test.sh --manifest-path crates/jwm_content_ui/Cargo.toml --lib -- --include-ignored --test-threads=1
```

For runtime checks, see [shared shell validation](docs/shared-desktop-shell.md#acceptance-gates)
and [native app validation](docs/native-apps.md). Report the backends exercised
and any untested hardware separately.

## Build environment

JWM targets Linux and requires the normal X11, Wayland, DRM/GBM, libinput,
libseat, EGL/GL, ALSA, D-Bus, font, and rendering development packages. The
repository toolchain file installs the expected Rust channel, Rustfmt, and
Clippy components when Rustup is used.

The minimum supported Rust version is declared as `rust-version` in
`Cargo.toml` (currently 1.89) and is enforced with the committed `Cargo.lock`
by a dedicated CI job. Raising it is a reviewable change: update `Cargo.toml`,
the CI `msrv` job, and this note together, and state the dependency that
forced the increase.

```bash
cargo build --locked
cargo fmt --all -- --check
scripts/lint-shell.sh
scripts/test-git-update-all.sh
scripts/test-install-jwm-build.sh
scripts/test-wallpaper-install.sh
scripts/test-install-portal.sh
scripts/test-runtime-helpers.sh
scripts/test-bootstrap-deps.sh
python3 scripts/test-release-install-failures.py
python3 scripts/test-showcase-lifecycle.py
python3 scripts/test-collector.py
python3 scripts/test-installer-config.py
PYTHONPATH=video-demo python3 -m unittest discover -s video-demo/tests -v
cargo check --locked --all-targets
cargo clippy --locked --lib --bins --tests --no-deps -- -D warnings
cargo test --locked --lib --bins --tests
```

### Cross-toolchain Rust preflight

On a Linux build host with the system packages from the CI and File Workspace
workflows, run the same static gates used by those jobs from the repository root:

```bash
rustup toolchain install stable 1.92.0 --profile minimal --component rustfmt,clippy
rustup toolchain install 1.89.0 --profile minimal
scripts/rust-preflight.sh
```

For a shorter iteration, use `scripts/rust-preflight.sh profile xcb-remote` or
`scripts/files-rust-preflight.sh stable jwm_files`. The root package builds on
1.89.0. The independent Files workspaces each use their own lockfile and
declare 1.92. File Workspace runs their tests on 1.92.0 and formats and lints
each manifest with 1.92.0 and stable. The root repository selects stable with
`rust-toolchain.toml`, so the scripts select Cargo explicitly and the native
Files test helpers inherit `RUSTUP_TOOLCHAIN=1.92.0`. A toolchain installation
banner alone does not identify the compiler used for the next command.

For interactive Files smoke tests, Weston gets its input seat from a private
Xvfb display. The GTK processes have no X11 display and use the Wayland socket.
The fresh-process benchmarks use the headless Weston backend with Pixman. The
separate native inter-window drag test runs inside JWM's nested compositor.

For integration, push a fast-forward candidate to `ci/rust-preflight` and record
its full commit ID. Review the checker's output before advancing master to that
exact commit. Run the checker again for the master push. Each invocation reads
GitHub Actions and verifies the run event, branch, commit, jobs and critical
native acceptance steps. Set a read-only GitHub token in `GH_TOKEN` or `GITHUB_TOKEN` for sustained
polling. Allow sufficient time for hosted runner queues.

```bash
candidate=$(git rev-parse HEAD)
git push origin "$candidate:refs/heads/ci/rust-preflight"
scripts/check-rust-preflight-runs.py "$candidate" --ref ci/rust-preflight --wait 7200 &&
  git push origin "$candidate:refs/heads/master" &&
  scripts/check-rust-preflight-runs.py "$candidate" --wait 7200
```

CI, File Workspace, Native Wayland terminal exit acceptance, Remote window
safety and Remote Wayland source safety must all pass. The checker also
reports failures from additional workflows triggered on the same event.
A missing path-filtered workflow leaves the check pending. A complete manual
validation can dispatch all five workflows against a branch held at the
candidate and use `--event workflow_dispatch --ref BRANCH`. Pull-request runs
may check a synthetic merge commit and are reported separately by GitHub.

Prefer `scripts/test.sh` (same arguments as `cargo test`) when running the
suite from an agent or an interruptible terminal: it runs cargo in its own
process group and kills that group on exit, including interrupted runs. Cleanup
never scans unrelated processes by command name. The stubborn-child tests also
use a parent-death signal and a bounded loop. It refuses to run inside a sandbox that blocks
`kill()`, where those tests fail for environmental reasons only.
`scripts/test-test-wrapper.sh` verifies cleanup and exit-status propagation with
an offline Cargo stand-in, including that an unrelated matching process survives.

The shell gate requires `shellcheck` (CI installs the distribution package)
and discovers executable Bash helpers automatically. It rejects
ShellCheck warning-level findings in every discovered script, so newly added
helpers cannot silently fall outside the CI list.
`test-git-update-all.sh` builds temporary local repositories and tool stubs;
it exercises updater arguments, scoping, artifact discovery, and output safety
without contacting a network or installing software.

Slim backend profiles must also remain free of compiler warnings. CI treats
warnings as errors for each supported feature combination; reproduce one with:

```bash
RUSTFLAGS="-D warnings" cargo check --locked --all-targets --no-default-features --features backend-x11rb
```

Those commands validate the main `jwm` package. The workspace also contains
the shared protocol and bar adapters; changes below `crates/xbar_core` must run:

```bash
cargo test --locked -p xbar_core --all-features --all-targets
cargo clippy --locked -p xbar_linux_actions -p xbar_dbus_providers --all-targets --no-deps -- -D warnings
cargo test --locked -p xbar_linux_actions -p xbar_dbus_providers --all-targets
```

The main crate denies Clippy's correctness, suspicious, and performance groups,
so findings in those groups fail the build. Existing style/complexity/pedantic
debt is deliberately non-blocking until it can be removed in reviewed batches;
new broad `allow` attributes are not an acceptable way around the high-signal
gate. A necessary exception belongs on the smallest item and must explain the
invariant that makes it safe.

Run focused tests while iterating, but run the applicable complete commands
before opening a pull request. The commands above test only the root package,
so the portal and bridge crates carry their own. Portal changes run:

```bash
(cd portal && cargo test --locked --all-targets)
scripts/test-portal.sh
```

The first is the portal's unit tests — restore tokens, the picker, dmabuf
handling and the ScreenCast option parsing — which CI runs and which nothing
else covers. The second is a different kind of check: a live D-Bus smoke test
that needs the backend installed and a jwm Wayland session running, and it
executes no unit tests, so neither stands in for the other.

Building the portal at all needs PipeWire 1.2 development metadata; on a
distribution that ships an older one, `bash scripts/ensure_pipewire.sh` builds
a private libraries-only prefix and `--env` prints the `KEY=VALUE` lines to put
in the environment first (which is what CI does).

Bridge changes run:

```bash
(cd bridge && JWM_REQUIRE_DBUS_DAEMON=1 cargo test --locked --all-targets)
```

The environment variable turns a missing `dbus-daemon` from a silent skip into
a failure, the way `JWM_REQUIRE_HEADLESS_GL` does for the GL tests: the BlueZ
tests that stand up a private session bus are the only executed coverage of
several pairing paths, and without the binary they skip themselves and the run
still exits 0. Install the distribution's `dbus` package to have them run.

## Runtime validation

Prefer a nested backend for routine development so a failed compositor does not
replace the active desktop session:

```bash
cargo run --locked -- --backend wayland-winit --doctor
cargo run --locked -- --backend wayland-winit

# X11 development can also use Xephyr/Xnest as described in src/lib.rs.
```

For backend-specific changes, report every path actually tested. Do not claim
direct DRM/KMS validation based only on a nested Wayland run, or XCB validation
based only on X11RB.

Useful diagnostics include:

```bash
jwm --backend <backend> --doctor --json
jwm-tool health --json
jwm-tool capabilities --json
jwm-support --backend <backend> --output jwm-support.json
```

## Tests and design expectations

- Add deterministic unit tests for policy, parsing, geometry, state transitions,
  resource limits, and serialization.
- Unit tests are host-config-independent: the global `CONFIG` starts from the
  built-in defaults under `cfg(test)`, so your own `~/.config/jwm` file must
  never change a test's outcome — set non-default values up in the test itself.
- Bound externally influenced buffers, queues, message counts, and timeouts.
- Version persisted or externally consumed JSON schemas.
- Use atomic writes and private permissions for state that may contain session
  information.
- Keep platform-neutral algorithms out of concrete backend modules.
- Avoid new process-global environment reads below the application boundary.
- Document unsafe code with its preconditions and keep the unsafe surface small.
- Never enable the commented release profile as generic cleanup; it requires a
  dedicated benchmark, build-time, and diagnostics review.

## Pull requests

Use a focused title and explain:

- the problem and user impact;
- the chosen design and important alternatives;
- backend and compatibility implications;
- tests and runtime validation performed;
- benchmark results for performance-sensitive changes;
- configuration, IPC, session, or support-bundle schema changes.

Screenshots are useful for visual changes, but they do not replace regression
tests or frame/latency measurements. Mark incomplete work as a draft pull
request and list the remaining validation explicitly.

## Commit hygiene

Write descriptive commits such as `fix(ipc): bound subscription state` or
`perf(x11): reuse damage-region storage`. Avoid large `update` commits in work
intended for review. Keep generated files, editor state, credentials, private
support bundles, and local benchmark captures out of the repository.

### Capture input regression

The normal Rust suite covers screenshot/recording press and release endpoints,
reverse drags, tiny selections, and repeated cancellation. To exercise actual
X11 motion delivery after a cursor change, start a dedicated Xvfb server and run:

```bash
Xvfb :99 -screen 0 1280x720x24 -nolisten tcp &
xvfb_pid=$!
trap 'kill "$xvfb_pid"' EXIT
JWM_TEST_X11_DISPLAY=:99 scripts/test.sh --lib \
  capture_cursor_updates_deliver_repeated_motion -- --ignored
```

Wait until the test display is ready before running the test. Never point this
test at an active desktop: it grabs the pointer and generates XTEST events.
It deliberately does not query pointer position between motion batches, because
that would hide the motion-hint regression. This tests the X11 transport; it
does not replace interactive capture or real-hardware Wayland validation.

### Audit regressions outside the root package

Run `node scripts/test-bar-startup.mjs` with Node 24 for the isolated
async-readiness contract (no browser or Tauri host). The locked React/Vue
frontends additionally require a frozen pnpm install and their build scripts.
The GTK3 compatibility patch has an optimization-sensitive regression:
`./scripts/test.sh --manifest-path tests/glib_backport/Cargo.toml --release`.
It uses synthetic strings only; see `vendor/glib/JWM-BACKPORT.md` for upstream
provenance and the version-based audit warning that remains applicable.

## Desktop visual extension boundary

Changes to `crates/desktop_visual`, the X11 generic consumer or producer SDKs run:

```sh
cargo test --locked -p desktop_visual --all-targets
cargo clippy --locked -p desktop_visual --all-targets --no-deps -- -D warnings
python3 -m unittest discover -s extensions/desktop_visual -p 'test_*.py' -v
python3 scripts/test-desktop-visual-gl.py
```

The native IPC cases require private Unix sockets. An explicit sandbox skip is
not a pass; retain the unskipped CI gate. The EGL check is software shader QA,
not a real compositor/driver smoke. WaterLily simulation tests now live with the
provider in `beamiter/juliafun/waterlily`; JWM retains compatibility-consumer tests.
