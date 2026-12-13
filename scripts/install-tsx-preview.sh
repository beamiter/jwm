#!/usr/bin/env bash
# Install the launcher only; never installs or executes project dependencies.
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
[[ $# == 0 ]] || { echo 'Usage: bash scripts/install-tsx-preview.sh' >&2; exit 2; }
# Validate first; do not follow .local/bin symlinks or repair permissions.
bin=$(python3 - <<'PY_INSTALL'
import os
import stat
from pathlib import Path

try:
    home = Path(os.environ["HOME"])
    if not home.is_absolute():
        raise ValueError("HOME must be absolute")
    home = home.resolve(strict=True)
    bin_dir = home / ".local/bin"
    if "\n" in str(bin_dir):
        raise ValueError("installation directory cannot contain a newline")
    for directory in (home, home / ".local", bin_dir):
        if directory != home:
            try:
                directory.mkdir(mode=0o755)
            except FileExistsError:
                pass
        info = directory.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o022:
            raise ValueError(f"unsafe installation directory: {directory}")
    launcher = bin_dir / "jwm-tsx-preview"
    try:
        info = launcher.lstat()
    except FileNotFoundError:
        pass
    else:
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o022:
            raise ValueError(f"unsafe existing launcher: {launcher}")
except (KeyError, OSError, RuntimeError, ValueError) as error:
    raise SystemExit(f"Cannot install TSX preview: {error}; no launcher replaced.")
print(bin_dir)
PY_INSTALL
)
temporary=$(mktemp "$bin/.jwm-tsx-preview.XXXXXXXX")
trap 'rm -f -- "$temporary"' EXIT
install -m755 "$ROOT/scripts/jwm-tsx-preview.mjs" "$temporary"
mv -fT -- "$temporary" "$bin/jwm-tsx-preview"
printf 'Installed %s/jwm-tsx-preview. Requires Node and project-local Vite/React; installs nothing else.\n' "$bin"
