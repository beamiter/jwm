#!/usr/bin/env bash
# Offline contract tests for git-update-all.sh.  Fixtures have no network
# remotes; the one fetch exercised below targets a local bare repository.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
UPDATER="${SCRIPT_DIR}/git-update-all.sh"
TEST_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/test-git-update-all.XXXXXX")"
trap 'rm -rf -- "$TEST_ROOT"' EXIT

fail() {
    printf 'test-git-update-all: %s\n' "$*" >&2
    exit 1
}

assert_contains() {
    local file="$1" expected="$2"
    grep -Fq -- "$expected" "$file" || fail "missing output: $expected"
}

assert_log_empty() {
    local log="$1"
    [ ! -s "$log" ] || fail "a build command ran unexpectedly: $(tr '\n' ' ' <"$log")"
}

init_repo() {
    local path="$1"
    mkdir -p -- "$path"
    git init -q "$path"
    git -C "$path" config user.name updater-test
    git -C "$path" config user.email updater-test@example.invalid
    printf 'fixture\n' >"$path/tracked.txt"
    git -C "$path" add tracked.txt
    git -C "$path" commit -q -m initial
}

make_tool_stubs() {
    local bin="$1" tool
    mkdir -p -- "$bin"
    for tool in cargo bash julia; do
        # The generated stub expands these variables when it runs.
        # shellcheck disable=SC2016
        printf '%s\n' \
            '#!/bin/sh' \
            'clean_target=""' \
            'if [ "${0##*/}" = cargo ] && [ "${1:-}" = clean ] && [ -n "${CARGO_TARGET_DIR:-}" ]; then' \
            '    clean_target=" (target: $CARGO_TARGET_DIR)"' \
            'fi' \
            'printf '\''%s:%s%s\n'\'' "${0##*/}" "$*" "$clean_target" >>"${GIT_UPDATE_TEST_LOG:?}"' \
            >"$bin/$tool"
        chmod +x "$bin/$tool"
    done
}

run_with_stubs() {
    local log="$1"
    shift
    GIT_UPDATE_TEST_LOG="$log" PATH="$STUB_BIN:$PATH" /bin/bash "$UPDATER" "$@"
}

add_install_stub() {
    local repo="$1" name="$2"
    mkdir -p -- "$repo/scripts"
    # The generated fixture expands these variables when the updater runs it.
    # shellcheck disable=SC2016
    printf '%s\n' \
        '#!/usr/bin/env bash' \
        'set -euo pipefail' \
        'command -v nix >/dev/null' \
        '! command -v cargo >/dev/null' \
        'printf '\''%s:nix-only\n'\'' '"$name"' >>"${GIT_UPDATE_TEST_LOG:?}"' \
        >"$repo/scripts/install.sh"
    chmod +x "$repo/scripts/install.sh"
    git -C "$repo" add scripts/install.sh
    git -C "$repo" commit -q -m 'add installer fixture'
}

# Argument errors must fail before repository discovery or any fetch.
mkdir -p "$TEST_ROOT/empty"
if /bin/bash "$UPDATER" -T unknown "$TEST_ROOT/empty" >"$TEST_ROOT/invalid.out" 2>&1; then
    fail "unknown -T target was accepted"
fi
assert_contains "$TEST_ROOT/invalid.out" "-T 包含未知项目"
if /bin/bash "$UPDATER" -j 65 "$TEST_ROOT/empty" >"$TEST_ROOT/jobs.out" 2>&1; then
    fail "excessive -j was accepted"
fi
assert_contains "$TEST_ROOT/jobs.out" "1..64"
if /bin/bash "$UPDATER" "$TEST_ROOT/empty" "$TEST_ROOT/empty" >"$TEST_ROOT/roots.out" 2>&1; then
    fail "multiple roots were accepted"
fi
assert_contains "$TEST_ROOT/roots.out" "只能指定一个扫描目录"

# Invalid build exclusions must fail before even discovering repositories. The
# Git wrapper delegates to the real tool if validation accidentally gets that
# far, but its log makes any discovery/fetch observable without network access.
INVALID_BIN="$TEST_ROOT/invalid-bin"
mkdir -p "$INVALID_BIN"
REAL_GIT="$(command -v git)"
cat >"$INVALID_BIN/git" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"${GIT_UPDATE_INVALID_GIT_LOG:?}"
exec "${GIT_UPDATE_REAL_GIT:?}" "$@"
EOF
chmod +x "$INVALID_BIN/git"

assert_invalid_skip_build() {
    local status=0
    : >"$TEST_ROOT/invalid-skip-build.log"
    (
        cd "$TEST_ROOT/empty"
        GIT_UPDATE_INVALID_GIT_LOG="$TEST_ROOT/invalid-skip-build.log" \
            GIT_UPDATE_REAL_GIT="$REAL_GIT" PATH="$INVALID_BIN:$PATH" \
            /bin/bash "$UPDATER" "$@"
    ) >"$TEST_ROOT/invalid-skip-build.out" 2>&1 || status=$?
    [ "$status" -eq 2 ] || fail "invalid build exclusion did not exit 2: $* (exit $status)"
    [ ! -s "$TEST_ROOT/invalid-skip-build.log" ] \
        || fail "invalid build exclusion reached repository discovery or fetch"
}

for invalid in unknown '' '   ' ',' ',jwm' 'jwm,' 'jwm,jwm,' 'jwm,,ember' 'j wm'; do
    assert_invalid_skip_build -X "$invalid"
done
assert_invalid_skip_build -X
assert_invalid_skip_build --skip-build
assert_invalid_skip_build --skip-build=
assert_invalid_skip_build --skip-build 'ember,'
assert_invalid_skip_build -X jwm -X 'jwm,'
assert_invalid_skip_build -X 'jwm,' -X ember

# -T scopes updates as well as builds and accepts the LifeAI convenience alias.
SCOPE_ROOT="$TEST_ROOT/scope"
init_repo "$SCOPE_ROOT/jagent"
init_repo "$SCOPE_ROOT/jwm"
init_repo "$SCOPE_ROOT/LifeAI.jl"
/bin/bash "$UPDATER" -N -T ' jagent, LifeAI ' "$SCOPE_ROOT" >"$TEST_ROOT/scope.out"
assert_contains "$TEST_ROOT/scope.out" "共 2 个"
assert_contains "$TEST_ROOT/scope.out" "jagent"
assert_contains "$TEST_ROOT/scope.out" "LifeAI.jl"
if grep -Eq '^.*jwm.*无 remote' "$TEST_ROOT/scope.out"; then
    fail "-T still processed an omitted repository"
fi

# Heterogeneous known targets dispatch to their own build entry points without
# running a real compiler, installer, network request, or sudo command.
STUB_BIN="$TEST_ROOT/stub-bin"
make_tool_stubs "$STUB_BIN"
DISPATCH_ROOT="$TEST_ROOT/dispatch"
for name in jagent jterm_core cplus LifeAI.jl; do
    init_repo "$DISPATCH_ROOT/$name"
done
: >"$TEST_ROOT/dispatch.log"
run_with_stubs "$TEST_ROOT/dispatch.log" -B -T jagent,jterm_core,cplus,LifeAI "$DISPATCH_ROOT" \
    >"$TEST_ROOT/dispatch.out"
[ "$(grep -Fc 'cargo:build --release --locked' "$TEST_ROOT/dispatch.log")" -eq 2 ] \
    || fail "Rust library targets did not use the locked release build"
assert_contains "$TEST_ROOT/dispatch.log" "bash:./build.sh"
assert_contains "$TEST_ROOT/dispatch.log" "julia:--project=. --startup-file=no --history-file=no -e"

# Build exclusions trim names, canonicalize aliases and accumulate across
# repeated short/long options. -T still defines the repository update scope.
: >"$TEST_ROOT/skip-build.log"
run_with_stubs "$TEST_ROOT/skip-build.log" -B -T jagent,jterm_core,cplus,LifeAI \
    -X ' LifeAI, LifeAI.jl ' -X ' cplus ' --skip-build ' jterm_core ' "$DISPATCH_ROOT" \
    >"$TEST_ROOT/skip-build.out"
[ "$(wc -l <"$TEST_ROOT/skip-build.log")" -eq 1 ] \
    || fail "build exclusions were not normalized or accumulated"
assert_contains "$TEST_ROOT/skip-build.log" 'cargo:build --release --locked'
assert_contains "$TEST_ROOT/skip-build.out" '共 4 个'

: >"$TEST_ROOT/skip-build-equals.log"
run_with_stubs "$TEST_ROOT/skip-build-equals.log" -B -T jagent,LifeAI \
    --skip-build=LifeAI "$DISPATCH_ROOT" >"$TEST_ROOT/skip-build-equals.out"
[ "$(wc -l <"$TEST_ROOT/skip-build-equals.log")" -eq 1 ] \
    || fail "--skip-build=LIST did not exclude the aliased target"
assert_contains "$TEST_ROOT/skip-build-equals.log" 'cargo:build --release --locked'

# Cleaning covers regular Rust repositories and projects with nested manifests,
# including Aether's centralized target. A broken remote must not affect clean-only.
CLEAN_ROOT="$TEST_ROOT/clean"
for name in aether jagent jcompanion cplus; do
    init_repo "$CLEAN_ROOT/$name"
done
mkdir -p "$CLEAN_ROOT/aether/frontend/target" "$CLEAN_ROOT/aether/target"
touch "$CLEAN_ROOT/aether/frontend/Cargo.toml" "$CLEAN_ROOT/jcompanion/Cargo.toml"
git -C "$CLEAN_ROOT/aether" remote add origin "$CLEAN_ROOT/absent.git"
: >"$TEST_ROOT/clean.log"
CARGO_TARGET_DIR='' run_with_stubs "$TEST_ROOT/clean.log" --clean-only -n "$CLEAN_ROOT" >"$TEST_ROOT/clean-preview.out"
assert_log_empty "$TEST_ROOT/clean.log"
assert_contains "$TEST_ROOT/clean-preview.out" '预览 aether/frontend/Cargo.toml (frontend/target)'
CARGO_TARGET_DIR='' run_with_stubs "$TEST_ROOT/clean.log" --clean-only -B "$CLEAN_ROOT" >"$TEST_ROOT/clean.out"
[ "$(wc -l <"$TEST_ROOT/clean.log")" -eq 3 ] || fail "unexpected clean-only commands"
assert_contains "$TEST_ROOT/clean.log" 'cargo:clean --offline --manifest-path frontend/Cargo.toml (target: target)'
assert_contains "$TEST_ROOT/clean.log" 'cargo:clean --offline --manifest-path frontend/Cargo.toml (target: frontend/target)'
assert_contains "$TEST_ROOT/clean.log" 'cargo:clean --offline --manifest-path Cargo.toml'

touch "$CLEAN_ROOT/jagent/Cargo.toml"
git -C "$CLEAN_ROOT/jagent" add Cargo.toml
git -C "$CLEAN_ROOT/jagent" commit -q -m 'add Cargo manifest'
: >"$TEST_ROOT/clean.log"
CARGO_TARGET_DIR='' run_with_stubs "$TEST_ROOT/clean.log" --cargo-clean -BC -T jagent "$CLEAN_ROOT" \
    >"$TEST_ROOT/clean-build.out"
expected=$'cargo:clean --offline --manifest-path Cargo.toml\ncargo:build --release --locked'
[ "$(cat "$TEST_ROOT/clean.log")" = "$expected" ] || fail "Cargo clean did not run before Cargo build"

# Install targets own their backend selection. In particular anvil/forge's
# default `--backend auto` must be allowed to choose Nix when Cargo is absent.
NIX_ROOT="$TEST_ROOT/nix-only"
NIX_BIN="$TEST_ROOT/nix-bin"
mkdir -p "$NIX_BIN" "$TEST_ROOT/nix-home"
printf '#!/bin/sh\nexit 0\n' >"$NIX_BIN/nix"
chmod +x "$NIX_BIN/nix"
for name in anvil forge; do
    init_repo "$NIX_ROOT/$name"
    add_install_stub "$NIX_ROOT/$name" "$name"
done
: >"$TEST_ROOT/nix-only.log"
HOME="$TEST_ROOT/nix-home" GIT_UPDATE_TEST_LOG="$TEST_ROOT/nix-only.log" \
    PATH="$NIX_BIN:/usr/bin:/bin" /bin/bash "$UPDATER" -B -T anvil,forge "$NIX_ROOT" \
    >"$TEST_ROOT/nix-only.out"
assert_contains "$TEST_ROOT/nix-only.log" "anvil:nix-only"
assert_contains "$TEST_ROOT/nix-only.log" "forge:nix-only"

# A dirty tree is never built or installed, even under explicit -B.
DIRTY_ROOT="$TEST_ROOT/dirty"
init_repo "$DIRTY_ROOT/jagent"
printf 'local edit\n' >>"$DIRTY_ROOT/jagent/tracked.txt"
: >"$TEST_ROOT/dirty.log"
run_with_stubs "$TEST_ROOT/dirty.log" -B -T jagent "$DIRTY_ROOT" >"$TEST_ROOT/dirty.out"
assert_log_empty "$TEST_ROOT/dirty.log"
assert_contains "$TEST_ROOT/dirty.out" "工作区脏，未编译"

# Artifact probes mirror each installer's real defaults and Cargo interprets a
# relative CARGO_TARGET_DIR from inside the repository.
ARTIFACT_ROOT="$TEST_ROOT/artifacts"
FAKE_HOME="$TEST_ROOT/home"
mkdir -p "$FAKE_HOME/.local/bin" "$FAKE_HOME/.cargo/bin"
for name in anvil ember frost forge; do
    init_repo "$ARTIFACT_ROOT/$name"
done
for name in anvil ember frost forge; do
    printf '#!/bin/sh\n' >"$FAKE_HOME/.local/bin/$name"
    chmod +x "$FAKE_HOME/.local/bin/$name"
done
: >"$TEST_ROOT/artifacts.log"
HOME="$FAKE_HOME" run_with_stubs "$TEST_ROOT/artifacts.log" \
    -T anvil,ember,frost,forge "$ARTIFACT_ROOT" >"$TEST_ROOT/artifacts.out"
assert_log_empty "$TEST_ROOT/artifacts.log"

init_repo "$ARTIFACT_ROOT/jagent"
mkdir -p "$ARTIFACT_ROOT/jagent/target/release"
printf 'rlib\n' >"$ARTIFACT_ROOT/jagent/target/release/libjagent.rlib"
: >"$TEST_ROOT/default-target.log"
run_with_stubs "$TEST_ROOT/default-target.log" -T jagent "$ARTIFACT_ROOT" \
    >"$TEST_ROOT/default-target.out"
assert_log_empty "$TEST_ROOT/default-target.log"
mkdir -p "$ARTIFACT_ROOT/jagent/shared-target/release"
printf 'rlib\n' >"$ARTIFACT_ROOT/jagent/shared-target/release/libjagent.rlib"
: >"$TEST_ROOT/relative-target.log"
CARGO_TARGET_DIR=shared-target run_with_stubs "$TEST_ROOT/relative-target.log" \
    -T jagent "$ARTIFACT_ROOT" >"$TEST_ROOT/relative-target.out"
assert_log_empty "$TEST_ROOT/relative-target.log"

# Repository names and fetched commit subjects cannot inject terminal control
# sequences or forge the pipe-delimited summary protocol.
DISPLAY_ROOT="$TEST_ROOT/display"
malicious_name=$'bad\\path|repo\033[31m\u2028\u2029\u202E\u2066\u200B'
init_repo "$DISPLAY_ROOT/$malicious_name"
/bin/bash "$UPDATER" -N "$DISPLAY_ROOT" >"$TEST_ROOT/display.out"
if LC_ALL=C grep -q $'\033' "$TEST_ROOT/display.out"; then
    fail "repository name emitted a raw terminal escape"
fi
assert_contains "$TEST_ROOT/display.out" 'bad\\path\x7Crepo\u{001B}[31m\u{2028}\u{2029}\u{202E}\u{2066}\u{200B}'
LC_ALL=C /bin/bash "$UPDATER" -N "$DISPLAY_ROOT" >"$TEST_ROOT/display-c-locale.out"
for unsafe in $'\u2028' $'\u2029' $'\u202E' $'\u2066' $'\u200B'; do
    if LC_ALL=C grep -Fq -- "$unsafe" "$TEST_ROOT/display-c-locale.out"; then
        fail "repository name emitted a raw Unicode display control under the C locale"
    fi
done

REMOTE_ROOT="$TEST_ROOT/local-remote"
git init -q --bare "$REMOTE_ROOT/remote.git"
init_repo "$REMOTE_ROOT/seed"
git -C "$REMOTE_ROOT/seed" remote add origin "$REMOTE_ROOT/remote.git"
git -C "$REMOTE_ROOT/seed" push -q -u origin HEAD
git clone -q "$REMOTE_ROOT/remote.git" "$REMOTE_ROOT/jagent"
printf 'upgrade\n' >>"$REMOTE_ROOT/seed/tracked.txt"
git -C "$REMOTE_ROOT/seed" add tracked.txt
git -C "$REMOTE_ROOT/seed" commit -q -m $'upgrade\033[2J|forged\u2028\u2029\u202E\u2066'
git -C "$REMOTE_ROOT/seed" push -q
/bin/bash "$UPDATER" -N -T jagent "$REMOTE_ROOT" >"$TEST_ROOT/commit.out"
if LC_ALL=C grep -q $'\033' "$TEST_ROOT/commit.out"; then
    fail "commit subject emitted a raw terminal escape"
fi
assert_contains "$TEST_ROOT/commit.out" 'upgrade\u{001B}[2J\x7Cforged\u{2028}\u{2029}\u{202E}\u{2066}'

# A remote can write arbitrary push sideband. It must be rendered as data, not
# replayed as terminal control sequences or summary-looking delimiters.
SIDEBAND_ROOT="$TEST_ROOT/sideband"
git init -q --bare "$SIDEBAND_ROOT/remote.git"
init_repo "$SIDEBAND_ROOT/jagent"
git -C "$SIDEBAND_ROOT/jagent" remote add origin "$SIDEBAND_ROOT/remote.git"
git -C "$SIDEBAND_ROOT/jagent" push -q -u origin HEAD
printf '%s\n' \
    '#!/bin/sh' \
    'cat >/dev/null' \
    'printf '\''remote\033[31m|forged  ‮⁦\n'\'' >&2' \
    >"$SIDEBAND_ROOT/remote.git/hooks/pre-receive"
chmod +x "$SIDEBAND_ROOT/remote.git/hooks/pre-receive"
printf 'ahead\n' >>"$SIDEBAND_ROOT/jagent/tracked.txt"
git -C "$SIDEBAND_ROOT/jagent" add tracked.txt
git -C "$SIDEBAND_ROOT/jagent" commit -q -m ahead
/bin/bash "$UPDATER" -N -T jagent "$SIDEBAND_ROOT" >"$TEST_ROOT/sideband.out"
if LC_ALL=C grep -q $'\033' "$TEST_ROOT/sideband.out"; then
    fail "remote sideband emitted a raw terminal escape"
fi
assert_contains "$TEST_ROOT/sideband.out" 'remote\u{001B}[31m\x7Cforged\u{2028}\u{2029}\u{202E}\u{2066}'
for unsafe in $'\u2028' $'\u2029' $'\u202E' $'\u2066'; do
    if LC_ALL=C grep -Fq -- "$unsafe" "$TEST_ROOT/sideband.out"; then
        fail "remote sideband emitted a raw Unicode display control"
    fi
done

# Ahead commits are pushed by default. Diverged histories are rebased onto the
# fetched upstream first, then pushed as a linear history.
SYNC_ROOT="$TEST_ROOT/default-sync"
git init -q --bare "$SYNC_ROOT/remote.git"
init_repo "$SYNC_ROOT/seed"
git -C "$SYNC_ROOT/seed" remote add origin "$SYNC_ROOT/remote.git"
git -C "$SYNC_ROOT/seed" push -q -u origin HEAD
git clone -q "$SYNC_ROOT/remote.git" "$SYNC_ROOT/jagent"
git -C "$SYNC_ROOT/jagent" config user.name updater-test
git -C "$SYNC_ROOT/jagent" config user.email updater-test@example.invalid
printf 'local\n' >"$SYNC_ROOT/jagent/local.txt"
git -C "$SYNC_ROOT/jagent" add local.txt
git -C "$SYNC_ROOT/jagent" commit -q -m local
printf 'remote\n' >"$SYNC_ROOT/seed/remote.txt"
git -C "$SYNC_ROOT/seed" add remote.txt
git -C "$SYNC_ROOT/seed" commit -q -m remote
git -C "$SYNC_ROOT/seed" push -q
/bin/bash "$UPDATER" -N -T jagent "$SYNC_ROOT" >"$TEST_ROOT/default-sync.out"
assert_contains "$TEST_ROOT/default-sync.out" "已推送 1 个提交"
[ "$(git --git-dir="$SYNC_ROOT/remote.git" rev-list --count HEAD)" -eq 3 ] \
    || fail "default rebase/push did not publish the local commit"
[ "$(git -C "$SYNC_ROOT/jagent" rev-list --count --merges HEAD)" -eq 0 ] \
    || fail "default sync created a merge commit instead of rebasing"

# Source selection is independent of branch tracking and never contacts an
# unrelated remote. SSH-looking URLs are rewritten to local bare repositories
# so every host test is deterministic and entirely offline.
SOURCE_ROOT="$TEST_ROOT/sources"
git init -q --bare "$SOURCE_ROOT/github.git"
init_repo "$SOURCE_ROOT/seed"
git -C "$SOURCE_ROOT/seed" remote add origin "$SOURCE_ROOT/github.git"
git -C "$SOURCE_ROOT/seed" push -q -u origin HEAD
git clone -q --bare "$SOURCE_ROOT/github.git" "$SOURCE_ROOT/host.git"
git clone -q "$SOURCE_ROOT/github.git" "$SOURCE_ROOT/jagent"
git -C "$SOURCE_ROOT/jagent" config user.name updater-test
git -C "$SOURCE_ROOT/jagent" config user.email updater-test@example.invalid
git -C "$SOURCE_ROOT/jagent" remote add broken "$SOURCE_ROOT/absent.git"
git -C "$SOURCE_ROOT/jagent" remote add box78 ubuntu@192.168.0.78:projects/jagent
git -C "$SOURCE_ROOT/jagent" config url."$SOURCE_ROOT/host.git".insteadOf ubuntu@192.168.0.78:projects/jagent
branch="$(git -C "$SOURCE_ROOT/jagent" branch --show-current)"
git -C "$SOURCE_ROOT/jagent" config "branch.$branch.remote" broken

# Default GitHub mode must work even with an unavailable upstream/other remote.
/bin/bash "$UPDATER" -N -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/github-source.out"
assert_contains "$TEST_ROOT/github-source.out" "更新源: origin/$branch"
assert_contains "$TEST_ROOT/github-source.out" "失败 0"

printf 'host-only\n' >"$SOURCE_ROOT/seed/host.txt"
git -C "$SOURCE_ROOT/seed" add host.txt
git -C "$SOURCE_ROOT/seed" commit -q -m host-only
git -C "$SOURCE_ROOT/seed" push -q "$SOURCE_ROOT/host.git" HEAD
before="$(git -C "$SOURCE_ROOT/jagent" rev-parse HEAD)"
/bin/bash "$UPDATER" -nN --host=192.168.0.78 -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/host-dry.out"
[ "$(git -C "$SOURCE_ROOT/jagent" rev-parse HEAD)" = "$before" ] || fail "host dry-run changed HEAD"
assert_contains "$TEST_ROOT/host-dry.out" "更新源: box78/$branch"
/bin/bash "$UPDATER" -N --host ubuntu@192.168.0.78 -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/host-source.out"
[ -f "$SOURCE_ROOT/jagent/host.txt" ] || fail "host commit was not pulled"
[ "$(git -C "$SOURCE_ROOT/jagent" config "branch.$branch.remote")" = broken ] || fail "source changed upstream"
[ "$(git --git-dir="$SOURCE_ROOT/github.git" rev-list --count HEAD)" -eq 1 ] || fail "host mode pushed to GitHub"

printf 'local-only\n' >"$SOURCE_ROOT/jagent/local.txt"
git -C "$SOURCE_ROOT/jagent" add local.txt
git -C "$SOURCE_ROOT/jagent" commit -q -m local-only
/bin/bash "$UPDATER" -N --host 192.168.0.78 -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/host-ahead.out"
[ "$(git --git-dir="$SOURCE_ROOT/host.git" rev-list --count HEAD)" -eq 2 ] || fail "host mode pushed by default"
/bin/bash "$UPDATER" -Nu --host 192.168.0.78 -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/host-push.out"
[ "$(git --git-dir="$SOURCE_ROOT/host.git" rev-list --count HEAD)" -eq 3 ] || fail "explicit host push used the wrong source"

git -C "$SOURCE_ROOT/jagent" remote add second-host ssh://ubuntu@192.168.0.78:2222/projects/jagent
if /bin/bash "$UPDATER" -N --host 192.168.0.78 -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/host-ambiguous.out" 2>&1; then
    fail "ambiguous host remotes were accepted"
fi
assert_contains "$TEST_ROOT/host-ambiguous.out" "多个 remote 匹配"
git -C "$SOURCE_ROOT/jagent" remote remove second-host

# No remote needs to be added to use an arbitrary SSH host/path.
git -C "$SOURCE_ROOT/jagent" remote remove box78
git -C "$SOURCE_ROOT/jagent" config url."$SOURCE_ROOT/host.git".insteadOf worker@example.test:/srv/repos/jagent
/bin/bash "$UPDATER" -N --host worker@example.test --host-root /srv/repos -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/host-direct.out"
assert_contains "$TEST_ROOT/host-direct.out" "worker@example.test:/srv/repos/jagent/$branch"
assert_contains "$TEST_ROOT/host-direct.out" "失败 0"

# A plain repository with no configured remote can use the direct host URL.
git -C "$SOURCE_ROOT/jagent" remote remove origin
git -C "$SOURCE_ROOT/jagent" remote remove broken
/bin/bash "$UPDATER" -N --host worker@example.test --host-root /srv/repos -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/host-without-remotes.out"
assert_contains "$TEST_ROOT/host-without-remotes.out" "失败 0"
git -C "$SOURCE_ROOT/jagent" remote add origin "$SOURCE_ROOT/github.git"
/bin/bash "$UPDATER" -N --remote origin --no-push -T jagent "$SOURCE_ROOT" >"$TEST_ROOT/remote-no-push.out"
[ "$(git --git-dir="$SOURCE_ROOT/github.git" rev-list --count HEAD)" -eq 1 ] || fail "--no-push was ignored"

for invalid_host in -bad 'name with space' 'ssh://host' 'host;command'; do
    if /bin/bash "$UPDATER" --host "$invalid_host" "$TEST_ROOT/empty" >"$TEST_ROOT/host-invalid.out" 2>&1; then
        fail "invalid host was accepted: $invalid_host"
    fi
done
# A successful pull is still incomplete when publishing is rejected. The
# remote and receive hook below are private fixtures, never a network service.
PUSH_FAILURE_ROOT="$TEST_ROOT/push-failure"
git init -q --bare "$PUSH_FAILURE_ROOT/remote.git"
init_repo "$PUSH_FAILURE_ROOT/seed"
git -C "$PUSH_FAILURE_ROOT/seed" remote add origin "$PUSH_FAILURE_ROOT/remote.git"
git -C "$PUSH_FAILURE_ROOT/seed" push -q -u origin HEAD
git clone -q "$PUSH_FAILURE_ROOT/remote.git" "$PUSH_FAILURE_ROOT/jagent"
git -C "$PUSH_FAILURE_ROOT/jagent" config user.name updater-test
git -C "$PUSH_FAILURE_ROOT/jagent" config user.email updater-test@example.invalid
printf 'local\n' > "$PUSH_FAILURE_ROOT/jagent/local.txt"
git -C "$PUSH_FAILURE_ROOT/jagent" add local.txt
git -C "$PUSH_FAILURE_ROOT/jagent" commit -q -m local
printf 'remote\n' > "$PUSH_FAILURE_ROOT/seed/remote.txt"
git -C "$PUSH_FAILURE_ROOT/seed" add remote.txt
git -C "$PUSH_FAILURE_ROOT/seed" commit -q -m remote
git -C "$PUSH_FAILURE_ROOT/seed" push -q
printf '#!/bin/sh\nexit 1\n' > "$PUSH_FAILURE_ROOT/remote.git/hooks/pre-receive"
chmod +x "$PUSH_FAILURE_ROOT/remote.git/hooks/pre-receive"
if /bin/bash "$UPDATER" -N -T jagent "$PUSH_FAILURE_ROOT" > "$TEST_ROOT/push-failure.out" 2>&1; then
    fail "a rejected push after a successful pull reported success"
fi
assert_contains "$TEST_ROOT/push-failure.out" "push 失败"
[ -f "$PUSH_FAILURE_ROOT/jagent/remote.txt" ] || fail "pull did not precede the rejected push"

# Restoring autostashed edits can conflict even when the update itself works.
STASH_FAILURE_ROOT="$TEST_ROOT/stash-failure"
git init -q --bare "$STASH_FAILURE_ROOT/remote.git"
init_repo "$STASH_FAILURE_ROOT/seed"
git -C "$STASH_FAILURE_ROOT/seed" remote add origin "$STASH_FAILURE_ROOT/remote.git"
git -C "$STASH_FAILURE_ROOT/seed" push -q -u origin HEAD
git clone -q "$STASH_FAILURE_ROOT/remote.git" "$STASH_FAILURE_ROOT/jagent"
printf 'local edit\n' > "$STASH_FAILURE_ROOT/jagent/tracked.txt"
printf 'remote edit\n' > "$STASH_FAILURE_ROOT/seed/tracked.txt"
git -C "$STASH_FAILURE_ROOT/seed" add tracked.txt
git -C "$STASH_FAILURE_ROOT/seed" commit -q -m 'remote edit'
git -C "$STASH_FAILURE_ROOT/seed" push -q
if /bin/bash "$UPDATER" -Ns --no-push -T jagent "$STASH_FAILURE_ROOT" > "$TEST_ROOT/stash-failure.out" 2>&1; then
    fail "an unresolved autostash conflict reported success"
fi
assert_contains "$TEST_ROOT/stash-failure.out" "stash 冲突"
[ -n "$(git -C "$STASH_FAILURE_ROOT/jagent" diff --name-only --diff-filter=U)" ] \
    || fail "the fixture did not produce an unresolved conflict"

printf 'test-git-update-all: ok\n'
