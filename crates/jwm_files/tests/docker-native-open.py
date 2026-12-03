#!/usr/bin/env python3
"""Native remote tab → default application acceptance on a disposable runner."""

from collections import deque
import hashlib
import json
import os
import pwd
from pathlib import Path
import re
import socket
import stat
import subprocess
import sys
import tempfile
import time

IMAGE = "alpine:3.22.8"
NAME = "JWM Docker 文档.txt"
PAYLOAD = b"JWM isolated real Docker remote document; full transfer\n" * 4096
UPLOAD_NAME = "完整上传 % 样本.txt"
UPLOAD_PAYLOAD = b"JWM real Docker clipboard upload acceptance\n" * 8192
PROTECTED = b"Existing remote document: must not change\n"
COLLISION = b"Local document with a colliding name: never publish\n"
SCRIPT = Path(__file__).resolve()


def run(*args, timeout=8, **kwargs):
    return subprocess.check_output(args, text=True, timeout=timeout, **kwargs).strip()


def wait_for(predicate, failure, seconds=12):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.08)
    raise AssertionError(failure)


def descendants(root, budget=300):
    queue = deque([root])
    while queue and budget:
        node = queue.popleft()
        budget -= 1
        yield node
        for index in range(min(node.get_child_count(), budget)):
            child = node.get_child_at_index(index)
            if child is not None:
                queue.append(child)


def application(atspi, pid):
    desktop = atspi.get_desktop(0)
    if desktop is None:
        return None
    for index in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(index)
        if app is not None and app.get_process_id() == pid:
            return app
    return None


def document_row(atspi, pid):
    app = application(atspi, pid)
    if app is None:
        return None
    for item in descendants(app):
        if item.get_name() != NAME or item.get_role() != atspi.Role.LABEL:
            continue
        if not item.get_state_set().contains(atspi.StateType.SHOWING):
            continue
        return item
    return None


def exact_focused(atspi, pid):
    item = document_row(atspi, pid)
    if item is None:
        return False
    for _ in range(5):
        if item is None or item.get_role() in (atspi.Role.LIST, atspi.Role.FRAME):
            break
        if item.get_state_set().contains(atspi.StateType.FOCUSED):
            return True
        item = item.get_parent()
    return False


def filter_focused(atspi, pid):
    app = application(atspi, pid)
    if app is None:
        return False
    return any(item.get_name() == "筛选名称" and item.get_state_set().contains(atspi.StateType.FOCUSED)
               for item in descendants(app))


def report_visible(atspi, pid):
    app = application(atspi, pid)
    if app is None:
        return []
    return sorted({item.get_name() for item in descendants(app)
                   if item.get_role() == atspi.Role.LABEL and item.get_name()
                   and item.get_state_set().contains(atspi.StateType.SHOWING)})


def write_receipt(receipt, document):
    data = document.read_bytes()
    evidence = {
        "path": str(document),
        "bytes": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
        "mode": stat.S_IMODE(document.stat().st_mode),
    }
    staging = receipt.with_suffix(".tmp")
    staging.write_text(json.dumps(evidence, ensure_ascii=False), encoding="utf-8")
    staging.replace(receipt)


def inside(binary, root, backend, location):
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib

    run("gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path",
        "/org/a11y/bus", "--method", "org.a11y.Bus.GetAddress")
    assert Atspi.init() == 0, "private AT-SPI unavailable"
    Atspi.set_timeout(750, 1000)
    receipt = root / "handoff.json"
    control = root / "launcher-control.txt"
    control.write_text("local launcher control\n", encoding="utf-8")
    run("gio", "open", str(control))
    wait_for(receipt.is_file, "private default text application failed its local positive control")
    assert Path(json.loads(receipt.read_text(encoding="utf-8"))["path"]) == control
    receipt.rename(root / "launcher-control.json")
    log = root / "files.log"
    with log.open("w", encoding="utf-8") as output:
        proc = subprocess.Popen([binary, location], stdout=output, stderr=output)
        try:
            def locate():
                assert proc.poll() is None, "Files exited before opening the Docker tab"
                try:
                    return document_row(Atspi, proc.pid)
                except GLib.Error:
                    return None

            wait_for(locate, f"real {backend} tab did not expose the exact remote document")
            windows = run("xdotool", "search", "--onlyvisible", "--pid", str(proc.pid), "--name",
                          "^JWM Files · ").splitlines()
            assert len(windows) == 1, windows
            run("xdotool", "windowfocus", "--sync", windows[0])
            # Use the actual keyboard route: Escape closes the remote filter
            # and puts native focus back in the list, so no screen-coordinate
            # assumptions are needed.
            run("xdotool", "key", "--clearmodifiers", "ctrl+f")
            wait_for(lambda: filter_focused(Atspi, proc.pid), "Ctrl+F did not focus the remote file filter")
            run("xdotool", "key", "--clearmodifiers", "--delay", "120", "Escape", "Home")
            wait_for(lambda: exact_focused(Atspi, proc.pid),
                     f"keyboard navigation did not focus the exact {backend} row")
            run("xdotool", "key", "--clearmodifiers", "Return")

            wait_for(receipt.is_file, "default text handler never received the selected remote document", seconds=25)
            evidence = json.loads(receipt.read_text(encoding="utf-8"))
            path = Path(evidence["path"])
            assert path.name == NAME and path.is_relative_to(root / "run"), evidence
            assert path.is_file() and not path.is_symlink(), evidence
            assert evidence["mode"] & 0o222 == 0, evidence
            assert evidence["bytes"] == len(PAYLOAD), evidence
            assert evidence["sha256"] == hashlib.sha256(PAYLOAD).hexdigest(), evidence
            assert (root / "source" / NAME).read_bytes() == PAYLOAD
            print(json.dumps({"backend": backend, "display": "X11",
                              "input": "native Ctrl+F → Escape → Home → Return", "receipt": evidence}, ensure_ascii=False))
        except Exception:
            try:
                print("Visible GTK labels:", json.dumps(report_visible(Atspi, proc.pid), ensure_ascii=False),
                      file=sys.stderr)
            except GLib.Error as error:
                print(f"Could not read diagnostic GTK labels: {error}", file=sys.stderr)
            runtime_entries = [str(p.relative_to(root / "run")) for p in (root / "run").rglob("*")]
            print("Private runtime entries:", runtime_entries, file=sys.stderr)
            print(log.read_text(encoding="utf-8", errors="replace")[-8000:], file=sys.stderr)
            raise
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=3)


def inside_upload(binary, root, backend, location):
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib

    run("gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path",
        "/org/a11y/bus", "--method", "org.a11y.Bus.GetAddress")
    assert Atspi.init() == 0, "private AT-SPI unavailable"
    Atspi.set_timeout(750, 1000)
    source = root / "uploads"
    target = Path(os.environ["JWM_FIXTURE_UPLOAD_TARGET"]) if backend == "SFTP" else root / "destination"
    uri_list = "\r\n".join((source / name).as_uri() for name in (NAME, UPLOAD_NAME)) + "\r\n"
    log = root / "files.log"
    with log.open("w", encoding="utf-8") as output:
        proc = subprocess.Popen([binary, location], stdout=output, stderr=output)
        clipboard = None
        try:
            def ready():
                assert proc.poll() is None, f"Files exited before opening the writable {backend} tab"
                try:
                    return document_row(Atspi, proc.pid)
                except GLib.Error:
                    return None
            wait_for(ready, f"{backend} tab did not show the existing remote conflict file")
            windows = run("xdotool", "search", "--onlyvisible", "--pid", str(proc.pid), "--name",
                          "^JWM Files · ").splitlines()
            assert len(windows) == 1, windows
            run("xdotool", "windowfocus", "--sync", windows[0])
            run("xdotool", "key", "--clearmodifiers", "ctrl+f")
            wait_for(lambda: filter_focused(Atspi, proc.pid), "Ctrl+F did not focus the remote file filter")
            run("xdotool", "key", "--clearmodifiers", "Escape")

            # Real X11 selection with the standard cross-file-manager MIME.
            # The process stays alive and owns only this fixture's clipboard.
            clipboard = subprocess.Popen(["xclip", "-quiet", "-selection", "clipboard", "-in",
                                          "-target", "text/uri-list"],
                                         stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                                         stderr=subprocess.DEVNULL)
            clipboard.stdin.write(uri_list.encode("ascii"))
            clipboard.stdin.close()

            def clipboard_ready():
                assert clipboard.poll() is None, "fixture clipboard owner exited"
                result = subprocess.run(["xclip", "-selection", "clipboard", "-out", "-target", "text/uri-list"],
                                        capture_output=True, timeout=3)
                return result.returncode == 0 and result.stdout.decode("ascii").splitlines() == uri_list.splitlines()
            wait_for(clipboard_ready, "the fixture clipboard does not contain the exact two source URIs")
            run("xdotool", "key", "--clearmodifiers", "ctrl+v")

            def completed():
                try:
                    return next((label for label in report_visible(Atspi, proc.pid)
                                 if "上传成功 1 项" in label and "1 项失败" in label), None)
                except GLib.Error:
                    return None
            status = wait_for(completed, "no visible one-success/one-failure upload receipt", seconds=25)
            conflict = ("目标名称已被占用，现有项目已保留。" if backend == "SFTP"
                        else "同名文件或文件夹已存在，未覆盖")
            assert f"{NAME}：{conflict}" in status, status
            assert {x.name for x in target.iterdir()} == {NAME, UPLOAD_NAME}, sorted(os.listdir(target))
            assert (target / NAME).read_bytes() == PROTECTED, "pre-existing remote destination changed"
            assert (target / UPLOAD_NAME).read_bytes() == UPLOAD_PAYLOAD, "committed destination differs"
            assert (source / NAME).read_bytes() == COLLISION, "colliding local source changed"
            assert (source / UPLOAD_NAME).read_bytes() == UPLOAD_PAYLOAD, "successful local source changed"
            print(json.dumps({"backend": backend, "display": "X11", "input": "external URI clipboard + Ctrl+V",
                              "status": status, "bytes": len(UPLOAD_PAYLOAD),
                              "sha256": hashlib.sha256(UPLOAD_PAYLOAD).hexdigest(),
                              "collision_preserved": True, "sources_preserved": True}, ensure_ascii=False))
        except Exception:
            try:
                print("Visible GTK labels:", json.dumps(report_visible(Atspi, proc.pid), ensure_ascii=False),
                      file=sys.stderr)
            except GLib.Error as error:
                print(f"Could not read diagnostic GTK labels: {error}", file=sys.stderr)
            print("Destination entries:", sorted(os.listdir(target)), file=sys.stderr)
            print(log.read_text(encoding="utf-8", errors="replace")[-8000:], file=sys.stderr)
            raise
        finally:
            for child in (clipboard, proc):
                if child is not None and child.poll() is None:
                    child.terminate()
                    try:
                        child.wait(timeout=4)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        child.wait(timeout=3)


def setup(root):
    for name in ("home", "config", "data", "state", "cache", "run"):
        (root / name).mkdir(mode=0o700)
    source = root / "source"
    source.mkdir(mode=0o755)
    (source / NAME).write_bytes(PAYLOAD)
    (source / NAME).chmod(0o644)
    (source / "unrelated.txt").write_text("incorrect document\n", encoding="utf-8")
    desktop = root / "data" / "applications"
    desktop.mkdir()
    (desktop / "org.jwm.Files.RemoteReceipt.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Private document receipt\n"
        f'Exec=/usr/bin/python3 "{SCRIPT}" --receipt "{root / "handoff.json"}" %f\n'
        "MimeType=text/plain;\nNoDisplay=true\n", encoding="utf-8")
    (root / "config" / "mimeapps.list").write_text(
        "[Default Applications]\ntext/plain=org.jwm.Files.RemoteReceipt.desktop;\n", encoding="utf-8")
    run("update-desktop-database", str(desktop))
    return source


def native(binary, root, backend, location, **extra):
    env = os.environ.copy()
    for key in ("DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS", "GTK_MODULES", "NO_AT_BRIDGE",
                "WAYLAND_DISPLAY", "DOCKER_HOST", "DOCKER_CONTEXT", "SSH_AUTH_SOCK", "SSH_ASKPASS",
                "GVFS_DISABLE_FUSE", "GVFS_REMOTE_VOLUME_MONITOR_IGNORE"):
        env.pop(key, None)
    env.update(
        HOME=str(root / "home"), XDG_CONFIG_HOME=str(root / "config"), XDG_DATA_HOME=str(root / "data"),
        XDG_STATE_HOME=str(root / "state"), XDG_CACHE_HOME=str(root / "cache"),
        XDG_RUNTIME_DIR=str(root / "run"), GDK_BACKEND="x11", GSK_RENDERER="cairo",
        GTK_A11Y="atspi", GIO_USE_VFS="local", GIO_USE_VOLUME_MONITOR="unix",
        XDG_CURRENT_DESKTOP="jwm", LC_ALL="C.UTF-8",
        DOCKER_CONFIG=str(root / "config" / "docker"),
    )
    env.update(extra)
    subprocess.run(["dbus-run-session", "--", "xvfb-run", "-a", "-s",
                    "-screen 0 1280x800x24 -nolisten tcp -noreset", "/usr/bin/python3", str(SCRIPT),
                    "--inside", binary, str(root), backend, location], env=env, check=True, timeout=60)


def docker_open(binary):
    docker = ("docker", "--context", "default")
    run(*docker, "pull", IMAGE, timeout=90)
    print("Docker fixture image:", run(*docker, "image", "inspect",
                                      "--format", "{{json .RepoDigests}}", IMAGE), flush=True)
    with tempfile.TemporaryDirectory(prefix="jwm-files-docker-") as tmp:
        root = Path(tmp)
        source = setup(root)
        container = run(*docker, "run", "--pull=never", "--rm", "-d", "--read-only", "--network", "none",
                        "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--user", "65534:65534",
                        "--mount", f"type=bind,src={source},dst=/documents,readonly", IMAGE, "sleep", "120",
                        timeout=20)
        try:
            assert len(container) == 64 and bytes.fromhex(container)
            native(binary, root, "Docker", f"docker://{container}/documents")
        finally:
            subprocess.run([*docker, "rm", "-f", container], check=True, timeout=10)


def docker_upload(binary):
    docker = ("docker", "--context", "default")
    run(*docker, "pull", IMAGE, timeout=90)
    with tempfile.TemporaryDirectory(prefix="jwm-files-docker-upload-") as tmp:
        root = Path(tmp)
        setup(root)
        uploads = root / "uploads"
        destination = root / "destination"
        uploads.mkdir(mode=0o700)
        destination.mkdir(mode=0o700)
        (uploads / NAME).write_bytes(COLLISION)
        (uploads / UPLOAD_NAME).write_bytes(UPLOAD_PAYLOAD)
        (destination / NAME).write_bytes(PROTECTED)
        me = f"{os.getuid()}:{os.getgid()}"
        assert os.getuid() != 0, "run the test as an unprivileged user"
        container = run(*docker, "run", "--pull=never", "--rm", "-d", "--read-only", "--network", "none",
                        "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--user", me,
                        "--mount", f"type=bind,src={destination},dst=/documents", IMAGE, "sleep", "120",
                        timeout=20)
        try:
            assert len(container) == 64 and bytes.fromhex(container)
            native(binary, root, "Docker upload", f"docker://{container}/documents")
        finally:
            subprocess.run([*docker, "rm", "-f", container], check=True, timeout=10)


def sftp_fixture(binary, jail=None):
    # This provisions a disposable daemon and never reads the account's SSH
    # keys, known-hosts file or SSH config. Never run on a user's desktop.
    assert os.environ.get("GITHUB_ACTIONS") == "true", "SFTP fixture requires an isolated Actions runner"
    user = pwd.getpwuid(os.getuid()).pw_name
    assert os.getuid() != 0 and re.fullmatch(r"[a-zA-Z0-9_-]+", user)
    with tempfile.TemporaryDirectory(prefix="jwm-files-sftp-") as tmp:
        root = Path(tmp)
        source = setup(root)
        if jail is None:
            remote_path = str(source)
            confinement = "ForceCommand internal-sftp -R\n"
        else:
            target = jail / "documents"
            uploads = root / "uploads"
            uploads.mkdir(mode=0o700)
            (uploads / NAME).write_bytes(COLLISION)
            (uploads / UPLOAD_NAME).write_bytes(UPLOAD_PAYLOAD)
            (target / NAME).write_bytes(PROTECTED)
            remote_path = "/documents"
            confinement = f"ChrootDirectory {jail}\nForceCommand internal-sftp -d /documents\n"
        for key in ("host", "client"):
            run("/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(root / key))
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        identity = (root / "host.pub").read_text(encoding="utf-8").split()[:2]
        known = root / "known_hosts"
        known.write_text(f"[127.0.0.1]:{port} {' '.join(identity)}\n", encoding="utf-8")
        client = root / "ssh_config"
        client.write_text(
            f"Host 127.0.0.1\n  IdentityFile {root / 'client'}\n"
            f"  UserKnownHostsFile {known}\n  GlobalKnownHostsFile /dev/null\n"
            "  StrictHostKeyChecking yes\n  UpdateHostKeys no\n  BatchMode yes\n"
            "  IdentitiesOnly yes\n  IdentityAgent none\n  ConnectTimeout 3\n", encoding="utf-8")
        server = root / "sshd_config"
        server.write_text(
            f"Port {port}\nListenAddress 127.0.0.1\nHostKey {root / 'host'}\n"
            f"AuthorizedKeysFile {root / 'client.pub'}\nPidFile {root / 'sshd.pid'}\n"
            f"AllowUsers {user}\nStrictModes no\nUsePAM yes\n"
            "PermitRootLogin no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n"
            "AuthenticationMethods publickey\nDisableForwarding yes\nPermitTTY no\n"
            f"Subsystem sftp internal-sftp\n{confinement}", encoding="utf-8")
        wrappers = root / "fixture-bin"
        wrappers.mkdir(mode=0o700)
        shim = wrappers / "ssh"
        shim.write_text('#!/bin/sh\nexec /usr/bin/ssh -F "$JWM_FIXTURE_SSH_CONFIG" "$@"\n',
                        encoding="utf-8")
        shim.chmod(0o700)
        log = root / "sshd.log"
        with log.open("w", encoding="utf-8") as output:
            daemon = subprocess.Popen(["sudo", "-n", "/usr/sbin/sshd", "-D", "-e", "-f", str(server)],
                                      stdout=output, stderr=output)
            try:
                def ready():
                    assert daemon.poll() is None, "fixture OpenSSH exited"
                    try:
                        with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                            return True
                    except OSError:
                        return False
                wait_for(ready, "fixture OpenSSH did not start")
                sftp = ("/usr/bin/sftp", "-F", str(client), "-P", str(port), "-b", "-",
                        f"{user}@127.0.0.1")
                listing = run(*sftp, input=f"ls {remote_path}\n", timeout=7)
                assert NAME in listing, "real SFTP positive control failed"
                options = {"GIO_USE_VFS": "gvfs", "PATH": str(wrappers) + os.pathsep + os.environ["PATH"],
                           "JWM_FIXTURE_SSH_CONFIG": str(client)}
                backend = "SFTP"
                if jail is None:
                    assert "unrelated.txt" in listing, listing
                else:
                    root_listing = run(*sftp, input="ls -1 /\n", timeout=7)
                    assert [line for line in root_listing.splitlines() if not line.startswith("sftp>")] == [
                        "/documents"
                    ], root_listing
                    backend = "SFTP upload"
                    options["JWM_FIXTURE_UPLOAD_TARGET"] = str(target)
                native(binary, root, backend, f"sftp://{user}@127.0.0.1:{port}{remote_path}", **options)
            except Exception:
                print(log.read_text(encoding="utf-8", errors="replace")[-8000:], file=sys.stderr)
                raise
            finally:
                if daemon.poll() is None:
                    daemon.terminate()
                    daemon.wait(timeout=7)


def sftp_upload(binary):
    assert os.environ.get("GITHUB_ACTIONS") == "true", "SFTP fixture requires an isolated Actions runner"
    assert os.getuid() != 0, "run the test as an unprivileged user"
    # OpenSSH requires every parent of ChrootDirectory to be owned by root
    # and not writable by the test user. Only /documents is writable.
    jail = Path(run("sudo", "-n", "mktemp", "-d", "/run/sshd/jwm-files-XXXXXXXXXX"))
    assert re.fullmatch(r"/run/sshd/jwm-files-[a-zA-Z0-9]{10}", str(jail)), jail
    try:
        run("sudo", "-n", "chmod", "0755", str(jail))
        run("sudo", "-n", "install", "-d", "-m", "0700", "-o", str(os.getuid()),
            "-g", str(os.getgid()), str(jail / "documents"))
        sftp_fixture(binary, jail)
    finally:
        run("sudo", "-n", "rm", "-r", "--", str(jail))


if __name__ == "__main__":
    if sys.argv[1] == "--receipt":
        write_receipt(Path(sys.argv[2]), Path(sys.argv[3]))
    elif sys.argv[1] == "--inside":
        if sys.argv[4] in ("Docker upload", "SFTP upload"):
            inside_upload(sys.argv[2], Path(sys.argv[3]), sys.argv[4].split()[0], sys.argv[5])
        else:
            inside(sys.argv[2], Path(sys.argv[3]), sys.argv[4], sys.argv[5])
    elif sys.argv[1] == "--docker-upload":
        docker_upload(str(Path(sys.argv[2]).resolve(strict=True)))
    elif sys.argv[1] == "--sftp":
        sftp_fixture(str(Path(sys.argv[2]).resolve(strict=True)))
    elif sys.argv[1] == "--sftp-upload":
        sftp_upload(str(Path(sys.argv[2]).resolve(strict=True)))
    else:
        docker_open(str(Path(sys.argv[1]).resolve(strict=True)))
