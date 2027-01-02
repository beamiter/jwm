#!/usr/bin/env python3
"""Exercise the session picker in a PTY with an isolated catalog and a slow loopback peer."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import socketserver
import subprocess as sp
import tempfile
import threading

import pexpect


def exercise(binary, work):
    env = dict(PATH=os.defpath, LANG="C.UTF-8", HOME=str(work), TERM="xterm-256color",
               XDG_RUNTIME_DIR=str(work), XDG_CONFIG_HOME=str(work / "config"))
    cli = [str(binary), "terminal", "session", "pool"]
    panes = [dict(app="forge", id=f"{i:032x}", label="fixture", pid=os.getpid(),
                  number=i, writable=True) for i in range(1, 13)]
    sessions = [dict(id=f"{p['number']:02x}" * 16, title=f"构建任务 {p['number']}",
                     role="edit" if p["number"] % 2 else "view", pane=p["id"]) for p in panes]
    joins = []

    class Catalog(socketserver.StreamRequestHandler):
        def handle(self):
            data = self.rfile.read(int.from_bytes(self.rfile.read(4), "big"))
            packet = json.loads(data)
            if packet["op"] == "list":
                reply = dict(status="catalog", panes=panes, sessions=sessions)
            else:
                assert packet["op"] == "join"
                joins.append(packet["id"])
                reply = dict(status="error", message="joined test row")
            data = json.dumps(reply).encode()
            self.wfile.write(len(data).to_bytes(4, "big") + data)

    def picker(*args, rows=34, cols=108, plain=False):
        return pexpect.spawn(cli[0], cli[1:] + list(args), cwd=str(work),
                             env=dict(env, NO_COLOR="1") if plain else env, encoding="utf-8",
                             dimensions=(rows, cols), timeout=5)

    def command(*args, denied=False):
        run = sp.run([*cli[:-1], *args], env=env, cwd=work, text=True, stdin=sp.DEVNULL,
                     capture_output=True, timeout=5)
        assert bool(run.returncode) == denied, (args, run.stderr)
        return run.stderr if denied else run.stdout

    with ExitStack() as stack:
        root = work / "jterm-remote-v1"
        root.mkdir()
        catalog = stack.enter_context(socketserver.UnixStreamServer(str(root / "forge.sessions"), Catalog))
        threading.Thread(target=catalog.serve_forever, daemon=True).start()
        stack.callback(catalog.shutdown)
        term = "构建 APP:Forge role:edit is:free"
        result = json.loads(command("probe", "--local", "--filter", term, "--json"))
        assert [row["id"] for row in result["sessions"]] == [s["id"] for s in sessions[::2]]
        assert result["remote_status"] == "local_only" and result["peer"] is None
        assert all(not {"pid", "pane", "source", "members"} & set(row) for row in result["sessions"])
        lines = command("probe", "--local", "--filter", "is:local id:0B").splitlines()
        assert len(lines) == 2 and "0b0b0b0b" in lines[1]
        assert not json.loads(command("probe", "--filter", "is:remote", "--json"))["sessions"]
        for invalid in ("x\ny", "a" * 257, "x\u202ey"):
            for sub in ("probe", "pool"):
                assert "256" in command(sub, "--filter", invalid, denied=True)
        original = sessions[1]["id"]
        sessions[1]["id"] = sessions[0]["id"][:6] + original[6:]
        assert "不唯一" in command("pool", "--filter", term, "--open", "010101", denied=True)
        sessions[1]["id"] = original
        assert "不符合筛选" in command("pool", "--filter", term, "--open", "010101,020202", denied=True)
        assert "会话 ID" in command("pool", "--filter", term, "--open", "forge", denied=True)
        assert not joins
        with picker("--filter", term, "--open", "010101") as child:
            child.expect_exact("joined test row")
            child.sendline()
            child.expect(pexpect.EOF)
        assert joins == [sessions[0]["id"]]
        joins.clear()
        print("ok  text and JSON filters, full-directory ID checks and all-or-nothing selection")

        with picker("--local", "--filter", "app:forge is:free") as child:
            child.expect_exact("匹配 12 / 12")
            child.send("m\r")
            child.expect_exact("打开已选的 0 个会话")
            child.send("1,2,3,4,5\r")
            child.expect_exact("打开已选的 5 个会话")
            child.send("r\r")
            child.expect_exact("打开已选的 5 个会话")
            # One removed, one republished under a new ID with the same
            # title, one new grant and one replaced process. Only #5 survives.
            previous = [s.copy() for s in sessions]
            sessions.pop(0)
            sessions[0]["id"] = "b" * 32
            sessions[1]["role"] = "view"
            panes[3]["pid"] += 1
            child.send("r\r")
            child.expect_exact("保留 1 · 取消 4")
            child.expect_exact("✓ 05050505")
            child.send("o\r")
            child.expect_exact("请核对保留的会话")
            child.expect_exact("✓ 05050505")
            assert not joins
            child.send("o\r")
            child.expect_exact("joined test row")
            child.sendline()
            child.expect(pexpect.EOF)
            assert joins == [previous[4]["id"]]
            sessions[:] = previous
            panes[3]["pid"] -= 1
            joins.clear()
        print("ok  refresh retains stable checks, removes changed sources and reviews partial results")

        line = sp.run([*cli, "--local"], env=dict(env, TERM="dumb"), cwd=work, text=True,
                      input="/id:0c\nq\n", capture_output=True, check=True, timeout=5)
        assert "匹配 1 / 12" in line.stdout and "0c0c0c0c" in line.stdout
        assert "\x1b" not in line.stdout and not joins
        with picker("--local") as child:
            child.expect_exact("多选会话")
            child.send("\x1b[6~")
            child.expect_exact("2/2")
            child.send("\x1b[5~")
            child.expect_exact("1/2")
            child.send("m\r")
            child.expect_exact("打开已选的 0 个会话")
            child.send("2\r")
            child.expect_exact("打开已选的 1 个会话")
            child.sendcontrol("f")
            child.expect_exact("Enter 筛选")
            child.send("构建 APP:Forge role:edit")
            child.expect_exact("匹配 6 / 12")
            child.send("\r")
            child.expect_exact("编号或 1,3")
            child.send("2\r")
            child.expect_exact("打开已选的 2 个会话")
            child.send("o\r")
            child.expect_exact("请核对跨页已选")
            child.expect_exact("02020202")
            child.expect_exact("03030303")
            assert not joins
            child.send("1\r")
            child.expect_exact("打开已选的 1 个会话")
            child.send("o\r")
            child.expect_exact("joined test row")
            child.sendline()
            child.expect(pexpect.EOF)
            assert joins == [sessions[2]["id"]]
        print("ok  pagination, live Unicode filter, hidden selections reviewed and exact ID joined")

        with picker("--local", rows=14, cols=40, plain=True) as child:
            child.expect_exact("搜索")
            child.send("/is:remote")
            child.expect_exact("匹配 0 / 12")
            child.sendcontrol("u")
            child.send("构建 #11👨‍💻")
            child.expect_exact("/构建 #11👨‍💻")
            child.send("\x7f")
            child.expect_exact("匹配 1 / 12")
            child.send("\x1b")
            child.expect_exact("01010101")
            child.setwinsize(34, 108)
            child.expect_exact("08080808")
            # With 8 visible rows and a page selector, slash is at y=16.
            child.send("\x1b[<0;20;16M\x1b[<0;20;16m")
            child.expect_exact("Enter 筛选")
            child.send("\x1b[200~id:0c\x1b[201~\r")
            child.expect_exact("匹配 1 / 12")
            child.expect_exact("0c0c0c0c")
            child.send("r\r")
            child.expect_exact("匹配 1 / 12")
            child.send("/\r")
            child.expect_exact("01010101")
            child.sendcontrol("q")
            child.expect(pexpect.EOF)
        print("ok  narrow NO_COLOR picker, grapheme backspace, cancel, resize, mouse and refresh")

        # An accepted TCP connection with no response simulates a stuck relay.
        listener = stack.enter_context(socket.socket())
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        root = work / "config/jwm/remote"
        root.mkdir(parents=True)
        (root / "relay.toml").write_text(f'address = "127.0.0.1:{listener.getsockname()[1]}"\n')
        (root / "session-pool.json").write_text(json.dumps(dict(local="lab", peer="slow")))
        for key in ["session-pool.key", "relay.key"]:
            sp.run([binary, "keygen", "--output", root / key], env=env, cwd=work, check=True,
                   capture_output=True, timeout=5)
        with picker("--filter", term) as child:
            child.expect_exact("slow 查找中", timeout=1.5)
            child.expect_exact("匹配 6 / 12")
            child.expect_exact("01010101")
            child.send("1\r")
            child.expect_exact("joined test row", timeout=1.5)
            child.sendline()
            child.expect(pexpect.EOF)
            assert joins == [sessions[2]["id"], sessions[0]["id"]]
        print("ok  local selection enters while a paired probe is still pending")


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jwm-remote", type=Path,
                        default=Path(__file__).resolve().parents[1] / "target/debug/jwm-remote")
    args = parser.parse_args()
    if not __debug__:
        parser.error("test requires assertions")
    with tempfile.TemporaryDirectory(prefix="jtp-picker-", dir="/tmp") as tmp:
        exercise(args.jwm_remote.resolve(), Path(tmp))
