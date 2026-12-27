#!/usr/bin/python3
"""Disposable observers for Music result-list publication, not product changes."""
import argparse
import json
import math
import re
from pathlib import Path
import statistics
import subprocess

from instrument_query_pair import replace_once, transform
from query_pair_receipt import validate_overlap

PIN = "8f66608876021fa7f69d801789770d4d99ff2d97"
PREFIX = "MUSIC_RENDER_TEST "
SEARCH_PREFIX = "MUSIC_RENDER_SEARCH_TEST "
TRIALS = 6


def instrument_source(manifest, lib, app):
    manifest, lib, app = transform("candidate", manifest, lib, app)
    app = replace_once(
        app,
        '        eprintln!("MUSIC_QUERY_TEST start {id}");',
        '        eprintln!("MUSIC_QUERY_TEST start {id}");\n'
        '        let search_started = Instant::now();',
    )
    app = replace_once(
        app,
        '        eprintln!("MUSIC_QUERY_TEST finish {id}");',
        '        let search_us = search_started.elapsed().as_micros();\n'
        '        eprintln!("MUSIC_RENDER_SEARCH_TEST {id} {search_us}");\n'
        '        eprintln!("MUSIC_QUERY_TEST finish {id}");',
    )
    app = replace_once(
        app,
        "Event::Results(id, found) if id == query_generation.load(Ordering::Acquire) => {",
        """Event::Results(id, found) if id == query_generation.load(Ordering::Acquire) => {
                    let (old_count, same_rows) = {
                        let old = tracks.borrow();
                        (old.len(), *old == found)
                    };
                    let new_count = found.len();
                    let render_started = Instant::now();""",
    )
    app = replace_once(
        app,
        '                    eprintln!("MUSIC_QUERY_TEST rendered {id}");',
        '''                    let render_us = render_started.elapsed().as_micros();
                    eprintln!("MUSIC_RENDER_TEST {id} {old_count} {new_count} {same_rows} {render_us}");
                    eprintln!("MUSIC_QUERY_TEST rendered {id}");''',
    )
    return manifest, lib, app


def instrument_driver(source):
    return replace_once(
        replace_once(
            source,
            '                normal_ms = (time.monotonic_ns() - start) / 1e6',
            '''                normal_ms = (time.monotonic_ns() - start) / 1e6
                normal_generation = latest_requested()
                assert normal_generation is not None
                wait(lambda: ("rendered", normal_generation) in records())
                # Whitespace variant has the exact same normalized search.
                # Wait for the new result, not the still-visible old list.
                repeat_input = edit("Fixture ")
                repeat_generation = latest_requested()
                assert repeat_generation is not None and repeat_generation > normal_generation
                wait(lambda: ("rendered", repeat_generation) in records())
                wait(lambda: actionable(oracle["normal_titles"]))
                repeat_ms = (time.monotonic_ns() - repeat_input) / 1e6''',
        ),
        'superseded_ms=superseded_ms, broad=broad, latest=latest,',
        '''superseded_ms=superseded_ms, broad=broad, latest=latest,
                              normal_generation=normal_generation,
                              repeat_generation=repeat_generation, repeat_ms=repeat_ms,''',
    )


def instrument(checkout, driver):
    if subprocess.check_output(["git", "-C", checkout, "rev-parse", "HEAD"], text=True).strip() != PIN:
        raise ValueError("wrong source revision")
    if subprocess.check_output(["git", "-C", checkout, "status", "--porcelain"]):
        raise ValueError("dirty source")
    pinned_tests = checkout / "crates/jwm_music/tests"
    for name in ("instrument_query_pair.py", "query_pair_receipt.py", "gtk-query-pair.py",
                 "unchanged_scan_pressure.py"):
        if (pinned_tests / name).read_bytes() != Path(__file__).with_name(name).read_bytes():
            raise ValueError(f"diagnostic helper changed since pinned source: {name}")
    paths = [checkout / "crates/jwm_music" / path for path in ("Cargo.toml", "src/lib.rs", "src/app.rs")]
    values = instrument_source(*(path.read_text() for path in paths))
    for path, value in zip(paths, values):
        path.write_text(value)
    with driver.open("x") as output:
        output.write(instrument_driver((pinned_tests / "gtk-query-pair.py").read_text()))


def timings(lines):
    result = {}
    for line in lines:
        if not line.startswith(PREFIX):
            continue
        fields = line[len(PREFIX):].split()
        if len(fields) != 5 or fields[3] not in ("true", "false"):
            raise ValueError("invalid render trace")
        generation, old, new, micros = map(int, fields[:3] + fields[4:])
        if generation < 0 or generation in result or not 0 <= old <= 50 or not 0 <= new <= 50 or micros < 0:
            raise ValueError("duplicate or out-of-range render trace")
        result[generation] = (old, new, fields[3] == "true", micros)
    return result


def search_timings(lines):
    result = {}
    for line in lines:
        if not line.startswith(SEARCH_PREFIX):
            continue
        fields = line[len(SEARCH_PREFIX):].split()
        if len(fields) != 2:
            raise ValueError("invalid search trace")
        generation, micros = map(int, fields)
        if generation < 0 or generation in result or micros < 0:
            raise ValueError("duplicate or invalid search timing")
        result[generation] = micros
    return result


def validate(receipt, lines):
    if (receipt["variant"] != "candidate" or receipt["tracks"] != 100_000
            or receipt["normal_rows"] != 50 or receipt["latest_rows"] != 1
            or receipt["queue_exact"] is not True or receipt["catalog_exact"] is not True
            or not 0 < receipt["initial_queue_id"] < receipt["added_queue_id"]):
        raise ValueError("invalid native acceptance")
    events = [tuple(item) for item in receipt["events"]]
    validate_overlap(events, receipt["broad"], receipt["latest"])
    normal, repeat, latest = (receipt[k] for k in ("normal_generation", "repeat_generation", "latest"))
    if not normal < repeat < receipt["broad"] < latest:
        raise ValueError("invalid generation order")
    render = timings(lines)
    search = search_timings(lines)
    if set(search) != {generation for kind, generation in events if kind == "finish"}:
        raise ValueError("missing or extra worker timing evidence")
    if set(render) != {generation for kind, generation in events if kind == "rendered"}:
        raise ValueError("missing or extra publication evidence")
    result = {}
    for label, generation, expected, wall in (
        ("normal", normal, (1, 50, False), "normal_ms"),
        ("identical", repeat, (50, 50, True), "repeat_ms"),
        ("superseded", latest, (0, 1, False), "superseded_ms"),
    ):
        if events.count(("requested", generation)) != 1 or events.count(("rendered", generation)) != 1:
            raise ValueError("missing or duplicate generation")
        prior, new, same, micros = render[generation]
        elapsed = receipt[wall]
        if (prior, new, same) != expected or not math.isfinite(elapsed) or elapsed <= 0 or (micros + search[generation]) / 1000 > elapsed:
            raise ValueError("incorrect result shape or timing")
        result[label] = {"worker_ms": search[generation] / 1000, "publish_ms": micros / 1000, "actionable_ms": elapsed}
    return result


def summarize(paths):
    if len(paths) != TRIALS or len({path.resolve() for path in paths}) != TRIALS:
        raise ValueError("incomplete trial matrix")
    receipts = [json.loads(path.read_text()) for path in paths]
    digests = {r["catalog_sha256"] for r in receipts}
    if len(digests) != 1 or not re.fullmatch(r"[0-9a-f]{64}", next(iter(digests))):
        raise ValueError("catalog fixture changed")
    rows = [validate(r, p.with_suffix(".log").read_text().splitlines()) for r, p in zip(receipts, paths)]
    return {
        label: {field: {"count": len(values), "p50_ms": statistics.median(values),
                        "p95_nearest_rank_ms": sorted(values)[math.ceil(.95 * len(values)) - 1]}
                for field in ("worker_ms", "publish_ms", "actionable_ms")
                for values in [[r[label][field] for r in rows]]}
        for label in ("normal", "identical", "superseded")
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    setup = sub.add_parser("instrument")
    setup.add_argument("checkout", type=Path)
    setup.add_argument("driver", type=Path)
    summary = sub.add_parser("summary")
    summary.add_argument("receipts", nargs="+", type=Path)
    args = parser.parse_args()
    if args.action == "instrument":
        instrument(args.checkout, args.driver)
    else:
        print(json.dumps(summarize(args.receipts), indent=2))
