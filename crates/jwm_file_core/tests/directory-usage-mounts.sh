#!/usr/bin/env bash
# Scope every mount and cleanup operation to a freshly allocated private fixture.
set -euo pipefail
umask 077
export LC_ALL=C
for tool in sudo mount umount findmnt stat python3 cargo; do
    command -v "$tool" >/dev/null
done
sudo -n true
manifest=$(cd -- "$(dirname -- "$0")/.." && pwd)/Cargo.toml
fixture=$(mktemp -d /tmp/jwm-directory-usage-mounts.XXXXXXXX)
bind="$fixture/selected/bind"
tmpfs="$fixture/selected/tmpfs"
source="jwm-directory-usage-$(basename -- "$fixture")"
bind_id=
tmpfs_id=
cleanup() {
    local result=$? path expected actual
    trap - EXIT
    for path in "$tmpfs" "$bind"; do
        if ! findmnt -rn -M "$path" >/dev/null; then continue; fi
        if [[ $path == "$tmpfs" ]]; then
            expected=$tmpfs_id
            [[ $(findmnt -rn -M "$path" -o SOURCE,FSTYPE) == "$source tmpfs" ]] || exit 1
        else
            expected=$bind_id
            [[ $(stat -c '%d:%i' "$path") == "$(stat -c '%d:%i' "$fixture/outside")" ]] || exit 1
        fi
        actual=$(findmnt -rn -M "$path" -o ID)
        if [[ -n $expected && $actual != "$expected" ]] || ! sudo -n umount -- "$path"; then
            printf 'Retained mounted usage fixture at %s\n' "$fixture" >&2
            exit 1
        fi
    done
    python3 - "$fixture" <<'PY'
from pathlib import Path
import shutil
import sys
root = Path(sys.argv[1])
assert root.parent == Path("/tmp") and root.name.startswith("jwm-directory-usage-mounts.")
shutil.rmtree(root)
PY
    exit "$result"
}
trap cleanup EXIT
mkdir -- "$fixture/selected" "$fixture/outside" "$bind" "$tmpfs"
sudo -n mount --bind -- "$fixture/outside" "$bind"
bind_id=$(findmnt -rn -M "$bind" -o ID)
[[ $bind_id =~ ^[0-9]+$ ]]
[[ $(stat -c '%d:%i' "$bind") == "$(stat -c '%d:%i' "$fixture/outside")" ]]
sudo -n mount -t tmpfs -o "size=1m,mode=0700,uid=$(id -u),gid=$(id -g),nodev,nosuid,noexec" \
    -- "$source" "$tmpfs"
tmpfs_id=$(findmnt -rn -M "$tmpfs" -o ID)
[[ $tmpfs_id =~ ^[0-9]+$ && $tmpfs_id != "$bind_id" ]]
[[ $(findmnt -rn -M "$tmpfs" -o SOURCE,FSTYPE) == "$source tmpfs" ]]
[[ $(stat -c %d "$fixture/selected") != "$(stat -c %d "$tmpfs")" ]]
JWM_DIRECTORY_USAGE_MOUNT_FIXTURE="$fixture" \
    cargo test --locked --manifest-path "$manifest" --test directory_usage_mounts \
    directory_usage_excludes_nested_bind_and_distinct_device_mounts -- --exact --ignored --nocapture
