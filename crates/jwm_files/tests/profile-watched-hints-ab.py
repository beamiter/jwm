#!/usr/bin/env python3
"""Alternating cold-worker / warm-filesystem trials, exact matched identities."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy

def main():
    p=argparse.ArgumentParser(description=__doc__)
    for arg in ("manifest", "test-binary", "output"):
        p.add_argument("--"+arg, type=Path, required=True)
    a=p.parse_args()
    manifest_raw=a.manifest.read_bytes()
    manifest=json.loads(manifest_raw)
    n=manifest["file_count"]
    assert n in (10000,100000) and manifest["root"]=="search-root"
    a.output.mkdir(mode=0o700)
    raw=a.output/"raw"; raw.mkdir(mode=0o700)
    probe=runpy.run_path(str(Path(__file__).with_name("profile-search-index.py")))["run_probe"]
    env=dict(os.environ,JWM_FILE_SEARCH_PILOT_ROOT=str(a.manifest.parent / "search-root"),
             JWM_FILE_SEARCH_PROFILE_FILES=str(n))
    cmd=[str(a.test_binary),"index_worker::tests::compare_staged_worker_with_watched_hints",
         "--exact","--ignored","--nocapture","--test-threads=1"]
    modes=("staged","hint")
    with (a.output/"trials.jsonl").open("w",encoding="utf-8") as stream:
        for i in range(1,17):
            order=modes if i%2 else modes[::-1]
            digests=[]
            for mode in order:
                env["JWM_HINT_COMPARISON_MODE"]=mode
                output,code,outcome,cost=probe(cmd,env,20,raw)
                name=f"{i:02}-{mode}.log"
                (raw/name).write_bytes(output)
                matches=re.findall(rb"watch-hint-ab (\{[^\n]+\})",output)
                row=json.loads(matches[0]) if len(matches)==1 else {}
                row.update(pair=i,order=order,evidence=name,sha256=hashlib.sha256(output).hexdigest(),
                           expected_mode=mode,exit_code=code,outcome=outcome,rss_kib=cost.get("process_peak_rss_kib"))
                stream.write(json.dumps(row)+"\n"); stream.flush()
                if not (outcome=="passed" and code==0 and row.get("mode")==mode and row.get("files")==n
                        and row.get("think_ms")==800 and isinstance(row["rss_kib"],int) and row["rss_kib"]>0):
                    raise ValueError(name+": "+output[-3500:].decode(errors="replace"))
                digests.append(row["identity_digest"])
            if digests[0]!=digests[1]:
                raise ValueError(f"pair {i}: paths, bytes or witnessed identities differ")
    (a.output/"provenance.json").write_text(json.dumps(dict(manifest_sha256=hashlib.sha256(manifest_raw).hexdigest(),
         binary_sha256=hashlib.sha256(a.test_binary.read_bytes()).hexdigest(), files=n, pairs=16))+"\n")
    return 0

if __name__=="__main__":
    raise SystemExit(main())
