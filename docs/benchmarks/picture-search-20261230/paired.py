#!/usr/bin/env python3
"""Rebuild the 8ddeaf4 name-miss control with the current scan as B."""
from pathlib import Path
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
OLD = HERE.parent / "picture-empty-field-20261230"
SRC = ROOT / "crates/jwm_apps/src/viewer"


def section(text, start, stop):
    return text[text.index(start):text.index(stop)]


with tempfile.TemporaryDirectory() as tmp:
    work = Path(tmp)
    # Reuse the historical fixture, worker stub and counter assertions exactly.
    # Abort if a metadata decode is ever requested by a name-only control.
    harness = (OLD / "empty-bench.rs").read_text()
    main = harness[harness.index("fn main()"):]
    main = main.replace("[1000,100000]", "[100000,1000000]")
    main = main.replace(".iter().enumerate()", ".iter().enumerate().skip(3)")
    original = (OLD / "candidate-extract.rs").read_text()
    exercise = original[original.index("pub(super) fn exercise"):]
    scan = section((SRC / "search.rs").read_text(), "const MAX_ROWS", "pub(crate) struct PhotoSearch")
    scan = scan.replace("#[cfg(test)]\nfn scan(", "fn scan(")
    new = "use super::*;\nmod cache;\nmod index;\nuse cache::IndexedByteCache;\n" + scan + exercise
    (work / "new").mkdir()
    for name in ("index.rs", "cache.rs"):
        (work / "new" / name).write_bytes((SRC / "search" / name).read_bytes())
    (work / "new/mod.rs").write_text(new)
    (work / "old.rs").write_text(original)
    (work / "cache-extract.rs").write_bytes((OLD / "cache-extract.rs").read_bytes())
    credit = ROOT / "crates/jwm_content_image/src/region_credit.rs"
    (work / "region_credit.rs").write_bytes(credit.read_bytes())
    prefix = harness[:harness.index("mod worker")]
    worker = """
mod worker {
    use super::*;
    pub(super) fn metadata_from_source(_: &File, _: FileVersion, _: &AtomicBool)
        -> Result<PhotoMetadata, String> {
        panic!("unexpected metadata decode")
    }
}
extern crate self as jwm_content_image;
pub mod region_credit;
#[path = "old.rs"] mod a;
#[path = "new/mod.rs"] mod b;
"""
    (work / "main.rs").write_text(prefix + worker + main)
    subprocess.run(["rustc", "--edition", "2024", "-O", "main.rs"], check=True, cwd=work)
    for cpu, arms in [(2, "ab"), (6, "ab"), (2, "aa"), (6, "aa")]:
        with Path(f"names-{arms}-{cpu}.csv").open("w") as output:
            subprocess.run(["taskset", "-c", str(cpu), str(work / "main"), arms],
                           stdout=output, check=True)
