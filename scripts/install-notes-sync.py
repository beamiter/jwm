#!/usr/bin/env python3
"""Opt-in, current-user install of a matched Notes SSH preview/helper pair.

No SSH connection, identity provisioning, desktop default or notebook mutation.
The active directory is switched only after both binaries have been published.
"""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent
BINARIES = ("jwm-notes-sync-lock", "jwm-notes-sync-preview")
RELEASE = re.compile(r"release-[0-9a-f]{64}")


def checked_dir(path):
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o022:
        raise ValueError(f"Expected a user-owned non-writable-by-others directory: {path}")


def digest_pair(directory):
    """Verify both files; derive the release ID from their ordered contents."""
    digest = hashlib.sha256()
    for name in BINARIES:
        file = directory / name
        before = file.lstat()
        if (not stat.S_ISREG(before.st_mode) or not before.st_mode & stat.S_IXUSR
                or before.st_uid != os.geteuid() or before.st_mode & 0o022):
            raise ValueError("Notes sync binary is not a private regular executable")
        with file.open("rb") as stream:
            actual = os.fstat(stream.fileno())
            if (actual.st_dev, actual.st_ino) != (before.st_dev, before.st_ino):
                raise ValueError("Notes sync binary was replaced")
            digest.update(name.encode("ascii") + b"\0")
            digest.update(hashlib.file_digest(stream, "sha256").digest())
    return "release-" + digest.hexdigest()


def fsync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def install_pair(build, base):
    # Only this explicit installer creates the dedicated directory. Never
    # replace a pre-existing symlink or non-managed current entry.
    base.mkdir(mode=0o700, parents=True, exist_ok=True)
    checked_dir(base)
    fd = os.open(base / ".install.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "r+b") as lock:
        info = os.fstat(lock.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                or info.st_nlink != 1 or info.st_mode & 0o077):
            raise ValueError("Unsafe Notes sync install lock")
        fcntl.flock(lock, fcntl.LOCK_EX)
        current = base / "current"
        if current.is_symlink():
            old = os.readlink(current)
            if not RELEASE.fullmatch(old):
                raise ValueError("Refusing to replace an unmanaged current link")
            checked_dir(base / old)
            if digest_pair(base / old) != old:
                raise ValueError("Current Notes sync release does not match its identity")
        elif current.exists():
            raise ValueError("Refusing to replace an unmanaged current entry")

        # Stage on the same filesystem. The release contains both files;
        # current_exe() in the preview resolves its matching sibling even
        # when a newer current is activated while a preview is running.
        with tempfile.TemporaryDirectory(prefix=".stage-", dir=base) as temporary:
            stage = Path(temporary)
            for name in BINARIES:
                source = build / name
                if not source.is_file() or source.is_symlink():
                    raise ValueError(f"Missing or unsafe built binary: {name}")
                output = stage / name
                shutil.copyfile(source, output)
                output.chmod(0o700)
                with output.open("rb") as stream:
                    os.fsync(stream.fileno())
            release = digest_pair(stage)
            destination = base / release
            if destination.exists() or destination.is_symlink():
                checked_dir(destination)
                if digest_pair(destination) != release:
                    raise ValueError("Existing release does not match its identity")
            else:
                # Move a subdirectory instead of the TemporaryDirectory root:
                # its context manager can then clean up normally.
                payload = stage / "payload"
                payload.mkdir(mode=0o700)
                for name in BINARIES:
                    (stage / name).rename(payload / name)
                fsync_directory(payload)
                payload.rename(destination)
                fsync_directory(base)
            pending = stage / "current"
            pending.symlink_to(release)
            os.replace(pending, current)
            fsync_directory(base)
        return current


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--debug", action="store_true", help="use the Cargo debug profile")
    args = parser.parse_args()
    # HOME is the caller's explicit current-user install scope. No sudo or
    # changes to PATH/SSH configuration/desktop application defaults.
    home = Path.home()
    if not home.is_absolute() or home == Path("/"):
        parser.error("A valid current-user HOME is required")
    target_parent = ROOT / "target" / "notes-sync-install"
    target_parent.mkdir(parents=True, exist_ok=True)
    # A concurrent build of another source revision must not replace either
    # binary between this build's completion and the matched pair copy.
    with tempfile.TemporaryDirectory(prefix="build-", dir=target_parent) as temporary:
        target = Path(temporary)
        command = [
            "cargo", "build", "--locked", "--manifest-path",
            str(ROOT / "crates/jwm_knowledge/Cargo.toml"),
            "--target-dir", str(target), "--features", "local",
        ]
        for name in BINARIES:
            command.extend(["--bin", name])
        if not args.debug:
            command.append("--release")
        subprocess.run(command, cwd=ROOT, check=True)
        current = install_pair(target / ("debug" if args.debug else "release"),
                               home / ".local/lib/jwm/notes-sync")
    print(f"Local preview: {current / BINARIES[1]}")
    print(f"Remote helper: {current / BINARIES[0]}")
    print("Read-only preview only. Provision trusted pair configuration independently.")


if __name__ == "__main__":
    main()
