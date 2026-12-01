#!/usr/bin/env python3
"""Install, atomically select, roll back or remove an optional user content suite."""
import argparse
import ctypes
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import sys
import uuid

APPS = {"jwm-notes": "org.jwm.Notes.desktop", "jwm-image-viewer": "org.jwm.ImageViewer.desktop",
        "jwm-music": "org.jwm.Music.desktop", "jwm-video": "org.jwm.Video.desktop"}
PAYLOAD = {"LICENSE", "RUNTIME.md", "install.py", "share/licenses/image-MIT.txt",
           "share/licenses/gst-plugin-gtk4/LICENSE-MPL-2.0", "share/doc/jwm-content/THIRD_PARTY.md",
           "share/source/gst-plugin-gtk4.tar.gz", *(f"bin/{app}" for app in APPS),
           *(f"share/applications/{desktop}" for desktop in APPS.values())}
OPTIONAL_NOTICES = {"share/licenses/kamadak-exif-BSD-2-Clause.txt", "share/licenses/mutate_once-BSD-2-Clause.txt", "share/licenses/notes-mermaid-LICENSES.txt"}

def payload_names(names, installed=False):
    required=PAYLOAD | ({"manifest.json"} if installed else set())
    return required <= set(names) <= required | OPTIONAL_NOTICES



def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sync_directory(path):
    descriptor = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def atomic_json(path, value):
    temporary = path.with_name(f".{path.name}-{uuid.uuid4().hex}")
    try:
        with temporary.open("x") as stream:
            os.chmod(temporary, 0o600)
            json.dump(value, stream, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        sync_directory(path.parent)
    finally:
        temporary.unlink(missing_ok=True)


def load_json(path):
    if path.is_symlink() or not path.is_file() or path.stat().st_size > 1024 * 1024:
        raise ValueError(f"Invalid metadata file: {path}")
    return json.loads(path.read_text())


def version_name(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+-]{0,63}", value) or ".." in value:
        raise ValueError("Unsafe suite version")
    return value


def validate_payload(source):
    manifest = load_json(source / "manifest.json")
    version_name(manifest.get("version"))
    if type(manifest.get("format")) is not int or manifest["format"] != 1 or not payload_names(manifest.get("files", {})):
        raise ValueError("Unsupported or incomplete content suite manifest")
    for relative, expected in manifest["files"].items():
        path = source / relative
        if path.is_symlink() or not path.is_file() or digest(path) != expected:
            raise ValueError(f"Payload checksum mismatch: {relative}")
        if any((source / parent).is_symlink() for parent in path.relative_to(source).parents
               if parent != Path(".")):
            raise ValueError(f"Payload parent is a symlink: {relative}")
    return manifest


def check_version(path):
    if path.is_symlink() or not path.is_dir():
        raise ValueError(f"Missing managed version: {path}")
    receipt = load_json(path / ".installed.json")
    if type(receipt.get("format")) is not int or receipt["format"] != 1:
        raise ValueError(f"Unsupported installed receipt: {path}")
    expected = receipt.get("files", {})
    if not payload_names(expected, installed=True):
        raise ValueError(f"Invalid installed receipt: {path}")
    actual = {str(file.relative_to(path)) for file in path.rglob("*") if file.is_file() or file.is_symlink()}
    directories = {str(directory.relative_to(path)) for directory in path.rglob("*") if directory.is_dir() and not directory.is_symlink()}
    expected_directories = {str(parent) for relative in expected for parent in Path(relative).parents if parent != Path(".")}
    if actual != set(expected) | {".installed.json"} or directories != expected_directories:
        raise ValueError(f"Version has additional or missing files; preserved: {path}")
    for relative, checksum in expected.items():
        file = path / relative
        mode = 0o755 if relative.startswith("bin/") or relative == "install.py" else 0o644
        if file.is_symlink() or not file.is_file() or digest(file) != checksum or stat.S_IMODE(file.stat().st_mode) != mode:
            raise ValueError(f"Installed version changed; preserved: {file}")
    return receipt


def rename(source, destination, flags):
    libc = ctypes.CDLL(None, use_errno=True)
    operation = getattr(libc, "renameat2", None)
    if operation is None:
        raise OSError(errno.ENOSYS, "Linux renameat2 is required for managed pointer changes")
    operation.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
    operation.restype = ctypes.c_int
    if operation(-100, os.fsencode(source), -100, os.fsencode(destination), flags):
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code), str(destination))


def atomic_link(path, target, allowed):
    temporary = path.with_name(f".{path.name}-{uuid.uuid4().hex}")
    temporary.symlink_to(target)
    new = temporary.lstat()
    preserve = False
    try:
        try:
            rename(temporary, path, 1)  # RENAME_NOREPLACE
        except FileExistsError:
            rename(temporary, path, 2)  # RENAME_EXCHANGE captures the old object.
            if not temporary.is_symlink() or os.readlink(temporary) not in allowed:
                preserve = True
                try:
                    current = path.lstat()
                    ours = (current.st_dev, current.st_ino) == (new.st_dev, new.st_ino)
                except FileNotFoundError:
                    current = None
                    ours = False
                try:
                    if current is None:
                        rename(temporary, path, 1)
                    elif ours:
                        rename(temporary, path, 2)
                    else:
                        raise ValueError(f"Concurrent external pointer preserved at {temporary}")
                except OSError as error:
                    raise ValueError(f"Concurrent external pointer preserved at {temporary}: {error}") from error
                preserve = False
                raise ValueError(f"Concurrent external pointer restored: {path}")
        sync_directory(path.parent)
    finally:
        if not preserve:
            temporary.unlink(missing_ok=True)


def remove_managed_link(path, expected):
    if not path.exists() and not path.is_symlink():
        return
    quarantine = path.parent / f".jwm-remove-{uuid.uuid4().hex}"
    quarantine.mkdir(mode=0o700)
    captured = quarantine / "object"
    try:
        try:
            rename(path, captured, 1)
        except FileNotFoundError:
            return
        if not captured.is_symlink() or os.readlink(captured) != expected:
            try:
                rename(captured, path, 1)
            except FileExistsError:
                raise ValueError(f"Concurrent external choice preserved at {captured}")
            raise ValueError(f"Concurrent external choice restored: {path}")
        captured.unlink()
        sync_directory(path.parent)
    finally:
        if not captured.exists() and not captured.is_symlink():
            quarantine.rmdir()


def remove_version(path):
    quarantine = path.parent / f".jwm-remove-{uuid.uuid4().hex}"
    quarantine.mkdir(mode=0o700)
    captured = quarantine / "payload"
    try:
        try:
            rename(path, captured, 1)
        except FileNotFoundError:
            return
        try:
            check_version(captured)
        except (OSError, ValueError):
            try:
                rename(captured, path, 1)
            except FileExistsError:
                raise ValueError(f"Changed version preserved at {captured}")
            raise
        shutil.rmtree(captured)
        sync_directory(path.parent)
    finally:
        if not captured.exists() and not captured.is_symlink():
            quarantine.rmdir()


def desktop_string(text):
    return text.replace("\\", "\\\\").replace("\n", "\\n").replace("\r", "\\r").replace("\t", "\\t")


def desktop_executable(path):
    # Exec quoting is decoded after the Desktop Entry string escape layer.
    text = str(path).replace("%", "%%")
    for character in ("\\", '"', "`", "$"):
        text = text.replace(character, "\\" + character)
    return desktop_string('"' + text + '"')


def install_version(source, state, manifest):
    version = manifest["version"]
    destination = state / "versions" / version
    if destination.exists() or destination.is_symlink():
        check_version(destination)
        if load_json(destination / "manifest.json") != manifest:
            raise ValueError("Version name already exists with different content")
        return
    temporary = state / "versions" / f".stage-{uuid.uuid4().hex}"
    temporary.mkdir(mode=0o700)
    try:
        for relative in sorted(set(manifest["files"]) | {"manifest.json"}):
            target = temporary / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source / relative, target)
            os.chmod(target, 0o755 if relative.startswith("bin/") or relative == "install.py" else 0o644)
        # Recheck the staged bytes against the originally admitted manifest.
        # A source modified between admission and copy cannot become a receipt.
        if load_json(temporary / "manifest.json") != manifest:
            raise ValueError("Source manifest changed while staging")
        for relative, expected_hash in manifest["files"].items():
            if digest(temporary / relative) != expected_hash:
                raise ValueError(f"Source payload changed while staging: {relative}")
        for app, desktop in APPS.items():
            path = temporary / "share/applications" / desktop
            lines = path.read_text().splitlines()
            executable = state / "current/bin" / app
            rewritten = []
            for line in lines:
                if line.startswith("Exec="):
                    fields = line[5:].split(maxsplit=1)
                    suffix = " " + fields[1] if len(fields) == 2 else ""
                    line = "Exec=" + desktop_executable(executable) + suffix
                elif line.startswith("TryExec="):
                    line = "TryExec=" + desktop_string(str(executable))
                rewritten.append(line)
            path.write_text("\n".join(rewritten) + "\n")
        expected = {relative: digest(temporary / relative) for relative in set(manifest["files"]) | {"manifest.json"}}
        atomic_json(temporary / ".installed.json", {"format": 1, "files": expected})
        for relative in expected:
            with (temporary / relative).open("rb") as stream:
                os.fsync(stream.fileno())
        for directory in sorted((path for path in temporary.rglob("*") if path.is_dir()), reverse=True):
            sync_directory(directory)
        sync_directory(temporary)
        rename(temporary, destination, 1)  # RENAME_NOREPLACE preserves a new external directory.
        sync_directory(destination.parent)
    finally:
        if temporary.exists():
            shutil.rmtree(temporary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("install", "rollback", "uninstall", "status"))
    parser.add_argument("source", nargs="?", type=Path, help="Extracted suite; defaults beside this bundled installer")
    args = parser.parse_args()
    home = Path.home()
    data = Path(os.environ.get("XDG_DATA_HOME", home / ".local/share")).absolute()
    state = data / "jwm/content-suite"
    bin_directory = (home / ".local/bin").absolute()
    applications = data / "applications"
    if state.is_symlink():
        raise ValueError("Suite state directory is a symlink")
    state.mkdir(parents=True, exist_ok=True)
    versions = state / "versions"
    if versions.is_symlink():
        raise ValueError("Suite versions directory is a symlink")
    versions.mkdir(exist_ok=True)
    lock = os.open(state / ".lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        receipt_path = state / "installation.json"
        managed = receipt_path.exists() or receipt_path.is_symlink()
        receipt = load_json(receipt_path) if managed else {"format": 1, "versions": [], "links": {}}
        if (type(receipt.get("format")) is not int or receipt["format"] != 1
                or not isinstance(receipt.get("versions"), list) or not isinstance(receipt.get("links"), dict)):
            raise ValueError("Unsupported user installation receipt")
        links = {}
        for app, desktop in APPS.items():
            for destination, payload in ((bin_directory / app, "bin/" + app),
                                         (applications / desktop, "share/applications/" + desktop)):
                links[str(destination)] = os.path.relpath(state / "current" / payload, destination.parent)
        if managed and receipt["links"] != links:
            raise ValueError("Installation paths changed; use its original HOME and XDG_DATA_HOME")
        for name in receipt["versions"]:
            version_name(name)
        for pointer in ("current", "previous"):
            path = state / pointer
            if path.exists() or path.is_symlink():
                if not path.is_symlink() or os.readlink(path) not in ["versions/" + name for name in receipt["versions"]]:
                    raise ValueError(f"Unmanaged suite pointer: {path}")
        allowed = {"versions/" + name for name in receipt["versions"]}
        current = os.readlink(state / "current") if (state / "current").is_symlink() else None
        if args.action == "status":
            print(json.dumps({"current": current, "versions": receipt["versions"]}))
            return
        for path, target in links.items():
            destination = Path(path)
            if destination.exists() or destination.is_symlink():
                if not managed or not destination.is_symlink() or os.readlink(destination) != target:
                    raise ValueError(f"Existing destination preserved: {destination}")
        if args.action == "install":
            source = (args.source or Path(__file__).parent).resolve()
            manifest = validate_payload(source)
            install_version(source, state, manifest)
            version = manifest["version"]
            receipt["versions"] = sorted(set(receipt["versions"]) | {version})
            receipt["links"] = links
            allowed = {"versions/" + name for name in receipt["versions"]}
            # Prepare recoverable ownership before creating links. Interrupted
            # first installs can be retried or removed with this same installer.
            atomic_json(receipt_path, receipt)
            for path, target in links.items():
                destination = Path(path)
                destination.parent.mkdir(parents=True, exist_ok=True)
                if not destination.is_symlink():
                    destination.symlink_to(target)
                    sync_directory(destination.parent)
            if current and current != "versions/" + version:
                atomic_link(state / "previous", current, allowed)
            atomic_link(state / "current", "versions/" + version, allowed)
        elif args.action == "rollback":
            previous = state / "previous"
            if not previous.is_symlink() or not current or os.readlink(previous) == current:
                raise ValueError("No different previous version is available")
            target = os.readlink(previous)
            check_version(state / target)
            atomic_link(state / "current", target, allowed)
            atomic_link(previous, current, allowed)
        else:
            for version in receipt["versions"]:
                if (versions / version).exists() or (versions / version).is_symlink():
                    check_version(versions / version)
            for path, expected in links.items():
                remove_managed_link(Path(path), expected)
            for pointer in ("current", "previous"):
                path = state / pointer
                if path.is_symlink():
                    remove_managed_link(path, os.readlink(path))
            for version in receipt["versions"]:
                if (versions / version).exists():
                    remove_version(versions / version)
            receipt_path.unlink(missing_ok=True)
            sync_directory(state)
        print(json.dumps({"action": args.action, "state": str(state),
                          "current": os.readlink(state / "current") if (state / "current").is_symlink() else None}))
    finally:
        os.close(lock)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"content-suite installation failed: {error}", file=sys.stderr)
        sys.exit(1)
