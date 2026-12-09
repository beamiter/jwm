import hashlib,json,math,statistics,sys
from pathlib import Path
root=Path(sys.argv[1])
audit=root/"common-clock-pilot"
jwm="jwm-files"
folio="folio"
def digest(b):
    return hashlib.sha256(b).hexdigest()
def sha(path):
    return digest(path.read_bytes())
def txt(path):
    return path.read_text().splitlines()
def read(path):
    return json.loads(path.read_text())
def percentile(xs,p):
    return sorted(xs)[max(0,math.ceil(p*len(xs))-1)]
assert txt(root/"jwm-revision.txt")==["5fd8211e4ff114aeab20cb3b22456571a82a28ef","2f7a632a12ffdd19e19a9f9377e33dfd1b4edc6d"]
assert "folio-source=155b807249958fdda04a0a4e924b8bc9cec195e2" in txt(root/"source.txt")
assert (root/"corpus.sha256").read_text().split()[0]==sha(root/"manifest.json")
manifest=read(root/"manifest.json")
assert manifest["file_count"]==100000
gate=read(audit/"paired-gate.json")
assert gate["formal"] and gate["complete"] and gate["planned"]==64
rows=[json.loads(l) for l in txt(audit/"paired-trials.jsonl")]
assert len(rows)==64
execs={name:(root/file).read_text().split()[1] for name,file in [(jwm,"jwm.sha256"),(folio,"folio.sha256")]}
target_paths=manifest["target_paths"]
failed=[]
arms={jwm:[],folio:[]}
observations=[]
deltas=[]
for i in range(32):
    pair=rows[i*2:i*2+2]
    target=("alpha","beta")[i%2]
    relative=next(path for path in target_paths if f"/{target}/" in path)
    truth=target_paths[relative]
    order=[jwm,folio] if i%4 in (0,3) else [folio,jwm]
    assert [r["app"] for r in pair]==order
    data={}
    for r in pair:
        app=r["app"]
        assert r["pair"]==i+1 and r["app_order"]==order and r["expected_target"]==relative
        if r["outcome"]!="observed":
            failed.append({"pair":i+1,"app":app,"reason":r.get("reason")})
            continue
        assert r["executable"]==execs[app]
        receipt=r["viewer_receipt"]
        assert receipt["event"]=="visible-open" and receipt["paint_boundary"]=="gdk-frame-clock-after-paint"
        assert receipt["opened_content"]==truth["content"]
        raw=receipt["opened_content"].encode("utf-8")
        assert receipt["opened_sha256"]==truth["sha256"]==digest(raw)
        assert receipt["opened_bytes"]==len(raw)
        scope=Path(read(audit/"paired-config.json")["manifest"]).parent/"search-root"
        assert Path(receipt["opened_path"])==scope/relative
        start=r["search_start_monotonic_ns"]
        end=receipt["after_paint_monotonic_ns"]
        assert 0<start<receipt["read_started_ns"]<end and abs(r["open_ms"]-(end-start)/1e6)<1e-9
        expected_count=5 if app==jwm else 4
        assert r["actions"]==expected_count
        events=[e for e in r["actions_trace"].get("events",[]) if e.get("event")=="xtest-action"]
        assert len(events)==expected_count and all(start<e["monotonic_ns"]<end for e in events)
        assert [e["ordinal"] for e in events]==list(range(1,expected_count+1))
        if app==jwm:
            log=[e["log"] for e in r["actions_trace"]["events"] if e["event"]=="application-ready"]
            assert len(log)==1
            route=[s.split("=",1)[1] for s in txt(audit/log[0]) if s.startswith("[watched-name-search] page backend=")]
            assert route==r["observed_jwm_routes"]==["hint"]
            proof=r["preopen_results"]
            assert proof["both_parents"] and proof["frame_sha256"]==sha(audit/f"jwm-visual-{i+1:03d}-results.png")
            assert r["selected_frame_sha256"]==sha(audit/f"jwm-visual-{i+1:03d}-selected.png")
            norm=["".join(l.lower().split()) for l in proof["ocr"].splitlines()]
            assert all(sum(f"projects/{t}/records/" in l for l in norm)==1 for t in ("alpha","beta"))
        else:
            proof=r["preopen_selection"]
            assert proof["target"]==target and proof["matches_expected_selection"]
            assert proof["frame_sha256"]==sha(audit/f"folio-{i+1:03d}-selected.png")
            norm="".join(proof["ocr"].lower().split())
            assert f"projects/{target}/records/" in norm
            assert ("alpha-proof-4701" if target=="alpha" else "beta-proof-7193") in norm
        observations.append(dict(pair=i+1, app=app, target=target,
                                 actions=expected_count, open_ms=r["open_ms"],
                                 opened_sha256=receipt["opened_sha256"]))
        data[app]=r["open_ms"]
        arms[app].append(r["open_ms"])
    if set(data)=={jwm,folio}:
        deltas.append(data[jwm]-data[folio])
assert sum(map(len,arms.values()))==gate["observed"]
summary=lambda xs:dict(n=len(xs),p50=statistics.median(xs),p95=percentile(xs,.95),min=min(xs),max=max(xs)) if xs else dict(n=0)
print(json.dumps({"valid_by_app":{app:summary(xs) for app,xs in arms.items()},"paired_jwm_minus_folio":summary(deltas),"jwm_faster_pairs":sum(d<0 for d in deltas),"failures":failed,"observations":observations},indent=2))

