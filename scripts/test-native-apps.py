#!/usr/bin/env python3
"""Exercise native Cairo windows on private Xvfb and D-Bus sessions.

Requires Xvfb, xdotool, xprop (x11-utils), xclip, ImageMagick, D-Bus, cc and Pillow. Never
uses the user's display, session bus, notes, or application defaults. Build the
apps before running.
"""
import argparse
import io
import os
import re
import signal
import threading
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]


def require_tools():
    # Check before starting any session: a missing probe must not look like an
    # application that never created its window.
    for tool in ("dbus-run-session", "Xvfb", "xdotool", "xprop", "xclip", "import", "cc"):
        if not shutil.which(tool):
            raise SystemExit(f"Required tool unavailable: {tool}")


def find_window(command, name):
    # Winit publishes the Unicode title in _NET_WM_NAME;
    # xdotool's legacy WM_NAME search interprets it as Latin-1.
    ids = command("xdotool", "search", "--onlyvisible", "--class", "org.jwm").splitlines()
    return next((identifier for identifier in ids
                 if re.search(name, command("xprop", "-id", identifier, "_NET_WM_NAME"))), None)


def type_block_fixture(kind, fixture, type_text, key):
    # This acceptance tests block-link selection, but the list fixture is
    # entered through the real Markdown editor: Return already inserts "- ".
    # Typing the full second marker again creates a different nested list.
    # The existing exact saved-byte gate also verifies native continuation.
    if kind == "list":
        first, second = fixture.split("\n")
        assert first.startswith("- ") and second.startswith("- ")
        type_text(first)
        key("Return")
        type_text(second.removeprefix("- "))
    else:
        type_text(fixture)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/native-apps/debug")
    parser.add_argument("--evidence-dir", type=Path)
    parser.add_argument("--mermaid-only", action="store_true", help="Exercise normal native Notes Mermaid composition")
    parser.add_argument("--advanced-preview-only", action="store_true", help="Exercise offline Notes math and code preview only")
    parser.add_argument("--blocks-only", action="store_true", help="Exercise stable Notes block links only")
    parser.add_argument("--under-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    require_tools()
    if not args.under_bus:
        with tempfile.TemporaryDirectory(prefix="jwm-native-bus-") as directory:
            env = dict(os.environ, GIO_USE_VFS="local")
            env.pop("AT_SPI_BUS_ADDRESS", None)
            for key in ("HOME", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME",
                        "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
                path = Path(directory) / key
                path.mkdir(mode=0o700)
                env[key] = str(path)
            return subprocess.call(["dbus-run-session", "--", sys.executable, __file__,
                                    *sys.argv[1:], "--under-bus"], env=env)
    from PIL import Image, ImageChops

    binary_dir = args.bin_dir.resolve()
    processes = []
    with tempfile.TemporaryDirectory(prefix="jwm-native-ui-") as temporary:
        work = Path(temporary)
        with (work / "apps.log").open("w+") as log:
            # Readiness is reported once, then its pipe is closed. Keep the
            # server alive across gaps between short-lived probe clients.
            xvfb = subprocess.Popen(["Xvfb", "-displayfd", "1", "-noreset", "-nolisten", "tcp",
                                     "-screen", "0", "1280x900x24"],
                                    stdout=subprocess.PIPE, stderr=log)
            processes.append(xvfb)
            display = ":" + xvfb.stdout.readline().decode().strip()
            xvfb.stdout.close()
            runtime = work / "runtime"
            runtime.mkdir(mode=0o700)
            env = dict(os.environ, DISPLAY=display, HOME=str(work), XDG_RUNTIME_DIR=str(runtime),
                       XDG_DATA_HOME=str(work / "data"), XDG_CONFIG_HOME=str(work / "config"),
                       XDG_CACHE_HOME=str(work / "cache"), GIO_USE_VFS="local")
            for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
                env.pop(name, None)

            def command(*argv, timeout=None):
                return subprocess.check_output(list(map(str, argv)), env=env,
                                               stderr=subprocess.PIPE, timeout=timeout).decode().strip()

            def wait(predicate, message):
                deadline = time.monotonic() + 8
                last_probe_error = None
                while time.monotonic() < deadline:
                    try:
                        value = predicate()
                        if value:
                            return value
                    except subprocess.CalledProcessError as error:
                        last_probe_error = (f"{error.cmd!r} exited {error.returncode}: "
                                            f"{(error.stderr or b'').decode(errors='replace').strip()}")
                    time.sleep(.05)
                log.flush()
                if args.evidence_dir:
                    args.evidence_dir.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(work / "apps.log", args.evidence_dir / "apps.log")
                    subprocess.run(["import", "-window", "root", str(args.evidence_dir / "failure.png")], env=env)
                saved = {str(path.relative_to(work)): path.read_text(errors="replace")
                         for path in work.glob("data/jwm/notes/*")
                         if path.is_file() and path.suffix.lower() in (".txt", ".md", ".markdown")}
                owned = [(process.pid, process.poll(), Path(process.args[0]).name)
                         for process in processes[-12:]]
                try:
                    tree = command("xwininfo", "-root", "-tree", timeout=2)
                except (OSError, subprocess.SubprocessError) as error:
                    tree = repr(error)
                raise AssertionError(message + "\nLast probe error: " + str(last_probe_error)
                                     + "\nRecent owned processes: " + repr(owned)
                                     + "\nPrivate X11 window tree:\n" + tree[-6000:]
                                     + "\nSaved: " + repr(saved) + "\n" + (work / "apps.log").read_text())

            def launch(name, *files):
                process = subprocess.Popen([str(binary_dir / name), "--", *map(str, files)],
                                           env=env, stdout=log, stderr=log)
                processes.append(process)
                return process

            def window(name):
                return wait(lambda: find_window(command, name), f"Window did not appear: {name}")

            def activate_note(path, title, primary):
                activation = launch("jwm-notes", path)
                wait(lambda: activation.poll() is not None, "Secondary Notes activation did not exit")
                assert activation.returncode == 0, f"Secondary Notes activation exited {activation.returncode}"
                assert primary.poll() is None, "Primary Notes host exited during secondary activation"
                return window(title)

            def focus(identifier):
                command("xdotool", "windowfocus", "--sync", identifier)
                time.sleep(.3)

            def key(*keys):
                command("xdotool", "key", "--clearmodifiers", *keys)
                time.sleep(.15)

            def type_text(text):
                for index, line in enumerate(text.split("\n")):
                    if index:
                        key("Return")
                    command("xdotool", "type", "--clearmodifiers", "--delay", "1", "--", line)

            def screenshot(identifier, *, timeout=None):
                result = subprocess.check_output(["import", "-window", str(identifier), "png:-"],
                                                 env=env, timeout=timeout)
                return Image.open(io.BytesIO(result)).convert("RGB")

            def close_button(identifier):
                image = screenshot(identifier)
                command("xdotool", "mousemove", "--window", identifier, image.width - 34, 32,
                        "click", "1")
                time.sleep(.15)

            def blue_bounds(image):
                red, green, blue = image.split()
                mask = ImageChops.multiply(
                    blue.point(lambda p: 255 if p > 180 else 0),
                    ImageChops.multiply(red.point(lambda p: 255 if p < 80 else 0),
                                        green.point(lambda p: 255 if p < 80 else 0)),
                )
                return mask.getbbox()

            def center_color(identifier):
                image = screenshot(identifier)
                return image.getpixel((image.width // 2, image.height // 2))

            def color_bounds(identifier):
                image = screenshot(identifier)
                # Red/green test images have high saturation; the neutral chrome
                # and antialiased text are neutral. Inspect actual rendered pixels.
                points = [(x, y) for y in range(image.height) for x in range(image.width)
                          if max(image.getpixel((x, y))) - min(image.getpixel((x, y))) > 150]
                assert points, "Image pixels were not rendered"
                return max(x for x, _ in points) - min(x for x, _ in points) + 1, \
                    max(y for _, y in points) - min(y for _, y in points) + 1

            try:
                if args.mermaid_only:
                    source=work / "mermaid.md"
                    fixture="# Mermaid chapter\n\nBefore diagram.\n\n```mermaid\nflowchart LR\n A[开始 Start] --> B{Decision}\n B -->|Yes| C[OK]\n B -->|No| D[Cancel]\n```\n\nBetween diagrams.\n\n```mermaid\nsequenceDiagram\n Alice->>Bob: Hello\n Bob-->>Alice: Reply\n```\n\n" + ("Paragraph after diagram.\n\n"*30) + "# Final chapter\n"
                    source.write_text(fixture)
                    running_bin=work/"running-bin"/"jwm-notes";running_bin.parent.mkdir()
                    shutil.copyfile(binary_dir/"jwm-notes",running_bin);running_bin.chmod(0o755)
                    primary=subprocess.Popen([running_bin,"--",source],env=env,stdout=log,stderr=log);processes.append(primary)
                    wid=window("mermaid.md.*JWM 备忘录");focus(wid)
                    # Replace only this owned fixture's on-disk executable. The
                    # worker must use the already loaded Notes image via procfs.
                    replacement=running_bin.with_name("replacement");shutil.copyfile("/bin/false",replacement);replacement.chmod(0o755);replacement.replace(running_bin)
                    def white_rows():
                        frame=screenshot(wid);crop=frame.crop((frame.width//2+24,110,frame.width-24,frame.height-40))
                        return sum(1 for y in range(crop.height) if sum(1 for x in range(crop.width) if min(crop.getpixel((x,y)))>235)>crop.width*.7)
                    key("ctrl+shift+p")
                    wait(lambda:white_rows()>250,"Normal Notes did not paint both composed Mermaid blocks")
                    assert source.read_text()==fixture
                    if args.evidence_dir:
                        args.evidence_dir.mkdir(parents=True,exist_ok=True);screenshot(wid).save(args.evidence_dir/"notes-mermaid-composed.png")
                    key("F6","End")
                    wait(lambda:white_rows()<5,"Mixed Mermaid/text preview did not scroll to final chapter")
                    if args.evidence_dir:screenshot(wid).save(args.evidence_dir/"notes-mermaid-scrolled.png")
                    key("Home")
                    wait(lambda:white_rows()>50,"Cached Mermaid pixels did not return after scrolling")
                    key("F6")
                    command("xdotool","windowsize",wid,"700","500")
                    wait(lambda:screenshot(wid).width==700 and white_rows()>20,"Width-invalidated Mermaid did not render")
                    if args.evidence_dir:screenshot(wid).save(args.evidence_dir/"notes-mermaid-resized.png")
                    for family,code in [
                        ("sequence","sequenceDiagram\n participant Alice\n participant Bob\n Alice->>Bob: Hello\n Bob-->>Alice: Reply\n"),
                        ("class","classDiagram\n class Animal {\n +String name\n +speak()\n }\n class Dog\n Animal <|-- Dog\n"),
                        ("er","erDiagram\n CUSTOMER ||--o{ ORDER : places\n CUSTOMER {\n string name\n }\n ORDER {\n int id\n }\n"),
                        ("state","stateDiagram-v2\n [*] --> Idle\n Idle --> Running : start\n Running --> Idle : stop\n Running --> [*]\n")]:
                        family_source="# "+family+" chapter\n\n```mermaid\n"+code+"```\n\nAfter diagram."
                        source.write_text(family_source);key("F5")
                        wait(lambda:white_rows()>30,"Normal Notes family did not paint: "+family)
                        assert source.read_text()==family_source
                        if args.evidence_dir:screenshot(wid).save(args.evidence_dir/("notes-mermaid-"+family+".png"))
                    # Normal source edit invalidates the diagram epoch and all
                    # old raster data, including a worker still preparing fonts.
                    key("ctrl+a");type_text("# Replacement chapter\n\nNo diagram remains.");key("ctrl+s")
                    wait(lambda:source.read_text()=="# Replacement chapter\n\nNo diagram remains." and white_rows()<5,"Stale Mermaid survived a source revision")
                    if args.evidence_dir:screenshot(wid).save(args.evidence_dir/"notes-mermaid-reset.png")
                    key("ctrl+a");type_text("# Forbidden\n\n```mermaid\nflowchart LR\n A-->B\n click A \"file:///etc/passwd\"\n```\n");key("ctrl+s")
                    wait(lambda:source.read_text().startswith("# Forbidden"),"Forbidden fixture not saved")
                    time.sleep(1)
                    assert white_rows()<5,"Forbidden Mermaid was drawn instead of source fallback"
                    if args.evidence_dir:screenshot(wid).save(args.evidence_dir/"notes-mermaid-source-fallback.png")
                    held=[]
                    def hold_next_worker():
                        deadline=time.monotonic()+5
                        while time.monotonic()<deadline:
                            try:
                                children=[pid for path in Path(f"/proc/{primary.pid}/task").glob("*/children") for pid in path.read_text().split()]
                                for pid in children:
                                    if b"--jwm-mermaid-worker" in Path(f"/proc/{pid}/cmdline").read_bytes():
                                        os.kill(int(pid),signal.SIGSTOP);held.append(int(pid));return
                            except (FileNotFoundError,ProcessLookupError):pass
                            time.sleep(.005)
                    observer=threading.Thread(target=hold_next_worker,daemon=True);observer.start()
                    source.write_text("# Held renderer\n\n```mermaid\nflowchart LR\n A[Old]-->B[Stale]\n```\n")
                    key("F5")
                    wait(lambda:held,"Owned Mermaid worker was not observed for cancellation fixture")
                    key("ctrl+a");type_text("# After held worker\n\nSafe final.");key("ctrl+s")
                    wait(lambda:source.read_text()=="# After held worker\n\nSafe final." and not Path(f"/proc/{held[0]}").exists() and white_rows()<5,
                         "Held old renderer was not cancelled/reaped after source edit")
                    observer.join(1)
                    if args.evidence_dir:screenshot(wid).save(args.evidence_dir/"notes-mermaid-held-worker-cancelled.png")
                    key("ctrl+w");wait(lambda:primary.poll() is not None,"Mermaid Notes did not close")
                    print("Native Notes Mermaid composition, mixed scrolling, width cache, revision reset and exact source fallback: PASS",flush=True)
                    return 0
                if args.advanced_preview_only:
                    source = work / "advanced-preview.md"
                    fixture = "# Offline mathematics\n\nInline $E=mc^2$ and $x_i\\leq \\alpha$.\n\n$$\\frac{-b\\pm\\sqrt{b^2-4ac}}{2a}$$\n\n```rust\nfn square(x: i32) -> i32 {\n    // owned fixture\n    let message = \"<script>&\";\n    x * x + 42\n}\n```\n"
                    source.write_text(fixture)
                    process = launch("jwm-notes", source)
                    wid = window("advanced-preview.md.*JWM 备忘录")
                    focus(wid)
                    key("ctrl+shift+p")
                    def accents():
                        frame = screenshot(wid)
                        pixels = frame.crop((frame.width // 2 + 30, 120, frame.width - 24, frame.height - 42))
                        return sum(1 for color in pixels.getdata() if max(color)-min(color) > 50 and max(color)>150) > 200
                    wait(accents, "Advanced fenced-code accents were not actually painted in Notes preview")
                    assert source.read_bytes() == fixture.encode()
                    if args.evidence_dir:
                        args.evidence_dir.mkdir(parents=True, exist_ok=True)
                        screenshot(wid).save(args.evidence_dir / "notes-advanced-preview.png")
                        (args.evidence_dir / "fixture.md").write_text(fixture)
                    key("F6", "PageDown", "Home", "F6")
                    assert source.read_bytes() == fixture.encode(), "Read-only preview navigation modified source"
                    key("ctrl+shift+p", "ctrl+Home", "Right", "Right", "Right")
                    type_text("x")
                    key("ctrl+s")
                    wait(lambda: source.read_text() == fixture[:3] + "x" + fixture[3:], "Source editing/cursor did not resume after advanced preview")
                    key("ctrl+w")
                    wait(lambda: process.poll() is not None, "Advanced Notes preview did not close")
                    print("Native offline formula/code preview paint, read-only navigation, exact source bytes and resumed source cursor: PASS", flush=True)
                    return 0
                if args.blocks_only:
                    primary = launch("jwm-notes")
                    wid = window("JWM 备忘录")
                    focus(wid)
                    type_text("Block target\n\nNeedle paragraph")
                    notes_dir = work / "data/jwm/notes"
                    target = wait(lambda: next((path for path in notes_dir.glob("*.md") if path.read_text() == "Block target\n\nNeedle paragraph"), None), "Initial block note not saved")
                    key("ctrl+k")
                    type_text("block")
                    key("Return")
                    def block_clipboard():
                        value = command("xclip", "-selection", "clipboard", "-o")
                        return value if re.fullmatch(r"\[\[id:[0-9a-f]{32}#[0-9a-f]{32}\|[^\]]+\]\]", value) else None
                    link = wait(block_clipboard, "Block link not published to clipboard")
                    anchored = wait(lambda: target.read_text() if "jwm-block-id:" in target.read_text() else None, "Block marker not saved")
                    key("ctrl+k")
                    type_text("block")
                    key("Return")
                    wait(lambda: block_clipboard() == link, "Repeated block command changed identity")
                    assert target.read_text().count("jwm-block-id:") == 1
                    key("ctrl+End", "Return", "Return", "ctrl+v")
                    wait(lambda: link in target.read_text(), "Same-document caller link not saved")
                    key("Left", "ctrl+Return")
                    def self_selection():
                        key("ctrl+c")
                        return command("xclip", "-selection", "clipboard", "-o").strip() == "Needle paragraph"
                    wait(self_selection, "Same-document block follow did not select target")
                    subprocess.run(["xclip", "-selection", "clipboard"], input=link.encode(), env=env, check=True)
                    key("ctrl+n")
                    type_text("Caller\n")
                    key("ctrl+v")
                    source_text = "Caller\n" + link
                    caller = wait(lambda: next((path for path in notes_dir.glob("*.md") if path.read_text() == source_text), None), "Block caller not saved")
                    moved = target.with_name("renamed-target.md")
                    target.rename(moved)
                    moved.write_text("Preface\n\n" + anchored.replace("Needle paragraph", "Needle edited paragraph"))
                    key("Home", "Right", "ctrl+Return")
                    window("Preface.*JWM 备忘录")
                    key("ctrl+c")
                    wait(lambda: command("xclip", "-selection", "clipboard", "-o").strip() == "Needle edited paragraph", "Block follow did not select edited paragraph after rename")
                    if args.evidence_dir:
                        args.evidence_dir.mkdir(parents=True, exist_ok=True)
                        screenshot(wid).save(args.evidence_dir / "notes-block-follow.png")
                        (args.evidence_dir / "block-link.txt").write_text(link)
                    # A fresh managed caller keeps this action in notebook scope.
                    key("ctrl+n")
                    type_text("Caller2\n")
                    subprocess.run(["xclip", "-selection", "clipboard"], input=link.encode(), env=env, check=True)
                    key("ctrl+v")
                    source_text = "Caller2\n" + link
                    wait(lambda: any(path.read_text() == source_text for path in notes_dir.glob("*.md")), "Second caller not saved")
                    text = moved.read_text()
                    marker = re.search(r"<!-- jwm-block-id: [0-9a-f]{32} -->", text).group()
                    moved.write_text(text + "\n" + marker + "\nDuplicate\n")
                    normal_status = screenshot(wid).crop((0, 650, 900, 680)).tobytes()
                    key("ctrl+End", "Left", "ctrl+Return")
                    wait(lambda: screenshot(wid).crop((0, 650, 900, 680)).tobytes() != normal_status,
                         "Duplicate block target did not paint background result status")
                    time.sleep(.5)
                    assert "Caller" in command("xdotool", "getwindowname", wid)
                    if args.evidence_dir:
                        screenshot(wid).save(args.evidence_dir / "notes-block-duplicate-refused.png")
                    key("ctrl+a", "ctrl+c")
                    wait(lambda: command("xclip", "-selection", "clipboard", "-o") == source_text, "Duplicate target replaced the caller draft")
                    for kind, fixture in [
                        ("heading", "# Block heading"),
                        ("list", "- block one\n- block two"),
                        ("quote", "> block quote\n> continued"),
                        ("fence", "```text\nblock fenced code\n```"),
                        ("indent", "    block indented code"),
                        ("table", "a | b\n--|--\nc | d"),
                        ("rule", "---"),
                    ]:
                        key("ctrl+n")
                        type_block_fixture(kind, fixture, type_text, key)
                        wait(lambda: any(path.read_text() == fixture for path in notes_dir.glob("*.md")), "Native block fixture not saved: " + kind)
                        key("ctrl+Home", "Right", "ctrl+k")
                        type_text("block")
                        key("Return")
                        previous_link = link
                        link = wait(lambda: block_clipboard() if block_clipboard() != previous_link else None,
                                    "Native block command not published: " + kind)
                        key("ctrl+n")
                        type_text("Follow " + kind + "\n")
                        key("ctrl+v")
                        wait(lambda: any(path.read_text() == "Follow " + kind + "\n" + link for path in notes_dir.glob("*.md")), "Native block caller not saved: " + kind)
                        key("Home", "Right", "ctrl+Return")
                        window(re.escape(fixture.splitlines()[0].strip()) + ".*JWM 备忘录")
                        key("ctrl+c")
                        wait(lambda: command("xclip", "-selection", "clipboard", "-o").strip() == fixture.strip(),
                             "Native block selection wrong: " + kind)
                        if args.evidence_dir:
                            screenshot(wid).save(args.evidence_dir / ("notes-block-" + kind + ".png"))
                    print("Native block palette copy/dedup, edited renamed target selection, duplicate refusal and heading/list/quote/fence/indent/table/rule selection: PASS", flush=True)
                    return 0
                notebook = launch("jwm-notes")
                notes_window = window("JWM 备忘录")
                focus(notes_window)
                type_text("Shopping\nmilk")
                key("Home")
                before_palette = screenshot(notes_window)
                key("ctrl+k")
                type_text("preview")
                if args.evidence_dir:
                    args.evidence_dir.mkdir(parents=True, exist_ok=True)
                    screenshot(notes_window).save(args.evidence_dir / "notes-command-palette.png")
                key("Escape")
                key("x")
                wait(lambda: any(path.read_text() == "Shopping\nxmilk" for path in (work / "data/jwm/notes").glob("*.md")),
                     "Palette cancel did not preserve Notes cursor and dirty save")
                key("BackSpace")
                key("ctrl+k")
                type_text("preview")
                key("Return")
                wait(lambda: ImageChops.difference(before_palette, screenshot(notes_window)).getbbox(),
                     "Notes command palette did not change painted preview")
                key("ctrl+k")
                type_text("preview")
                frame = screenshot(notes_window)
                # First filtered row in the centered native command modal.
                command("xdotool", "mousemove", "--window", notes_window,
                        str(frame.width // 2), str((frame.height - min(frame.height - 48, 480)) // 2 + 122), "click", "1")
                key("ctrl+End")
                print("Notes command palette preview, mouse dispatch, Escape cursor and dirty save preservation: PASS", flush=True)
                notes_dir = work / "data/jwm/notes"
                wait(lambda: any(path.read_text() == "Shopping\nmilk" for path in notes_dir.glob("*.md")),
                     "Notebook did not automatically save")
                key("ctrl+a", "ctrl+c", "ctrl+End", "Return", "ctrl+v")
                wait(lambda: any(path.read_text() == "Shopping\nmilk\nShopping\nmilk" for path in notes_dir.glob("*.md")),
                     "Clipboard copy/paste failed")
                key("ctrl+z", "ctrl+z")
                wait(lambda: any(path.read_text() == "Shopping\nmilk" for path in notes_dir.glob("*.md")),
                     "Undo did not restore the note")
                # Desktop activation must focus the existing notebook.
                activated = launch("jwm-notes")
                wait(lambda: activated.poll() == 0, "Repeated activation did not reuse the app")
                assert len(command("xdotool", "search", "--onlyvisible", "--class", "org.jwm.Notes").splitlines()) == 1
                key("ctrl+n")
                type_text("Second note")
                wait(lambda: len(list(notes_dir.glob("*.md"))) == 2 and
                     any(path.read_text() == "Second note" for path in notes_dir.glob("*.md")),
                     "New note did not save independently")
                if args.evidence_dir:
                    args.evidence_dir.mkdir(parents=True, exist_ok=True)
                    screenshot(notes_window).save(args.evidence_dir / "notes.png")
                close_button(notes_window)
                wait(lambda: notebook.poll() is not None, "Notebook did not exit after closing")
                notebook = launch("jwm-notes")
                notes_window = window("Second note.*JWM 备忘录")
                focus(notes_window)
                key("ctrl+w")
                wait(lambda: notebook.poll() is not None, "Reopened notebook did not close")
                print("Notebook autosave, independent notes and restart persistence: PASS", flush=True)

                # Managed notes offer the same guarded recovery automatically
                # after a debounce; no explicit Ctrl+S is sent in this case.
                primary = next(path for path in notes_dir.glob("*.md") if path.read_text() == "Second note")
                existing = primary.with_name(f"{primary.stem} (恢复副本){primary.suffix}")
                # Launch before putting any other note into the notebook: the
                # notebook opens the newest available note by default.
                notebook = launch("jwm-notes")
                notes_window = window("Second note.*JWM 备忘录")
                focus(notes_window)
                outside = work / "notebook-replacement.tmp"
                outside.write_bytes(b"Notebook changed externally")
                outside.replace(primary)
                existing.write_bytes(b"Reserved recovery stays unchanged")
                prior_paths = set(notes_dir.iterdir())
                initial_frame = screenshot(notes_window, timeout=2)
                shade_at = (initial_frame.width - 16, 10)
                normal_shade = initial_frame.getpixel(shade_at)

                def conflict_overlay():
                    color = screenshot(notes_window, timeout=2).getpixel(shade_at)
                    # The dialog paints a 65% black overlay on this static
                    # title-bar area, outside the centered modal itself.
                    return sum(color) < sum(normal_shade) * .60

                key("ctrl+End")
                type_text(" draft")
                wait(conflict_overlay, "Managed autosave did not show conflict overlay")
                assert prior_paths == set(notes_dir.iterdir()), "Autosave created a copy before Keep Both"
                assert primary.read_bytes() == b"Notebook changed externally"
                key("Escape")
                wait(lambda: not conflict_overlay(), "Cancel did not dismiss the managed conflict")
                window("• Second note draft.*JWM 备忘录")
                # A dismissed conflict must not reappear on later idle ticks.
                time.sleep(1.)
                assert not conflict_overlay()
                assert prior_paths == set(notes_dir.iterdir()), "Cancel created a recovery copy"
                assert primary.read_bytes() == b"Notebook changed externally"

                type_text(" retained")
                wait(conflict_overlay, "A new edit did not offer managed conflict recovery")
                key("Tab", "Tab", "Tab", "Return")
                recovered = primary.with_name(f"{primary.stem} (恢复副本 2){primary.suffix}")
                wait(lambda: recovered.is_file() and recovered.read_bytes() == b"Second note draft retained",
                     "Keep Both did not save the exact managed draft to a new recovery file")
                assert primary.read_bytes() == b"Notebook changed externally"
                assert existing.read_bytes() == b"Reserved recovery stays unchanged"
                wait(lambda: not conflict_overlay(), "Managed recovery did not return to the editor")
                key("ctrl+w")
                wait(lambda: notebook.poll() is not None, "Recovered notebook did not close")
                print("Managed autosave conflict, Cancel, and no-clobber Keep Both: PASS", flush=True)

                # Route real keyboard events through a managed notebook with
                # a settled filter. Opening a result must refresh changes made
                # externally to a different note without editing either target.
                older = notes_dir / "switch-older.txt"
                target = notes_dir / "switch-target.txt"
                changed = notes_dir / "switch-external.txt"
                source = notes_dir / "switch-source.txt"
                token = "JwmSwitchReceipt"
                older.write_text(f"Older {token}")
                target.write_text(f"Target {token}")
                changed.write_text("Unmatched external note")
                source.write_text("Switch source")
                now = time.time_ns()
                for index, note in enumerate((older, target, changed, source)):
                    timestamp = now + index * 1_000_000
                    os.utime(note, ns=(timestamp, timestamp))
                notebook = launch("jwm-notes")
                notes_window = window("Switch source.*JWM 备忘录")
                focus(notes_window)

                def open_result(direction, title):
                    # A key delivered while the worker is pending is ignored.
                    # Wait on the actual title, not an assumed scan duration.
                    def opened():
                        if find_window(command, title) == notes_window:
                            return True
                        key("ctrl+f", direction, "Return")
                        return False
                    wait(opened, f"Notebook result did not open: {title}")

                key("End")
                type_text(" draft")
                key("ctrl+f")
                type_text(token)
                open_result("Down", f"Target {token}.*JWM 备忘录")
                assert source.read_bytes() == b"Switch source draft"
                changed.write_text(f"Updated {token}")
                # Its new timestamp must sort after the initially matched rows.
                os.utime(changed, ns=(now + 1_000_000_000, now + 1_000_000_000))
                open_result("Up", f"Older {token}.*JWM 备忘录")
                open_result("Down", f"Updated {token}.*JWM 备忘录")
                assert target.read_text() == f"Target {token}"
                assert older.read_text() == f"Older {token}"
                assert changed.read_text() == f"Updated {token}"
                print("Managed Notes result switch, saved source and refreshed external note: PASS", flush=True)

                before_new = set(notes_dir.glob("*.md"))
                key("End")
                type_text(" dirty")
                key("ctrl+n")

                def created_note():
                    added = set(notes_dir.glob("*.md")) - before_new
                    return next(iter(added)) if len(added) == 1 else None

                created = wait(created_note, "Filtered Ctrl+N did not create exactly one note")
                assert changed.read_bytes() == f"Updated {token} dirty".encode()
                assert created.suffix == ".md"
                assert created.read_bytes() == b"", "New notebook file was not empty"
                type_text("Fresh editor accepts input")
                wait(lambda: created.read_bytes() == b"Fresh editor accepts input",
                     "Ctrl+N did not return focus to the new note editor")
                assert set(notes_dir.glob("*.md")) - before_new == {created}
                key("ctrl+shift+l")
                wait(lambda: "<!-- jwm-document-id: " in created.read_text(),
                     "Copy Link did not persist a stable document ID")
                identified = created.read_text()
                identity = re.search(r"<!-- jwm-document-id: ([0-9a-f]{32}) -->", identified).group(1)
                expected_link = f"[[id:{identity}|Fresh editor accepts input]]"

                def published_clipboard():
                    try:
                        copied = command("xclip", "-selection", "clipboard", "-out", timeout=1)
                        return copied if copied == expected_link else None
                    except subprocess.TimeoutExpired:
                        return False

                # The footer is durable before indexing finishes. Only the
                # actual clipboard response proves the copy worker was applied.
                observed_link = wait(published_clipboard, "Stable wiki link was not published to CLIPBOARD")
                if args.evidence_dir:
                    (args.evidence_dir / "notes-knowledge-clipboard.txt").write_text(observed_link)
                assert created.read_text().count("<!-- jwm-document-id: ") == 1
                before_source = set(notes_dir.glob("*.md"))
                key("ctrl+n")
                type_text("Knowledge source\n")
                key("ctrl+v")
                def knowledge_source():
                    paths = set(notes_dir.glob("*.md")) - before_source
                    return next(iter(paths)) if len(paths) == 1 else None
                source = wait(knowledge_source, "Knowledge source was not created")
                wait(lambda: "[[id:" in source.read_text(), "Stable wiki link did not paste/save")
                key("ctrl+End", "ctrl+Return")
                wait(lambda: find_window(command, "Fresh editor accepts input.*JWM 备忘录") == notes_window,
                     "Follow stable wiki link did not open the target")
                key("ctrl+shift+b")

                def painted_single_search_result():
                    frame = screenshot(notes_window, timeout=2)
                    # Default isolated chrome puts the body at y=108. A
                    # completed single-result view paints its query and one
                    # matching row, with no second row. Pending/old results
                    # cannot satisfy all three content witnesses.
                    def bright(rect):
                        return sum(min(pixel) > 200 for pixel in frame.crop(rect).getdata())
                    return (bright((20, 128, 220, 150)) > 15
                            and bright((20, 176, 220, 204)) > 15
                            and bright((20, 224, 220, 252)) == 0)

                wait(painted_single_search_result, "Backlink query and sole result did not paint")
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-backlinks-ready.png")
                key("Down", "Return")
                wait(lambda: find_window(command, "Knowledge source.*JWM 备忘录") == notes_window,
                     "Backlinks did not navigate to the source")
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-knowledge.png")
                print("Notes stable wiki link creation, clipboard follow and backlink navigation: PASS", flush=True)
                key("ctrl+End")
                type_text("\n<!-- jwm-tags: work -->\n")
                wait(lambda: "<!-- jwm-tags: work -->" in source.read_text(), "Portable tags did not save")
                decoy = notes_dir / "tag-code-decoy.md"
                decoy.write_text("Knowledge decoy\n```markdown\n<!-- jwm-tags: work -->\n```\n")
                key("ctrl+f", "ctrl+a")
                type_text("Knowledge decoy")
                wait(painted_single_search_result, "Literal query and sole result did not paint")
                key("Down", "Return")
                wait(lambda: find_window(command, "Knowledge decoy.*JWM 备忘录") == notes_window,
                     "Normal notebook Ctrl+F search changed its literal semantics")
                key("ctrl+f", "ctrl+a")
                type_text("tag:work knowledge")
                wait(painted_single_search_result, "Tag query and sole result did not paint")
                key("Down", "Return")
                wait(lambda: find_window(command, "Knowledge source.*JWM 备忘录") == notes_window,
                     "Tag-filtered search failed or included code-example metadata")
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-tags.png")
                print("Notes portable tag save, ordinary Ctrl+F and tag-filtered navigation excluding code examples: PASS", flush=True)
                if env.get("JWM_NOTES_SEARCH_TRACE"):
                    import json
                    log.flush()
                    trace_text = (work / "apps.log").read_text()
                    traces = [json.loads(line.split(" ", 1)[1]) for line in trace_text.splitlines()
                              if line.startswith("JWM_NOTES_SEARCH ")]
                    assert any(trace["fts_used"] and trace["fallback"] is None for trace in traces)
                    assert any(trace["reused"] > 0 and trace["read_files"] == 0 for trace in traces)
                    if args.evidence_dir:
                        (args.evidence_dir / "notes-fts-trace.log").write_text(trace_text)
                    print("Notes normal search used real FTS5 and reused persisted unchanged content: PASS", flush=True)
                # Daily uses a deterministic local-day path. Reopening it
                # must retain an unsaved caret rather than reload the file.
                key("ctrl+shift+d")
                daily_path = wait(lambda: next((notes_dir / "Daily").glob("*.md"), None),
                                  "Daily Note did not create its local-day file")
                assert re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}\.md", daily_path.name)
                type_text("Daily content")
                key("Home", "ctrl+shift+d")
                type_text("Daily prefix ")
                wait(lambda: daily_path.read_text().endswith("Daily prefix Daily content"),
                     "Same-day Daily Note reloaded or lost its draft/cursor")
                key("ctrl+shift+d")
                assert list((notes_dir / "Daily").glob("*.md")) == [daily_path]
                template_directory = work / "config/jwm/notes/templates"
                template_directory.mkdir(parents=True, exist_ok=True)
                template_source = template_directory / "Meeting.md"
                template_bytes = b"Template {{date}}\nBefore {{cursor}}after\n"
                template_source.write_bytes(template_bytes)
                template_drafts = []
                for _ in range(2):
                    before_template = set(notes_dir.glob("*.md"))
                    key("ctrl+shift+t", "ctrl+a")
                    type_text(str(template_source))
                    key("Return")
                    def created_template():
                        created = set(notes_dir.glob("*.md")) - before_template
                        return next(iter(created)) if len(created) == 1 else None
                    draft = wait(created_template, "Configured template did not create a separate draft")
                    type_text("CURRENT ")
                    wait(lambda: "Before CURRENT after" in draft.read_text(),
                         "Template cursor marker was not honored")
                    template_drafts.append(draft)
                assert template_drafts[0] != template_drafts[1]
                assert template_source.read_bytes() == template_bytes
                key("ctrl+shift+q")
                type_text("Capture line one\nCapture line two")
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-quick-capture.png")
                key("ctrl+Return")
                capture_path = wait(lambda: next((notes_dir / "Captures").glob("*.md"), None),
                                    "Quick capture did not create its own note")
                assert capture_path.read_text() == "Capture line one\nCapture line two"
                type_text("RESUMED ")
                wait(lambda: "Before CURRENT RESUMED after" in template_drafts[1].read_text(),
                     "Quick capture replaced current editor content or cursor")
                key("ctrl+shift+q")
                type_text("Capture line one\nCapture line two")
                key("ctrl+Return")
                wait(lambda: len(list((notes_dir / "Captures").glob("*.md"))) == 2,
                     "Repeated quick capture overwrote its earlier record")
                assert capture_path.read_text() == "Capture line one\nCapture line two"
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-productivity.png")
                key("ctrl+shift+d", "ctrl+End")
                type_text(" conflict draft")
                external_daily = work / "daily-external.md"
                external_daily.write_text("External Daily replacement")
                external_daily.replace(daily_path)
                key("ctrl+shift+d")
                wait(lambda: sum(screenshot(notes_window).getpixel((944, 10))) < sum(normal_shade)*.6,
                     "Changed Daily Note did not refuse replacement")
                assert daily_path.read_text() == "External Daily replacement"
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-daily-conflict.png")
                # Discard only the private test draft, preserving the external file.
                key("Escape", "ctrl+w", "Tab", "Tab", "Return")
                wait(lambda: notebook.poll() is not None, "Daily conflict draft did not close by explicit discard")
                assert daily_path.read_text() == "External Daily replacement"
                notebook = launch("jwm-notes")
                notes_window = window("External Daily replacement.*JWM 备忘录")
                focus(notes_window)
                key("ctrl+f", "ctrl+a")
                type_text("Knowledge source")
                wait(painted_single_search_result, "Return-to-source query did not paint")
                key("Down", "Return")
                wait(lambda: find_window(command, "Knowledge source.*JWM 备忘录") == notes_window,
                     "Productivity flow did not return to original notebook source")
                print("Notes native daily idempotence/cursor, immutable templates, separate quick capture and source-conflict refusal: PASS", flush=True)
                import hashlib
                attachment_text = "Notebook attachment content\nOwned bytes visible in native preview"
                attachment_sources = [work / "attachment-first.txt", work / "attachment-second.txt"]
                for attachment_source in attachment_sources:
                    attachment_source.write_text(attachment_text)
                attachment_digest = hashlib.sha256(attachment_text.encode()).hexdigest()
                key("ctrl+End")
                for count, attachment_source in enumerate(attachment_sources, 1):
                    key("ctrl+shift+a", "ctrl+a")
                    type_text(str(attachment_source))
                    key("Return")
                    wait(lambda count=count: source.read_text().count(f".jwm-attachments/{attachment_digest}") == count,
                         "Native attachment picker did not save its portable Markdown link")
                attachment_directory = notes_dir / ".jwm-attachments"
                blobs = [path for path in attachment_directory.iterdir()
                         if re.fullmatch(r"[0-9a-f]{64}", path.name)]
                assert len(blobs) == 1, "Identical byte imports created duplicate blobs"
                assert blobs[0].read_text() == attachment_text
                key("ctrl+Return")
                wait(lambda: sum(screenshot(notes_window).getpixel((944, 10))) < sum(normal_shade) * .6,
                     "Owned attachment did not open its native read-only preview")
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-attachment-open.png")
                key("Escape")
                blob = blobs[0]
                saved_blob = attachment_directory / "saved-original"
                blob.rename(saved_blob)
                foreign_attachment = work / "foreign-attachment.txt"
                foreign_attachment.write_text("Foreign target must remain unopened")
                blob.symlink_to(foreign_attachment)
                key("ctrl+Return")
                wait(lambda: sum(screenshot(notes_window).getpixel((944, 10))) < sum(normal_shade) * .6,
                     "Substituted attachment did not show a refusal dialog")
                assert foreign_attachment.read_text() == "Foreign target must remain unopened"
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-attachment-refused.png")
                key("Escape")
                blob.unlink()
                saved_blob.rename(blob)
                print("Notes native attachment picker, portable links, byte dedup, pinned read-only open and symlink refusal: PASS", flush=True)
                before_history = set(notes_dir.glob("*.md"))
                key("ctrl+n")
                type_text("History one")
                def history_note():
                    added = set(notes_dir.glob("*.md")) - before_history
                    return next(iter(added)) if len(added) == 1 else None
                history_path = wait(history_note, "History fixture note was not created")
                wait(lambda: history_path.read_text() == "History one", "First version did not save")
                for text in ("History two", "History three"):
                    key("ctrl+a")
                    type_text(text)
                    wait(lambda text=text: history_path.read_text() == text, "Managed history predecessor did not save")
                key("ctrl+shift+h")
                key("Down")
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-history-browse.png")
                key("Return")
                wait(lambda: history_path.read_text() == "History one", "History browse/restore did not publish the selected predecessor")
                wait(lambda: find_window(command, "History one.*JWM 备忘录") == notes_window,
                     "Restored note title did not update")
                key("ctrl+shift+h")
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-history-current-backup.png")
                key("Return")
                wait(lambda: history_path.read_text() == "History three", "History restore lost the former current version")
                key("ctrl+shift+h")
                history_frame = screenshot(notes_window)
                history_top = ((history_frame.width - min(history_frame.width - 48, 640)) // 2 + 12,
                               (history_frame.height - min(history_frame.height - 48, 480)) // 2 + 20)
                history_shade = sum(history_frame.getpixel(history_top))
                external = work / "history-external-replacement.md"
                external.write_text("External history replacement")
                external.replace(history_path)
                key("Return")
                wait(lambda: sum(screenshot(notes_window).getpixel(history_top)) < history_shade * .65,
                     "Changed-source restore did not show its refusal dialog")
                assert history_path.read_text() == "External history replacement"
                if args.evidence_dir:
                    screenshot(notes_window).save(args.evidence_dir / "notes-history-conflict.png")
                key("Escape")
                print("Notes native version browse, exact restore, current-version backup and replaced-source refusal: PASS", flush=True)
                key("ctrl+w")
                wait(lambda: notebook.poll() is not None, "Notebook result and creation smoke did not close")
                print("Managed Notes dirty Ctrl+N with active filter, exact saved bytes and editor focus: PASS",
                      flush=True)

                # For managed Ctrl+S, block only post-save folder reads and
                # witness a new real key reaching the window while blocked.
                # The write itself must already be present, before release.
                manual_source = notes_dir / "manual-save-source.txt"
                manual_source.write_text("Manual save original")
                # Make it newest independently of the runner's wall clock.
                newest = max(p.stat().st_mtime_ns for p in notes_dir.iterdir() if p.is_file())
                os.utime(manual_source, ns=(newest + 1, newest + 1))
                armed = work / "manual-save-scan-armed"
                entered = work / "manual-save-scan-entered"
                release = work / "manual-save-scan-release"
                scan_gate = work / "manual-save-scan-gate.so"
                command("cc", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
                        "-o", scan_gate, ROOT / "scripts/test-native-viewer-scan-gate.c", "-ldl",
                        timeout=10)
                scan_env = dict(env, LD_PRELOAD=str(scan_gate), JWM_TEST_SCAN_DIRECTORY=str(notes_dir),
                                JWM_TEST_SCAN_ARM=str(armed), JWM_TEST_SCAN_ENTERED=str(entered),
                                JWM_TEST_SCAN_RELEASE=str(release))
                manual = subprocess.Popen([binary_dir / "jwm-notes"],
                                          env=scan_env, stdout=log, stderr=log)
                processes.append(manual)
                try:
                    manual_window = window("Manual save original.*JWM 备忘录")
                    focus(manual_window)
                    armed.touch()
                    command("xdotool", "key", "--clearmodifiers", "--delay", "1",
                            "ctrl+a", *"updated", "ctrl+s", timeout=2)
                    wait(entered.exists, "Manual save did not start the held notebook scan")
                    assert manual_source.read_bytes() == b"updated"
                    window(r'WM_NAME.*"updated.*JWM 备忘录')
                    # The clean title is stronger than bytes alone: under
                    # the old synchronous save, the guard is still blocked
                    # in opendir and the new clean title cannot be drawn.
                    command("xdotool", "key", "--clearmodifiers", "ctrl+w", timeout=2)
                    wait(lambda: manual.poll() is not None,
                         "Saved Notes window did not close while its notebook scan was held")
                    assert manual.returncode == 0
                finally:
                    release.touch()
                print("Notes manual save persisted and accepted close while the notebook scan was held: PASS",
                      flush=True)

                # The knowledge worker enumerates via an opened directory FD.
                # The gate resolves that FD path and holds only this fixture.
                manual_source.write_text("Knowledge held")
                knowledge_arm = work / "knowledge-arm"
                knowledge_entered = work / "knowledge-entered"
                knowledge_release = work / "knowledge-release"
                knowledge_env = dict(env, LD_PRELOAD=str(scan_gate),
                                     JWM_TEST_SCAN_DIRECTORY=str(notes_dir),
                                     JWM_TEST_SCAN_ARM=str(knowledge_arm),
                                     JWM_TEST_SCAN_ENTERED=str(knowledge_entered),
                                     JWM_TEST_SCAN_RELEASE=str(knowledge_release))
                held = subprocess.Popen([binary_dir / "jwm-notes"], env=knowledge_env,
                                        stdout=log, stderr=log)
                processes.append(held)
                try:
                    held_window = window("Knowledge held.*JWM 备忘录")
                    focus(held_window)
                    knowledge_arm.touch()
                    key("ctrl+shift+l")
                    wait(knowledge_entered.exists, "Knowledge index did not reach the held scan")
                    type_text("Held input")
                    key("ctrl+s")
                    wait(lambda: "Held input" in manual_source.read_text(),
                         "Knowledge scan blocked input or saving")
                    key("ctrl+w")
                    wait(lambda: held.poll() is not None,
                         "Knowledge scan blocked clean window close")
                    assert held.returncode == 0
                finally:
                    knowledge_release.touch()
                print("Notes accepted edits, explicit save and close during a held knowledge scan: PASS", flush=True)
                manual_source.write_text("Attachment held")
                held_source = work / "held-attachment.txt"
                held_source.write_text("Owned attachment that will be canceled")
                attach_entered = work / "attachment-entered"
                attach_release = work / "attachment-release"
                attach_env = dict(env, LD_PRELOAD=str(scan_gate), JWM_TEST_ATTACHMENT_FILE=str(held_source),
                                  JWM_TEST_ATTACHMENT_ENTERED=str(attach_entered),
                                  JWM_TEST_ATTACHMENT_RELEASE=str(attach_release))
                attachment_host = subprocess.Popen([binary_dir / "jwm-notes"], env=attach_env, stdout=log, stderr=log)
                processes.append(attachment_host)
                try:
                    attachment_window = window("Attachment held.*JWM 备忘录")
                    focus(attachment_window)
                    key("ctrl+End", "ctrl+shift+a", "ctrl+a")
                    type_text(str(held_source))
                    key("Return")
                    wait(attach_entered.exists, "Attachment worker did not reach its pinned read")
                    type_text(" input during import")
                    key("ctrl+s")
                    wait(lambda: "input during import" in manual_source.read_text(),
                         "Attachment streaming blocked native editing/save")
                    assert ".jwm-attachments/" not in manual_source.read_text()
                    key("ctrl+w")
                    wait(lambda: attachment_host.poll() is not None,
                         "Attachment streaming blocked native close")
                    assert attachment_host.returncode == 0
                finally:
                    attach_release.touch()
                print("Notes attachment streaming stayed off input loop; changed note canceled stale link and closed during held read: PASS", flush=True)


                # Mixed CRLF/LF must survive real End/Delete/Backspace/Enter events.
                mixed = work / "mixed-newlines.txt"
                mixed.write_bytes(b"\xef\xbb\xbfa\r\nb\nc")
                mixed_app = launch("jwm-notes", mixed)
                mixed_window = window("mixed-newlines.txt.*JWM 备忘录")
                focus(mixed_window)
                mixed_trace = []

                def acknowledge_title(step, file, xid, dirty):
                    title = ("• " if dirty else "") + file.name + " — JWM 备忘录"
                    expected = f'_NET_WM_NAME(UTF8_STRING) = "{title}"'
                    last = None

                    def observed():
                        nonlocal last
                        try:
                            actual = command("xprop", "-id", xid, "_NET_WM_NAME", timeout=1)
                        except subprocess.TimeoutExpired:
                            actual = "<title probe timed out>"
                        if actual != last:
                            mixed_trace.append(f"{time.monotonic_ns()} {step}: title={actual!r}")
                            last = actual
                        return actual == expected

                    try:
                        wait(observed, f"{step}: window {xid} did not publish title {title!r}")
                    except AssertionError:
                        record_mixed_failure(file, xid)
                        raise

                def record_mixed_failure(file, xid):
                    if not args.evidence_dir:
                        return
                    args.evidence_dir.mkdir(parents=True, exist_ok=True)
                    detail = "\n".join(mixed_trace) + "\n"
                    if file.exists():
                        detail += f"last bytes={file.read_bytes().hex()}\n"
                    (args.evidence_dir / "mixed-newlines.log").write_text(detail)
                    log.flush()
                    shutil.copyfile(work / "apps.log", args.evidence_dir / "mixed-apps.log")
                    try:
                        screenshot(xid, timeout=3).save(args.evidence_dir / "mixed-newlines.png")
                    except (OSError, subprocess.SubprocessError) as error:
                        print(f"Mixed-newline screenshot unavailable: {error}", flush=True)

                def check_mixed(step, file, xid, expected):
                    # The title separately proves the edit and synchronous save
                    # happened. Read the exact bytes once, not until they match.
                    acknowledge_title(step + " dirty", file, xid, True)
                    key("ctrl+s")
                    acknowledge_title(step + " saved", file, xid, False)
                    got = file.read_bytes()
                    mixed_trace.append(f"{time.monotonic_ns()} {step}: "
                                       f"actual={got.hex()} expected={expected.hex()}")
                    if got != expected:
                        record_mixed_failure(file, xid)
                        raise AssertionError("\n".join(mixed_trace))

                acknowledge_title("initial clean", mixed, mixed_window, False)
                key("End")
                type_text("X")
                check_mixed("End/insert/save", mixed, mixed_window, b"\xef\xbb\xbfaX\r\nb\nc")
                key("Delete")
                check_mixed("Delete/save", mixed, mixed_window, b"\xef\xbb\xbfaXb\nc")
                key("ctrl+z", "BackSpace")
                check_mixed("Undo/Backspace/save", mixed, mixed_window, b"\xef\xbb\xbfaXb\nc")
                key("ctrl+z", "Return")
                check_mixed("Undo/Return/save", mixed, mixed_window, b"\xef\xbb\xbfaX\r\n\nb\nc")
                key("ctrl+w")
                wait(lambda: mixed_app.poll() is not None, "Mixed-newline editor did not close")

                # Independent Backspace case: the bytes before and after are
                # different here, unlike the chained Delete/Undo case above.
                control = work / "mixed-backspace.txt"
                control.write_bytes(b"\xef\xbb\xbfleft\r\nright\ntail")
                control_app = launch("jwm-notes", control)
                control_window = window("mixed-backspace.txt.*JWM 备忘录")
                focus(control_window)
                acknowledge_title("Backspace control initial clean", control, control_window, False)
                key("End", "Right", "BackSpace")
                check_mixed("Backspace control", control, control_window, b"\xef\xbb\xbfleftright\ntail")
                key("ctrl+w")
                wait(lambda: control_app.poll() is not None, "Backspace control editor did not close")
                print("Mixed newline native editing and BOM preservation: PASS", flush=True)

                external = work / "external-reload.md"
                replacement = work / "external-reload.tmp"
                external.write_text("old disk text\n", encoding="utf-8")
                external_app = launch("jwm-notes", external)
                external_window = window(r"external-reload\.md.*JWM 备忘录")
                focus(external_window)
                for trigger, text in (("key", b"new KEY disk text"), ("button", b"new BUTTON disk text")):
                    on_disk = b"\xef\xbb\xbf" + text + b"\r\nsecond\r\n"
                    replacement.write_bytes(on_disk)
                    replacement.replace(external)
                    if trigger == "key":
                        key("F5")
                    else:
                        command("xdotool", "mousemove", "--window", external_window, 180, 86,
                                "click", "1")
                    # Appended text and current disk metadata both have to come
                    # from the reload or this save cannot match the new bytes.
                    key("ctrl+Home", "End")
                    type_text(" marker")
                    check_mixed(f"external reload via {trigger}", external, external_window,
                                b"\xef\xbb\xbf" + text + b" marker\r\nsecond\r\n")
                key("ctrl+Home", "End")
                type_text(" unsaved")
                acknowledge_title("dirty before reload", external, external_window, True)
                before = external.read_bytes()
                key("F5", "Escape")
                acknowledge_title("dirty after refused reload", external, external_window, True)
                assert external.read_bytes() == before, "Refused reload wrote to disk"
                check_mixed("external unsaved text preserved", external, external_window,
                            b"\xef\xbb\xbfnew BUTTON disk text marker unsaved\r\nsecond\r\n")
                key("ctrl+w")
                wait(lambda: external_app.poll() is not None, "External reload editor did not close")
                print("External reload F5 and toolbar, format adoption and dirty buffer: PASS", flush=True)

                picker_root = work / "keyboard-picker"
                picker_folder = picker_root / "folder"
                picker_folder.mkdir(parents=True)
                picker_source = picker_root / "picker-source.txt"
                picker_source.write_text("Source")
                for index in range(12):
                    (picker_folder / f"row{index}.txt").write_text(str(index))
                target = picker_folder / "row11.txt"
                picker_host = launch("jwm-notes", picker_source)
                source_window = window(r"picker-source\.txt.*JWM 备忘录")
                focus(source_window)
                key("ctrl+o", "Tab", "Escape")
                key("ctrl+o", "Tab", "Return")
                for _ in range(11):
                    key("Down")
                key("Return")
                target_window = window(r"row11\.txt.*JWM 备忘录")
                focus(target_window)
                key("ctrl+End")
                type_text(" keyboard")
                key("ctrl+s")
                wait(lambda: target.read_text() == "11 keyboard",
                     "Keyboard picker did not open the selected file past the first page")
                key("ctrl+w")
                focus(source_window)
                key("ctrl+w")
                wait(lambda: picker_host.poll() is not None, "Keyboard picker editors did not close")
                print("Keyboard picker Tab, directory Enter and off-screen file selection: PASS", flush=True)

                external = work / 'file with spaces.txt'
                external.write_bytes(b"\xef\xbb\xbfOriginal\r\n")
                editor = launch("jwm-notes", external)
                edit_window = window("file with spaces.txt.*JWM 备忘录")
                focus(edit_window)
                key("ctrl+End")
                type_text("Appended")
                assert external.read_bytes() == b"\xef\xbb\xbfOriginal\r\n", "External file autosaved unexpectedly"
                key("ctrl+s")
                wait(lambda: external.read_bytes() == b"\xef\xbb\xbfOriginal\r\nAppended",
                     "External UTF-8 BOM/CRLF save failed")
                # Replace the file to guarantee an etag change even on a
                # filesystem with coarse modification timestamps.
                replacement = work / "replacement.txt"
                replacement.write_text("Changed by another editor")
                replacement.replace(external)
                type_text("Conflict")
                key("ctrl+s")
                time.sleep(.2)
                assert external.read_text() == "Changed by another editor", "Save overwrote an external change"
                assert editor.poll() is None, "Conflict killed the editor"
                key("Escape")  # Cancel the recovery choices without writing.
                close_button(edit_window)
                time.sleep(.2)
                assert editor.poll() is None, "Header close discarded unsaved edits"
                key("Escape")  # Cancel the unsaved-changes prompt.
                assert external.read_text() == "Changed by another editor", "Header close overwrote the conflict"
                print("Explicit text save, encoding preservation and external conflict: PASS", flush=True)
                alias = work / "conflicted file alias.txt"
                alias.symlink_to(external)
                key("ctrl+shift+s")
                type_text(str(alias))
                key("Return")
                key("shift+Tab", "Return")
                assert alias.is_symlink(), "Save As replaced the symbolic link"
                assert external.read_text() == "Changed by another editor", "Alias bypassed stamped Save"
                acknowledge_title("alias refusal retained dirty original", external, edit_window, True)
                key("Return")  # Dismiss the normal outside-change warning.
                print("Save As through an alias preserves external edits and source draft: PASS", flush=True)
                # Export through the actual self-drawn path picker. A target
                # that exists must remain untouched until explicit confirmation.
                existing = work / "existing copy.txt"
                existing.write_text("Keep this file")
                key("ctrl+shift+s")
                type_text(str(existing))
                key("Return")
                assert existing.read_text() == "Keep this file", "Save-as overwrote without confirmation"
                key("Escape")
                exported = work / "export with spaces.txt"
                key("ctrl+shift+s")
                type_text(str(exported))
                key("Return")
                wait(lambda: exported.exists() and exported.read_bytes() == b"\xef\xbb\xbfOriginal\r\nAppendedConflict",
                     "Self-drawn save-as did not preserve content and encoding")
                assert external.read_text() == "Changed by another editor"
                key("ctrl+w")
                wait(lambda: editor.poll() is not None, "Saved editor did not close")
                print("Clipboard, undo, desktop activation, file picker and overwrite confirmation: PASS", flush=True)

                # Confirming an overwrite must not replace a live document.
                a = work / "save-as-source.txt"
                b = work / "save-as-target.txt"
                copy = work / "save-as-fresh.txt"
                a.write_text("Source")
                b.write_text("Target")
                primary = launch("jwm-notes", a)
                a_window = window(r"save-as-source\.txt.*JWM 备忘录")
                b_window = activate_note(b, r"save-as-target\.txt.*JWM 备忘录", primary)
                assert a_window != b_window
                focus(b_window)
                key("ctrl+End")
                type_text(" dirty-B")
                acknowledge_title("target dirty before Save As", b, b_window, True)
                focus(a_window)
                key("ctrl+End")
                type_text(" dirty-A")
                acknowledge_title("source dirty before Save As", a, a_window, True)
                key("ctrl+shift+s")
                type_text(str(b))
                key("Return")
                assert b.read_text() == "Target", "Overwrite ran before confirmation"
                key("shift+Tab", "Return")  # Explicitly choose Replace.
                assert a.read_text() == "Source" and b.read_text() == "Target"
                acknowledge_title("rejected Save As retained dirty source", a, a_window, True)
                acknowledge_title("rejected Save As retained dirty target", b, b_window, True)
                key("Return")  # Dismiss the rejection.

                # Reopen B by desktop activation; it must not create a third window.
                existing_windows = set(command("xdotool", "search", "--onlyvisible",
                                               "--class", "org.jwm").splitlines())
                reopened = launch("jwm-notes", b)
                wait(lambda: reopened.poll() == 0, "Target activation did not return")
                time.sleep(.35)  # Allow the primary host to process the open request.
                assert set(command("xdotool", "search", "--onlyvisible",
                                   "--class", "org.jwm").splitlines()) == existing_windows
                focus(b_window)
                key("ctrl+s")
                wait(lambda: b.read_text() == "Target dirty-B", "Target's dirty text was not retained")
                acknowledge_title("target saved normally after refusal", b, b_window, False)
                key("ctrl+w")

                focus(a_window)
                key("ctrl+shift+s")
                type_text(str(copy))
                key("Return")
                wait(lambda: copy.exists() and copy.read_text() == "Source dirty-A",
                     "Source's dirty text was not retained for a fresh destination")
                acknowledge_title("new copy adopted normally", copy, a_window, False)
                # B is now closed. Explicit overwrite must still work.
                key("ctrl+shift+s")
                type_text(str(b))
                key("Return")
                assert b.read_text() == "Target dirty-B", "Closed target was overwritten without confirmation"
                key("shift+Tab", "Return")
                wait(lambda: b.read_text() == "Source dirty-A", "Closed target no longer accepts overwrite")
                acknowledge_title("closed target adopted after confirmation", b, a_window, False)
                key("ctrl+w")
                wait(lambda: primary.poll() is not None, "Save As proof editors did not close")
                print("Two-window Save As protects both drafts and allows closed or fresh targets: PASS",
                      flush=True)

                # Recovery cannot claim a filename held by another live editor,
                # even when that editor was opened through an alias to a leaf
                # that has since been removed from the filesystem.
                source = work / "recovery-source.md"
                reserved = work / "recovery-source (恢复副本).md"
                sibling = work / "recovery-source (恢复副本 2).md"
                alias = work / "recovery-other-editor.md"
                exported_other = work / "other-editor-draft.md"
                source.write_bytes(b"\xef\xbb\xbfsource\r\n")
                reserved.write_bytes(b"other")
                alias.symlink_to(reserved)
                primary = launch("jwm-notes", source)
                source_window = window(r"recovery-source\.md.*JWM 备忘录")
                other_window = activate_note(alias, r"recovery-other-editor\.md.*JWM 备忘录", primary)
                assert source_window != other_window
                focus(other_window)
                key("ctrl+End")
                type_text(" dirty-B")
                acknowledge_title("other editor dirty before deletion", alias, other_window, True)
                reserved.unlink()
                focus(source_window)
                key("ctrl+End")
                type_text("draft-A")
                replacement.write_bytes(b"outside edit")
                replacement.replace(source)
                key("ctrl+s", "Escape")
                acknowledge_title("cancel keeps source dirty", source, source_window, True)
                assert not reserved.exists() and not sibling.exists()
                key("ctrl+s", "shift+Tab", "Return")
                wait(lambda: sibling.exists() and sibling.read_bytes() == b"\xef\xbb\xbfsource\r\ndraft-A",
                     "Keep Both did not save the original editor draft under the next suffix")
                acknowledge_title("recovery copy adopted", sibling, source_window, False)
                assert not reserved.exists() and alias.is_symlink()
                assert source.read_bytes() == b"outside edit"
                key("ctrl+End")
                type_text(" again")
                key("ctrl+s")
                wait(lambda: sibling.read_bytes() == b"\xef\xbb\xbfsource\r\ndraft-A again",
                     "Immediate save on newly adopted recovery copy failed")
                acknowledge_title("recovery copy saved again", sibling, source_window, False)
                key("ctrl+w")

                focus(other_window)
                acknowledge_title("other editor remained dirty", alias, other_window, True)
                key("ctrl+shift+s")
                type_text(str(exported_other))
                key("Return")
                wait(lambda: exported_other.exists() and exported_other.read_bytes() == b"other dirty-B",
                     "Live editor holding the missing name lost its draft")
                assert not reserved.exists() and alias.is_symlink()
                assert source.read_bytes() == b"outside edit"
                key("ctrl+w")
                wait(lambda: primary.poll() is not None, "Recovery proof editors did not close")
                print("Keep Both preserves both drafts, skips an open missing name and saves again: PASS",
                      flush=True)

                # Real keyboard focus and scrolling must not edit the Markdown preview.
                markdown = work / "preview.md"
                source = (
                    "# Preview heading\n\n**Bold content** and `code`\n\n- one\n- two\n\n"
                    + "A short line.\n\n" * 30
                    + "**Different content at the end of the preview.**\n\n" * 30
                )
                markdown.write_text(source)
                preview_app = launch("jwm-notes", markdown)
                preview_window = window("preview.md.*JWM 备忘录")
                focus(preview_window)
                before = screenshot(preview_window)
                key("ctrl+shift+p")
                after = screenshot(preview_window)
                region = (after.width // 2 + 24, 150, after.width - 24, after.height - 64)
                old_pixels = list(before.crop(region).getdata())
                new_pixels = list(after.crop(region).getdata())
                assert sum(a != b for a, b in zip(old_pixels, new_pixels)) > 100, "Markdown content was not rendered"
                key("F6", "End")
                end_pixels = list(screenshot(preview_window).crop(region).getdata())
                assert sum(a != b for a, b in zip(new_pixels, end_pixels)) > 100, "F6 then End did not scroll the preview"
                key("Home")
                home_pixels = list(screenshot(preview_window).crop(region).getdata())
                assert home_pixels == new_pixels, "Home did not restore the preview"
                type_text("MUST NOT MODIFY SOURCE")
                key("ctrl+s")
                assert markdown.read_text() == source, "Preview accepted text input"
                if args.evidence_dir:
                    screenshot(preview_window).save(args.evidence_dir / "markdown-preview.png")
                key("F6", "ctrl+End")
                type_text("Source edit")
                key("ctrl+s")
                wait(lambda: markdown.read_text() == source + "Source edit", "F6 did not restore source editing")
                key("ctrl+shift+p")
                key("ctrl+w")
                wait(lambda: preview_app.poll() is not None, "Markdown editor did not close")
                print("Native Markdown rendering, read-only preview and source focus: PASS", flush=True)

                # Search input and match navigation must not dirty external text.
                find_path = work / "find.txt"
                find_source = "needle first\nneedle second\n"
                find_path.write_text(find_source)
                find_app = launch("jwm-notes", find_path)
                find_window_id = window("find.txt.*JWM 备忘录")
                focus(find_window_id)
                key("ctrl+f")
                type_text("needle")
                key("Return", "ctrl+s")
                assert find_path.read_text() == find_source, "Find input modified source"
                key("Escape")
                type_text("MATCH")
                key("ctrl+s")
                wait(lambda: find_path.read_text() == "needle first\nMATCH second\n",
                     "Find next/Escape did not retain the second match")
                # Typed characters are separate undo edits, not a single word.
                # Restart from an exact fixture instead of relying on undo grouping.
                key("ctrl+w")
                wait(lambda: find_app.poll() is not None, "Forward-find editor did not close")
                find_path.write_text(find_source)
                find_app = launch("jwm-notes", find_path)
                find_window_id = window("find.txt.*JWM 备忘录")
                focus(find_window_id)
                key("ctrl+Home", "ctrl+f")
                type_text("needle")
                key("shift+Return", "Escape")
                type_text("LAST")
                key("ctrl+s")
                wait(lambda: find_path.read_text() == "needle first\nLAST second\n",
                     "Find previous did not wrap to the last match")
                key("ctrl+w")
                wait(lambda: find_app.poll() is not None, "Find editor did not close")
                print("Native document find input, next/previous wrap and source focus: PASS", flush=True)

                # Ctrl+E starts at the chosen occurrence without using the clipboard.
                selection_path = work / "find-selection.txt"
                selection_source = "clipboard-sentinel\nneedle first\nneedle second\nNeedle case\n"
                selection_path.write_text(selection_source)
                selection_app = launch("jwm-notes", selection_path)
                focus(window("find-selection.txt.*JWM 备忘录"))
                key("ctrl+Home", "shift+End", "ctrl+c")
                key("ctrl+Home", "Down", "Down", "Home", *(["Right"] * 6))
                key(*(["shift+Left"] * 6), "ctrl+e", "ctrl+s")
                assert selection_path.read_text() == selection_source, "Find selection modified source"
                key("Return", "Escape", "ctrl+v", "ctrl+s")
                expected = "clipboard-sentinel\nclipboard-sentinel first\nneedle second\nNeedle case\n"
                wait(lambda: selection_path.read_text() == expected,
                     "Selection find did not wrap from the second occurrence or preserve clipboard")
                key("ctrl+w")
                wait(lambda: selection_app.poll() is not None, "Selection-find editor did not close")
                print("Native Ctrl+E selection, case-sensitive wrap and unchanged clipboard: PASS", flush=True)

                # Code view changes presentation, not source bytes or keyboard routing.
                code_path = work / "component.tsx"
                code_source = b"\xef\xbb\xbfconst view = <div>iiii WWWW</div>;\r\n"
                code_path.write_bytes(code_source)
                code_app = launch("jwm-notes", code_path)
                code_window = window("component.tsx.*JWM 备忘录")
                focus(code_window)
                before = screenshot(code_window)
                command("xdotool", "mousemove", "--window", code_window, 540, 86, "click", "1")
                after = screenshot(code_window)
                region = (16, 120, after.width - 16, 190)
                assert before.crop(region).tobytes() != after.crop(region).tobytes(), "Code view did not change source rendering"
                key("ctrl+s")
                assert code_path.read_bytes() == code_source, "Code view modified source bytes"
                key("ctrl+End")
                type_text("// appended")
                key("ctrl+s")
                wait(lambda: code_path.read_bytes() == code_source + b"// appended",
                     "Code view lost source focus or changed encoding")
                command("xdotool", "mousemove", "--window", code_window, 540, 86, "click", "1")
                key("ctrl+s", "ctrl+w")
                wait(lambda: code_app.poll() is not None, "Code-view editor did not close")
                assert code_path.read_bytes() == code_source + b"// appended"
                print("Native code-view toggle, source editing and BOM/CRLF preservation: PASS", flush=True)

                # Code indentation is one undo transaction across selected lines.
                indent_path = work / "indent.tsx"
                indent_source = b"\xef\xbb\xbf    first\r\nsecond\r\n"
                indent_path.write_bytes(indent_source)
                indent_app = launch("jwm-notes", indent_path)
                indent_window = window("indent.tsx.*JWM 备忘录")
                focus(indent_window)
                key("ctrl+a", "Tab", "ctrl+s")
                indented = b"\xef\xbb\xbf\t    first\r\n\tsecond\r\n"
                wait(lambda: indent_path.read_bytes() == indented, "Selected lines were not indented")
                key("shift+Tab", "ctrl+s")
                wait(lambda: indent_path.read_bytes() == indent_source, "Selected lines were not outdented")
                key("ctrl+z", "ctrl+s")
                wait(lambda: indent_path.read_bytes() == indented, "Outdent was not one undo transaction")
                key("ctrl+z", "ctrl+s")
                wait(lambda: indent_path.read_bytes() == indent_source, "Indent was not one undo transaction")
                key("ctrl+Home", "End", "Return")
                type_text("next")
                key("ctrl+s")
                wait(lambda: indent_path.read_bytes() == b"\xef\xbb\xbf    first\r\n    next\r\nsecond\r\n",
                     "Enter did not preserve current code indentation")
                key("ctrl+w")
                wait(lambda: indent_app.poll() is not None, "Indent editor did not close")
                print("Native code indentation, outdent, grouped undo and Enter prefix: PASS", flush=True)

                # Solid asymmetric images make fit, zoom and rotation measurable.
                images = work / "numbered-images"
                images.mkdir()
                first, second, tenth = (images / "shot1.png", images / "shot2.webp",
                                         images / "shot10.png")
                Image.new("RGB", (400, 200), (240, 20, 20)).save(first)
                Image.new("RGB", (200, 400), (20, 240, 20)).save(second)
                Image.new("RGB", (100, 100), (20, 20, 240)).save(tenth)
                viewer = launch("jwm-image-viewer", first)
                image_window = window("shot1.png.*JWM 图片查看器")
                focus(image_window)
                wait(lambda: color_bounds(image_window)[0] > 400, "Fit-to-window did not render")
                key("1")
                wait(lambda: color_bounds(image_window) == (400, 200), "Original-size view is wrong")
                key("ctrl+k")
                type_text("rotate")
                key("Down", "Up")
                if args.evidence_dir:
                    screenshot(image_window).save(args.evidence_dir / "viewer-command-palette.png")
                key("Return")
                wait(lambda: color_bounds(image_window) == (200, 400), "Command palette rotation did not swap image dimensions")
                print("Viewer command palette query, arrow selection and actual rotated pixels: PASS", flush=True)
                key("plus")
                wait(lambda: color_bounds(image_window) == (250, 500), "Zoom did not resize the image")
                key("Right")
                window("shot2.webp.*JWM 图片查看器")
                key("1")
                wait(lambda: color_bounds(image_window) == (200, 400), "WebP or directory navigation failed")
                key("Right")
                window("shot10.png.*JWM 图片查看器")
                key("Right")
                window("shot1.png.*JWM 图片查看器")
                key("Left")
                window("shot10.png.*JWM 图片查看器")
                key("Right")
                window("shot1.png.*JWM 图片查看器")
                key("f")
                # Jump directly to the natural-order endpoints. Repeating
                # End on the last image must preserve its manual zoom.
                key("End")
                window("shot10.png.*JWM 图片查看器")
                wait(lambda: center_color(image_window) == (20, 20, 240), "End did not decode the last image")
                key("1")
                wait(lambda: color_bounds(image_window) == (100, 100), "End did not render the last image")
                # '=' is the same ZoomIn action without synthesizing Shift.
                # Confirm its result before delivering End as a separate event.
                key("equal")
                measured = None

                def zoomed_frame():
                    nonlocal measured
                    frame = screenshot(image_window, timeout=2)
                    measured = blue_bounds(frame)
                    if measured is None:
                        return None
                    left, top, right, bottom = measured
                    if abs(right - left - 125) <= 2 and abs(bottom - top - 125) <= 2:
                        return frame

                try:
                    before = wait(zoomed_frame, "Zoom did not produce a ~125x125 last image before End")
                except AssertionError as error:
                    raise AssertionError(f"Last blue bbox before End: {measured!r}\n{error}") from error
                expected_box = blue_bounds(before)
                left, top, right, bottom = expected_box
                region = (left - 2, top - 2, right + 2, bottom + 2)
                expected_pixels = before.crop(region)
                title_before = command("xprop", "-id", image_window, "_NET_WM_NAME")
                assert command("xdotool", "getwindowfocus") == image_window, "Lost viewer input focus before End"
                key("End")
                # Inspect several frames after the event, not an immediate
                # equality success that could predate event handling.
                observation_start = time.monotonic()
                for sample in range(5):
                    frame = screenshot(image_window, timeout=2)
                    bounds = blue_bounds(frame)
                    title = command("xprop", "-id", image_window, "_NET_WM_NAME")
                    difference = ImageChops.difference(expected_pixels, frame.crop(region)).getbbox()
                    if bounds != expected_box or difference or title != title_before:
                        if args.evidence_dir:
                            before.save(args.evidence_dir / "viewer-end-before.png")
                            frame.save(args.evidence_dir / "viewer-end-after.png")
                        raise AssertionError(
                            f"End changed zoomed last frame at sample {sample}: "
                            f"bbox {expected_box!r} -> {bounds!r}, pixel difference={difference!r}, "
                            f"title {title_before!r} -> {title!r}")
                    if sample < 4:
                        time.sleep(.15)
                print(f"Viewer repeated End preserved bbox {expected_box} and pixels after "
                      f"{time.monotonic() - observation_start:.2f}s observation: PASS", flush=True)
                key("Home")
                window("shot1.png.*JWM 图片查看器")
                wait(lambda: center_color(image_window) == (240, 20, 20), "Home did not decode the first image")
                key("1")
                wait(lambda: color_bounds(image_window) == (400, 200), "Home did not render the first image")
                key("f")
                if args.evidence_dir:
                    time.sleep(.2)
                    screenshot(image_window).save(args.evidence_dir / "image-viewer.png")
                close_button(image_window)
                wait(lambda: viewer.poll() is not None, "Viewer did not exit after closing")
                print("Image rendering, actual size, rotation, zoom, WebP, numeric order, directory wrap and Home/End: PASS",
                      flush=True)

                explicit = launch("jwm-image-viewer", first, tenth, second)
                explicit_window = window("shot1.png.*JWM 图片查看器")
                focus(explicit_window)
                key("Right")
                window("shot10.png.*JWM 图片查看器")
                key("Right")
                window("shot2.webp.*JWM 图片查看器")
                key("Home")
                window("shot1.png.*JWM 图片查看器")
                key("End")
                window("shot2.webp.*JWM 图片查看器")
                def explicit_last_decoded():
                    red, green, blue = center_color(explicit_window)
                    return green > 200 and max(red, blue) < 60

                wait(explicit_last_decoded, "End did not decode the explicit last image")
                key("1")
                wait(lambda: color_bounds(explicit_window) == (200, 400),
                     "End did not render the explicit last image")
                close_button(explicit_window)
                wait(lambda: explicit.poll() is not None, "Explicit file list viewer did not close")
                print("Image viewer preserves explicitly opened file order and endpoints: PASS", flush=True)

                # Hold only this fixture's directory discovery. Rotation is a
                # real framebuffer acknowledgement that the preceding Right
                # event was delivered before we let the scan complete.
                slow_images = work / "held-discovery-images"
                slow_images.mkdir()
                red = slow_images / "held-red.png"
                blue = slow_images / "held-blue.png"
                # The blue path sorts first, so Right from red must wrap.
                Image.new("RGB", (320, 160), (240, 20, 20)).save(red)
                Image.new("RGB", (160, 320), (20, 20, 240)).save(blue)
                entered, release = work / "scan-entered", work / "scan-release"
                scan_gate = work / "scan-gate.so"
                command("cc", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
                        "-o", scan_gate, ROOT / "scripts/test-native-viewer-scan-gate.c", "-ldl",
                        timeout=10)
                scan_env = dict(env, LD_PRELOAD=str(scan_gate), JWM_TEST_SCAN_DIRECTORY=str(slow_images),
                                JWM_TEST_SCAN_ENTERED=str(entered), JWM_TEST_SCAN_RELEASE=str(release))
                delayed = subprocess.Popen([binary_dir / "jwm-image-viewer", "--", red],
                                           env=scan_env, stdout=log, stderr=log)
                processes.append(delayed)
                try:
                    delayed_window = window("held-red.png.*JWM 图片查看器")
                    wait(entered.exists, "Viewer did not reach the held directory scan")
                    wait(lambda: center_color(delayed_window) == (240, 20, 20),
                         "First image did not render during the held scan")
                    focus(delayed_window)
                    key("1")
                    wait(lambda: color_bounds(delayed_window) == (320, 160),
                         "First image did not render at actual size during the held scan")
                    assert command("xdotool", "getwindowfocus") == delayed_window
                    command("xdotool", "key", "--clearmodifiers", "Right", "r", timeout=2)
                    wait(lambda: color_bounds(delayed_window) == (160, 320),
                         "Rotation did not acknowledge the keys during the held scan")
                    assert center_color(delayed_window) == (240, 20, 20)
                finally:
                    release.touch()
                window("held-blue.png.*JWM 图片查看器")
                wait(lambda: center_color(delayed_window) == (20, 20, 240),
                     "Right during discovery did not render the next image after release")
                close_button(delayed_window)
                wait(lambda: delayed.poll() is not None, "Delayed discovery viewer did not close")
                print("Viewer kept Right during held discovery and rendered the next image: PASS",
                      flush=True)

                # This time hold the source file open itself, before any
                # frame or directory scan. The picker is a visible event-loop
                # acknowledgement independent of the loading image.
                entered, release = work / "decode-entered", work / "decode-release"
                decode_env = dict(env, LD_PRELOAD=str(scan_gate), JWM_TEST_DECODE_FILE=str(red),
                                  JWM_TEST_DECODE_ENTERED=str(entered),
                                  JWM_TEST_DECODE_RELEASE=str(release))
                decoding = subprocess.Popen([binary_dir / "jwm-image-viewer", "--", red],
                                            env=decode_env, stdout=log, stderr=log)
                processes.append(decoding)
                try:
                    decode_window = window("held-red.png.*JWM 图片查看器")
                    wait(entered.exists, "Viewer did not reach the held initial decode")
                    focus(decode_window)
                    initial = screenshot(decode_window, timeout=2)
                    shade_at = (initial.width - 16, 10)
                    normal = sum(initial.getpixel(shade_at))
                    assert normal > 0, "Viewer did not paint its loading window"
                    assert center_color(decode_window) not in [(240, 20, 20), (20, 20, 240)]
                    assert command("xdotool", "getwindowfocus") == decode_window
                    command("xdotool", "key", "--clearmodifiers", "Right", "ctrl+o", timeout=2)

                    def visibly_in_picker():
                        return sum(screenshot(decode_window, timeout=2).getpixel(shade_at)) < .6 * normal

                    wait(visibly_in_picker, "Picker did not acknowledge keys before initial decode")
                    command("xdotool", "key", "--clearmodifiers", "Escape", timeout=2)
                    wait(lambda: not visibly_in_picker(), "Picker did not close before initial decode")
                finally:
                    release.touch()
                window("held-blue.png.*JWM 图片查看器")
                wait(lambda: center_color(decode_window) == (20, 20, 240),
                     "Right before the first frame did not reach the next image")
                close_button(decode_window)
                wait(lambda: decoding.poll() is not None, "Initial decode viewer did not close")
                print("Viewer kept Right before the first frame and rendered the next image: PASS",
                      flush=True)

                jpeg = images / "oriented.jpg"
                exif = Image.Exif()
                exif[274] = 6  # Rotate the stored landscape 90° clockwise.
                Image.new("RGB", (260, 160), (241, 18, 30)).save(jpeg, quality=95, exif=exif)
                oriented = launch("jwm-image-viewer", jpeg)
                oriented_window = window("oriented.jpg.*JWM 图片查看器")
                focus(oriented_window)

                def jpeg_color_drawn():
                    return max(abs(a - b) for a, b in
                               zip(center_color(oriented_window), (241, 18, 30))) <= 4

                wait(jpeg_color_drawn, "Opaque JPEG channels did not render accurately")
                key("1")
                wait(lambda: color_bounds(oriented_window) == (160, 260),
                     "EXIF orientation did not set the actual-size JPEG bounds")
                # A private citation window must not be forwarded to the
                # existing ordinary Picture instance. Exercise real rendered
                # pixels and actual key input before reading the bounded reply.
                import json
                import socket
                import struct

                stat = jpeg.stat()
                version = struct.pack("<7Q", stat.st_dev, stat.st_ino, stat.st_size,
                                      *divmod(stat.st_mtime_ns, 10**9),
                                      *divmod(stat.st_ctime_ns, 10**9)).hex()

                def private_picture():
                    receive, send = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
                    receive.settimeout(2)
                    try:
                        child = subprocess.Popen(
                            [str(binary_dir / "jwm-image-viewer"), "--knowledge-capture",
                             str(send.fileno()), version, "--", str(jpeg)],
                            pass_fds=(send.fileno(),), env=env, stdout=log, stderr=log)
                        processes.append(child)
                        return child, receive
                    except BaseException:
                        receive.close()
                        raise
                    finally:
                        send.close()

                citation, receipt = private_picture()
                with receipt:
                    citation_window = window("oriented.jpg.*JWM Picture 引用")
                    assert citation_window != oriented_window and oriented.poll() is None
                    focus(citation_window)
                    wait(lambda: max(abs(a - b) for a, b in
                                     zip(center_color(citation_window), (241, 18, 30))) <= 4,
                         "Picture citation did not draw the selected oriented JPEG")
                    key("Right", "Down", "shift+Right")
                    key("Return")
                    reply = json.loads(receipt.recv(2049))
                    assert reply == {
                        "protocol": 1, "source_version": version,
                        "frame": {"width": 160, "height": 260},
                        "selection": {"region": {"left": 41, "top": 66, "right": 122, "bottom": 196}},
                    }, reply
                    wait(lambda: citation.poll() is not None, "Private Picture did not close after send")
                    assert citation.returncode == 0 and oriented.poll() is None
                cancelled, receipt = private_picture()
                with receipt:
                    focus(window("oriented.jpg.*JWM Picture 引用"))
                    key("Escape")
                    wait(lambda: cancelled.poll() is not None, "Private Picture cancellation did not close")
                    receipt.setblocking(False)
                    try:
                        packet = receipt.recv(2049)
                    except BlockingIOError:
                        pass
                    else:
                        raise AssertionError(f"Cancelled Picture sent a packet: {packet!r}")
                assert oriented.poll() is None
                close_button(oriented_window)
                wait(lambda: oriented.poll() is not None, "JPEG viewer did not close")
                original = jpeg.read_bytes()
                jpeg.rename(images / "held-oriented.jpg")
                jpeg.write_bytes(original)
                stale, receipt = private_picture()
                with receipt:
                    wait(lambda: stale.poll() is not None, "Replaced Picture capture did not fail")
                    assert stale.returncode != 0
                    receipt.setblocking(False)
                    try:
                        packet = receipt.recv(2049)
                    except BlockingIOError:
                        pass
                    else:
                        raise AssertionError(f"Stale Picture sent a packet: {packet!r}")
                print("Viewer opaque JPEG color, EXIF orientation and isolated Picture citation: PASS", flush=True)

                # A solid-color EXIF 6 image cannot witness same-size mirrors
                # or a 180-degree rotation. Keep that original citation gate
                # and add independent asymmetric JPEGs with the same scan data.
                from picture_orientation_fixture import matches, write_fixtures

                for orientation, path in write_fixtures(work / "exif-quadrants").items():
                    picture = launch("jwm-image-viewer", path)
                    wid = window(re.escape(path.name) + ".*JWM 图片查看器")
                    focus(wid)
                    wait(lambda: matches(screenshot(wid, timeout=2), orientation, actual_size=False),
                         f"EXIF {orientation} did not paint the correct Fit quadrants")
                    assert command("xdotool", "getwindowfocus") == wid
                    key("1")

                    def oriented_frame():
                        frame = screenshot(wid, timeout=2)
                        return frame if matches(frame, orientation, actual_size=True) else None

                    frame = wait(oriented_frame, f"EXIF {orientation} actual-size quadrants and extent")
                    if args.evidence_dir:
                        frame.save(args.evidence_dir / f"viewer-exif-{orientation}.png")
                    close_button(wid)
                    wait(lambda: picture.poll() is not None, f"EXIF {orientation} Viewer did not close")
                    assert picture.returncode == 0
                    print(f"X11 Picture EXIF {orientation} actual-size quadrants and extent: PASS", flush=True)

                log.flush()
                contents = (work / "apps.log").read_text()
                assert all(error not in contents for error in
                           ("panicked", "CRITICAL", "Theme parser error")), contents
            finally:
                for process in reversed(processes):
                    if process.poll() is None:
                        process.terminate()
                        try:
                            process.wait(3)
                        except subprocess.TimeoutExpired:
                            process.kill()
                            process.wait(3)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
