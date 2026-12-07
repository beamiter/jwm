#!/usr/bin/env python3
"""Validate same-toolkit stock and Files text coordinates from real X11 fixtures."""
from collections import Counter
import json
import sys


def main():
    log, require = sys.argv[1:]
    receipts = []
    with open(log, encoding="utf-8") as stream:
        for line in stream:
            marker = line.find('{"mode": ')
            if marker >= 0:
                raw = line[marker:]
                receipt, _ = json.JSONDecoder().raw_decode(raw)
                receipts.append(receipt)
    stock = [r for r in receipts if r["mode"] == "control"]
    previews = [r for r in receipts if r["mode"] == "preview"]
    assert len(stock) == 1 and len(previews) == 4
    assert len({r["pid"] for r in previews}) == 1 and stock[0]["pid"] != previews[0]["pid"]
    assert stock[0]["first_line"] == "stock GtkTextView positive control"
    assert Counter(r["first_line"] for r in previews) == {"alpha preview": 1, "beta preview": 3}
    assert Counter((r["mode"], r.get("focused_row_path")) for r in receipts
                   if r["mode"] in ("row_before", "row_after")) == {
        ("row_before", "sub/alpha/same-preview.txt"): 1,
        ("row_after", "sub/alpha/same-preview.txt"): 1,
        ("row_before", "sub/beta/same-preview.txt"): 1,
        ("row_after", "sub/beta/same-preview.txt"): 2,
    }
    assert sum(r["mode"] == "preview_loading" for r in receipts) == 1
    for p in previews:
        leaf = p["first_line"].split()[0]
        assert p["name"] == f"只读文本预览：sub/{leaf}/same-preview.txt"
    control = stock[0]["geometry"]["state"]
    results = [p["geometry"]["state"] for p in previews]
    print(json.dumps({"geometry_control": control, "geometry_previews": results,
                      "stock_pids": [r["pid"] for r in stock],
                      "preview_pids": sorted({r["pid"] for r in previews})}), flush=True)
    if require == "yes":
        assert control == "valid", "stock GTK geometry capability required; Files comparison blocked"
    if control == "valid":
        assert all(s == "valid" for s in results), "Files lost geometry supported by stock GTK"
    elif not all(s == control for s in results):
        raise RuntimeError("stock and Files differ without a positive control; inspect raw receipts")


if __name__ == "__main__":
    main()
