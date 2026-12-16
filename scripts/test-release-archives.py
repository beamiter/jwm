#!/usr/bin/env python3
"""Exercise actual release archives in an isolated destination, without root."""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import struct
import subprocess
import sys
import tarfile
import tempfile
import time


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            value.update(block)
    return value.hexdigest()


def verify_installation(bundle, version, destination):
    """Check bytes and links after both installation and rollback."""
    current = destination / "usr/local/lib/jwm/current"
    assert current.is_symlink() and not os.readlink(current).startswith("/")
    assert current.resolve() == destination / f"usr/local/lib/jwm/versions/{version}"
    payload = bundle / f"payload/usr/local/lib/jwm/versions/{version}"
    hashes, elf, stable_paths = {}, {}, []
    for line in (bundle / "release-manifest.tsv").read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        kind, name, version_path, stable_path, mode = line.split("\t")
        if stable_path != "-":
            stable = destination / stable_path
            assert stable.is_symlink() and not os.readlink(stable).startswith("/"), stable_path
            assert stable.resolve() == (current / version_path).resolve(), stable_path
            stable_paths.append(stable_path)
        if kind in ("built", "repo-file"):
            source = payload / version_path
            installed = current / version_path
            assert installed.is_file() and not installed.is_symlink(), version_path
            hashes[name] = digest(installed)
            assert hashes[name] == digest(source), name
            assert installed.stat().st_mode & 0o7777 == int(mode, 8), name
            if kind == "built":
                with installed.open("rb") as executable:
                    header = executable.read(20)
                assert len(header) == 20 and header[:4] == b"\x7fELF", name
                assert header[4] in (1, 2) and header[5] in (1, 2) and header[6] == 1, name
                byte_order = "<" if header[5] == 1 else ">"
                executable_type, machine = struct.unpack(byte_order + "HH", header[16:20])
                assert executable_type in (2, 3) and machine != 0, name
                elf[name] = {"class": 32 if header[4] == 1 else 64, "machine": machine}
        elif kind == "repo-tree":
            source = payload / version_path
            installed = current / version_path
            assert installed.is_dir() and not installed.is_symlink(), version_path
            expected_files = {p.relative_to(source) for p in source.rglob("*") if p.is_file()}
            actual_files = {p.relative_to(installed) for p in installed.rglob("*") if p.is_file()}
            assert expected_files == actual_files, version_path
            for relative in sorted(expected_files):
                path = installed / relative
                assert not path.is_symlink() and path.stat().st_mode & 0o7777 == int(mode, 8), str(path)
                key = str(PurePosixPath(version_path) / relative)
                hashes[key] = digest(path)
                assert hashes[key] == digest(source / relative), key
    for directory in [current.resolve(), *(p for p in current.rglob("*") if p.is_dir())]:
        assert not directory.is_symlink() and directory.stat().st_mode & 0o7777 == 0o755, str(directory)
    return {"sha256": hashes, "elf": elf, "stable_paths": stable_paths}


def verify_files_default(destination, stable_paths, work, run):
    app_id = "org.jwm.Files.desktop"
    previous = "org.jwm.ReleaseTestFolder.desktop"
    files_paths = {
        "usr/local/bin/jwm-files",
        "usr/local/bin/jwm-files-default",
        f"usr/local/share/applications/{app_id}",
    }
    installed = files_paths.intersection(stable_paths)
    if not installed:
        return {"status": "not packaged"}
    assert installed == files_paths, f"incomplete Files payload: {files_paths - installed}"

    prefix = destination / "usr/local"
    # The additional launcher is not a folder handler. Older archives without it
    # remain valid, but a packaged launcher must not claim a default association.
    knowledge_id = "org.jwm.Files.Knowledge.desktop"
    knowledge_path = f"usr/local/share/applications/{knowledge_id}"
    if knowledge_path in stable_paths:
        shortcut = (prefix / "share/applications" / knowledge_id).read_text(encoding="utf-8")
        assert "Exec=jwm-files --knowledge" in shortcut.splitlines()
        assert not any(line.startswith(("MimeType=", "DBusActivatable=")) for line in shortcut.splitlines())
    profile = work / "files-default"
    for name in ("config", "data/applications", "system-config", "system-data", "state", "cache", "runtime"):
        (profile / name).mkdir(mode=0o700, parents=True)
    system_mime = Path("/usr/share/mime")
    if system_mime.is_dir():
        (profile / "system-data/mime").symlink_to(system_mime, target_is_directory=True)
    (profile / "data/applications" / previous).write_text(
        "[Desktop Entry]\nType=Application\nName=Release test folder handler\n"
        "Exec=/bin/true %f\nMimeType=inode/directory;\n",
        encoding="utf-8",
    )
    generic = profile / "config/mimeapps.list"
    generic_before = f"[Default Applications]\ninode/directory={previous};\n".encode()
    generic.write_bytes(generic_before)
    scope = profile / "config/jwm-mimeapps.list"
    scope_before = b"# Before installation smoke\n\n" + generic_before
    scope.write_bytes(scope_before)
    scope.chmod(0o640)
    env = {
        "HOME": str(profile),
        "PATH": os.pathsep.join((str(prefix / "bin"), os.defpath)),
        "XDG_CONFIG_HOME": str(profile / "config"),
        "XDG_CONFIG_DIRS": str(profile / "system-config"),
        "XDG_DATA_HOME": str(profile / "data"),
        "XDG_DATA_DIRS": os.pathsep.join((str(prefix / "share"), str(profile / "system-data"))),
        "XDG_STATE_HOME": str(profile / "state"),
        "XDG_CACHE_HOME": str(profile / "cache"),
        "XDG_RUNTIME_DIR": str(profile / "runtime"),
        "XDG_CURRENT_DESKTOP": "JWM",
        "DBUS_SESSION_BUS_ADDRESS": f"unix:path={profile / 'no-session-bus'}",
        "GIO_USE_VFS": "local",
        "LC_ALL": "C.UTF-8",
    }
    helper = prefix / "bin/jwm-files-default"

    def assert_default(expected, desktop="JWM"):
        output = run("gio", "mime", "inode/directory", env={**env, "XDG_CURRENT_DESKTOP": desktop}, timeout=15)
        assert output.partition("\n")[0].endswith(": " + expected), output

    assert_default(previous)
    enabled = json.loads(run(helper, "enable-jwm-session", "--json", env=env, timeout=15))
    assert enabled.get("session_default") is True and enabled["effective_default"] == app_id, enabled
    assert scope.read_bytes() == scope_before.replace(
        f"inode/directory={previous};".encode(), f"inode/directory={app_id};{previous};".encode()
    )
    assert generic.read_bytes() == generic_before
    assert not (profile / "data/dbus-1/services/org.freedesktop.FileManager1.service").exists()
    assert_default(app_id)
    assert_default(previous, desktop="GNOME")

    disabled = json.loads(run(helper, "disable", "--json", env=env, timeout=15))
    assert disabled["effective_default"] == previous, disabled
    assert scope.read_bytes() == scope_before and scope.stat().st_mode & 0o777 == 0o640
    assert generic.read_bytes() == generic_before
    assert_default(previous)
    print("PASS: staged Files launcher enabled and restored the JWM-only folder default", flush=True)
    return {"status": "passed", "enabled": app_id, "restored": previous}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archives", type=Path, nargs="+")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--require-files-default", action="store_true",
                        help="require JWM Files in the newest archive")
    parser.add_argument("--require-files-session", action="store_true",
                        help="also start the newest archive in a private JWM X11 session")
    args = parser.parse_args()
    report = {"status": "running", "installations": [], "commands": []}

    def run(*argv, cwd=None, env=None, timeout=None):
        print("+", *map(str, argv), flush=True)
        # File operations can wait on the host filesystem journal. Do not kill
        # an in-progress installer transaction merely because storage is slow;
        # runtime smoke commands below have their own bounded timeout.
        started = time.monotonic()
        result = subprocess.run(list(map(str, argv)), cwd=cwd, env=env, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
        report["commands"].append({"argv": list(map(str, argv)),
                                   "elapsed_seconds": round(time.monotonic() - started, 3),
                                   "returncode": result.returncode})
        print(result.stdout, end="", flush=True)
        result.check_returncode()
        return result.stdout

    with tempfile.TemporaryDirectory(prefix="jwm-release-acceptance-") as directory:
        work = Path(directory)
        destination = work / "system"
        original = destination / "usr/local/bin/jwm"
        original.parent.mkdir(parents=True)
        original.write_text("pre-existing installation\n")
        config = destination / "home/test/.config/jwm/config_x11.toml"
        config.parent.mkdir(parents=True)
        config.write_text('[status_bar]\nname = "custom_bar"\n')
        config_before = config.read_bytes()
        bundles = []
        stable_paths = set()
        for index, archive in enumerate(args.archives):
            archive = archive.resolve()
            run("sha256sum", "-c", archive.name + ".sha256", cwd=archive.parent)
            extraction = work / f"archive-{index}"
            extraction.mkdir()
            with tarfile.open(archive) as source:
                for member in source.getmembers():
                    path = PurePosixPath(member.name)
                    if path.is_absolute() or ".." in path.parts or not (member.isfile() or member.isdir()):
                        raise ValueError(f"unsafe archive member: {member.name}")
                source.extractall(extraction)
            entries = list(extraction.iterdir())
            assert len(entries) == 1 and entries[0].is_dir()
            bundle = entries[0]
            version = (bundle / "VERSION").read_text().strip()
            assert re.fullmatch(r"[0-9A-Za-z][0-9A-Za-z._+-]{0,127}", version) and ".." not in version
            bundles.append((bundle, version))
            run("bash", bundle / "install-release.sh", "install", "--destdir", destination, "--replace")
            verified = verify_installation(bundle, version, destination)
            stable_paths.update(verified["stable_paths"])
            helper = destination / "usr/local/bin/jwm-toggle-sidebar-mode"
            if "usr/local/bin/jwm-toggle-sidebar-mode" in verified["stable_paths"]:
                assert "Toggle shared sidebars" in run(helper, "--help", timeout=15)
            assert config.read_bytes() == config_before
            assert "protocol 1" in run(destination / "usr/local/bin/jwm-shell", "--version", timeout=15)
            report["installations"].append({"archive": str(archive), "archive_sha256": digest(archive),
                                             "version": version, **verified})
        # The newest archive is the release under test. Older inputs can be
        # used as installation and rollback baselines without running their helpers.
        latest = report["installations"][-1]
        latest["files_default"] = verify_files_default(destination, latest["stable_paths"], work, run)
        if (args.require_files_default or args.require_files_session) and latest["files_default"]["status"] != "passed":
            raise RuntimeError("The newest archive must package JWM Files")
        if args.require_files_session:
            session_smoke = Path(__file__).resolve().with_name("test-files-jwm-session-x11.py")
            run(sys.executable, session_smoke, "--prefix", destination / "usr/local")
            latest["files_session"] = {"status": "passed", "backend": "x11rb"}
        if len(bundles) > 1:
            run("bash", bundles[-1][0] / "install-release.sh", "rollback", "--destdir", destination)
            report["rollback"] = {"version": bundles[-2][1],
                                  **verify_installation(*bundles[-2], destination)}
            assert config.read_bytes() == config_before
        run("bash", bundles[-1][0] / "install-release.sh", "uninstall", "--all", "--destdir", destination)
        assert original.is_file() and not original.is_symlink()
        assert original.read_text() == "pre-existing installation\n"
        assert config.read_bytes() == config_before
        for stable_path in stable_paths - {"usr/local/bin/jwm"}:
            path = destination / stable_path
            assert not path.exists() and not path.is_symlink(), stable_path
        assert not (destination / "usr/local/lib/jwm").exists()
    report.update(status="passed", config_preserved=True, original_installation_restored=True)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(mode="w", dir=args.output.parent, delete=False) as target:
        target.write(json.dumps(report, indent=2) + "\n")
        target.flush()
        os.fsync(target.fileno())
        temporary = target.name
    os.replace(temporary, args.output)
    directory = os.open(args.output.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)
    print("PASS: actual release installation, upgrade, rollback, uninstall and preservation")


if __name__ == "__main__":
    main()
