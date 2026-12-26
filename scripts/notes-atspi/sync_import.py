#!/usr/bin/env python3
"""Experimental Notes import via real X11 input, AT-SPI and owned OpenSSH.

No existing notebook, key, display, session bus or XDG state is used. The
fixture-only mode exercises the actual installed helper and locks without a
display; it is not a substitute for the native gate.
"""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import select
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time

import probe

BODY = b"\xef\xbb\xbf# Imported native witness\r\nexact\r\n"
ORIGINAL = b"# Original native witness\noriginal\n"
NOTE = "研究.md"
ROW = f"查看 • {NOTE} · {len(BODY)} B · {hashlib.sha256(BODY).hexdigest()[:8]}"
DETAIL = "SSH 远程笔记详情"
PREVIEW = "SSH 远程笔记导入预览"
PICKER = "选择已启用正文读取的可信 SSH 配对 JSON"
IMPORT = "SSH 导入新笔记（实验）"
# The notebook index reads exact UTF-8; its title retains the leading BOM.
RESULT_ROW = "\ufeff# Imported native witness"


def require(condition, message):
    if not condition:
        raise probe.ProbeError(message)


def checked(*args, **kwargs):
    return subprocess.run(list(map(str, args)), check=True, timeout=kwargs.pop("timeout", 8), **kwargs)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=4)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=4)


def private_env(root):
    env = dict(os.environ, GIO_USE_VFS="local", GSETTINGS_BACKEND="memory",
               JWM_ATSPI_ISOLATED="1", WINIT_UNIX_BACKEND="x11",
               GDK_BACKEND="x11", XDG_SESSION_TYPE="x11")
    for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY",
                "DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS", "NO_AT_BRIDGE",
                "GTK_MODULES", "GTK_A11Y", "SSH_AUTH_SOCK"):
        env.pop(key, None)
    for key in ("HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
        path = root / key
        path.mkdir(mode=0o700)
        env[key] = str(path)
    return env


PRIVATE_DIRS = ("HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                "XDG_STATE_HOME", "XDG_RUNTIME_DIR")


def require_fresh_private(root, env):
    require(root is not None and root.is_absolute() and not root.is_symlink()
            and root.is_dir() and root.stat().st_uid == os.getuid()
            and root.stat().st_mode & 0o077 == 0, "private state root required")
    for key in PRIVATE_DIRS:
        path = root / key
        require(env.get(key) == str(path) and not path.is_symlink() and path.is_dir()
                and path.stat().st_uid == os.getuid()
                and path.stat().st_mode & 0o077 == 0 and not any(path.iterdir()),
                "test must use explicitly fresh private " + key)


def private_session_command(root, env, command):
    # The D-Bus daemon can create its own runtime service directories during
    # startup. Keep those outside the application's fresh runtime directory
    # instead of accepting pre-existing files or clearing the daemon's state.
    require_fresh_private(root, env)
    bus_runtime = root / "bus-runtime"
    bus_runtime.mkdir(mode=0o700)
    bus_env = dict(env, XDG_RUNTIME_DIR=str(bus_runtime))
    return bus_env, ["dbus-run-session", "--", "env",
                     "XDG_RUNTIME_DIR=" + env["XDG_RUNTIME_DIR"], *command]


class SSHFixture:
    def __init__(self, work, binaries, stack, log):
        self.work = work
        self.home = Path(os.environ["HOME"])
        self.bin = self.home / ".local/lib/jwm/notes-sync/current"
        self.bin.mkdir(parents=True)
        for name in ("jwm-notes-sync-lock", "jwm-notes-sync-preview"):
            shutil.copy2(binaries / name, self.bin / name)
        for name in ("host", "client"):
            checked("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", work / name)
        authorized = work / "authorized_keys"
        shutil.copyfile(work / "client.pub", authorized)
        authorized.chmod(0o600)
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            self.port = listener.getsockname()[1]
        self.user = pwd.getpwuid(os.getuid()).pw_name
        require(os.getuid() != 0 and re.fullmatch(r"[A-Za-z0-9_.-]+", self.user), "requires nonroot fixture user")
        self.known = work / "known_hosts"
        public = " ".join((work / "host.pub").read_text().split()[:2])
        self.known.write_text(f"[127.0.0.1]:{self.port} {public}\n")
        config = work / "sshd_config"
        config.write_text(f"""Port {self.port}
ListenAddress 127.0.0.1
HostKey {work / 'host'}
PidFile {work / 'pid'}
AuthorizedKeysFile {authorized}
StrictModes no
UsePAM no
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin no
AllowUsers {self.user}
AllowTcpForwarding no
X11Forwarding no
AllowAgentForwarding no
PermitTTY no
PrintMotd no
LogLevel ERROR
""")
        server = subprocess.Popen(["/usr/sbin/sshd", "-D", "-e", "-f", str(config)],
                                  stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        stack.callback(stop, server)
        end = time.monotonic() + 5
        while True:
            require(server.poll() is None, "private sshd exited")
            try:
                with socket.create_connection(("127.0.0.1", self.port), timeout=.1):
                    break
            except OSError:
                require(time.monotonic() < end, "private sshd not ready")
                time.sleep(.025)

    def pair(self, name, reverse):
        root = self.work / name
        root.mkdir()
        local, peer = root / "local", root / "peer"
        local.mkdir()
        peer.mkdir()
        identities = [bytes([1])*16 + bytes([2])*16, bytes([3])*16 + bytes([4])*16]
        if reverse:
            identities.reverse()
        for path, identity in zip((local, peer), identities):
            (path / ".jwm-notes-replica").write_bytes(identity)
        original = local / "original.md"
        original.write_bytes(ORIGINAL)
        (peer / NOTE).write_bytes(BODY)
        marker = root / "release-error"
        release_ready = root / "release-ready"
        release = root / "release"
        wrapper = root / "peer-helper"
        # Generated paths only; the controlled exit is after the real helper
        # has completed its protocol (including Q), not a physical network cut.
        wrapper.write_text("#!/bin/sh\n" + shlex.quote(str(self.bin / "jwm-notes-sync-lock"))
                           + ' "$@"\nr=$?\nif [ "$r" -eq 0 ] && [ -f '
                           + shlex.quote(str(marker)) + ' ]; then\n'
                           + '  : > ' + shlex.quote(str(release_ready)) + '\n'
                           + '  n=0; while [ ! -f ' + shlex.quote(str(release))
                           + ' ] && [ "$n" -lt 160 ]; do sleep 0.05; n=$((n+1)); done\n'
                           + '  exit 9\nfi\nexit "$r"\n')
        wrapper.chmod(0o700)
        witness = peer.stat()
        pair = root / "pair.json"
        pair.write_text(json.dumps({
            "local_root": str(local), "local_identity": identities[0].hex(),
            "peer_identity": identities[1].hex(), "peer_host": "127.0.0.1",
            "peer_user": self.user, "peer_port": self.port, "peer_root": str(peer),
            "peer_helper": str(wrapper), "known_hosts": str(self.known),
            "identity_file": str(self.work / "client"),
            "peer_body_read": {"device": witness.st_dev, "inode": witness.st_ino},
        }))
        return {"local": local, "peer": peer, "original": original, "pair": pair,
                "marker": marker, "release_ready": release_ready, "release": release,
                "identities": identities, "target": local / NOTE}

    def verify_preview(self, case):
        root, path = case["local"], case["pair"]
        st = root.stat()
        result = checked(self.bin / "jwm-notes-sync-preview", path, "--expect-local-root",
                         root, st.st_dev, st.st_ino, "--offers-json",
                         "--expect-pair-sha256", digest(path), capture_output=True, timeout=35)
        value = json.loads(result.stdout)
        require(value["preview_only"] is True and value["offers_total"] == 1
                and value["offers_omitted"] == 0 and value["offers"] == [{
                    "path": NOTE, "bytes": len(BODY), "sha256": hashlib.sha256(BODY).hexdigest()
                }], "unexpected exact helper preview receipt")
        self.verify_originals(case, False)
        return value

    def verify_originals(self, case, published, original=ORIGINAL):
        require(case["original"].read_bytes() == original, "original draft file changed")
        require((case["peer"] / NOTE).read_bytes() == BODY, "peer source changed")
        for root, token in zip((case["local"], case["peer"]), case["identities"]):
            require((root / ".jwm-notes-replica").read_bytes() == token, "replica identity changed")
            output = checked(self.bin / "jwm-notes-sync-lock", root,
                             input=b"JWMNS\x01LQ", capture_output=True, timeout=3)
            require(output.stdout == b"RL", "original lock not immediately reusable")
        if published:
            require(case["target"].read_bytes() == BODY, "import body mismatch")
        else:
            require(not case["target"].exists(), "unconfirmed import published")


class Desktop:
    def __init__(self, work, stack, log):
        import gi
        gi.require_version("Atspi", "2.0")
        from gi.repository import Atspi, Gio, GLib
        self.atspi, self.glib = Atspi, GLib
        self.roles = Atspi.Role
        server = subprocess.Popen(["Xvfb", "-displayfd", "1", "-screen", "0", "1280x900x24",
                                   "-noreset", "-nolisten", "tcp"], stdout=subprocess.PIPE, stderr=log)
        stack.callback(stop, server)
        require(select.select([server.stdout], [], [], 10)[0], "private Xvfb readiness timeout")
        display = server.stdout.readline().decode().strip()
        require(display.isdecimal() and server.poll() is None, "private Xvfb not ready")
        os.environ["DISPLAY"] = ":" + display
        server.stdout.close()
        require(Atspi.init() == 0, "AT-SPI unavailable")
        Atspi.set_timeout(1500, 3000)
        conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        conn.call_sync("org.a11y.Bus", "/org/a11y/bus", "org.freedesktop.DBus.Properties", "Set",
                       GLib.Variant("(ssv)", ("org.a11y.Status", "ScreenReaderEnabled", GLib.Variant("b", True))),
                       None, Gio.DBusCallFlags.NONE, 3000, None)
        receipt = work / "gtk-receipt"
        control = subprocess.Popen([sys.executable, str(Path(probe.__file__)), "--gtk", str(receipt)],
                                   stdout=log, stderr=log)
        stack.callback(stop, control)
        button = self.required(lambda: self.find(control.pid, probe.CONTROL, {self.roles.PUSH_BUTTON}),
                               "independent GTK positive control missing")
        require(probe.activate(button), "GTK positive control not actionable")
        self.required(lambda: receipt.exists() and receipt.read_text() == "activated\n",
                      "GTK activation receipt missing")
        stop(control)
        self.close_tool = work / "wm-close"
        # Request a real WM_DELETE_WINDOW, not XDestroyWindow or kill.
        source = Path(__file__).with_name("wm_close.c")
        checked("cc", "-Wall", "-Wextra", "-Werror", str(source), "-o", self.close_tool, "-lX11")

    @staticmethod
    def cmd(*args):
        return checked(*args, capture_output=True, text=True, timeout=4).stdout.strip()

    @staticmethod
    def required(fn, label, timeout=10):
        value = probe.wait(fn, timeout)
        require(value is not None, label)
        return value

    def find(self, pid, label, roles):
        try:
            desktop = self.atspi.get_desktop(0)
            desktop.clear_cache()
            apps = [n for n in probe.children(desktop) if n.get_process_id() == pid]
            require(len(apps) <= 1, "ambiguous app identity")
            return probe.named(apps[0] if apps else None, label, roles, fresh=True)
        except probe.TreeTransition:
            return None
        except self.glib.Error as error:
            if probe.retired_atspi_node(error):
                return None
            raise

    def button(self, pid, label):
        return self.find(pid, label, {self.roles.PUSH_BUTTON})

    def modal(self, pid, title):
        return self.find(pid, title, {self.roles.DIALOG})

    def message(self, pid, title):
        node = self.modal(pid, title)
        return node.get_description() if node is not None else None

    def window(self, pid):
        result = subprocess.run(["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
                                capture_output=True, text=True, timeout=3)
        if result.returncode == 1:
            return None
        result.check_returncode()
        wins = result.stdout.splitlines()
        require(len(wins) <= 1, "multiple owned windows")
        return wins[0] if wins else None

    def owner(self, pid, wid):
        # Every injected action targets the same live, focused window.
        actual = self.cmd("xprop", "-id", wid, "_NET_WM_PID")
        require(re.search(r"= (\d+)$", actual) is not None
                and int(re.search(r"= (\d+)$", actual).group(1)) == pid, "window owner changed")
        require(self.cmd("xdotool", "getwindowfocus") == wid, "owned window lost focus")

    def send(self, pid, wid, *args):
        self.owner(pid, wid)
        self.cmd("xdotool", *args)

    def click(self, pid, wid, label):
        node = self.required(lambda: self.button(pid, label), f"button missing: {label}")
        component = node.get_component_iface()
        require(component is not None, "button has no native geometry")
        bounds = component.get_extents(self.atspi.CoordType.WINDOW)
        geometry = dict(line.split("=", 1) for line in self.cmd("xdotool", "getwindowgeometry", "--shell", wid).splitlines())
        require(bounds.width > 0 and bounds.height > 0 and bounds.x >= 0 and bounds.y >= 0
                and bounds.x + bounds.width <= int(geometry["WIDTH"])
                and bounds.y + bounds.height <= int(geometry["HEIGHT"]), "button outside owned window")
        x, y = bounds.x + bounds.width//2, bounds.y + bounds.height//2
        self.send(pid, wid, "mousemove", "--window", wid, str(x), str(y), "click", "1")

    def capture(self, pid, wid, path):
        self.owner(pid, wid)
        checked("import", "-window", wid, path, timeout=5)


def review_page(message):
    match = re.match(r"仅查看 · 详情 (\d+) / (\d+)(?:\n|$)", message)
    require(match is not None, "missing exact detail page identity")
    page, total = map(int, match.groups())
    require(1 <= page <= total <= 64, "invalid detail page count")
    return page, total


DETAIL_FIELDS = ("远程笔记（完整名称）", "名称精确码点（Unicode）", "正文大小（字节）",
                 "正文 SHA-256", "目标笔记本（完整路径）", "配对配置（完整路径）", "配对 SHA-256")


def verify_details(lines, case):
    values = {}
    current = None
    for line in lines:
        if line in DETAIL_FIELDS:
            require(line not in values, "duplicate reviewed identity field")
            current = line
            values[current] = ""
        else:
            require(current is not None, "identity field has no heading")
            values[current] += line
    require(tuple(values) == DETAIL_FIELDS, "missing or reordered reviewed identity fields")
    expected = {
        DETAIL_FIELDS[0]: NOTE,
        DETAIL_FIELDS[1]: "".join(f"{ord(c):x} " for c in NOTE),
        DETAIL_FIELDS[2]: str(len(BODY)),
        DETAIL_FIELDS[3]: hashlib.sha256(BODY).hexdigest(),
        DETAIL_FIELDS[4]: str(case["local"]),
        DETAIL_FIELDS[5]: str(case["pair"]),
        DETAIL_FIELDS[6]: digest(case["pair"]),
    }
    require(values == expected, "reviewed identity differs from exact fixture selection")


def open_review(desktop, child, wid, case):
    pid = child.pid
    desktop.send(pid, wid, "key", "--clearmodifiers", "ctrl+k")
    desktop.required(lambda: desktop.find(pid, "搜索命令", {desktop.roles.ENTRY, desktop.roles.TEXT}),
                     "palette query missing")
    desktop.send(pid, wid, "type", "--clearmodifiers", "--delay", "20", "ssh")
    desktop.click(pid, wid, PREVIEW)
    desktop.required(lambda: desktop.modal(pid, PICKER), "pair picker missing")
    desktop.send(pid, wid, "key", "--clearmodifiers", "ctrl+a")
    desktop.send(pid, wid, "type", "--clearmodifiers", "--delay", "1", str(case["pair"]))
    desktop.send(pid, wid, "key", "--clearmodifiers", "Return")
    desktop.required(lambda: desktop.button(pid, ROW), "exact returned offer missing", timeout=35)
    desktop.click(pid, wid, ROW)
    message = desktop.required(lambda: desktop.message(pid, DETAIL), "selected details missing")
    require(NOTE in message, "selected detail is not the original exact note")
    page, total = review_page(message)
    reviewed_lines = message.splitlines()[1:-1]
    require(page == 1, "review did not begin on the first identity page")
    while page < total:
        require(desktop.button(pid, "导入新笔记") is None, "confirmation appeared before final review")
        previous = message
        desktop.click(pid, wid, "下一页")
        message = desktop.required(lambda: (current if (current := desktop.message(pid, DETAIL)) and current != previous else None),
                                   "details did not advance")
        new_page, new_total = review_page(message)
        require(new_total == total and new_page == page + 1, "detail pages skipped or changed")
        page = new_page
        reviewed_lines.extend(message.splitlines()[1:-1])
        require(not case["target"].exists(), "unconfirmed selection published")
    verify_details(reviewed_lines, case)
    desktop.required(lambda: desktop.button(pid, "导入新笔记"), "explicit final confirmation missing")
    pages = total
    return pages


def native_case(desktop, fixture, binary, case, late, evidence, log, stack):
    child = subprocess.Popen([str(binary), "--notebook", str(case["local"]), "--", str(case["original"])],
                             stdout=log, stderr=log)
    stack.callback(stop, child)
    pid = child.pid
    wid = desktop.required(lambda: desktop.window(pid), "Notes window missing")
    desktop.cmd("xdotool", "windowfocus", "--sync", wid)
    desktop.required(lambda: desktop.find(pid, probe.EDITOR, {desktop.roles.TEXT, desktop.roles.ENTRY,
                                                              desktop.roles.DOCUMENT_TEXT}), "original editor missing")
    require("Original native witness" in desktop.cmd("xprop", "-id", wid, "_NET_WM_NAME"), "wrong original window")
    pages = open_review(desktop, child, wid, case)
    print(f"native {'late' if late else 'normal'}: exact {pages} review pages observed", flush=True)
    if not late:
        # An unfocused Return on the final detail must not imply confirmation.
        desktop.send(pid, wid, "key", "--clearmodifiers", "Return")
        desktop.required(lambda: desktop.modal(pid, DETAIL) is None, "unfocused Return did not dismiss the detail")
        require(not case["target"].exists(), "unfocused Return imported a note")
        pages = open_review(desktop, child, wid, case)
    desktop.capture(pid, wid, evidence / f"{'late' if late else 'normal'}-review.png")
    if late:
        case["marker"].write_text("controlled release error\n")
    desktop.click(pid, wid, "导入新笔记")
    desktop.required(lambda: case["target"].exists(), "new note was not published", timeout=35)
    require(case["target"].read_bytes() == BODY, "published bytes differ")
    print(f"native {'late' if late else 'normal'}: exact body published", flush=True)
    if late:
        desktop.required(lambda: case["release_ready"].exists(), "real helper did not reach release acknowledgement gate")
        desktop.required(lambda: desktop.button(pid, "请求取消"), "pending owner not observable before late close")
        desktop.send(pid, wid, "type", "--clearmodifiers", "MUST-NOT-EDIT")
        desktop.owner(pid, wid)
        checked(desktop.close_tool, wid)
        desktop.required(lambda: (m if (m := desktop.message(pid, IMPORT)) and "已请求取消" in m else None),
                         "close request did not preserve pending owner")
        require(child.poll() is None, "close removed pending window")
        case["release"].write_text("observed cancellation request\n")
        print("native late: WM_DELETE_WINDOW left owner pending; release gate acknowledged", flush=True)
    result = desktop.required(lambda: (m if (m := desktop.message(pid, IMPORT)) and "新笔记已导入" in m else None),
                              "terminal publication receipt missing", timeout=35)
    require(("释放确认失败" in result) == late, "release observation mismatch")
    desktop.capture(pid, wid, evidence / f"{'late' if late else 'normal'}-result.png")
    fixture.verify_originals(case, True)
    desktop.click(pid, wid, "关闭")
    desktop.required(lambda: desktop.button(pid, RESULT_ROW), "originating notebook did not refresh")
    require("Original native witness" in desktop.cmd("xprop", "-id", wid, "_NET_WM_NAME"), "import replaced original editor")
    # Explicit input and save in the same original window, not in the newly
    # imported note. A hidden edit during the pending import fails this oracle.
    desktop.send(pid, wid, "key", "--clearmodifiers", "ctrl+End")
    desktop.send(pid, wid, "type", "--clearmodifiers", "native-proof")
    desktop.send(pid, wid, "key", "--clearmodifiers", "ctrl+s")
    desktop.required(lambda: case["original"].read_bytes() == ORIGINAL + b"native-proof",
                     "original editor identity/content was not preserved")
    fixture.verify_originals(case, True, ORIGINAL + b"native-proof")
    desktop.capture(pid, wid, evidence / f"{'late' if late else 'normal'}-resumed.png")
    stop(child)
    return {"detail_pages": pages, "late_close": late, "result": result,
            "body_sha256": hashlib.sha256(BODY).hexdigest(), "locks_reusable": True,
            "original_editor_explicit_save": True}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--evidence-dir", type=Path, required=True)
    parser.add_argument("--fixture-only", action="store_true")
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--private-root", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    args.bin_dir = args.bin_dir.resolve()
    args.evidence_dir = args.evidence_dir.resolve()
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-native-import-bus-") as directory:
            env = private_env(Path(directory))
            command = [sys.executable, str(Path(__file__).resolve()), "--bin-dir", str(args.bin_dir),
                       "--evidence-dir", str(args.evidence_dir), "--under-bus", "--private-root", directory]
            if args.fixture_only:
                command.append("--fixture-only")
            else:
                env, command = private_session_command(Path(directory), env, command)
            return subprocess.call(command, env=env)
    private = args.private_root
    require_fresh_private(private, os.environ)
    args.evidence_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="jwm-native-import-") as directory, ExitStack() as stack:
        work = Path(directory)
        log = stack.enter_context((args.evidence_dir / "processes.log").open("w"))
        # Never attach to any existing display, even when invoked manually.
        os.environ.pop("DISPLAY", None)
        desktop = None if args.fixture_only else Desktop(work, stack, log)
        fixture = SSHFixture(work, args.bin_dir, stack, log)
        results = []
        for name, late in (("normal", False), ("late", True)):
            case = fixture.pair(name, late)
            offer = fixture.verify_preview(case)
            if args.fixture_only:
                results.append({"mode": name, "offer": offer, "native": False})
            else:
                results.append({"mode": name, "native": True, **native_case(
                    desktop, fixture, args.bin_dir / "jwm-notes", case, late,
                    args.evidence_dir, log, stack)})
        result = {"scope": "real helper only" if args.fixture_only else "private X11/XTEST + AT-SPI + loopback SSH; not physical",
                  "cases": results}
        (args.evidence_dir / "report.json").write_text(json.dumps(result, ensure_ascii=False, indent=2)+"\n")
        print(json.dumps(result, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
