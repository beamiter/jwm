#!/usr/bin/env python3
"""Build a deterministic, names-only nested search benchmark corpus."""
import argparse
import hashlib
import json
from pathlib import Path

ENTRY_LIMIT = 160_000
DIRECTORY_LIMIT = 8_192
DEPTH_LIMIT = 48
QUERY = "机房交接"
TARGETS = {
    "projects/alpha/records/机房交接.txt": "alpha-proof-4701\n",
    "projects/beta/records/机房交接.txt": "beta-proof-7193\n",
}

def write(path: Path, data: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("x", encoding="utf-8", newline="\n") as handle:
        handle.write(data)

def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("new_directory", type=Path)
    parser.add_argument("--files", type=int, choices=(10_000, 100_000), default=10_000,
                        help="number of in-scope regular files; directories are counted separately")
    args = parser.parse_args()
    out = args.new_directory
    out.mkdir(mode=0o700)
    root = out / "search-root"
    for i in range(args.files - 3):
        path = root / "dataset" / f"group-{i // 100:03d}" / f"section-{i // 20 % 5:02d}"
        write(path / f"entry-{i:05d}.txt", f"synthetic search fixture {i:05d}\n")
    for name, value in TARGETS.items():
        write(root / name, value)
    content_decoy = "projects/beta/records/content-only.txt"
    outside_decoy = "outside-root/机房交接.txt"
    write(root / content_decoy, f"name filter must not match this content: {QUERY}\n")
    write(out / outside_decoy, "out-of-scope-proof-1882\n")
    files = sorted(p.relative_to(root).as_posix() for p in root.rglob("*.txt") if p.is_file())
    directories = [path for path in root.rglob("*") if path.is_dir()]
    directory_count = len(directories) + 1  # Include the search root conservatively.
    max_depth = max(len(Path(name).parts) for name in files)
    if not (
        len(files) == args.files
        and len(files) + directory_count <= ENTRY_LIMIT
        and directory_count <= DIRECTORY_LIMIT
        and max_depth <= DEPTH_LIMIT
        and [name for name in files if QUERY in Path(name).name] == sorted(TARGETS)
    ):
        raise ValueError("fixture does not fit the bounded filename-index traversal")
    manifest = {
        "schema": "jwm-search-task-fixture-1",
        "root": "search-root",
        "query": QUERY,
        "file_count": len(files),
        "directory_count_including_root": directory_count,
        "max_file_depth": max_depth,
        "target_paths": {
            k: {"sha256": hashlib.sha256(v.encode("utf-8")).hexdigest(), "content": v}
            for k, v in sorted(TARGETS.items())
        },
        "content_only_decoy": content_decoy,
        "outside_root_decoy": outside_decoy,
    }
    write(out / "manifest.json", json.dumps(manifest, ensure_ascii=False, indent=2) + "\n")
    print(json.dumps(manifest, ensure_ascii=False, sort_keys=True))

if __name__ == "__main__":
    main()
