#!/usr/bin/env python3
"""Exercise two private desktops and their real PTYs, with a loopback-only relay."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import runpy
import shutil
import socket
import subprocess as sp
import sys
import tempfile

import pexpect


def exercise(h, lab):
    wait = lab["eventually"]
    host, guest = h.env["studio"], h.env["office"]
    cli = [str(h.jwm), "terminal", "session"]
    h.start_relay()
    directories = []
    for env, local, peer in [(host, "studio", "office"), (guest, "office", "studio")]:
        root = Path(env["XDG_CONFIG_HOME"]) / "jwm/remote"
        directories.append(root)
        root.mkdir(parents=True)
        (root / "relay.toml").write_text(f'address = "{h.relay}"\n')
        (root / "session-pool.json").write_text(json.dumps(dict(local=local, peer=peer)))
        shutil.copyfile(h.key, root / "relay.key")
        if env is host:
            h.start(
                "pair-key", env, h.jwm, "keygen", "--output", root / "session-pool.key", check=True
            )
        else:
            shutil.copyfile(directories[0] / "session-pool.key", root / "session-pool.key")
        bindir = Path(env["HOME"]) / ".local/bin"
        bindir.mkdir(parents=True)
        (bindir / "jwm-remote").symlink_to(h.jwm)
        for app in lab["APPS"]:
            (bindir / app).symlink_to(h.args.bin_dir / app)
        env["PATH"] = str(bindir) + ":/usr/bin:/bin"
        binary = h.args.legacy_remote if env is guest and h.args.legacy_remote else h.jwm
        h.start(local + "-broker", env, binary, *cli[1:], "serve", "--allow-input")

    def cmd(*args, env=host, raw=False, fail=False, binary=h.jwm):
        result = sp.run(
            [binary, *cli[1:], *args, *(() if raw else ("--json",))],
            cwd=h.path,
            stdin=sp.DEVNULL,
            env=env,
            capture_output=True,
            timeout=12,
            text=True,
        )
        assert bool(result.returncode) == fail, (args, result.stderr)
        return result.stdout if raw or fail else json.loads(result.stdout)

    def cli_tty(*args, env=guest, cols=108):
        return pexpect.spawn(
            cli[0],
            cli[1:] + list(args),
            cwd=str(h.path),
            env=env,
            encoding="utf-8",
            timeout=10,
            dimensions=(34, cols),
        )

    def x(*parts):
        proc = sp.run(["xdotool", *parts], env=guest, capture_output=True, text=True, timeout=6)
        return proc.stdout.strip()

    for app in ["anvil", "forge", "frost"]:
        h.launch("studio", app)
    h.launch("office", "ember")
    wait(
        lambda: len(cmd("list")["panes"]) == 3 and len(cmd("list", env=guest)["panes"]) == 1,
        "panes",
    )
    panes = {p["app"]: p for p in cmd("list")["panes"]}
    files = {app: h.path / "studio" / app / "received" for app in panes}
    for path in files.values():
        wait(path.exists, "real PTY")
    private = cmd("share", panes["frost"]["id"], "--title", "local only", "--role", "edit")["id"]
    assert len(cmd("probe", "--local")["sessions"]) == 1
    assert not cmd("probe", env=guest)["sessions"]
    with cli_tty("manage", panes["anvil"]["id"], env=host) as p:
        p.expect_exact("公网可控")
        p.sendline("w")
        p.expect_exact("确认共享")
        p.sendline("")
        p.expect(pexpect.EOF)
    assert len(cmd("list")["sessions"]) == 1
    with cli_tty("manage", panes["anvil"]["id"], env=host) as p:
        p.expect_exact("公网可控")
        p.sendline("w")
        p.expect_exact("确认共享")
        p.sendline("y")
        p.expect_exact("撤回公网共享")
        p.sendline("")
        p.expect(pexpect.EOF)
    one = next(r for r in cmd("list")["sessions"] if r["id"] != private)
    two = cmd("share", panes["forge"]["id"], "--title", one["title"], "--role", "edit")
    cmd("publish", two["id"], "--role", "edit", raw=True)

    def probe(n=2):
        def read():
            report = cmd("probe", env=guest)
            assert "local only" not in str(report)
            assert all(
                k not in str(report)
                for k in ("session_key", "frame", "proposals", "members", "pid")
            )
            return report if len(report["sessions"]) == n else None

        return wait(read, "paired pool")["sessions"]

    first, second = probe()
    assert [first["id"], second["id"]] == [one["id"], two["id"]]
    assert not cmd("status", first["id"])["members"]
    assert not cmd("probe", "--local", env=guest)["sessions"]
    print(
        "ok  source preview, cancellation, public opt-in, metadata-only discovery, private pane hidden"
    )
    wrong = directories[1] / "session-pool.key"
    wrong.write_text("04" * 32 + "\n")
    assert not cmd("probe", env=guest)["sessions"]
    shutil.copyfile(directories[0] / wrong.name, wrong)
    probe()
    print("ok  incorrect pair key cannot discover sessions")
    old = set(x("search", "--onlyvisible", "--class", "ember").splitlines())
    with cli_tty("mirror", "--name", "Ember") as p:
        p.expect_exact("多选会话")

        # Mouse hit targets in the 108x34 picker. Toggle both rows,
        # deselect one, then use the page shortcut to complete the set.
        def click(y):
            p.send(f"\x1b[<0;20;{y}M\x1b[<0;20;{y}m")

        click(8)
        p.expect_exact("选中本页")
        click(6)
        p.expect_exact("打开已选的 1 个会话")
        click(7)
        p.expect_exact("打开已选的 2 个会话")
        click(6)
        p.expect_exact("打开已选的 1 个会话")
        p.sendline("a")
        p.expect_exact("打开已选的 2 个会话")
        p.sendline("o")
        p.expect_exact("直接输入")
        p.expect_exact(first["id"][:8])
        p.expect_exact("anvil")
        wait(lambda: cmd("status", two["id"])["members"] == ["Ember"], "second viewer")
        new = wait(
            lambda: set(x("search", "--onlyvisible", "--class", "ember").splitlines()) - old,
            "new window",
        )
        (window,) = new
        x("windowraise", window, "windowfocus", "--sync", window, "sleep", "0.55")
        assert all(r["connections"] == 1 and not r["occupied"] for r in probe())
        if h.args.legacy_remote:
            legacy = cmd("probe", env=guest, binary=h.args.legacy_remote)["sessions"]
            assert len(legacy) == 2 and all(r["occupied"] and "connections" not in r for r in legacy)
        assert cmd("seal", one["id"])["admission"]["sealed"]
        assert probe(1)[0]["id"] == two["id"]
        assert {r["id"] for r in cmd("probe", "--local")["sessions"]} == {two["id"], private}
        with cli_tty("mirror", first["id"], "--pool-slot", first["slot"]) as cached:
            cached.expect_exact("源端已锁定接入")
            cached.expect_exact("回车关闭")
            cached.sendline("")
            cached.expect(pexpect.EOF)
        p.send("alpha\r")
        x("type", "--delay", "40", "beta")
        x("key", "Up", "Return")
        wait(lambda: files["anvil"].read_bytes() == b"alpha\r", "exact first pane")
        wait(lambda: files["forge"].read_bytes() == b"beta\x1b[A\r", "exact second pane")
        assert not files["frost"].read_bytes()
        assert not cmd("unseal", one["id"])["admission"]["sealed"]
        assert probe()[0]["slot"] == first["slot"]
        print("ok  sealed session hidden locally and remotely, cached join refused, existing mirrors live")
        with ExitStack() as stack:
            # Race the same pinned snapshot from three more terminals.
            def attach(name):
                return stack.enter_context(cli_tty(
                    "mirror", first["id"], "--pool-slot", first["slot"], "--name", name
                ))

            peers = [attach(name) for name in ("Forge", "Frost", "Aether")]
            for peer in peers:
                peer.expect_exact("直接输入")
            full = probe()[0]
            assert full["connections"] == 4 and full["occupied"]
            assert full["slot"] == first["slot"]
            extra = attach("fifth")
            extra.expect_exact("回车关闭")
            extra.sendline("")
            extra.expect(pexpect.EOF)
            assert sorted(cmd("status", one["id"])["members"]) == ["Aether", "Ember", "Forge", "Frost"]

            def assign(name):
                connections = cmd("status", one["id"])["admission"]["connections"]
                member, = [c["member"] for c in connections if c["name"] == name]
                report = cmd("writer", one["id"], "--member", str(member))
                assert report["admission"]["writer"] == member
                return f"主笔 #{member} {name}"

            def confirm(peers):
                for peer in peers:
                    peer.expect_exact("输入已恢复")
                    peer.send("before-confirm\r")
                    peer.sendcontrol("g")
                    peer.expect_exact("直接输入")

            label = assign("Ember")
            p.expect_exact("主笔 · 直接输入")
            for peer in peers:
                peer.expect_exact(label)
                peer.send("not-the-writer\r")
            p.send("lead\r")
            expected = b"alpha\rlead\r"
            wait(lambda: files["anvil"].read_bytes() == expected, "only assigned editor wrote")
            cmd("writer", one["id"], "--clear")
            confirm(peers)
            assert files["anvil"].read_bytes() == expected

            p.sendcontrol("t")
            p.expect_exact("专注输入")
            for peer in peers:
                peer.expect_exact("Ember 专注中")
                peer.send("blocked")
            p.sendcontrol("t")
            peers[0].expect_exact("直接输入")
            peers[0].sendcontrol("t")
            p.expect_exact("Forge 专注中")
            connected = cmd("seal", one["id"])["admission"]["connections"]
            holder, = [c for c in connected if c["focused"]]
            assert holder["name"] == "Forge"
            remaining = cmd("remove", one["id"], "--member", str(holder["member"]))
            assert remaining["admission"]["sealed"] and len(remaining["members"]) == 3
            peers[0].expect(pexpect.EOF)
            p.expect_exact("直接输入")
            cmd("unseal", one["id"])
            vacancy = probe()[0]
            assert vacancy["connections"] == 3 and not vacancy["occupied"]
            assert not cmd("status", one["id"])["focus"]
            # The three remaining viewers may occupy non-contiguous
            # routes. Discovery's count is a preference, never a pin.
            peers[0] = stack.enter_context(cli_tty("pool", "--open", one["id"], "--name", "Forge"))
            peers[0].expect_exact("直接输入")
            assert probe()[0]["connections"] == 4
            label = assign("Forge")
            peers[0].expect_exact("主笔 · 直接输入")
            remaining = [p, *peers[1:]]
            for peer in remaining:
                peer.expect_exact(label)
            peers[0].sendcontrol("q")
            peers[0].expect(pexpect.EOF)
            for peer in remaining:
                peer.expect_exact("输入已暂停")
                peer.send("writer-left\r")
            paused = cmd("status", one["id"])
            assert paused["input_paused"] and not paused["admission"].get("writer")
            cmd("resume", one["id"])
            confirm(remaining)
            peers[0] = attach("Forge")
            peers[0].expect_exact("直接输入")
            assert files["anvil"].read_bytes() == expected
            print("ok  paired writer badge, exclusive input, explicit resume and pause on departure")
            cmd("withdraw", one["id"], raw=True)
            for peer in [p, *peers]:
                peer.expect(pexpect.EOF)
        print("ok  four paired mirrors, hard limit, focus handoff, removal, rejoin and group withdrawal")
        assert not cmd("status", one["id"])["members"]
        x("type", "post")
        wait(lambda: files["forge"].read_bytes().endswith(b"post"), "independent mirror survived")
        x("key", "ctrl+q")
        wait(lambda: not cmd("status", two["id"])["members"], "second detach")
    print("ok  parallel same-title mirrors, exact per-pane keys and isolated withdrawal")
    cmd("publish", one["id"], "--role", "view", raw=True)
    replacement = probe()[0]
    assert replacement["slot"] != first["slot"] and replacement["role"] == "view"
    with cli_tty("mirror", first["id"], "--pool-slot", first["slot"]) as p:
        p.expect_exact("回车关闭")
        p.sendline("")
        p.expect(pexpect.EOF)
    with cli_tty("pool", "--open", one["id"]) as p, ExitStack() as stack:
        p.expect_exact("只读")
        # Fresh discovery yields hints 1, 2, 3. Then make all four recover
        # using only their already authenticated publication, without a probe.
        others = []
        for name in ("Forge", "Frost", "Aether"):
            peer = stack.enter_context(cli_tty("pool", "--open", one["id"], "--name", name))
            peer.expect_exact("只读")
            others.append(peer)
        lab["stop"](h.relay_server)
        for peer in [p, *others]:
            peer.expect_exact("正在重连")
            peer.send("during-outage\r")
        h.start_relay()
        for peer in [p, *others]:
            peer.expect_exact("已重连", timeout=17)
            peer.sendcontrol("g")
            peer.expect_exact("只读")
            peer.send("blocked\r")
        resumed = probe()[0]
        assert resumed["connections"] == 4 and resumed["slot"] == replacement["slot"]
        assert files["anvil"].read_bytes() == expected
        for peer in [p, *others]:
            peer.sendcontrol("q")
            peer.expect(pexpect.EOF)
    print("ok  four pinned viewers recover across relay restart without replay or elevation")
    cmd("pause", two["id"])
    assert probe()[1]["paused"]
    cmd("resume", two["id"])
    print("ok  stale publication refused, read-only enforced, pause reported")
    local_pane = cmd("list", env=guest)["panes"][0]
    local = cmd("share", local_pane["id"], "--role", "edit", env=guest)
    mixed = probe(3)
    assert mixed[0]["origin"] == "local" and mixed[0]["id"] == local["id"]
    with cli_tty("pool", cols=44) as p:
        p.expect_exact("共享池")
        p.expect_exact("studio")
        p.sendline("1")
        p.expect_exact("直接输入")
        p.send("private")
        wait(lambda: (h.path / "office/ember/received").read_bytes() == b"private", "local pool")
        p.sendcontrol("q")
        p.expect(pexpect.EOF)
    cmd("stop", one["id"])
    assert probe(2)[1]["id"] == two["id"]
    cmd("stop", two["id"])
    assert probe(1)[0]["id"] == local["id"]
    assert not files["frost"].read_bytes()
    print("ok  narrow mixed pool, local interactive attach, stop and prune")
    if h.args.legacy_remote:
        cmd("publish", local["id"], "--role", "view", env=guest, raw=True, binary=h.args.legacy_remote)
        legacy = next(r for r in cmd("probe")["sessions"] if r["id"] == local["id"])
        assert "connections" not in legacy and not legacy["occupied"]
        with cli_tty("pool", "--open", local["id"], env=host) as p:
            p.expect_exact("只读")
            p.sendcontrol("q")
            p.expect(pexpect.EOF)
        cmd("withdraw", local["id"], env=guest, raw=True, binary=h.args.legacy_remote)
        print("ok  v1 client against v2 host and v2 discovery and attach to v1 host")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument(
        "--core-dir", type=Path, default=Path(__file__).resolve().parents[2] / "jterm_core"
    )
    parser.add_argument("--jwm-remote", type=Path)
    parser.add_argument("--relay-binary", type=Path)
    parser.add_argument("--legacy-remote", type=Path, help="Optional original single-viewer pool binary")
    args = parser.parse_args()
    lab = runpy.run_path(str(args.core_dir / "scripts/native-terminal-remote-smoke.py"))
    if os.getpid() != 1:
        with tempfile.TemporaryDirectory(prefix="jtp-x-") as tmp:
            return sp.call(
                [
                    "xvfb-run",
                    "-a",
                    "-s",
                    "-screen 0 1650x1050x24 -nolisten tcp",
                    "unshare",
                    "--user",
                    "--map-current-user",
                    "--keep-caps",
                    "--net",
                    "--pid",
                    "--fork",
                    "--mount-proc",
                    "sh",
                    "-ec",
                    'ip link set lo up; exec "$@"',
                    "sh",
                    sys.executable,
                    "-Bu",
                    *sys.argv,
                ],
                env=lab["private_env"](Path(tmp)),
            )
    if (
        not __debug__
        or {n for _, n in socket.if_nameindex()} != {"lo"}
        or not os.environ.get("DISPLAY")
    ):
        parser.error("requires assertions, Xvfb and loopback isolation")
    args.bin_dir = args.bin_dir.resolve()
    if args.relay_binary:
        args.relay_binary = args.relay_binary.resolve()
    if args.legacy_remote:
        args.legacy_remote = args.legacy_remote.resolve()
    args.backend, args.mode, args.netns, args.tabs = "x11", "raw", False, False
    with tempfile.TemporaryDirectory(prefix="jtp-", dir="/tmp") as tmp, ExitStack() as stack:
        h = lab["Harness"](Path(tmp), args, stack)
        if args.jwm_remote:
            h.jwm = args.jwm_remote.resolve()
        exercise(h, lab)
    return 0


if __name__ == "__main__":
    os.umask(0o077)
    sys.exit(main())
