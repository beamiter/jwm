#!/usr/bin/python3
"""Private Music ABBA for product changes or same-binary AT-SPI observer comparisons."""
import argparse
from collections import Counter
import hashlib
import json
import math
from pathlib import Path
import re
import statistics
import subprocess

from instrument_query_pair import replace_once
from music_render_pair import ORDER, transform_candidate, validate_pair
from music_render_probe import instrument_driver
from query_pair_receipt import parse_trace

BASE = "490ce69e7544031bf1aed4b1bd19805460efa9cf"
# Keep the historical three-block order. Five passes give 30 per arm per renderer.
MATRIX = ORDER * 5
PROFILE = ("baseline",) * 30
LABELS = {"normal": ("normal_generation", "normal_ms"),
          "identical": ("repeat_generation", "repeat_ms"),
          "superseded": ("latest", "superseded_ms")}
PREFIX = "MUSIC_STAGE "
STAGES = {"signal", "change", "dispatch", "start", "finish", "send", "notify",
          "receive_wake", "receive_poll", "publish", "before", "after"}

# GLib monotonic microseconds in the process and in the Linux AT-SPI driver.
# Take the stamp before a successful send: the receiver can run before try_send
# or wake returns. Never make the worker wait for a frame or a probe.
CLOCK = """
fn music_stamp(id: u64, stage: &str, us: i64) {
    eprintln!("MUSIC_STAGE {id} {stage} {us}");
}
fn music_mark(id: u64, stage: &str) {
    music_stamp(id, stage, gtk::glib::monotonic_time());
}

"""
FRAME = """
    let backend = window.renderer().expect("mapped renderer");
    eprintln!("MUSIC_RENDERER {}", backend.type_().name());
    let clock = window.frame_clock().expect("mapped Music window");
    let painting = Rc::new(Cell::new(None::<u64>));
    let begin = painting.clone();
    clock.connect_before_paint(move |_| {
        if let Some(id) = frame_source.take() {
            begin.set(Some(id));
            music_mark(id, "before");
        }
    });
    clock.connect_after_paint(move |_| {
        if let Some(id) = painting.take() {
            music_mark(id, "after");
        }
    });"""


def transform_stages(manifest, lib, app):
    manifest, lib, app = transform_candidate(manifest, lib, app)
    app = replace_once(app, "struct QueryJob(u64, String);", "struct QueryJob(u64, String);\n" + CLOCK)
    app = replace_once(app, """        match self.jobs.try_send(job) {
            Ok(()) => true,""", """        let dispatched = gtk::glib::monotonic_time();
        let id = job.0;
        match self.jobs.try_send(job) {
            Ok(()) => {
                music_stamp(id, "dispatch", dispatched);
                true
            },""")
    app = replace_once(app, '        let sent = events\n            .send(match result {',
                       '        music_mark(id, "send");\n        let sent = events\n            .send(match result {')
    app = replace_once(app, "        if sent {\n            wake();",
                       """        if sent {
            let notified = gtk::glib::monotonic_time();
            wake();
            music_stamp(id, "notify", notified);""")
    app = replace_once(app, "    let mut rendered_revision = None;",
                       """    let frame_pending = Rc::new(Cell::new(None::<u64>));
    let frame_source = frame_pending.clone();
    let mut rendered_revision = None;""")
    app = replace_once(app, "    window.present();\n    Box::new(move |path| {",
                       "    window.present();" + FRAME + "\n    Box::new(move |path| {")
    app = replace_once(app, "                    let (old_count, same_rows) = {",
                       """                    music_mark(id, if only_replies { "receive_wake" } else { "receive_poll" });
                    let (old_count, same_rows) = {""")
    app = replace_once(app, "        search.connect_changed(move |search| {",
                       """        search.connect_changed(move |search| {
            let signal_us = gtk::glib::monotonic_time();""")
    app = replace_once(app, '            eprintln!("MUSIC_QUERY_TEST requested {id}");',
                       """            music_stamp(id, "signal", signal_us);
            eprintln!("MUSIC_QUERY_TEST requested {id}");""")
    for stage, anchor in [
        ("change", '            eprintln!("MUSIC_QUERY_TEST requested {id}");'),
        ("start", '        let search_started = Instant::now();'),
        ("finish", '        eprintln!("MUSIC_RENDER_SEARCH_TEST {id} {search_us}");'),
        ("publish", '                    eprintln!("MUSIC_RENDER_TEST {id} {old_count} {new_count} {same_rows} {render_us}");'),
    ]:
        indent = anchor[:len(anchor)-len(anchor.lstrip())]
        remember = '                    frame_pending.set(Some(id));\n' if stage == "publish" else ''
        app = replace_once(app, anchor, f'{indent}music_mark(id, "{stage}");\n' + remember + anchor)
    return manifest, lib, app


def instrument(root, arm, revision):
    def git(*args):
        return subprocess.check_output(["git", "-C", root, *args], text=True).strip()
    if (git("rev-parse", "HEAD") != revision or git("status", "--porcelain")
            or (revision == BASE) != (arm == "baseline")):
        raise ValueError("unexpected source tree")
    paths = [root / "crates/jwm_music" / p for p in ("Cargo.toml", "src/lib.rs", "src/app.rs")]
    for path, text in zip(paths, transform_stages(*(p.read_text() for p in paths))):
        path.write_text(text)


def verify_bound(listing, expected, atspi):
    """Read every current row exactly once, retaining no per-row proxies."""
    if (not expected or not listing.getState().contains(atspi.STATE_SENSITIVE)
            or listing.childCount != len(expected)):
        return False
    for index, title in enumerate(expected):
        row = listing[index]
        if row.childCount != 1:
            return False
        label = row[0]
        if index == 0 and (not row.getState().contains(atspi.STATE_SELECTED)
                           or not label.getState().contains(atspi.STATE_SHOWING)):
            return False
        if label.name.split("\n", 1)[0] != title:
            return False
    return True


# The process-owned ListBox is stable across result generations, its rows are
# not. Re-read the row, label and state on every attempt. The independent
# original full-tree observer still has to check **all** ordered titles.
PROBE = '''
            from music_latency_pair import verify_bound
            observations = {}
            experiment = os.environ["MUSIC_EXPERIMENT"]
            use_bound = experiment == "observer" and variant == "candidate"
            now = GLib.get_monotonic_time

            def observe(label, start, expected):
                generation = latest_requested()
                assert generation is not None
                wait(lambda: ("rendered", generation) in records(), sleep=.001)
                observed = now()
                attempts = 0

                def ready():
                    nonlocal attempts
                    attempts += 1
                    if (not bound.getState().contains(pyatspi.STATE_SENSITIVE)
                            or bound.childCount != len(expected)):
                        return False
                    row = bound[0]
                    if row.childCount != 1 or not row.getState().contains(pyatspi.STATE_SELECTED):
                        return False
                    title = row[0]
                    return (title.getState().contains(pyatspi.STATE_SHOWING)
                            and title.name.split("\\n", 1)[0] == expected[0])

                wait(ready, sleep=.001)
                first = now()
                def inspect_bound():
                    # Bound once via PID-scoped discovery for this process. Never
                    # reuse children. A changed list identity fails the audit.
                    if bound.getRoleName() != "list" or bound.name != "Library":
                        return False
                    complete_tree[0] = now()
                    return verify_bound(bound, expected, pyatspi)

                if use_bound:
                    wait(inspect_bound)
                else:
                    wait(lambda: actionable(expected))
                full = now()
                tree = complete_tree[0]
                assert tree >= first and latest_requested() == generation
                if experiment == "observer":
                    # Independent oracle for both arms. No retry can hide an
                    # early success, a different list, or a wrong last title.
                    assert actionable(expected) and audit_list[0] == bound
                audit = now()
                assert latest_requested() == generation
                # Serialize only between inputs, outside both measured endpoints.
                wait(lambda: f"MUSIC_STAGE {generation} after " in logpath.read_text(errors="replace"), sleep=.001)
                observations[label] = dict(generation=generation, input=start, observed=observed,
                                           first=first, tree=tree, full=full, audit=audit,
                                           attempts=attempts)
                return (full - start) / 1000
'''


def driver_source():
    source = instrument_driver(Path(__file__).with_name("gtk-query-pair.py").read_text())
    source = replace_once(source, '    import pyatspi', '''    import pyatspi
    import hashlib
    import secrets
    if not __debug__:
        raise RuntimeError("native acceptance needs Python assertions")
    assert os.environ["MUSIC_RENDERER"] in ("default", "cairo")
    assert os.environ.get("DBUS_SESSION_BUS_ADDRESS") and os.environ.get("DISPLAY")
    assert not os.environ.get("WAYLAND_DISPLAY") and not os.environ.get("WAYLAND_SOCKET")
    session_id = secrets.token_hex(16)''')
    source = replace_once(source, '        logpath = receipt.with_suffix(".log")',
                          '''        if os.environ["MUSIC_RENDERER"] == "default":
            env.pop("GSK_RENDERER", None)
        def root_snapshot():
            with sqlite3.connect(database) as db:
                roots = db.execute("SELECT id,path FROM roots ORDER BY id").fetchall()
            assert len(roots) == 1 and Path(roots[0][1]) == fixture / "music"
            st = Path(roots[0][1]).stat()
            return hashlib.sha256(repr((roots, st.st_dev, st.st_ino)).encode()).hexdigest()
        root_id = root_snapshot()
        logpath = receipt.with_suffix(".log")''')
    source = replace_once(source, "            def actionable(expected):\n                listing = library()",
                          """            audit_list = [None]
            complete_tree = [0]
            def actionable(expected):
                listing = library()
                audit_list[0] = listing
                complete_tree[0] = GLib.get_monotonic_time()""")
    source = replace_once(source, "            def queue():", PROBE + "\n            def queue():")
    source = replace_once(source, "                start = time.monotonic_ns()", "                start = now()")
    source = replace_once(source, '                initial_queue = queue()',
                          '                bound = wait(library)\n                initial_queue = queue()')
    for name, start, titles, field in (
        ("normal", "start", 'oracle["normal_titles"]', "normal_ms"),
        ("identical", "repeat_input", 'oracle["normal_titles"]', "repeat_ms"),
        ("superseded", "latest_input", "rare", "superseded_ms"),
    ):
        source = replace_once(source,
            f"                wait(lambda: actionable({titles}))\n                {field} = (time.monotonic_ns() - {start}) / 1e6",
            f'                {field} = observe("{name}", {start}, {titles})')
    source = replace_once(source, '                wait(lambda: ("rendered", repeat_generation) in records())\n', '')
    source = replace_once(source, '                result = dict(variant=variant, tracks=100_000, normal_ms=normal_ms,',
                          '''                assert root_snapshot() == root_id
                result = dict(variant=variant, tracks=100_000, normal_ms=normal_ms,
                              revision=os.environ["MUSIC_REVISION"], session_id=session_id,
                              slot=int(os.environ["MUSIC_SLOT"]), renderer=os.environ["MUSIC_RENDERER"],
                              binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                              experiment=experiment, verifier="bound" if use_bound else "tree",
                              root_sha256=root_id, observations=observations,''')
    compile(source, "music-stage-driver", "exec")
    return source


def stamps(lines):
    markers = {}
    for line in lines:
        if not line.startswith(PREFIX):
            continue
        parts = line[len(PREFIX):].split()
        if len(parts) != 3 or parts[1] not in STAGES:
            raise ValueError("bad stamp")
        generation, stage, stamp = int(parts[0]), parts[1], int(parts[2])
        row = markers.setdefault(generation, {})
        if generation < 0 or stamp <= 0 or stage in row:
            raise ValueError("invalid or duplicate stamp")
        row[stage] = stamp
    return markers


def validate_trial(receipt, lines):
    if receipt["variant"] not in ("baseline", "candidate") or receipt["cursor"] is not None:
        raise ValueError("invalid arm or cursor")
    if parse_trace(lines) != [tuple(item) for item in receipt["events"]]:
        raise ValueError("driver trace disagrees with application log")
    # Both arms are newer than the original reuse patch. Keep its complete
    # checks, including native identity, cancellation and generation binding.
    legacy = validate_pair({**receipt, "variant": "candidate"}, lines)
    markers = stamps(lines)
    if set(receipt["observations"]) != LABELS.keys():
        raise ValueError("wrong probe labels")
    observer = receipt.get("experiment") == "observer"
    if observer and receipt.get("verifier") != ("bound" if receipt["variant"] == "candidate" else "tree"):
        raise ValueError("wrong observer for ABBA slot")
    previous = 0
    result = {}
    for label, (key, wall) in LABELS.items():
        gen = receipt[key]
        m = markers.get(gen, {})
        obs = receipt["observations"][label]
        if (obs["generation"] != gen or type(obs["attempts"]) is not int or obs["attempts"] < 1
                or set(m) not in (STAGES - {"receive_wake"}, STAGES - {"receive_poll"})):
            raise ValueError("missing stage, ambiguous drain or wrong generation")
        source = "wake" if "receive_wake" in m else "poll"
        received = m["receive_" + source]
        sequence = [obs["input"], m["signal"], m["change"], m["dispatch"], m["start"], m["finish"],
                    m["send"], received, m["publish"], obs["observed"], obs["first"],
                    obs["tree"], obs["full"]]
        if (any(type(n) is not int or n <= 0 for n in sequence) or sequence != sorted(sequence)
                or not previous < obs["input"] or m["notify"] < m["send"]
                or not m["publish"] <= m["before"] <= m["after"]
                or receipt[wall] != (obs["full"] - obs["input"]) / 1000):
            raise ValueError("inconsistent clocks or observation interval")
        audit = obs.get("audit") if observer else obs["full"]
        if type(audit) is not int or audit < obs["full"]:
            raise ValueError("missing or inverted independent audit")
        previous = max(audit, m["after"])
        if (legacy[label]["worker_ms"] * 1000 > m["finish"] - m["start"] + 1
                or legacy[label]["publish_ms"] * 1000 > m["publish"] - received + 1):
            raise ValueError("stage cannot contain the existing observer duration")
        # The paint and accessibility branches overlap. Never add their totals.
        fields = ("input_to_change", "change_setup", "coalesce_retry", "worker_queue", "query", "finish_to_send",
                  "send_to_receive", "ui_publish", "observer_lag", "atspi_first_probe",
                  "full_tree_retry", "full_titles")
        values = {k + "_ms": (b - a) / 1000 for k, a, b in zip(fields, sequence, sequence[1:])}
        values.update(
            input_to_publish_ms=(m["publish"] - obs["input"]) / 1000,
            frame_wait_ms=(m["before"] - m["publish"]) / 1000,
            frame_ms=(m["after"] - m["before"]) / 1000,
            input_to_after_paint_ms=(m["after"] - obs["input"]) / 1000,
            input_to_first_ms=(obs["first"] - obs["input"]) / 1000,
            input_to_verified_ms=receipt[wall],
            worker_ms=legacy[label]["worker_ms"], publish_ms=legacy[label]["publish_ms"],
            send_to_notify_ms=(m["notify"] - m["send"]) / 1000,
        )
        if observer:
            values["audit_ms"] = (audit - obs["full"]) / 1000
            values["input_to_audit_ms"] = (audit - obs["input"]) / 1000
        # A FIFO may already be draining by the time the sender calls wake().
        # That is not a negative wake latency or a new wake for this generation.
        if source == "wake" and received >= m["notify"]:
            values["notify_to_wake_drain_ms"] = (received - m["notify"]) / 1000
        result[label] = (source, values)
    return result


def distribution(samples):
    return dict(count=len(samples), p50_ms=statistics.median(samples),
                p95_nearest_rank_ms=sorted(samples)[math.ceil(.95 * len(samples)) - 1])


def summarize(root, candidate, observer=False):
    if candidate is not None and observer:
        raise ValueError("observer ABBA requires identical application builds")
    order = MATRIX if candidate is not None or observer else PROFILE
    if candidate is not None and (not re.fullmatch("[0-9a-f]{40}", candidate) or candidate == BASE):
        raise ValueError("invalid candidate")
    expected = {root / f"{mode}-{i}.json" for mode in ("default", "cairo")
                for i in range(1, len(order) + 1)}
    if set(root.glob("*.json")) != expected:
        raise ValueError("incomplete or extra sessions")
    fixtures, binaries, sessions, raw = set(), {}, set(), set()
    report = {}
    for mode in ("default", "cairo"):
        runs = []
        backends = set()
        for slot, variant in enumerate(order, 1):
            path = root / f"{mode}-{slot}.json"
            row = json.loads(path.read_text())
            log = path.with_suffix(".log").read_bytes()
            digest = hashlib.sha256(log).hexdigest()
            ident = row["session_id"]
            if (row["variant"] != variant or row["renderer"] != mode or row["slot"] != slot
                    or (row.get("experiment") == "observer") != observer
                    or row["revision"] != (BASE if observer or variant == "baseline" else candidate)
                    or not re.fullmatch("[0-9a-f]{32}", ident) or ident in sessions or digest in raw):
                raise ValueError("wrong slot, variant, revision or repeated native session")
            sessions.add(ident)
            raw.add(digest)
            if any(not re.fullmatch("[0-9a-f]{64}", row[k]) for k in
                   ("catalog_sha256", "root_sha256", "binary_sha256")):
                raise ValueError("bad evidence digest")
            fixtures.add((row["catalog_sha256"], row["root_sha256"]))
            if binaries.setdefault(variant, row["binary_sha256"]) != row["binary_sha256"]:
                raise ValueError("binary changed between sessions")
            lines = log.decode(errors="replace").splitlines()
            backend = [line.split(" ", 1)[1] for line in lines if line.startswith("MUSIC_RENDERER ")]
            if (len(backend) != 1 or not backend[0]
                    or (mode == "cairo" and backend[0] != "GskCairoRenderer")):
                raise ValueError("missing or wrong GTK renderer")
            backends.add(backend[0])
            runs.append(validate_trial(row, lines))
        if len(backends) != 1:
            raise ValueError("renderer changed inside a matched comparison")
        report[mode] = {"actual_renderer": backends.pop()}
        for label in LABELS:
            arms = {}
            for arm in dict.fromkeys(order):
                cells = [r[label] for r, v in zip(runs, order) if v == arm]
                keys = sorted({k for _, values in cells for k in values})
                arms[arm] = {"drains": dict(Counter(route for route, _ in cells)),
                             "timing": {k: distribution([v[k] for _, v in cells if k in v]) for k in keys}}
            if candidate is None and not observer:
                report[mode][label] = arms
                continue
            deltas = {}
            for field in ("query_ms", "input_to_publish_ms", "input_to_first_ms",
                          "input_to_verified_ms", "input_to_after_paint_ms"):
                samples = [run[label][1][field] for run in runs]
                blocks = [(b+c-a-d)/2 for a, b, c, d in zip(*[samples[i::4] for i in range(4)])]
                deltas[field] = {"blocks": len(blocks), "improved": sum(x < 0 for x in blocks),
                                 "median_candidate_minus_baseline_ms": statistics.median(blocks)}
            report[mode][label] = {**arms, "abba": deltas}
    if len(fixtures) != 1 or len(set(binaries.values())) != (1 if observer else len(set(order))):
        raise ValueError("wrong fixture or identical builds")
    if report["default"]["actual_renderer"] == report["cairo"]["actual_renderer"]:
        raise ValueError("default fell back to Cairo; two distinct renderers not verified")
    catalog, root_id = fixtures.pop()
    return dict(mode="observer-ABBA" if observer else ("profile" if candidate is None else "ABBA"), baseline=BASE,
                candidate=candidate, sessions=len(sessions), binary_sha256=binaries,
                catalog_sha256=catalog, root_sha256=root_id, renderers=report)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    hook = sub.add_parser("instrument")
    hook.add_argument("root", type=Path)
    hook.add_argument("variant", choices=("baseline", "candidate"))
    hook.add_argument("sha")
    driver = sub.add_parser("driver")
    driver.add_argument("path", type=Path)
    summary = sub.add_parser("summary")
    summary.add_argument("receipts", type=Path)
    summary.add_argument("candidate", nargs="?")
    summary.add_argument("--observer", action="store_true")
    sub.add_parser("order").add_argument("--profile", action="store_true")
    args = parser.parse_args()
    if args.action == "instrument":
        instrument(args.root, args.variant, args.sha)
    elif args.action == "driver":
        with args.path.open("x") as output:
            output.write(driver_source())
    elif args.action == "order":
        print(*(PROFILE if args.profile else MATRIX), sep="\n")
    else:
        print(json.dumps(summarize(args.receipts, args.candidate, args.observer), indent=2))
