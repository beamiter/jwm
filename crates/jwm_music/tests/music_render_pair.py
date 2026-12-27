#!/usr/bin/python3
"""Paired native Music publication with exact same-revision row reuse witness."""
import argparse
import json
import math
from pathlib import Path
import re
import statistics
import subprocess

from instrument_query_pair import replace_once, transform
from music_render_probe import instrument_driver, instrument_source, validate

BASELINE = "760d7c4baae9a5342053a8ac433e1a9f58a2cd82"
ORDER = ("baseline", "candidate", "candidate", "baseline") * 3
PREFIX = "MUSIC_REUSE_TEST "


def transform_candidate(manifest, lib, app):
    manifest, lib, app = transform("candidate", manifest, lib, app)
    app = replace_once(app, '        eprintln!("MUSIC_QUERY_TEST start {id}");',
                       '        eprintln!("MUSIC_QUERY_TEST start {id}");\n'
                       '        let search_started = Instant::now();')
    app = replace_once(app, '        eprintln!("MUSIC_QUERY_TEST finish {id}");',
                       '        let search_us = search_started.elapsed().as_micros();\n'
                       '        eprintln!("MUSIC_RENDER_SEARCH_TEST {id} {search_us}");\n'
                       '        eprintln!("MUSIC_QUERY_TEST finish {id}");')
    app = replace_once(app, """Event::Results(id, found, revision)
                    if id == query_generation.load(Ordering::Acquire) =>
                {""", """Event::Results(id, found, revision)
                    if id == query_generation.load(Ordering::Acquire) =>
                {
                    let (old_count, same_rows) = {
                        let old = tracks.borrow();
                        (old.len(), *old == found)
                    };
                    let new_count = found.len();
                    let render_started = Instant::now();""")
    app = replace_once(app, '                    refresh_library_rows(&list, &scroll, &found, identical_snapshot);',
                       '                    let reused = refresh_library_rows(&list, &scroll, &found, identical_snapshot);')
    app = replace_once(app, '                    eprintln!("MUSIC_QUERY_TEST rendered {id}");',
                       '''                    let render_us = render_started.elapsed().as_micros();
                    eprintln!("MUSIC_RENDER_TEST {id} {old_count} {new_count} {same_rows} {render_us}");
                    eprintln!("MUSIC_REUSE_TEST {id} {reused}");
                    eprintln!("MUSIC_QUERY_TEST rendered {id}");''')
    return manifest, lib, app


def transform_baseline(manifest, lib, app):
    manifest, lib, app = instrument_source(manifest, lib, app)
    app = replace_once(app, '                    eprintln!("MUSIC_QUERY_TEST rendered {id}");',
                       '                    eprintln!("MUSIC_REUSE_TEST {id} false");\n'
                       '                    eprintln!("MUSIC_QUERY_TEST rendered {id}");')
    return manifest, lib, app


def instrument(checkout, variant, sha):
    if subprocess.check_output(["git", "-C", checkout, "rev-parse", "HEAD"], text=True).strip() != sha:
        raise ValueError("wrong source revision")
    if variant == "baseline" and sha != BASELINE:
        raise ValueError("wrong baseline")
    if subprocess.check_output(["git", "-C", checkout, "status", "--porcelain"]):
        raise ValueError("dirty source")
    paths = [checkout / "crates/jwm_music" / path for path in ("Cargo.toml", "src/lib.rs", "src/app.rs")]
    transform_source = transform_baseline if variant == "baseline" else transform_candidate
    values = transform_source(*(path.read_text() for path in paths))
    for path, value in zip(paths, values):
        path.write_text(value)


def reuse_witnesses(lines):
    result = {}
    for line in lines:
        if not line.startswith(PREFIX):
            continue
        fields = line[len(PREFIX):].split()
        if len(fields) != 2 or fields[1] not in ("true", "false"):
            raise ValueError("invalid reuse witness")
        generation = int(fields[0])
        if generation < 0 or generation in result:
            raise ValueError("duplicate or invalid reuse witness")
        result[generation] = fields[1] == "true"
    return result


def validate_pair(receipt, lines):
    variant = receipt["variant"]
    if variant not in ("baseline", "candidate"):
        raise ValueError("unknown variant")
    values = validate({**receipt, "variant": "candidate"}, lines)
    reuse = reuse_witnesses(lines)
    events = receipt["events"]
    if set(reuse) != {generation for kind, generation in events if kind == "rendered"}:
        raise ValueError("missing or extra reuse witnesses")
    if (reuse[receipt["normal_generation"]] or reuse[receipt["latest"]]
            or reuse[receipt["repeat_generation"]] != (variant == "candidate")):
        raise ValueError("wrong reuse decision in measured generation")
    return values


def summarize(paths):
    if len(paths) != len(ORDER) or len({path.resolve() for path in paths}) != len(ORDER):
        raise ValueError("incomplete paired matrix")
    rows = [json.loads(path.read_text()) for path in paths]
    if tuple(r["variant"] for r in rows) != ORDER:
        raise ValueError("wrong trial order")
    digests = {r["catalog_sha256"] for r in rows}
    if len(digests) != 1 or not re.fullmatch(r"[0-9a-f]{64}", next(iter(digests))):
        raise ValueError("catalog changed")
    values = [validate_pair(r, path.with_suffix(".log").read_text().splitlines()) for r, path in zip(rows, paths)]
    return {variant: {
        label: {field: {"count": len(samples), "p50_ms": statistics.median(samples),
                        "p95_nearest_rank_ms": sorted(samples)[math.ceil(.95 * len(samples)) - 1]}
                for field in ("worker_ms", "publish_ms", "actionable_ms")
                for samples in [[v[label][field] for v, arm in zip(values, ORDER) if arm == variant]]}
        for label in ("normal", "identical", "superseded")}
        for variant in ("baseline", "candidate")}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    hook = sub.add_parser("instrument")
    hook.add_argument("variant", choices=("baseline", "candidate"))
    hook.add_argument("checkout", type=Path)
    hook.add_argument("sha")
    driver = sub.add_parser("driver")
    driver.add_argument("path", type=Path)
    summary = sub.add_parser("summary")
    summary.add_argument("receipts", nargs="+", type=Path)
    args = parser.parse_args()
    if args.action == "instrument":
        instrument(args.checkout, args.variant, args.sha)
    elif args.action == "driver":
        with args.path.open("x") as output:
            output.write(instrument_driver(Path(__file__).with_name("gtk-query-pair.py").read_text()))
    else:
        print(json.dumps(summarize(args.receipts), indent=2))
