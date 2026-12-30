#!/usr/bin/python3
"""Exact-parent paired native scan-preparation witness, not physical input."""
import argparse
import hashlib
import importlib.util
import json
import math
from pathlib import Path
import re
import sqlite3
import statistics
import subprocess

from unchanged_scan_pressure import catalog_digest, seed

BASELINE = "c087900ad91f6a17f3c435a8e59316ce50bdbfc2"
CANDIDATE = "4bfff15e53ffa65678e1a288fa86a1fdd988ce9f"
ORDER = tuple((layout, variant) for layout in ("sorted", "permuted")
              for variant in ("baseline", "candidate", "candidate", "baseline") * 2)
PREFIX = "JWM_MUSIC_PRIOR_TEST "
COUNT = 100000
FIELDS = ("stage_ms", "scan_ms", "actionable_ms", "queue_input_ms")


def replace_once(source, old, new):
    if source.count(old) != 1:
        raise ValueError("source anchor missing or ambiguous")
    return source.replace(old, new, 1)


def transform(source, variant):
    if variant == "baseline":
        start = "        self.connection.execute_batch(\n            \"CREATE TEMP TABLE IF NOT EXISTS scan_prior(track_id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, identity TEXT NOT NULL);"
        source = replace_once(source, start, "        let prior_test_start = Instant::now();\n" + start)
        end = "            [root_id],\n        )?;\n        let directory = std::fs::OpenOptions::new()"
        source = replace_once(source, end, """            [root_id],
        )?;
        let prior_test_ns = prior_test_start.elapsed().as_nanos();
        eprintln!("JWM_MUSIC_PRIOR_TEST {original_tracks} 0 0 0 false {prior_test_ns}");
        let directory = std::fs::OpenOptions::new()""")
    elif variant == "candidate":
        anchor = "        let original_tracks = stage_prior_snapshot(&self.connection, root_id)?;"
        source = replace_once(source, anchor, """        PRIOR_TEST_SAMPLE.set((0, 0, 0, false));
        let prior_test_start = Instant::now();
        let original_tracks = stage_prior_snapshot(&self.connection, root_id)?;
        let prior_test_ns = prior_test_start.elapsed().as_nanos();
        let (count, ascending, descending, bulk) = PRIOR_TEST_SAMPLE.get();
        eprintln!("JWM_MUSIC_PRIOR_TEST {original_tracks} {count} {ascending} {descending} {bulk} {prior_test_ns}");""")
        source = replace_once(source, "fn bulk_prior_index(db: &Connection, root_id: i64) -> rusqlite::Result<bool> {",
                              """std::thread_local! {
    static PRIOR_TEST_SAMPLE: std::cell::Cell<(usize, usize, usize, bool)> =
        const { std::cell::Cell::new((0, 0, 0, false)) };
}
fn bulk_prior_index(db: &Connection, root_id: i64) -> rusqlite::Result<bool> {""")
        source = replace_once(source, "    Ok(count == 64 && ascending >= 16 && descending >= 16)",
                              """    let bulk = count == 64 && ascending >= 16 && descending >= 16;
    PRIOR_TEST_SAMPLE.set((count, ascending, descending, bulk));
    Ok(bulk)""")
    else:
        raise ValueError("unknown revision")
    # Existing sparse cancellation observer is opt-in and test-only in these
    # private worktrees. Enable its two debug traces in Release so the same
    # original sparse cancel/retry controls can run after the timing matrix.
    for follow in ('            eprintln!(\n                "JWM_MUSIC_SPARSE staged={}",',
                   '            eprintln!("JWM_MUSIC_SPARSE committed={}", summary.removed);'):
        anchor = ('        #[cfg(debug_assertions)]\n'
                  '        if sparse_removals && std::env::var_os("JWM_MUSIC_TRACE_SPARSE_REMOVAL").is_some() {\n'
                  + follow)
        source = replace_once(source, anchor, anchor.removeprefix("        #[cfg(debug_assertions)]\n"))
    return source


def instrument(checkout, variant):
    sha = BASELINE if variant == "baseline" else CANDIDATE
    if subprocess.check_output(["git","-C",checkout,"rev-parse","HEAD"],text=True).strip() != sha:
        raise ValueError("wrong source revision")
    if subprocess.check_output(["git","-C",checkout,"status","--porcelain"]):
        raise ValueError("dirty source revision")
    path = checkout / "crates/jwm_music/src/lib.rs"
    path.write_text(transform(path.read_text(), variant))


def payload_digest(database):
    digest = hashlib.sha256()
    with sqlite3.connect(database) as db:
        for row in db.execute("SELECT root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY path"):
            digest.update(json.dumps(row, ensure_ascii=False).encode()+b"\n")
    return digest.hexdigest()


def admission(database, root):
    with sqlite3.connect(database) as db:
        row = db.execute("SELECT id FROM roots WHERE path=?", (str(root),)).fetchone()
        if row is None:
            raise ValueError("missing exact root")
        index = db.execute("SELECT sql FROM sqlite_master WHERE name='tracks_by_root' AND tbl_name='tracks' AND type='index'").fetchone()
        if index != ("CREATE INDEX tracks_by_root ON tracks(root_id)",):
            raise ValueError("unregistered root index")
        paths = [r[0] for r in db.execute("SELECT path FROM tracks INDEXED BY tracks_by_root WHERE root_id=? ORDER BY id LIMIT 64 OFFSET 4032",row)]
    asc = sum(a<b for a,b in zip(paths,paths[1:]))
    desc = sum(a>b for a,b in zip(paths,paths[1:]))
    return dict(count=len(paths), ascending=asc, descending=desc,
                bulk=len(paths)==64 and asc>=16 and desc>=16)


def permute_catalog(database, count):
    # This database is an empty-queue owned fixture copy. Keep the target
    # first (same ID); only filler insertion order differs, not file bytes,
    # metadata/version, root or target ID. Exact actual FTS triggers run.
    before=payload_digest(database)
    with sqlite3.connect(database) as db:
        if db.execute("SELECT count(*) FROM queue_items").fetchone() != (0,):
            raise ValueError("cannot permute a live queue")
        rows=db.execute("SELECT root_id,path,identity,title,artist,album,duration FROM tracks ORDER BY id").fetchall()
        if len(rows)!=count or not rows[0][1].endswith("/target.wav"):
            raise ValueError("unexpected seed rows")
        fillers=count-1
        step=(fillers-1)//2
        while math.gcd(step,fillers)!=1:
            step-=1
        db.execute("DELETE FROM tracks")
        db.executemany("INSERT INTO tracks(root_id,path,identity,title,artist,album,duration) VALUES(?,?,?,?,?,?,?)",
                       [rows[0]]+[rows[1+(i*step)%fillers] for i in range(fillers)])
        target=db.execute("SELECT id,path FROM tracks WHERE id=1").fetchone()
        if target != (1,rows[0][1]):
            raise ValueError("target identity changed")
        db.execute("INSERT INTO search(search,rank) VALUES('integrity-check',1)")
    if payload_digest(database)!=before:
        raise ValueError("permutation changed fixture payload")


def seed_pair(binary, work, count=COUNT):
    work.mkdir(mode=0o700)
    root, sorted_db, target = seed(binary, work, count)
    random_db=work/"permuted.sqlite3"
    with sqlite3.connect(sorted_db) as src, sqlite3.connect(random_db) as dst:
        src.backup(dst)
    permute_catalog(random_db,count)
    common=payload_digest(sorted_db)
    fixtures={}
    for layout, db in (("sorted",sorted_db),("permuted",random_db)):
        sample=admission(db,root)
        if sample["count"]!=64 or sample["bulk"]!=(layout=="permuted"):
            raise ValueError("seed does not prove requested branch")
        if payload_digest(db)!=common:
            raise ValueError("payload changed across layouts")
        fixtures[layout]=dict(root=str(root), database=str(db), target=str(target),
                              layout=layout, catalog_sha256=catalog_digest(db),
                              payload_sha256=common, sample=sample, tracks=count)
    (work/"fixture.json").write_text(json.dumps(fixtures,indent=2))


def parse_trace(lines):
    out=[]
    for line in lines:
        if not line.startswith(PREFIX):
            continue
        parts=line[len(PREFIX):].split()
        if len(parts)!=6 or parts[4] not in ("true","false"):
            raise ValueError("invalid prior stage receipt")
        n,count,asc,desc=map(int,parts[:4]);ns=int(parts[5])
        if n<1 or count not in (0,64) or asc<0 or desc<0 or asc+desc!=max(0,count-1) or ns<=0:
            raise ValueError("invalid sample or duration")
        out.append(dict(tracks=n,count=count,ascending=asc,descending=desc,
                        bulk=parts[4]=="true",stage_ms=ns/1e6))
    return out


def validate_trace(record, fixture, variant):
    sample=fixture["sample"]
    expected={"count":0,"ascending":0,"descending":0,"bulk":False} if variant=="baseline" else sample
    if record["tracks"]!=fixture["tracks"] or any(record[k]!=v for k,v in expected.items()):
        raise ValueError("wrong actual admission/branch")


def trial(binaries, work, layout, variant, receipt):
    fixture=json.loads((work/"fixture.json").read_text())[layout]
    if fixture["tracks"]!=COUNT or fixture["layout"]!=layout:
        raise ValueError("wrong fixture")
    if (catalog_digest(Path(fixture["database"]))!=fixture["catalog_sha256"]
            or payload_digest(Path(fixture["database"]))!=fixture["payload_sha256"]
            or admission(Path(fixture["database"]),Path(fixture["root"]))!=fixture["sample"]):
        raise ValueError("fixture changed")
    spec=importlib.util.spec_from_file_location("gtk_unchanged_scan",Path(__file__).with_name("gtk-unchanged-scan.py"))
    module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
    module.run(binaries,COUNT,pair_fixture=fixture,pair_variant=variant,pair_receipt=receipt)


def summarize(paths):
    if len(paths)!=len(ORDER) or len({path.resolve() for path in paths})!=len(ORDER):
        raise ValueError("incomplete paired matrix")
    rows=[json.loads(p.read_text()) for p in paths]
    for path,row in zip(paths,rows):
        raw=parse_trace(path.with_suffix(".trace").read_text().splitlines())
        if raw!=[row["trace"]]:
            raise ValueError("raw trace and receipt disagree")
    if tuple((r["layout"],r["variant"]) for r in rows)!=ORDER:
        raise ValueError("wrong trial order")
    payloads={r["payload_sha256"] for r in rows}
    if len(payloads)!=1 or not re.fullmatch(r"[0-9a-f]{64}",next(iter(payloads))):
        raise ValueError("fixture payload changed")
    metrics={}
    for layout in ("sorted","permuted"):
        group=[r for r in rows if r["layout"]==layout]
        if len({r["catalog_sha256"] for r in group})!=1 or len({json.dumps(r["sample"],sort_keys=True) for r in group})!=1:
            raise ValueError("catalog/sample changed within pair")
        for r in group:
            if (r["tracks"]!=COUNT or r["sample"]["count"]!=64
                    or r["sample"]["bulk"]!=(layout=="permuted")
                    or r["outcome"]!="native-noop-queue-checkpoint-exact"
                    or r["revision"]!=(BASELINE if r["variant"]=="baseline" else CANDIDATE)
                    or not all(type(r[k]) in (int,float) and math.isfinite(r[k]) and r[k]>0 for k in FIELDS)
                    or not r["stage_ms"]<=r["scan_ms"]<=r["actionable_ms"]):
                raise ValueError("invalid native receipt")
            validate_trace(r["trace"],r,r["variant"])
            if r["stage_ms"]!=r["trace"]["stage_ms"]:
                raise ValueError("stage timing changed")
        metrics[layout]={}
        for variant in ("baseline","candidate"):
            arm=[r for r in group if r["variant"]==variant]
            metrics[layout][variant]={field:{"samples_ms":[r[field] for r in arm],
                "p50_ms":statistics.median(r[field] for r in arm)} for field in FIELDS}
    return dict(baseline_sha=BASELINE,candidate_sha=CANDIDATE,order=ORDER,metrics=metrics,
                scope="four matched samples per revision and layout; held-writer native no-op; stage vs release-to-status vs correct actionable rows; not physical scanout",receipts=rows)


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    sub=parser.add_subparsers(dest="action",required=True)
    p=sub.add_parser("instrument");p.add_argument("variant",choices=("baseline","candidate"));p.add_argument("checkout",type=Path)
    p=sub.add_parser("seed");p.add_argument("binary",type=Path);p.add_argument("work",type=Path)
    p=sub.add_parser("trial");p.add_argument("binaries",type=Path);p.add_argument("work",type=Path);p.add_argument("layout",choices=("sorted","permuted"));p.add_argument("variant",choices=("baseline","candidate"));p.add_argument("receipt",type=Path)
    p=sub.add_parser("summary");p.add_argument("receipts",type=Path,nargs="+")
    a=parser.parse_args()
    if a.action=="instrument":instrument(a.checkout,a.variant)
    elif a.action=="seed":seed_pair(a.binary.resolve(strict=True),a.work.resolve())
    elif a.action=="trial":trial(a.binaries.resolve(strict=True),a.work.resolve(strict=True),a.layout,a.variant,a.receipt)
    else:print(json.dumps(summarize(a.receipts),indent=2))
