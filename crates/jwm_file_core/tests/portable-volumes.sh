#!/usr/bin/env bash
# Exercise only new disposable filesystem images. Never format an existing device.
set -euo pipefail
umask 077
for tool in sudo mkfs.vfat mkfs.exfat mount umount findmnt truncate python3 timeout; do
  command -v "$tool" >/dev/null
done
sudo -n true
manifest=$(cd -- "$(dirname -- "$0")/.." && pwd)/Cargo.toml
fixture=$(mktemp -d /tmp/jwm-files-portable-volumes.XXXXXXXX)
mkdir -- "$fixture/mount"
cleanup() {
  local result=$?
  trap - EXIT
  if findmnt -rn -M "$fixture/mount" >/dev/null; then
    if ! sudo -n umount -- "$fixture/mount"; then
      printf 'Retained mounted test fixture at %s\n' "$fixture" >&2
      exit 1
    fi
  fi
  python3 - "$fixture" <<'PY'
import pathlib
import sys
root = pathlib.Path(sys.argv[1])
(root / "mount").rmdir()
(root / "volume.img").unlink(missing_ok=True)
root.rmdir()
PY
  exit "$result"
}
trap cleanup EXIT
for filesystem in vfat exfat; do
  truncate -s 64M -- "$fixture/volume.img"
  "mkfs.$filesystem" "$fixture/volume.img" >/dev/null
  options="loop,nodev,nosuid,noexec,uid=$(id -u),gid=$(id -g),fmask=0177,dmask=0077"
  if [[ $filesystem == vfat ]]; then
    options+=,utf8
  fi
  sudo -n mount -t "$filesystem" -o "$options" -- "$fixture/volume.img" "$fixture/mount"
  [[ $(findmnt -rn -M "$fixture/mount" -o FSTYPE) == "$filesystem" ]]
  JWM_FILE_PORTABLE_DESTINATION="$fixture/mount" \
    timeout 90s cargo test --locked --manifest-path "$manifest" \
      copy::portable::tests::portable_volume_copies_files_and_folders_without_overwrite \
      -- --exact --ignored --nocapture
  JWM_FILE_PORTABLE_DESTINATION="$fixture/mount" \
    timeout 90s cargo test --locked --manifest-path "$manifest" --test trash_volume \
      portable_volume_trash_moves_lists_and_restores_exact_unicode_name \
      -- --exact --ignored --nocapture
  sudo -n umount -- "$fixture/mount"
  printf 'JWM Files %s: verified copy, move, Trash and restore on a disposable volume\n' "$filesystem"
done
