# Packaging

JWM's first-class install path remains the in-tree helper and the release
bundle from `scripts/package-release.sh`. Distro recipes below are starting
points so external packagers can pick the project up after the first
`jwm-v*` tag.

For missing Pinyin candidates on Ubuntu 22.04 amd64, see the optional
[Fcitx 5.0.14 Wayland popup fix](fcitx5-jammy/README.md).

## Official artifacts

| Artifact | Source |
| --- | --- |
| Binary + session bundle | `scripts/package-release.sh` → GitHub Release on `jwm-v*` |
| Optional JWM Portal descriptor Debian package | `scripts/package-portal-metadata.sh` → separate `jwm-portal-metadata_*_all.deb` release asset |
| Source archive | `git archive` from the same tag |
| Checksums / provenance | `SHA256SUMS` + `actions/attest` |

Prefer installing the Wayland session (`jwm-wayland.desktop`) and the official
bar `winit_softbuffer_bar` and the independent `jwm-shell` host. See [hardware-validation](../docs/hardware-validation.md)
before calling a package "stable".

Manifest format 6 requires `jwm-shell`, `winit_softbuffer_bar` and `relm_bar`
in the versioned payload and stable executable map. The installer also
accepts formats 1–5. The release keeps the defaults from formats 2–5
(`tauri_leptos_bar`, `xilem_bar`, `gpui_kit_bar` and `relm_bar`) available
for existing configurations. Upgrade and rollback
preserve stable paths. Runtime shell registration checks the IPC version.

The default shared panels auto-hide; Super+Shift+B toggles enabled panels to
pinned mode and back. The packaged `jwm-toggle-sidebar-mode` compatibility helper
also supports older running WM versions through existing IPC, without a session
restart. It needs Python 3.11+, or Python 3 plus `tomli` (`python3-tomli`). The
native shortcut in a new JWM does not require this helper.

Music/video playback ships as `jwm-player`, built with the `jwm-bridge`
package. It requires the `mpv` executable at runtime; the compositor and
installer continue to work when mpv is absent. Both source and release installs
register `jwm-player.desktop` / `jwm-video.desktop` as **Open With** choices.
The source installer also sets them as the defaults in the target user's
`jwm-mimeapps.list`, which applies only to JWM sessions; Ubuntu/GNOME and shared
MIME defaults are unchanged. Release bundles only register the applications and
leave the user's MIME configuration untouched.

The same source installation also builds `jwm-notes` and `jwm-image-viewer`
from the independent `crates/jwm_apps` package and sets text/image defaults in
`jwm-mimeapps.list`. The apps use Cairo/Pango with native X11/Wayland software
surfaces; the release runner uses Ubuntu 24.04. Release payloads include both binaries
and their `org.jwm.Notes.desktop` / `org.jwm.ImageViewer.desktop` entries.
See [native applications](../docs/native-apps.md) for storage and shortcuts.

Both installation paths include the independent GTK4 `jwm-files` application,
`org.jwm.Files.desktop`, `jwm-files-default`, and the `jwm-contentd` index service.
Building Files needs GTK4 and libjpeg development libraries. The source
installer also builds and installs native `jwm-video` for track-specific
Knowledge citations. Building Video needs GTK4 and GStreamer 1.20 or later.
The default-association helper uses Python 3 and the GIO command. The shared Shell's Files
button opens JWM Files when available, with the system directory handler as a
fallback on older installations. On login, JWM may initialize its local-folder
default in the current user's `jwm-mimeapps.list`, respecting existing user
directory choices and the persistent automatic-association policy. The Files
settings dialog and `jwm-files-default enable` offer explicit default and
FileManager1 setup. `disable` releases both automatic and explicit transactions
and keeps automatic association off across restart, login and upgrade; a
successful explicit `enable` is required to opt back in. Installers preserve
the journals and `$XDG_STATE_HOME/jwm-files/session-policy-v1.json`.

Before removing an installation, every account that used Files as its default
should run
`jwm-files-default uninstall` as that user. Resolve any reported journal or
configuration conflict before deleting the helper and launcher. System package
removal does not modify other accounts' preferences. User cleanup retains the
disabled policy, including across reinstall. Keep a copy of the
standalone helper if an account needs to finish recovery after removal. The
Files operational and recovery details are in [File Workspace](../docs/file-workspace.md).

The release installer accepts additional stable helper paths while preserving
every existing destination's target. Use the newer bundle's installer for
upgrade, rollback, and uninstall. Rolling back to a pre-player payload leaves
the player's managed links inactive; final uninstall restores any legacy files
that were replaced with explicit `--replace`. Existing unrelated files at new
destinations are never overwritten without that option.

## Optional Debian package for Portal discovery

The Ubuntu 24.04 broker update `1.18.4-1ubuntu2.24.04.3` does not discover the user's
`jwm.portal` descriptor. Install the optional `jwm-portal-metadata_*_all.deb`
from the **same JWM release** (verify its checksum and provenance first), or
build it in a private directory from the checkout containing the matching
`portal/dist/jwm.portal`:

```bash
out=$(mktemp -d)
artifact=$(bash scripts/package-portal-metadata.sh "$out")
dpkg-deb --contents "$artifact"    # inspect without installing
sudo apt install "$artifact"     # explicit, only on the intended Debian/Ubuntu host
bash scripts/install-portal.sh    # as your session user, not with sudo
```

This metadata-only, architecture-independent package owns
`/usr/share/xdg-desktop-portal/portals/jwm.portal`. It does not install the JWM
backend or user configuration and has no maintainer scripts. The user installer
installs the backend and JWM-specific routing configuration separately. The
package does not overwrite GTK descriptors, set global session environment,
select a different desktop's backend, or disable the source picker. Do not use
`XDG_DESKTOP_PORTAL_DIR` as an installation workaround. On a broker that
already finds per-user descriptors, the package is not needed. The installer
only enforces this check for the tested broker version; other revisions and
vendor builds require their own discovery check.

This package has its own lifecycle, outside the core tarball upgrade,
rollback, or uninstall. Keep its descriptor aligned with the backend version
and remove it separately with `sudo apt remove jwm-portal-metadata` if no
longer needed. Removing the package does not remove any per-user files. Verify
routing from the JWM Wayland session, not by calling the backend directly.
A visible ScreenCast interface confirms broker export, not that the compositor
can capture or that PipeWire delivered a frame.

## Arch Linux (AUR sketch)

```pkgbuild
# Maintainer: ...
pkgname=jwm-git
pkgver=0.2.0.r0.gdeadbee
pkgrel=1
pkgdesc="Tag-based WM/compositor with built-in shell (Wayland DRM primary)"
arch=('x86_64')
url="https://github.com/<org>/jwm"
license=('MIT')
depends=('libx11' 'libxkbcommon' 'wayland' 'mesa' 'libinput' 'seatd' 'alsa-lib' 'dbus' 'cairo' 'pango' 'glib2' 'gtk4' 'libjpeg-turbo' 'python' 'xdg-utils')
optdepends=('mpv: JWM music and video playback')
makedepends=('cargo' 'git' 'clang' 'pkgconf')
provides=('jwm')
conflicts=('jwm')
source=("git+$url.git")
sha256sums=('SKIP')

pkgver() {
  cd jwm
  git describe --long --tags | sed 's/^jwm-v//;s/-/.r/;s/-/./'
}

build() {
  cd jwm
  cargo build --locked --release --bins
  cargo build --locked --release -p jwm-bridge --bins
  cargo build --locked --release --manifest-path crates/jwm_apps/Cargo.toml --target-dir target
  cargo build --locked --release --manifest-path crates/jwm_files/Cargo.toml --target-dir target
}

package() {
  cd jwm
  install -Dm755 target/release/jwm target/release/jwm-tool \
    target/release/jwm-support target/release/jwm-remote \
    target/release/jwm-bridge target/release/jwm-player \
    target/release/jwm-notes target/release/jwm-image-viewer target/release/jwm-files \
    crates/jwm_files/scripts/jwm-files-default -t "$pkgdir/usr/bin"
  install -Dm644 bridge/dist/jwm-player.desktop bridge/dist/jwm-video.desktop \
    -t "$pkgdir/usr/share/applications"
  install -Dm644 crates/jwm_apps/dist/*.desktop crates/jwm_files/data/org.jwm.Files.desktop \
    -t "$pkgdir/usr/share/applications"
  install -Dm644 jwm-wayland.desktop \
    "$pkgdir/usr/share/wayland-sessions/jwm.desktop"
  install -Dm644 jwm-x11rb.desktop jwm-xcb.desktop -t "$pkgdir/usr/share/xsessions"
  install -Dm644 LICENSE -t "$pkgdir/usr/share/licenses/$pkgname"
}
```

Publish only after a tagged release and hardware sign-off. Adjust the `url`
and dependency list to match the packaging distribution.

## Nix flake sketch

```nix
{
  description = "JWM — Wayland-first tag WM with built-in shell";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in {
      packages.${system}.default = pkgs.rustPlatform.buildRustPackage {
        pname = "jwm";
        version = "0.2.0";
        src = self;
        cargoLock.lockFile = ./Cargo.lock;
        buildInputs = with pkgs; [
          xorg.libX11 libxkbcommon wayland mesa libinput seatd alsa-lib dbus
        ];
        nativeBuildInputs = with pkgs; [ pkg-config clang ];
      };
    };
}
```

Wire session desktop files through a NixOS module once the package builds on
hydra-style CI.

## Demo

After hardware validation, replace nested/CI footage in `video-demo/` with a
short **real DRM/KMS** capture that shows: cold start, Shell Hub audio switch,
screenshot to clipboard, and a cube/expose transition — then link it from the
README.

## Optional native content suite

[Content suite packaging](content-suite.md) provides an independent deterministic
archive and user installation lifecycle for Image Viewer, Notes, Music and Video.
Its private acceptance probe executes all four supplied real applications through
installation, version switching and rollback while preserving user data and MIME
preferences.
