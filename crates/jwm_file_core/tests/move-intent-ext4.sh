#!/usr/bin/env bash
# Restrict device operations to two newly allocated images on a disposable hosted runner.
set -euo pipefail
export LC_ALL=C
if [[ ${GITHUB_ACTIONS:-} != true || ${RUNNER_ENVIRONMENT:-} != github-hosted || $EUID == 0 ]]; then
  echo 'The ext4 move fixture requires an unprivileged GitHub-hosted runner.' >&2
  exit 1
fi
for tool in sudo mkfs.ext4 mount umount losetup findmnt truncate; do
  command -v "$tool" >/dev/null
done
sudo -n true

root=$(mktemp -d /tmp/jwm-move-volumes.XXXXXXXX)
src_loop=
dst_loop=
cleanup() {
  local rc=$?
  trap - EXIT
  set +e
  if [[ -n $dst_loop ]] && findmnt -rn -M "$root/target" -S "$dst_loop" >/dev/null; then
    sudo -n umount -- "$root/target" || rc=1
  fi
  if [[ -n $src_loop ]] && findmnt -rn -M "$root/source" -S "$src_loop" >/dev/null; then
    sudo -n umount -- "$root/source" || rc=1
  fi
  if [[ -n $dst_loop && $(sudo -n losetup --list --noheadings --output BACK-FILE "$dst_loop") == "$root/target.ext4" ]]; then
    sudo -n losetup -d -- "$dst_loop" || rc=1
  fi
  if [[ -n $src_loop && $(sudo -n losetup --list --noheadings --output BACK-FILE "$src_loop") == "$root/source.ext4" ]]; then
    sudo -n losetup -d -- "$src_loop" || rc=1
  fi
  rmdir -- "$root/source" "$root/target" || rc=1
  rm -f -- "$root/source.ext4" "$root/target.ext4" "$root/witness" || rc=1
  rmdir -- "$root" || rc=1
  exit "$rc"
}
trap cleanup EXIT
mkdir -- "$root/source" "$root/target"
for name in source target; do
  image="$root/$name.ext4"
  truncate -s 64M -- "$image"
  mkfs.ext4 -q -F "$image"
done
src_loop=$(sudo -n losetup --find --show -- "$root/source.ext4")
dst_loop=$(sudo -n losetup --find --show -- "$root/target.ext4")
[[ $src_loop =~ ^/dev/loop[0-9]+$ && $dst_loop =~ ^/dev/loop[0-9]+$ && $src_loop != "$dst_loop" ]]
[[ $(sudo -n losetup --list --noheadings --output BACK-FILE "$src_loop") == "$root/source.ext4" ]]
[[ $(sudo -n losetup --list --noheadings --output BACK-FILE "$dst_loop") == "$root/target.ext4" ]]

attach() {
  local device=$1 path=$2
  sudo -n mount -t ext4 -o nodev,nosuid,noexec -- "$device" "$path"
  [[ $(findmnt -rn -M "$path" -o SOURCE,FSTYPE) == "$device ext4" ]]
}
phase() {
  JWM_FILES_EXT4_FIXTURE="$root" JWM_FILES_EXT4_PHASE="$1" \
    cargo test --locked --test move_intent_ext4 -- move_intent_across_ext4_volume_lifecycle --exact --ignored
}
attach "$src_loop" "$root/source"
attach "$dst_loop" "$root/target"
sudo -n chown -- "$(id -u):$(id -g)" "$root/source" "$root/target"
[[ $(stat -c %d "$root/source") != "$(stat -c %d "$root/target")" ]]
phase prepare
sudo -n umount -- "$root/target"
if findmnt -rn -M "$root/target" >/dev/null; then
  echo 'Fixture target did not unmount.' >&2
  exit 1
fi
phase offline
sudo -n umount -- "$root/source"
if findmnt -rn -M "$root/source" >/dev/null; then
  echo 'Fixture source did not unmount.' >&2
  exit 1
fi
attach "$src_loop" "$root/source"
attach "$dst_loop" "$root/target"
phase reconnected
printf '%s\n' 'JWM Files ext4 move intents: two block images, offline inventory, separate-process comparison after both remounts'
