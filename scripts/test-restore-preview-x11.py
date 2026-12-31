#!/usr/bin/env python3
"""Isolated Xvfb regression for the default restore shortcut (no live desktop).

Build jwm and jwm-tool with the selected backend first. Requires Xvfb,
dbus-run-session, xdpyinfo, xdotool and xmessage.
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("private_desktop", ROOT / "eva/tests/desktop-ipc.py")
FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FIXTURE)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", choices=("x11rb", "xcb"), default="x11rb")
    parser.add_argument("--bin-dir", type=Path,
                        default=Path(os.environ.get("JWM_TEST_BIN_DIR", ROOT / "target/debug")))
    args = parser.parse_args()
    binary = args.bin_dir / "jwm"
    tool = args.bin_dir / "jwm-tool"
    for command in ["Xvfb", "dbus-run-session", "xdpyinfo", "xdotool", "xmessage"]:
        if not shutil.which(command):
            raise RuntimeError(f"missing required executable: {command}")
    with tempfile.TemporaryDirectory(prefix="jwm-restore-x11-") as directory:
        work = Path(directory)
        env = FIXTURE.isolated_environment()
        for var in ("HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "XDG_CACHE_HOME",
                    "XDG_STATE_HOME", "XDG_DATA_HOME"):
            (work / var).mkdir(mode=0o700)
            env[var] = str(work / var)
        # Xvfb's software EGL can lack pixmap imports. Use the same GLX
        # path as the other picker tests unless explicitly testing an API.
        env.update(LIBGL_ALWAYS_SOFTWARE="1", DBUS_SYSTEM_BUS_ADDRESS="unix:path=" + str(work / "no-system-bus"),
                   JWM_COMPOSITOR_API=os.environ.get("JWM_COMPOSITOR_API", "glx"))
        children = FIXTURE.Children()
        log = work / "session.log"

        def run(*args):
            return subprocess.check_output(args, env=env, text=True, stderr=subprocess.STDOUT, timeout=10)

        def wait_for(predicate):
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                try:
                    result = predicate()
                    if result:
                        return result
                except (subprocess.CalledProcessError, OSError, ValueError):
                    pass
                time.sleep(0.05)
            raise AssertionError("timed out waiting for X11/JWM state")

        def msg(name, args=None):
            command = [tool, "msg", name, "--raw"]
            if args is not None:
                command += ["--args", json.dumps(args)]
            result = json.loads(run(*command))
            assert result.get("success", True), result
            return result.get("data", result)

        def windows():
            return msg("get_windows")

        def key(chord):
            run("xdotool", "key", "--clearmodifiers", chord)
            time.sleep(0.15)

        try:
            env["DISPLAY"] = children.display("Xvfb", env, work)
            run("xdpyinfo")
            run(binary, "--backend", args.backend, "--gen-config")
            config = work / "XDG_CONFIG_HOME/jwm/config_x11.toml"
            text = FIXTURE.disable_desktop_shell(config.read_text())
            text = FIXTURE.edit_setting(text, "status_bar", "show_bar", "false")
            text = FIXTURE.edit_setting(text, "behavior", "wallpaper_effect", '"off"', False)
            config.write_text(text)
            children.spawn(["dbus-run-session", "--", binary, "--backend", args.backend], env, log)
            wait_for(lambda: msg("get_monitors"))
            children.spawn(["xmessage", "-name", "RestoreRegression", "-geometry", "400x260+120+100",
                            "restore regression"], env, work / "client.log")
            target = wait_for(lambda: next((w for w in windows() if "RestoreRegression" in str(w)), None))
            target_id = target["id"]
            current = lambda: next(w for w in windows() if w["id"] == target_id)
            wait_for(lambda: current().get("is_focused"))
            if not current()["is_floating"]:
                msg("togglefloating")
            before = wait_for(lambda: (w if (w := current())["is_floating"] else None))
            key("alt+n")
            wait_for(lambda: current()["is_minimized"])
            hidden = current()
            key("alt+ctrl+n")
            wait_for(lambda: msg("get_system_ui")["kind"] == "launcher")
            key("Escape")
            wait_for(lambda: not msg("get_system_ui")["active"])
            after_cancel = current()
            for field in ["is_minimized", "tags", "x", "y", "w", "h", "is_focused"]:
                assert after_cancel[field] == hidden[field], (field, hidden, after_cancel)
            msg("view", {"tag": 2})
            key("alt+ctrl+n")
            wait_for(lambda: msg("get_system_ui")["kind"] == "launcher")
            key("Return")
            restored = wait_for(lambda: w if not (w := current())["is_minimized"] and w["is_focused"] else None)
            for field in ["tags", "x", "y", "w", "h"]:
                assert restored[field] == before[field], (field, before, restored)
            print("PASS: Alt+N; Alt+Ctrl+N/Escape cancellation; cross-tag floating restore, geometry and focus")
        except BaseException:
            if log.exists():
                print(log.read_text(errors="replace")[-12000:])
            raise
        finally:
            children.close()


if __name__ == "__main__":
    main()
