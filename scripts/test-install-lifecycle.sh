#!/usr/bin/env bash
# End-to-end DESTDIR test for legacy replacement and release lifecycle state.
set -euo pipefail
umask 022

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
PROJECT_ROOT=$(cd -- "$SCRIPT_DIR/.." && pwd -P)
MANIFEST="$PROJECT_ROOT/packaging/release-manifest.tsv"
INSTALLER="$PROJECT_ROOT/scripts/install-release.sh"
PACKAGER="$PROJECT_ROOT/scripts/package-release.sh"
TMP_ROOT=$(mktemp -d "${TMPDIR:-/tmp}/jwm-install-test.XXXXXXXX")
DESTDIR="$TMP_ROOT/root"

cleanup() {
    case "$TMP_ROOT" in
        "${TMPDIR:-/tmp}"/jwm-install-test.*) rm -rf -- "$TMP_ROOT" ;;
        *) printf 'Refusing to clean unexpected test path: %s\n' "$TMP_ROOT" >&2 ;;
    esac
}
trap cleanup EXIT HUP INT TERM

fail() {
    printf 'test-install-lifecycle: FAIL: %s\n' "$*" >&2
    exit 1
}

assert_file_contains() {
    local path=$1 expected=$2
    [[ -f $path ]] || fail "expected a regular file: $path"
    grep -Fq -- "$expected" "$path" || fail "$path does not contain: $expected"
}

assert_relative_link() {
    local path=$1 target
    [[ -L $path ]] || fail "expected a symlink: $path"
    target=$(readlink -- "$path")
    [[ -n $target && $target != /* ]] || fail "expected a relative symlink: $path -> $target"
}

for session in \
    jwm-x11rb.desktop \
    jwm-x11rb-debug.desktop \
    jwm-xcb.desktop \
    jwm-xcb-debug.desktop; do
    if grep -q 'JWM_WATERLILY_' "$PROJECT_ROOT/$session"; then
        fail "release session forces opt-in WaterLily settings: $session"
    fi
done

make_fake_bundle() {
    local version=$1 marker=$2 manifest=${3:-$MANIFEST} bundle root
    bundle="$TMP_ROOT/bundle-$version"
    root="$bundle/payload/usr/local/lib/jwm/versions/$version"
    local kind source version_path stable_path mode extra destination
    mkdir -p -- "$root"
    cp -- "$INSTALLER" "$bundle/install-release.sh"
    cp -- "$manifest" "$bundle/release-manifest.tsv"
    printf '%s\n' "$version" > "$bundle/VERSION"

    while IFS=$'\t' read -r kind source version_path stable_path mode extra || [[ -n ${kind:-} ]]; do
        [[ -n ${kind:-} && $kind != \#* ]] || continue
        [[ -z ${extra:-} ]] || fail "test manifest has too many columns"
        destination="$root/$version_path"
        case "$kind" in
            built)
                mkdir -p -- "$(dirname -- "$destination")"
                printf '#!/usr/bin/env sh\nprintf "%%s\\n" "%s:%s"\n' "$marker" "$source" > "$destination"
                chmod 0755 -- "$destination"
                ;;
            repo-file)
                mkdir -p -- "$(dirname -- "$destination")"
                printf '%s:%s\n' "$marker" "$source" > "$destination"
                chmod "$mode" -- "$destination"
                ;;
            repo-tree)
                mkdir -p -- "$destination"
                printf '%s:documentation\n' "$marker" > "$destination/lifecycle.md"
                ;;
            stable-link)
                mkdir -p -- "$destination"
                ;;
            *) fail "unknown test manifest kind: $kind" ;;
        esac
    done < "$manifest"
    printf '%s\n' "$bundle"
}

mkdir -p -- "$DESTDIR/usr/local/bin"
printf 'legacy-jwm\n' > "$DESTDIR/usr/local/bin/jwm"
chmod 0751 -- "$DESTDIR/usr/local/bin/jwm"

# Model a pre-player release. v2 adds player/desktop and remote-helper stable
# destinations. Upgrade and rollback must retain the original managed paths
# and restore collisions only with explicit --replace.
LEGACY_MANIFEST="$TMP_ROOT/release-manifest-v1.tsv"
awk -F '\t' '
    NR == 1 { sub("format 6", "format 1") }
    $1 == "built" && ($2 == "jwm-remote" || $2 == "jwm-player" || $2 == "jwm-shell" || $2 == "winit_softbuffer_bar" || $2 == "relm_bar" || $2 == "gpui_kit_bar" || $2 == "xilem_bar" || $2 == "tauri_leptos_bar" || $2 == "jwm-notes" || $2 == "jwm-image-viewer" || $2 == "jwm-files" || $2 == "jwm-contentd") { next }
    $2 ~ /^crates\/jwm_apps\/dist\// || $2 ~ /^crates\/jwm_files\// { next }
    $2 == "bridge/dist/jwm-player.desktop" || $2 == "bridge/dist/jwm-video.desktop" || $2 == "scripts/jwm-toggle-sidebar-mode" || $2 == "scripts/jwm-display-preview" { next }
    $2 == "packaging/69-jwm-touchpad-gestures.rules" { next }
    { print }
' \
    "$MANIFEST" > "$LEGACY_MANIFEST"
BUNDLE_V1=$(make_fake_bundle 1.0.0 release-v1 "$LEGACY_MANIFEST")
BUNDLE_V2=$(make_fake_bundle 2.0.0 release-v2 "$MANIFEST")

# Format 6 cannot silently omit the shared host, current or preceding default.
for missing in jwm-shell winit_softbuffer_bar relm_bar; do
    reduced="$TMP_ROOT/manifest-missing-$missing.tsv"
    awk -F '\t' -v missing="$missing" '$2 != missing { print }' "$MANIFEST" > "$reduced"
    incomplete=$(make_fake_bundle "4.0.0-missing-$missing" incomplete "$reduced")
    if bash "$incomplete/install-release.sh" install --destdir "$DESTDIR" --replace > "$TMP_ROOT/missing-$missing.log" 2>&1; then
        fail "format 6 accepted missing required executable: $missing"
    fi
    grep -Fq "manifest omits required destination: usr/local/bin/$missing" "$TMP_ROOT/missing-$missing.log" || fail "missing-$missing was rejected for the wrong reason"
done

# Keep saved bar selections working through upgrade and rollback from each
# previous release that shipped a default frontend.
for format in 2 3 4 5; do
    case "$format" in
        2) previous=tauri_leptos_bar ;;
        3) previous=xilem_bar ;;
        4) previous=gpui_kit_bar ;;
        5) previous=relm_bar ;;
    esac
    previous_manifest="$TMP_ROOT/release-manifest-v$format.tsv"
    awk -F '\t' -v version="$format" '
        NR == 1 { sub("format 6", "format " version) }
        $2 == "winit_softbuffer_bar" || (version < 5 && $2 == "relm_bar") || (version < 4 && $2 == "gpui_kit_bar") || (version < 3 && $2 == "xilem_bar") { next }
        { print }
    ' "$MANIFEST" > "$previous_manifest"
    previous_bundle=$(make_fake_bundle "1.$format.0" "legacy-$previous" "$previous_manifest")
    compat_root="$TMP_ROOT/$previous-compat-root"
    compat_home="$TMP_ROOT/$previous-compat-home"
    compat_config="$compat_home/.config/jwm/config_x11.toml"
    mkdir -p -- "$(dirname -- "$compat_config")"
    printf '[status_bar]\nname = "%s"\n' "$previous" > "$compat_config"
    cp -- "$compat_config" "$compat_home/expected.toml"
    HOME="$compat_home" XDG_CONFIG_HOME="$compat_home/.config" \
        bash "$previous_bundle/install-release.sh" install --destdir "$compat_root"
    HOME="$compat_home" XDG_CONFIG_HOME="$compat_home/.config" \
        bash "$BUNDLE_V2/install-release.sh" install --destdir "$compat_root"
    cmp -- "$compat_home/expected.toml" "$compat_config" || fail "upgrade rewrote explicit $previous configuration"
    [[ -x $compat_root/usr/local/bin/winit_softbuffer_bar ]] || fail 'upgrade omitted Winit Softbuffer default'
    [[ -x $compat_root/usr/local/bin/relm_bar ]] || fail 'upgrade omitted previous Relm default'
    [[ -x $compat_root/usr/local/bin/$previous ]] || fail "upgrade broke saved $previous configurations"
    if [[ $format == 5 ]]; then
        # Model a fresh config written under format 6. The synthetic bundle
        # cannot generate a real config, but rollback must preserve these bytes.
        printf '[status_bar]\nname = "winit_softbuffer_bar"\n' > "$compat_config"
        cp -- "$compat_config" "$compat_home/expected.toml"
    fi
    HOME="$compat_home" XDG_CONFIG_HOME="$compat_home/.config" \
        bash "$BUNDLE_V2/install-release.sh" rollback --destdir "$compat_root"
    cmp -- "$compat_home/expected.toml" "$compat_config" || fail "rollback rewrote user configuration"
    [[ -x $compat_root/usr/local/bin/$previous ]] || fail "rollback lost legacy default $previous"
    assert_relative_link "$compat_root/usr/local/bin/winit_softbuffer_bar"
    [[ ! -e $compat_root/usr/local/bin/winit_softbuffer_bar ]] || fail "rollback activated a bar absent from the old release"
    bash "$BUNDLE_V2/install-release.sh" uninstall --destdir "$compat_root"
done

# Bundle extraction metadata is untrusted input. A privileged installation
# must not preserve a user's writable or set-id modes in the immutable tree.
chmod 04755 -- "$BUNDLE_V1/payload/usr/local/lib/jwm/versions/1.0.0/bin/jwm"
chmod 0666 -- "$BUNDLE_V1/payload/usr/local/lib/jwm/versions/1.0.0/share/xsessions/jwm-x11rb.desktop"

# DESTDIR is a security boundary and must be absolute.
if bash "$BUNDLE_V1/install-release.sh" install --destdir relative-root >"$TMP_ROOT/relative.log" 2>&1; then
    fail "relative --destdir was accepted"
fi

# A bundle manifest may never escape its immutable version directory, even
# when replacement was explicitly requested.
BAD_BUNDLE="$TMP_ROOT/bundle-unsafe"
cp -a -- "$BUNDLE_V1" "$BAD_BUNDLE"
printf 'built\tjwm\t../escape\tusr/local/bin/jwm\t0755\n' >> "$BAD_BUNDLE/release-manifest.tsv"
if bash "$BAD_BUNDLE/install-release.sh" install --destdir "$DESTDIR" --replace >"$TMP_ROOT/unsafe.log" 2>&1; then
    fail "unsafe manifest version path was accepted"
fi
assert_file_contains "$DESTDIR/usr/local/bin/jwm" legacy-jwm
[[ ! -e $DESTDIR/usr/local/lib/jwm/.release-state ]] || fail "unsafe bundle left installation state behind"

BAD_PAYLOAD="$TMP_ROOT/bundle-symlink"
cp -a -- "$BUNDLE_V1" "$BAD_PAYLOAD"
rm -- "$BAD_PAYLOAD/payload/usr/local/lib/jwm/versions/1.0.0/bin/jwm"
ln -s -- /etc/passwd "$BAD_PAYLOAD/payload/usr/local/lib/jwm/versions/1.0.0/bin/jwm"
if bash "$BAD_PAYLOAD/install-release.sh" install --destdir "$DESTDIR" --replace >"$TMP_ROOT/symlink.log" 2>&1; then
    fail "symlink payload was accepted"
fi
assert_file_contains "$DESTDIR/usr/local/bin/jwm" legacy-jwm
[[ ! -e $DESTDIR/usr/local/lib/jwm/.release-state ]] || fail "symlink payload left installation state behind"

# The legacy binary is an intentional collision. No mutation is allowed until
# replacement is explicit.
if bash "$BUNDLE_V1/install-release.sh" install --destdir "$DESTDIR" >"$TMP_ROOT/no-replace.log" 2>&1; then
    fail "legacy destination was replaced without --replace"
fi
assert_file_contains "$DESTDIR/usr/local/bin/jwm" legacy-jwm
[[ ! -e $DESTDIR/usr/local/lib/jwm/.release-state ]] || fail "failed preflight left installation state behind"

bash "$BUNDLE_V1/install-release.sh" install --destdir "$DESTDIR" --replace
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/1.0.0 ]] || fail "v1 did not become current"
assert_relative_link "$DESTDIR/usr/local/bin/jwm"
assert_file_contains "$DESTDIR/usr/local/bin/jwm" release-v1:jwm
assert_file_contains "$DESTDIR/usr/local/lib/jwm/.release-state/backups/usr/local/bin/jwm" legacy-jwm
[[ ! -e $DESTDIR/usr/local/lib/jwm/current/bin/jwm-remote ]] ||
    fail "pre-remote v1 unexpectedly contains jwm-remote"
[[ ! -e $DESTDIR/usr/local/bin/jwm-remote && ! -L $DESTDIR/usr/local/bin/jwm-remote ]] ||
    fail "managed install unexpectedly created a stable jwm-remote path"
[[ $(stat -c '%a' "$DESTDIR/usr/local/lib/jwm/versions/1.0.0/bin/jwm") == 755 ]] ||
    fail "installed executable mode was not normalized"
[[ $(stat -c '%a' "$DESTDIR/usr/local/lib/jwm/versions/1.0.0/share/xsessions/jwm-x11rb.desktop") == 644 ]] ||
    fail "installed data-file mode was not normalized"

while IFS=$'\t' read -r kind source version_path stable_path mode extra || [[ -n ${kind:-} ]]; do
    [[ -n ${kind:-} && $kind != \#* && $stable_path != - ]] || continue
    assert_relative_link "$DESTDIR/$stable_path"
done < "$LEGACY_MANIFEST"

# New destinations are allowed; changing an existing managed target is not.
BAD_REMAP="$TMP_ROOT/bundle-remapped"
cp -a -- "$BUNDLE_V2" "$BAD_REMAP"
sed -i 's@bin/jwm-tool\t@bin/renamed-tool\t@' "$BAD_REMAP/release-manifest.tsv"
cp -- "$BAD_REMAP/payload/usr/local/lib/jwm/versions/2.0.0/bin/jwm-tool" \
    "$BAD_REMAP/payload/usr/local/lib/jwm/versions/2.0.0/bin/renamed-tool"
if bash "$BAD_REMAP/install-release.sh" install --destdir "$DESTDIR" --replace >"$TMP_ROOT/remap.log" 2>&1; then
    fail "upgrade changed an existing managed symlink's target"
fi
assert_file_contains "$TMP_ROOT/remap.log" 'bundle changes an installed stable path'
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/1.0.0 ]] || fail "rejected path remap changed current"

printf 'legacy-remote\n' > "$DESTDIR/usr/local/bin/jwm-remote"
chmod 0711 -- "$DESTDIR/usr/local/bin/jwm-remote"
if bash "$BUNDLE_V2/install-release.sh" install --destdir "$DESTDIR" >"$TMP_ROOT/remote-collision.log" 2>&1; then
    fail "upgrade replaced a newly managed remote destination without --replace"
fi
assert_file_contains "$TMP_ROOT/remote-collision.log" '/usr/local/bin/jwm-remote'
assert_file_contains "$DESTDIR/usr/local/bin/jwm-remote" legacy-remote
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/1.0.0 ]] || fail "remote collision changed current"

printf 'legacy-player\n' > "$DESTDIR/usr/local/bin/jwm-player"
if bash "$BUNDLE_V2/install-release.sh" install --destdir "$DESTDIR" >"$TMP_ROOT/player-collision.log" 2>&1; then
    fail "upgrade replaced a newly managed player destination without --replace"
fi
assert_file_contains "$TMP_ROOT/player-collision.log" '/usr/local/bin/jwm-player'
assert_file_contains "$DESTDIR/usr/local/bin/jwm-player" legacy-player
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/1.0.0 ]] || fail "player collision changed current"
bash "$BUNDLE_V2/install-release.sh" install --destdir "$DESTDIR" --replace
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/2.0.0 ]] || fail "v2 did not become current"
assert_file_contains "$DESTDIR/usr/local/bin/jwm" release-v2:jwm
assert_file_contains "$DESTDIR/usr/local/lib/jwm/current/bin/jwm-remote" release-v2:jwm-remote
assert_relative_link "$DESTDIR/usr/local/bin/jwm-remote"
assert_file_contains "$DESTDIR/usr/local/bin/jwm-remote" release-v2:jwm-remote
assert_file_contains "$DESTDIR/usr/local/lib/jwm/.release-state/backups/usr/local/bin/jwm-remote" legacy-remote
assert_file_contains "$DESTDIR/usr/local/bin/jwm-player" release-v2:jwm-player
assert_relative_link "$DESTDIR/usr/local/share/applications/jwm-remote.desktop"
assert_relative_link "$DESTDIR/usr/local/share/applications/jwm-player.desktop"
assert_relative_link "$DESTDIR/usr/local/share/applications/jwm-video.desktop"
assert_file_contains "$DESTDIR/usr/local/lib/jwm/.release-state/backups/usr/local/bin/jwm-player" legacy-player
bash "$BUNDLE_V2/install-release.sh" rollback --destdir "$DESTDIR"
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/1.0.0 ]] || fail "rollback did not reactivate v1"
assert_file_contains "$DESTDIR/usr/local/bin/jwm" release-v1:jwm
[[ ! -e $DESTDIR/usr/local/lib/jwm/current/bin/jwm-remote ]] ||
    fail "rollback to pre-remote v1 left jwm-remote active"
[[ -L $DESTDIR/usr/local/bin/jwm-remote && ! -e $DESTDIR/usr/local/bin/jwm-remote ]] ||
    fail "rollback to pre-remote release left remote executable active"
[[ -L $DESTDIR/usr/local/bin/jwm-player && ! -e $DESTDIR/usr/local/bin/jwm-player ]] ||
    fail "rollback to pre-player release left player executable active"
[[ -d $DESTDIR/usr/local/lib/jwm/versions/2.0.0 ]] || fail "rollback unexpectedly deleted v2"

# Exercise both version-selective branches: removing an inactive version must
# leave current untouched, while removing the active version must reactivate
# the latest remaining history entry.
bash "$BUNDLE_V2/install-release.sh" uninstall --destdir "$DESTDIR" --version 2.0.0
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/1.0.0 ]] || fail "removing inactive v2 changed current"
[[ ! -e $DESTDIR/usr/local/lib/jwm/versions/2.0.0 ]] || fail "inactive v2 was not removed"

bash "$BUNDLE_V2/install-release.sh" install --destdir "$DESTDIR"
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/2.0.0 ]] || fail "reinstalled v2 did not become current"
assert_file_contains "$DESTDIR/usr/local/lib/jwm/current/bin/jwm-remote" release-v2:jwm-remote
assert_file_contains "$DESTDIR/usr/local/bin/jwm-remote" release-v2:jwm-remote
bash "$BUNDLE_V2/install-release.sh" uninstall --destdir "$DESTDIR" --version 2.0.0
[[ $(readlink -- "$DESTDIR/usr/local/lib/jwm/current") == versions/1.0.0 ]] || fail "removing active v2 did not reactivate v1"
assert_file_contains "$DESTDIR/usr/local/bin/jwm" release-v1:jwm
[[ ! -e $DESTDIR/usr/local/lib/jwm/current/bin/jwm-remote ]] ||
    fail "removing v2 left its jwm-remote active"
[[ -L $DESTDIR/usr/local/bin/jwm-remote && ! -e $DESTDIR/usr/local/bin/jwm-remote ]] ||
    fail "removing v2 left remote executable active"

bash "$BUNDLE_V2/install-release.sh" uninstall --destdir "$DESTDIR"
[[ -f $DESTDIR/usr/local/bin/jwm && ! -L $DESTDIR/usr/local/bin/jwm ]] || fail "legacy jwm was not restored"
assert_file_contains "$DESTDIR/usr/local/bin/jwm" legacy-jwm
[[ $(stat -c '%a' "$DESTDIR/usr/local/bin/jwm") == 751 ]] || fail "legacy jwm mode was not restored"
[[ -f $DESTDIR/usr/local/bin/jwm-remote && ! -L $DESTDIR/usr/local/bin/jwm-remote ]] || fail "legacy remote helper was not restored"
assert_file_contains "$DESTDIR/usr/local/bin/jwm-remote" legacy-remote
[[ $(stat -c '%a' "$DESTDIR/usr/local/bin/jwm-remote") == 711 ]] || fail "legacy remote helper mode was not restored"
[[ ! -e $DESTDIR/usr/local/lib/jwm && ! -L $DESTDIR/usr/local/lib/jwm ]] || fail "managed library tree remains after uninstall"

while IFS=$'\t' read -r kind source version_path stable_path mode extra || [[ -n ${kind:-} ]]; do
    [[ -n ${kind:-} && $kind != \#* && $stable_path != - ]] || continue
    [[ $stable_path == usr/local/bin/jwm || $stable_path == usr/local/bin/jwm-player || $stable_path == usr/local/bin/jwm-remote ]] && continue
    [[ ! -e $DESTDIR/$stable_path && ! -L $DESTDIR/$stable_path ]] || fail "managed destination remains after uninstall: $stable_path"
done < "$MANIFEST"
assert_file_contains "$DESTDIR/usr/local/bin/jwm-player" legacy-player

# A fixed source epoch and identical inputs must produce byte-identical release
# archives, and each adjacent checksum must verify from its output directory.
PACKAGE_VERSION=9.9.9-test
FAKE_TARGET="$TMP_ROOT/fake-target"
OUTPUT_ONE="$TMP_ROOT/package-one"
OUTPUT_TWO="$TMP_ROOT/package-two"
mkdir -p -- "$FAKE_TARGET/release" "$OUTPUT_ONE" "$OUTPUT_TWO"
while IFS=$'\t' read -r kind source version_path stable_path mode extra || [[ -n ${kind:-} ]]; do
    [[ $kind == built ]] || continue
    printf '#!/usr/bin/env sh\nprintf "fake release binary: %%s\\n" "%s"\n' "$source" > "$FAKE_TARGET/release/$source"
    chmod 0755 -- "$FAKE_TARGET/release/$source"
done < "$MANIFEST"

bash "$PACKAGER" \
    --no-build \
    --version "$PACKAGE_VERSION" \
    --source-date-epoch 1700000000 \
    --target-dir "$FAKE_TARGET" \
    --output-dir "$OUTPUT_ONE"
bash "$PACKAGER" \
    --no-build \
    --version "$PACKAGE_VERSION" \
    --source-date-epoch 1700000000 \
    --target-dir "$FAKE_TARGET" \
    --output-dir "$OUTPUT_TWO"

ARCH=$(uname -m)
ARCHIVE_NAME="jwm-$PACKAGE_VERSION-linux-$ARCH.tar.gz"
ARCHIVE_ONE="$OUTPUT_ONE/$ARCHIVE_NAME"
ARCHIVE_TWO="$OUTPUT_TWO/$ARCHIVE_NAME"
[[ -f $ARCHIVE_ONE && -f $ARCHIVE_TWO ]] || fail "reproducibility archives are missing"
HASH_ONE=$(sha256sum -- "$ARCHIVE_ONE" | awk '{print $1}')
HASH_TWO=$(sha256sum -- "$ARCHIVE_TWO" | awk '{print $1}')
[[ $HASH_ONE == "$HASH_TWO" ]] || fail "fixed-epoch release archives are not reproducible"
BUNDLE_NAME=${ARCHIVE_NAME%.tar.gz}
tar -tzf "$ARCHIVE_ONE" > "$TMP_ROOT/archive-contents.txt"
for license_path in \
    share/licenses/masonry_winit/LICENSE \
    share/licenses/masonry_winit/JWM-ALPHA-PATCH.md \
    share/doc/jwm/third-party/smithay/LICENSE.txt \
    share/doc/jwm/third-party/smithay/JWM_BACKPORT.patch \
    share/doc/jwm/third-party/glib/LICENSE \
    share/doc/jwm/third-party/glib/COPYRIGHT; do
    grep -Fq -- "/$license_path" "$TMP_ROOT/archive-contents.txt" || fail "vendored dependency notice missing: $license_path"
done
for required_path in \
    release-manifest.tsv \
    install-release.sh \
    VERSION \
    ARCH \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-tool \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-support \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-remote \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-bridge \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-player \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-notes \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-image-viewer \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-files \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-contentd \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-files-default \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/tao_glow_bar \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/tao_pixels_bar \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-shell \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/jwm-toggle-sidebar-mode \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/winit_softbuffer_bar \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/relm_bar \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/gpui_kit_bar \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/xilem_bar \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/bin/tauri_leptos_bar \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/xsessions/jwm-x11rb.desktop \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/wayland-sessions/jwm-wayland.desktop \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/dbus-1/services/org.freedesktop.Notifications.service \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/applications/jwm-remote.desktop \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/applications/jwm-player.desktop \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/applications/jwm-video.desktop \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/applications/org.jwm.Notes.desktop \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/applications/org.jwm.ImageViewer.desktop \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/applications/org.jwm.Files.desktop \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/doc/jwm/README.md \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/doc/jwm/CHANGELOG.md \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/doc/jwm/LICENSE \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/doc/jwm/docs/architecture.md \
    payload/usr/local/lib/jwm/versions/$PACKAGE_VERSION/share/doc/jwm/docs/remote-control.md; do
    grep -Fxq -- "$BUNDLE_NAME/$required_path" "$TMP_ROOT/archive-contents.txt" ||
        fail "release archive omits $required_path"
done
(
    cd -- "$OUTPUT_ONE"
    sha256sum -c -- "$ARCHIVE_NAME.sha256"
)
(
    cd -- "$OUTPUT_TWO"
    sha256sum -c -- "$ARCHIVE_NAME.sha256"
)

printf 'test-install-lifecycle: PASS (legacy -> upgrade -> rollback -> selective/final uninstall; reproducible package %s)\n' "$HASH_ONE"
