# Repeated Wayland candidate popups on Ubuntu 22.04

This optional fix targets the Ubuntu amd64 build of Fcitx 5.0.14-1 in a
JWM Wayland session. It requires working Pinyin input with Classic UI.
If text commits but candidates disappear after the first popup, try the
check below before installing anything.

Classic UI destroys its input popup when it hides the panel. The next
composition can reuse the same input context. The patch requests a new
popup whenever the previous one is gone, even if the context is unchanged.
The brief input method indicator can itself be the first popup.

## Build the module

Use the Fcitx 5 build dependencies for Jammy, CMake, Ninja, curl and patch.
With Jammy source repositories enabled, `sudo apt-get build-dep fcitx5`
installs the package build dependencies. Run this block in Bash from the
JWM repository root. It builds in a temporary directory and installs only
the module and launcher under your home directory.

```bash
(
  set -eu
  recipe="$PWD/packaging/fcitx5-jammy"
  dest="$HOME/.local/lib/jwm/fcitx5-5.0.14-1"
  cd "$(mktemp -d)"
  archive=fcitx5_5.0.14.orig.tar.xz
  curl -fSLO "https://archive.ubuntu.com/ubuntu/pool/universe/f/fcitx5/$archive"
  echo "051ac54dce3d7da604a8f7407aacf9b4507f7c735b376655f8aa078c3fc47e5c  $archive" | sha256sum -c -
  tar -xf "$archive"
  patch --fuzz=0 -p1 -d fcitx5-5.0.14 < "$recipe/recreate-v2-popup.patch"
  cmake -G Ninja -S fcitx5-5.0.14 -B build -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX=/usr -DCMAKE_INSTALL_LIBDIR=lib/x86_64-linux-gnu \
    -DCMAKE_SKIP_RPATH=YES -DENABLE_TEST=OFF -DENABLE_EMOJI=OFF -DENABLE_ENCHANT=OFF
  cmake --build build --target classicui --parallel 4
  install -d -m700 "$dest"
  install -s -m700 build/src/ui/classic/libclassicui.so "$dest/"
  install -m700 "$recipe/fcitx5-jwm" "$dest/"
)
```

The launcher respects any explicit `FCITX_ADDON_DIRS`. It uses the local
module only while the installed Classic UI matches the tested Ubuntu
binary's SHA-256. A changed system module automatically takes precedence.

## Enable for JWM Wayland

Use one Fcitx startup mechanism. If another service already launches Fcitx,
use the installed `fcitx5-jwm` launcher there instead of adding the units
below. The example units expect JWM's session environment in the user
service manager and `jwm-tool` in `/usr/local/bin`.

```bash
recipe=packaging/fcitx5-jammy
units="$HOME/.config/systemd/user"
mkdir -p "$units/jwm-fcitx5.service.d"
cp -n "$recipe/jwm-fcitx5.service" "$recipe/jwm-fcitx5.path" "$units/"
cp -n "$recipe/wayland-popup.conf" "$units/jwm-fcitx5.service.d/"
systemctl --user daemon-reload
systemctl --user enable --now jwm-fcitx5.path
systemctl --user restart jwm-fcitx5.service
```

To revert the override, move `wayland-popup.conf` out of the drop-in
directory, reload the user service manager and restart the service.
The original system module, input profile and dictionaries stay in place.

## Check candidate visibility

In a native Wayland text field, switch to Pinyin and wait for the indicator
to disappear. Type `nihao`, check the numbered list, then select 你好 with
Space. Without changing focus, type `zhongguo` and select 中国 by number.
Press Esc during another composition, then type `hanzi`. The panel should
close on Esc and reappear near the caret on the next keystroke. Check the
list itself on every attempt. Text can still commit with a missing panel.

The patch applies to Fcitx 5 Classic UI by CSSlayer, licensed under
LGPL-2.1-or-later. The upstream source archive includes the license.
