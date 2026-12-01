#!/usr/bin/env python3
"""Verify optional content archives and user lifecycle using supplied real binaries."""
import argparse
import ctypes
import ctypes.util
import contextlib
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import signal
import re
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import wave

ROOT = Path(__file__).resolve().parents[1]
APPS = ("jwm-notes", "jwm-image-viewer", "jwm-music", "jwm-video")


def cleanup_private_portals(env, runtime, report):
    stopped = set()
    listed = subprocess.run(["dbus-send", "--session", "--print-reply", "--dest=org.freedesktop.DBus",
                             "/org/freedesktop/DBus", "org.freedesktop.DBus.ListNames"], env=env, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=3)
    names = sorted(name for name in re.findall(r'string "([^" ]+)"', listed.stdout)
                   if name.startswith(("org.freedesktop.portal.", "org.freedesktop.impl.portal.", "org.gtk.vfs.")))
    for name in names:
        result = subprocess.run(["dbus-send", "--session", "--print-reply", "--dest=org.freedesktop.DBus",
                                 "/org/freedesktop/DBus", "org.freedesktop.DBus.GetConnectionUnixProcessID", "string:" + name],
                                env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=3)
        found = re.search(r"uint32 (\d+)", result.stdout)
        if not found:
            continue
        pid = int(found.group(1))
        if pid in stopped:
            continue
        try:
            if Path(f"/proc/{pid}").stat().st_uid != os.getuid():
                raise RuntimeError("Private portal owner has an unexpected UID")
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            continue
        except FileNotFoundError:
            continue
        stopped.add(pid)
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and any(Path(f"/proc/{pid}").exists() for pid in stopped):
        time.sleep(.02)
    for name in ("doc", "gvfs"):
        mount = runtime / name
        if os.path.ismount(mount):
            unmount = shutil.which("fusermount3") or shutil.which("fusermount")
            if not unmount:
                raise RuntimeError("Private service mount requires fusermount for cleanup")
            result = subprocess.run([unmount, "-u", str(mount)], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            if result.returncode and os.path.ismount(mount):
                subprocess.run([unmount, "-u", "-z", str(mount)], env=env, check=True)
        if os.path.ismount(mount):
            raise RuntimeError(f"Private service mount remained active: {mount}")
    report["private_portal_cleanup"] = {"stopped_owned_bus_pids": sorted(stopped),
                                         "document_mount_active": False, "gvfs_mount_active": False}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--build-profile", default="local-acceptance-supplied-binaries")
    parser.add_argument("--upgrade-binary-dir", type=Path,
                        help="Override upgrade binaries present in this directory; at least one must differ")
    parser.add_argument("--legacy-music-library", type=Path,
                        help="Baseline real music-library CLI used to seed and verify the rollback catalog")
    parser.add_argument("--require-music-playback-table", action="store_true",
                        help="Require the upgrade Music UI to create its queue_playback extension table")
    for app in APPS:
        parser.add_argument("--" + app, type=Path, required=True)
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    for tool in ("dbus-run-session", "dbus-send", "dbus-update-activation-environment", "Xvfb", "xdotool", "xprop", "import"):
        if not shutil.which(tool):
            parser.error(f"Required tool unavailable: {tool}")
    if args.legacy_music_library and not shutil.which("ffprobe"):
        parser.error("Legacy catalog seeding requires ffprobe")
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-suite-private-bus-") as temporary:
            base = Path(temporary)
            bus_env = dict(os.environ, HOME=str(base / "home"), XDG_DATA_HOME=str(base / "data"),
                           XDG_STATE_HOME=str(base / "state"), XDG_CONFIG_HOME=str(base / "config"),
                           XDG_CACHE_HOME=str(base / "cache"), XDG_RUNTIME_DIR=str(base / "runtime"),
                           JWM_CONTENT_SUITE_OWNED_BUS="1", GIO_USE_VFS="local")
            (base / "home").mkdir()
            (base / "runtime").mkdir(mode=0o700)
            for variable in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
                bus_env.pop(variable, None)
            return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                    *sys.argv[1:], "--under-bus"], env=bus_env)
    if os.environ.get("JWM_CONTENT_SUITE_OWNED_BUS") != "1":
        parser.error("--under-bus is internal to the private test session")
    from PIL import Image
    import io
    gio = ctypes.CDLL(ctypes.util.find_library("gio-2.0"))
    gio.g_desktop_app_info_new_from_filename.argtypes = [ctypes.c_char_p]
    gio.g_desktop_app_info_new_from_filename.restype = ctypes.c_void_p
    gio.g_app_launch_context_new.restype = ctypes.c_void_p
    gio.g_app_launch_context_setenv.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p]
    gio.g_app_launch_context_unsetenv.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
    gio.g_app_info_launch.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
    gio.g_app_info_launch.restype = ctypes.c_int
    gio.g_file_new_for_path.argtypes = [ctypes.c_char_p]
    gio.g_file_new_for_path.restype = ctypes.c_void_p
    gio.g_list_append.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
    gio.g_list_append.restype = ctypes.c_void_p
    gio.g_list_free.argtypes = [ctypes.c_void_p]
    gio.g_main_context_iteration.argtypes = [ctypes.c_void_p, ctypes.c_int]
    gio.g_error_free.argtypes = [ctypes.c_void_p]
    gio.g_object_unref.argtypes = [ctypes.c_void_p]
    for function in (gio.g_object_unref, gio.g_list_free, gio.g_error_free,
                     gio.g_app_launch_context_setenv, gio.g_app_launch_context_unsetenv):
        function.restype = None
    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    report = {"scope": "private user lifecycle with local real-binary candidate archives",
              "versions_use_same_supplied_binaries": True, "checks": [], "gui": [],
              "legacy_music_library_rollback": {"status": "not_requested"},
              "music_database_stages": {}, "music_playback_table_required": args.require_music_playback_table}
    source = subprocess.check_output(["git", "-C", ROOT, "rev-parse", "HEAD"], text=True).strip()
    diff = subprocess.check_output(["git", "-C", ROOT, "diff", "HEAD", "--binary"])
    report["source_commit"] = source
    report["source_diff_sha256"] = hashlib.sha256(diff).hexdigest()
    try:
        with tempfile.TemporaryDirectory(prefix="jwm-suite-lifecycle-") as temporary, contextlib.ExitStack() as cleanup:
            work = Path(temporary)
            home = work / "home with spaces"
            home.mkdir()
            runtime = work / "runtime"
            runtime.mkdir(mode=0o700)
            env = dict(os.environ, HOME=str(home), XDG_DATA_HOME=str(home / "data"),
                       XDG_STATE_HOME=str(home / "state"), XDG_CONFIG_HOME=str(home / "config"),
                       XDG_CACHE_HOME=str(home / "cache"), XDG_RUNTIME_DIR=str(runtime), GIO_USE_VFS="local")
            for variable in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "JWM_IPC_SOCKET"):
                env.pop(variable, None)
            cleanup.callback(cleanup_private_portals, env, runtime, report)
            data = Path(env["XDG_DATA_HOME"])
            state = data / "jwm/content-suite"
            bin_dir = home / ".local/bin"
            notes = data / "jwm/notes"
            notes.mkdir(parents=True)
            note = notes / "user-note.md"
            note.write_text("Release lifecycle note\nUser content preserved.\n")
            image = work / "owned-image.png"
            Image.new("RGB", (400, 200), (240, 20, 20)).save(image)
            database = Path(env["XDG_STATE_HOME"]) / "jwm/music/library.sqlite3"
            database.parent.mkdir(parents=True, mode=0o700)
            with sqlite3.connect(database) as connection:
                connection.execute("CREATE TABLE user_lifecycle_fixture(value TEXT)")
                connection.execute("INSERT INTO user_lifecycle_fixture VALUES ('preserve-library-content')")
            mime = Path(env["XDG_CONFIG_HOME"]) / "mimeapps.list"
            mime.parent.mkdir(parents=True)
            mime.write_text("[Default Applications]\ntext/plain=user-editor.desktop;\naudio/mpeg=user-music.desktop;\n")
            expected_mime = mime.read_bytes()
            expected_note = note.read_bytes()

            def run(name, argv, expected=0):
                started = time.monotonic()
                result = subprocess.run(list(map(str, argv)), env=env, text=True,
                                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120)
                (output / f"{name}.log").write_text(result.stdout)
                report["checks"].append({"name": name, "exit_code": result.returncode,
                                         "expected": expected, "seconds": time.monotonic()-started,
                                         "command": list(map(str, argv))})
                if result.returncode != expected:
                    raise RuntimeError(f"{name} exited {result.returncode}, expected {expected}: {result.stdout[-2000:]}")
                return result.stdout

            # Freeze supplied artifacts and packaging inputs before checking
            # reproducibility, including when other workspace builds continue.
            snapshot = work / "packaging-source"
            rust_notices = ("licenses/image-MIT.txt", "licenses/kamadak-exif-BSD-2-Clause.txt",
                            "licenses/mutate_once-BSD-2-Clause.txt", "licenses/notes-mermaid-LICENSES.txt")
            relative_inputs = ["LICENSE", "scripts/package-content-suite.py", "scripts/install-content-suite.py",
                               "crates/jwm_apps/dist/org.jwm.Notes.desktop", "crates/jwm_apps/dist/org.jwm.ImageViewer.desktop",
                               "crates/jwm_music/dist/org.jwm.Music.desktop", "crates/jwm_video/dist/org.jwm.Video.desktop",
                               *rust_notices]
            relative_inputs.extend(str(path.relative_to(ROOT)) for path in
                                   (ROOT / "crates/jwm_video/vendor/gst-plugin-gtk4").rglob("*") if path.is_file())
            report["packaging_input_sha256"] = {}
            for relative in relative_inputs:
                target = snapshot / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / relative, target)
                report["packaging_input_sha256"][relative] = hashlib.sha256(target.read_bytes()).hexdigest()
            common = [sys.executable, snapshot / "scripts/package-content-suite.py",
                      "--source-commit", source, "--source-diff-sha256", report["source_diff_sha256"],
                      "--source-date-epoch", "1700000000", "--build-profile", args.build_profile]
            legacy_helper = None
            baseline_music_search = None
            if args.legacy_music_library:
                legacy_helper = snapshot / "supplied-helpers/jwm-music-library"
                legacy_helper.parent.mkdir()
                shutil.copyfile(args.legacy_music_library.resolve(), legacy_helper)
                os.chmod(legacy_helper, 0o755)
                media = work / "owned-music"
                media.mkdir()
                track = media / "releasefixture.wav"
                with wave.open(str(track), "wb") as stream:
                    stream.setnchannels(1)
                    stream.setsampwidth(2)
                    stream.setframerate(48000)
                    stream.writeframes(b"\x00\x00" * 4800)
                run("legacy-music-add-owned-root", [legacy_helper, "add-root", media])
                run("legacy-music-scan-owned-track", [legacy_helper, "scan", media])
                baseline_music_search = json.loads(run("legacy-music-baseline-search", [legacy_helper, "search", "releasefixture"]))
                if not isinstance(baseline_music_search, list) or not any(row.get("path") == str(track) for row in baseline_music_search):
                    raise RuntimeError("Baseline legacy library did not index the owned real audio fixture")
                report["legacy_music_library_rollback"] = {
                    "status": "pending", "supplied_path": str(args.legacy_music_library.resolve()),
                    "sha256": hashlib.sha256(legacy_helper.read_bytes()).hexdigest(),
                    "database": str(database), "baseline_search": baseline_music_search,
                }
            binary_arguments = {"acceptance-a": [], "acceptance-b": []}
            report["binary_sha256_by_version"] = {"acceptance-a": {}, "acceptance-b": {}}
            if args.upgrade_binary_dir and not args.upgrade_binary_dir.is_dir():
                raise RuntimeError("Upgrade binary directory does not exist")
            for version in binary_arguments:
                for app in APPS:
                    supplied = getattr(args, app.replace("-", "_")).resolve()
                    if version == "acceptance-b" and args.upgrade_binary_dir:
                        replacement = args.upgrade_binary_dir / app
                        if replacement.is_file():
                            supplied = replacement.resolve()
                    frozen = snapshot / "supplied-binaries" / version / app
                    frozen.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(supplied, frozen)
                    binary_arguments[version].extend(["--" + app, frozen])
                    report["binary_sha256_by_version"][version][app] = hashlib.sha256(frozen.read_bytes()).hexdigest()
            report["versions_use_same_supplied_binaries"] = (report["binary_sha256_by_version"]["acceptance-a"]
                                                            == report["binary_sha256_by_version"]["acceptance-b"])
            if args.upgrade_binary_dir and report["versions_use_same_supplied_binaries"]:
                raise RuntimeError("Upgrade inputs must change at least one actual application binary")
            specification = importlib.util.spec_from_file_location("candidate_installer", snapshot / "scripts/install-content-suite.py")
            candidate = importlib.util.module_from_spec(specification)
            specification.loader.exec_module(candidate)
            races = work / "race-fixtures"
            races.mkdir()
            original_rename = candidate.rename
            pointer = races / "current"
            pointer.symlink_to("versions/old")
            injected = False
            def replace_pointer(source_path, destination, flags):
                nonlocal injected
                if not injected and flags == 2:
                    injected = True
                    pointer.unlink()
                    pointer.write_text("external pointer file")
                return original_rename(source_path, destination, flags)
            candidate.rename = replace_pointer
            try:
                try:
                    candidate.atomic_link(pointer, "versions/new", {"versions/old", "versions/new"})
                except ValueError:
                    pass
                else:
                    raise RuntimeError("Concurrent foreign pointer was accepted")
                if pointer.read_text() != "external pointer file":
                    raise RuntimeError("Concurrent foreign pointer data was lost")
            finally:
                candidate.rename = original_rename
            link = races / "application"
            link.symlink_to("managed-target")
            injected = False
            def replace_link(source_path, destination, flags):
                nonlocal injected
                if not injected and Path(source_path) == link:
                    injected = True
                    link.unlink()
                    link.write_text("concurrent external application")
                return original_rename(source_path, destination, flags)
            candidate.rename = replace_link
            try:
                try:
                    candidate.remove_managed_link(link, "managed-target")
                except ValueError:
                    pass
                else:
                    raise RuntimeError("Concurrent foreign link replacement was accepted")
                if link.read_text() != "concurrent external application":
                    raise RuntimeError("Concurrent foreign executable data was lost")
            finally:
                candidate.rename = original_rename
            report["race_boundaries"] = {"pointer_exchange_restored_foreign_file": True,
                                         "managed_link_removal_restored_foreign_file": True,
                                         "method": "real filesystem operations with an injected competing write at the rename boundary"}
            archives = []
            for version, directory in (("acceptance-a", "a"), ("acceptance-a", "repeat-a"), ("acceptance-b", "b")):
                package = json.loads(run("package-" + directory, [*common, *binary_arguments[version], "--version", version, "--output-dir", output / directory]))
                archives.append(Path(package["archive"]))
            if archives[0].read_bytes() != archives[1].read_bytes():
                raise RuntimeError("Repeated identical package inputs produced different archive bytes")
            report["reproducible_archive_sha256"] = hashlib.sha256(archives[0].read_bytes()).hexdigest()
            packages = []
            for number, archive in enumerate((archives[0], archives[2])):
                destination = work / f"extract-{number}"
                destination.mkdir()
                with tarfile.open(archive) as bundle:
                    bundle.extractall(destination, filter="data")
                packages.append(next(destination.iterdir()))
            for package in packages:
                for notice in rust_notices:
                    if (package / "share" / notice).read_bytes() != (snapshot / notice).read_bytes():
                        raise RuntimeError(f"Rust dependency notice was not preserved: {notice}")
                license_path = package / "share/licenses/gst-plugin-gtk4/LICENSE-MPL-2.0"
                if license_path.read_bytes() != (snapshot / "crates/jwm_video/vendor/gst-plugin-gtk4/LICENSE-MPL-2.0").read_bytes():
                    raise RuntimeError("Vendored MPL license was not preserved")
                with tarfile.open(package / "share/source/gst-plugin-gtk4.tar.gz") as source_archive:
                    for relative in relative_inputs:
                        prefix = "crates/jwm_video/vendor/gst-plugin-gtk4/"
                        if relative.startswith(prefix):
                            member = source_archive.extractfile("gst-plugin-gtk4/" + relative[len(prefix):])
                            if not member or member.read() != (snapshot / relative).read_bytes():
                                raise RuntimeError(f"Vendored source was not preserved: {relative}")
            report["vendored_mpl_license_and_source_preserved"] = True
            report["rust_dependency_notices_preserved"] = True
            # Old format-1 archives/receipts without optional notices remain
            # admissible, and can be selected again after a newer payload.
            legacy = work / "legacy-notice-shape"
            shutil.copytree(packages[0], legacy)
            legacy_manifest = json.loads((legacy / "manifest.json").read_text())
            for relative in candidate.OPTIONAL_NOTICES:
                legacy_manifest["files"].pop(relative, None)
                (legacy / relative).unlink(missing_ok=True)
            (legacy / "manifest.json").write_text(json.dumps(legacy_manifest))
            admitted_legacy = candidate.validate_payload(legacy)
            compatibility_state = work / "legacy-notice-state"
            (compatibility_state / "versions").mkdir(parents=True)
            candidate.install_version(legacy, compatibility_state, admitted_legacy)
            candidate.install_version(packages[1], compatibility_state, candidate.validate_payload(packages[1]))
            for version in ("acceptance-a", "acceptance-b", "acceptance-a"):
                candidate.check_version(compatibility_state / "versions" / version)
                candidate.atomic_link(compatibility_state / "current", "versions/" + version,
                                      {"versions/acceptance-a", "versions/acceptance-b"})
            assert not (compatibility_state / "current/share/licenses/notes-mermaid-LICENSES.txt").exists()
            report["legacy_notice_manifest_and_receipt_rollback_compatible"] = True
            race_source = work / "source-copy-race"
            shutil.copytree(packages[0], race_source)
            race_state = work / "staging-race-state"
            (race_state / "versions").mkdir(parents=True)
            admitted = candidate.validate_payload(race_source)
            original_copy = candidate.shutil.copyfile
            changed = False
            def change_before_copy(source_path, destination, *copy_args, **copy_kwargs):
                nonlocal changed
                if not changed and Path(source_path) == race_source / "bin/jwm-notes":
                    changed = True
                    with Path(source_path).open("ab") as stream:
                        stream.write(b"concurrent source change")
                return original_copy(source_path, destination, *copy_args, **copy_kwargs)
            candidate.shutil.copyfile = change_before_copy
            try:
                try:
                    candidate.install_version(race_source, race_state, admitted)
                except ValueError:
                    pass
                else:
                    raise RuntimeError("Changed source was admitted into an installed receipt")
                if (race_state / "versions/acceptance-a").exists():
                    raise RuntimeError("Changed staged payload was published")
            finally:
                candidate.shutil.copyfile = original_copy
            foreign = race_state / "versions/acceptance-a"
            published = False
            def create_before_publication(source_path, destination, flags):
                nonlocal published
                if not published and Path(destination) == foreign:
                    published = True
                    foreign.mkdir()
                return original_rename(source_path, destination, flags)
            candidate.rename = create_before_publication
            try:
                try:
                    candidate.install_version(packages[0], race_state, candidate.validate_payload(packages[0]))
                except FileExistsError:
                    pass
                else:
                    raise RuntimeError("Concurrent external version directory was overwritten")
                if not foreign.is_dir() or list(foreign.iterdir()):
                    raise RuntimeError("Concurrent external empty directory was not preserved")
            finally:
                candidate.rename = original_rename
            report["race_boundaries"].update(staged_copy_rechecked_against_admitted_manifest=True,
                                             version_publication_preserved_external_directory=True)
            install = lambda package, action: [sys.executable, package / "install.py", action]
            bin_dir.mkdir(parents=True)
            conflict = bin_dir / "jwm-notes"
            conflict.write_text("owned legacy executable\n")
            run("reject-legacy-bin", install(packages[0], "install"), 1)
            if conflict.read_text() != "owned legacy executable\n":
                raise RuntimeError("Legacy executable was overwritten")
            conflict.unlink()
            applications = data / "applications"
            applications.mkdir(parents=True)
            desktop = applications / "org.jwm.Notes.desktop"
            desktop.write_text("owned user desktop entry\n")
            run("reject-legacy-desktop", install(packages[0], "install"), 1)
            if desktop.read_text() != "owned user desktop entry\n":
                raise RuntimeError("Legacy desktop entry was overwritten")
            desktop.unlink()
            corrupt = work / "corrupt"
            shutil.copytree(packages[0], corrupt)
            with (corrupt / "bin/jwm-notes").open("ab") as stream:
                stream.write(b"corrupt")
            run("reject-corrupt-payload", install(corrupt, "install"), 1)
            if (state / "current").exists():
                raise RuntimeError("Corrupt payload became active")
            with (output / "gui.log").open("w") as log:
                server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp", "-screen", "0", "1280x900x24"], stdout=subprocess.PIPE, stderr=log)
                env["DISPLAY"] = ":" + server.stdout.readline().decode().strip()
                server.stdout.close()
                try:
                    run("private-bus-environment", ["dbus-update-activation-environment", "HOME", "XDG_DATA_HOME",
                                                    "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME",
                                                    "XDG_RUNTIME_DIR", "GIO_USE_VFS", "DISPLAY"])
                    for stage, package, action, expected_version in (
                        ("install-a", packages[0], "install", "acceptance-a"),
                        ("upgrade-b", packages[1], "install", "acceptance-b"),
                        ("rollback-a", packages[1], "rollback", "acceptance-a"),
                    ):
                        run(stage, install(package, action))
                        for notice in rust_notices:
                            if (state / "current/share" / notice).read_bytes() != (snapshot / notice).read_bytes():
                                raise RuntimeError(f"Installed dependency notice differs: {notice}")
                        report["installed_dependency_notices_preserved"] = True
                        if stage == "install-a":
                            run("repeat-install-a", install(package, action))
                            existing_race = work / "existing-version-race"
                            shutil.copytree(package, existing_race)
                            changed_runtime = existing_race / "RUNTIME.md"
                            changed_runtime.write_text(changed_runtime.read_text() + "Changed source candidate\n")
                            changed_manifest = json.loads((existing_race / "manifest.json").read_text())
                            changed_manifest["files"]["RUNTIME.md"] = hashlib.sha256(changed_runtime.read_bytes()).hexdigest()
                            (existing_race / "manifest.json").write_text(json.dumps(changed_manifest))
                            admitted_change = candidate.validate_payload(existing_race)
                            (existing_race / "manifest.json").write_bytes((package / "manifest.json").read_bytes())
                            try:
                                candidate.install_version(existing_race, state, admitted_change)
                            except ValueError:
                                pass
                            else:
                                raise RuntimeError("Source manifest replacement changed existing-version admission")
                            report["race_boundaries"]["existing_version_compared_with_original_admitted_manifest"] = True
                        if os.readlink(state / "current") != "versions/" + expected_version:
                            raise RuntimeError("Version selection did not match the lifecycle action")
                        for app in APPS:
                            path = bin_dir / app
                            expected_hash = report["binary_sha256_by_version"][expected_version][app]
                            if hashlib.sha256(path.read_bytes()).hexdigest() != expected_hash:
                                raise RuntimeError(f"Selected binary hash differs from independent {expected_version} input: {app}")
                            run(stage + "-help-" + app, [path, "--help"])
                            desktop_names = {"jwm-notes": "org.jwm.Notes.desktop", "jwm-image-viewer": "org.jwm.ImageViewer.desktop",
                                             "jwm-music": "org.jwm.Music.desktop", "jwm-video": "org.jwm.Video.desktop"}
                            desktop_path = applications / desktop_names[app]
                            info = gio.g_desktop_app_info_new_from_filename(os.fsencode(desktop_path))
                            if not info:
                                raise RuntimeError(f"GIO rejected installed desktop entry: {desktop_path}")
                            fixture = [image] if app == "jwm-image-viewer" else [note] if app == "jwm-notes" else []
                            context = gio.g_app_launch_context_new()
                            files = None
                            file_objects = []
                            for key, value in env.items():
                                gio.g_app_launch_context_setenv(context, os.fsencode(key), os.fsencode(value))
                            for variable in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "JWM_IPC_SOCKET"):
                                gio.g_app_launch_context_unsetenv(context, variable.encode())
                            for fixture_path in fixture:
                                file_object = gio.g_file_new_for_path(os.fsencode(fixture_path))
                                file_objects.append(file_object)
                                files = gio.g_list_append(files, file_object)
                            error = ctypes.c_void_p()
                            saved_descriptors = [os.dup(1), os.dup(2)]
                            try:
                                os.dup2(log.fileno(), 1)
                                os.dup2(log.fileno(), 2)
                                launched = gio.g_app_info_launch(info, files, context, ctypes.byref(error))
                            finally:
                                for descriptor, saved in zip((1, 2), saved_descriptors):
                                    os.dup2(saved, descriptor)
                                    os.close(saved)
                                gio.g_object_unref(info)
                                gio.g_object_unref(context)
                                gio.g_list_free(files)
                                for file_object in file_objects:
                                    gio.g_object_unref(file_object)
                            if not launched:
                                if error.value:
                                    gio.g_error_free(error)
                                raise RuntimeError(f"GIO could not launch installed desktop entry: {desktop_path}")
                            pid = None
                            last_pixels = None
                            last_music_tables = []
                            try:
                                deadline = time.monotonic() + 15
                                while time.monotonic() < deadline:
                                    gio.g_main_context_iteration(None, False)
                                    selector = ["--name", "JWM Music"] if app == "jwm-music" else ["--name", "JWM Video"] if app == "jwm-video" else ["--class", "org.jwm"]
                                    found = subprocess.run(["xdotool", "search", "--onlyvisible", *selector], env=env,
                                                           stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
                                    if found.returncode == 0 and found.stdout.strip():
                                        identifier = found.stdout.splitlines()[0]
                                        property_value = subprocess.check_output(["xprop", "-id", identifier, "_NET_WM_PID"], env=env, text=True)
                                        pid = int(re.search(r"= (\d+)", property_value).group(1))
                                        actual_binary = Path(f"/proc/{pid}/exe").resolve()
                                        if actual_binary != path.resolve():
                                            raise RuntimeError(f"Desktop Entry launched unexpected executable: {actual_binary}")
                                        if hashlib.sha256(Path(f"/proc/{pid}/exe").read_bytes()).hexdigest() != expected_hash:
                                            raise RuntimeError(f"Running binary differs from independent {expected_version} input: {app}")
                                        pixels = Image.open(io.BytesIO(subprocess.check_output(["import", "-window", identifier, "png:-"], env=env, timeout=5))).convert("RGB")
                                        last_pixels = pixels
                                        if app == "jwm-image-viewer":
                                            x, y = pixels.width // 2, pixels.height // 2
                                            ready = all(r > 220 and g < 50 and b < 50 for r, g, b in pixels.crop((x-5, y-5, x+5, y+5)).getdata())
                                        elif app == "jwm-notes":
                                            ready = sum(min(pixel) > 180 for pixel in pixels.crop((20, 120, 600, 180)).getdata()) > 15
                                        else:
                                            ready = pixels.width > 200 and pixels.height > 150
                                            if app == "jwm-music":
                                                try:
                                                    with contextlib.closing(sqlite3.connect(database, timeout=.1)) as connection:
                                                        last_music_tables = [row[0] for row in connection.execute("SELECT name FROM sqlite_master WHERE type='table'")]
                                                    ready = ready and "tracks" in last_music_tables
                                                    if stage == "upgrade-b" and args.require_music_playback_table:
                                                        ready = ready and "queue_playback" in last_music_tables
                                                except sqlite3.OperationalError:
                                                    ready = False
                                        if ready:
                                            pixels.save(output / f"{stage}-{app}.png")
                                            report["gui"].append({"stage": stage, "app": app, "pid": pid,
                                                                  "resolved_binary": str(path.resolve()),
                                                                  "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
                                                                  "witness": "fixture content pixels" if fixture else "native visible window"})
                                            break
                                    time.sleep(.05)
                                else:
                                    if last_pixels is not None:
                                        last_pixels.save(output / f"failed-{stage}-{app}.png")
                                    detail = f"; observed SQLite tables={last_music_tables}" if app == "jwm-music" else ""
                                    raise RuntimeError(f"{stage} {app} native window/content initialization timeout{detail}; see gui.log")
                            finally:
                                if pid is not None:
                                    try:
                                        os.kill(pid, signal.SIGTERM)
                                    except ProcessLookupError:
                                        pass
                                    deadline = time.monotonic() + 5
                                    while time.monotonic() < deadline:
                                        gio.g_main_context_iteration(None, False)
                                        try:
                                            os.kill(pid, 0)
                                        except ProcessLookupError:
                                            break
                                        time.sleep(.02)
                                    else:
                                        os.kill(pid, signal.SIGKILL)
                                        gio.g_main_context_iteration(None, False)
                        with sqlite3.connect(database) as connection:
                            schema_version = connection.execute("PRAGMA user_version").fetchone()[0]
                            playback = bool(connection.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='queue_playback'").fetchone())
                            catalog_count = connection.execute("SELECT COUNT(*) FROM tracks").fetchone()[0]
                        report["music_database_stages"][stage] = {"user_version": schema_version,
                            "queue_playback_exists": playback, "catalog_track_count": catalog_count}
                        if stage == "upgrade-b" and args.require_music_playback_table and not playback:
                            raise RuntimeError("Upgrade Music did not initialize its queue_playback table in the real runtime database")
                        if stage == "rollback-a" and legacy_helper:
                            restored = json.loads(run("legacy-music-rollback-search", [legacy_helper, "search", "releasefixture"]))
                            if restored != baseline_music_search:
                                raise RuntimeError("Legacy A search did not preserve the seeded catalog after rollback")
                            report["legacy_music_library_rollback"].update(status="passed", rollback_search=restored)
                finally:
                    server.terminate()
                    server.wait(timeout=5)
            # Preserve an external user choice and changed version on removal.
            link = bin_dir / "jwm-notes"
            expected_link = os.readlink(link)
            link.unlink()
            link.write_text("new external user choice\n")
            run("reject-external-choice-uninstall", install(packages[1], "uninstall"), 1)
            if link.read_text() != "new external user choice\n":
                raise RuntimeError("Uninstall changed an external user choice")
            link.unlink()
            link.symlink_to(expected_link)
            installed = state / "versions/acceptance-b/bin/jwm-notes"
            original = installed.read_bytes()
            with installed.open("ab") as stream:
                stream.write(b"external edit")
            run("reject-modified-version-uninstall", install(packages[1], "uninstall"), 1)
            installed.write_bytes(original)
            # Simulate completed removal substeps, then retry the real CLI.
            for pointer_name in ("current", "previous"):
                pointer_path = state / pointer_name
                candidate.remove_managed_link(pointer_path, os.readlink(pointer_path))
            candidate.remove_version(state / "versions/acceptance-a")
            run("uninstall", install(packages[1], "uninstall"))
            run("repeat-uninstall", install(packages[1], "uninstall"))
            report["partial_uninstall_retry_passed"] = True
            concurrent = [subprocess.Popen(list(map(str, install(package, "install"))), env=env,
                                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                          for package in packages]
            for index, process in enumerate(concurrent):
                result, _ = process.communicate(timeout=120)
                (output / f"concurrent-install-{index}.log").write_text(result)
                if process.returncode:
                    raise RuntimeError(f"Concurrent install {index} failed: {result}")
            before = os.readlink(state / "current")
            for app in APPS:
                version = before.split("/")[1]
                if hashlib.sha256((bin_dir / app).read_bytes()).hexdigest() != report["binary_sha256_by_version"][version][app]:
                    raise RuntimeError("Concurrent install selected an inconsistent application set")
            run("concurrent-rollback", install(packages[1], "rollback"))
            after = os.readlink(state / "current")
            if before == after:
                raise RuntimeError("Concurrent installer history did not retain the other candidate")
            for app in APPS:
                version = after.split("/")[1]
                if hashlib.sha256((bin_dir / app).read_bytes()).hexdigest() != report["binary_sha256_by_version"][version][app]:
                    raise RuntimeError("Concurrent rollback selected an inconsistent application set")
            run("concurrent-uninstall", install(packages[1], "uninstall"))
            report["concurrent_install_and_rollback_passed"] = True
            if any((bin_dir / app).exists() or (bin_dir / app).is_symlink() for app in APPS):
                raise RuntimeError("Uninstall left managed executable links")
            if note.read_bytes() != expected_note or mime.read_bytes() != expected_mime:
                raise RuntimeError("Lifecycle changed user notes or MIME preferences")
            with sqlite3.connect(database) as connection:
                if connection.execute("SELECT value FROM user_lifecycle_fixture").fetchall() != [("preserve-library-content",)]:
                    raise RuntimeError("Lifecycle lost library user data")
            report["user_data_and_mime_preserved"] = True
        report["status"] = "passed"
    except Exception as error:
        report["status"] = "failed"
        report["error"] = str(error)
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"status": report["status"], "report": str(output / "report.json"), "error": report.get("error")}))
    return 0 if report["status"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
