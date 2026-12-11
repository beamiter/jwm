#!/usr/bin/env python3
"""Supplementary exact-focus metrics; original claim/citation score untouched."""

import argparse, collections, copy, hashlib, importlib.util, json, re
from pathlib import Path

FROZEN = "ffb62363673cd88bbbf1794d0203249ecd9913a8a11c695bf69c419a35b2cd34"


def validate_focus(claim):
    f = claim.get("focus")
    if f is None:
        return True, None, None
    if f.get("verified") is not True:
        return False, "unverified_focus_readback", None
    cs = claim.get("citations", [])
    if not cs or cs[0].get("verified") is not True:
        return False, "unverified_parent_citation", None
    quote = cs[0].get("quote", "")
    if (
        not quote
        or claim.get("text") != quote
        or any(c.get("verified") is not True or c.get("verify_error") for c in cs)
    ):
        return False, "invalid_original_claim_provenance", None
    parent = cs[0].get("range", {})
    if (
        not isinstance(parent.get("start"), int)
        or not isinstance(parent.get("end"), int)
        or parent["end"] - parent["start"] != len(quote.encode())
    ):
        return False, "invalid_parent_byte_range", None
    ran = f.get("range_in_quote", {})
    start = ran.get("start")
    end = ran.get("end")
    body = quote.encode()
    if (
        not isinstance(start, int)
        or not isinstance(end, int)
        or not (0 <= start < end <= len(body))
    ):
        return False, "invalid_utf8_range", None
    try:
        prefix = body[:start].decode()
        text = body[start:end].decode()
        suffix = body[end:].decode()
    except UnicodeDecodeError:
        return False, "cuts_utf8_character", None
    if text != f.get("text"):
        return False, "focus_text_not_exact_parent_subrange", None
    if prefix and text[0].isalnum() and prefix[-1].isalnum():
        return False, "cuts_alphanumeric_token", None
    if suffix and text[-1].isalnum() and suffix[0].isalnum():
        return False, "cuts_alphanumeric_token", None
    # Numeric signs, scientific punctuation and percent symbols remain attached
    # even when PDF layout inserts spaces. Do not turn -5 or5% into positive5.
    numeric_start = bool(re.match(r"[+\-−–]?(?:\d|\.\d)", text))
    if numeric_start and prefix.rstrip().endswith(("+", "-", "−", "–", ".")):
        return False, "drops_numeric_sign_or_decimal_prefix", None
    if text[-1].isdigit():
        tail = suffix.lstrip()
        if tail.startswith(("%", "‰")) or re.match(r"[.,]\d", tail):
            return False, "cuts_decimal_group_or_percent_unit", None
    if (
        text[0].isdigit()
        and prefix.endswith(",")
        and len(prefix) > 1
        and prefix[-2].isdigit()
    ):
        return False, "cuts_thousands_group", None
    derived_range = {
        "start": cs[0]["range"]["start"] + start,
        "end": cs[0]["range"]["start"] + end,
    }
    if (
        f.get("path") != cs[0].get("path")
        or f.get("part") != cs[0].get("part")
        or f.get("physical_range") != derived_range
    ):
        return False, "focus_parent_telemetry_mismatch", None
    physical = copy.deepcopy(cs[0])
    physical["quote"] = text
    physical["range"] = derived_range
    return True, None, physical


def project_visible(row):
    result = copy.deepcopy(row)
    errors = []
    focus_count = 0
    for i, claim in enumerate(result.get("claims", [])):
        ok, error, citation = validate_focus(claim)
        if not ok:
            errors.append({"claim": i, "error": error})
            continue
        if citation is not None:
            focus_count += 1
            claim["text"] = citation["quote"]
            claim["citations"][0] = citation
    return result, errors, focus_count


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--selection", type=Path, required=True)
    p.add_argument("--input", type=Path, nargs="+", required=True)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument(
        "--arm-labels",
        nargs="+",
        help="Comparison labels only, preserve raw model/context arm",
    )
    p.add_argument(
        "--frozen-scorer",
        type=Path,
        default=Path(__file__).with_name("score-qasper-grounded-generation.py"),
        help="Frozen scorer source; default sibling file, never requires ignored artifacts",
    )
    a = p.parse_args()
    script = a.frozen_scorer
    if not script.exists() or hashlib.sha256(script.read_bytes()).hexdigest() != FROZEN:
        p.error(
            "Frozen scorer SHA mismatch; provide --frozen-scorer pointing to the preserved ffb6236 version"
        )
    spec = importlib.util.spec_from_file_location("frozen_generation", script)
    g = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(g)
    sel = json.load(open(a.selection))
    gold = {
        q["id"]: {
            "paper": p["id"],
            "question": q["question"],
            "answers": [x["answer"] for x in q["annotations"]],
        }
        for p in sel["papers"]
        for q in p["questions"]
    }
    raw = []
    if a.arm_labels:
        assert len(a.arm_labels) == len(a.input)
    for i, file in enumerate(a.input):
        loaded = json.load(open(file))["rows"]
        if a.arm_labels:
            loaded = [dict(r, raw_arm=r["arm"], arm=a.arm_labels[i]) for r in loaded]
        raw += loaded
    raw = [
        dict(
            r,
            raw_status=r["status"],
            status="model_error" if r["status"] == "invalid_answer" else r["status"],
        )
        for r in raw
    ]
    g.ARMS = {r["arm"].upper() for r in raw}
    assert len(raw) == len(gold) * len(g.ARMS) and len(
        {(r["id"], r["arm"].upper()) for r in raw}
    ) == len(raw)
    original = []
    visible = []
    details = []
    for row in raw:
        assert row["id"] in gold
        old = g.score(row, gold[row["id"]])
        view, errors, n = project_visible(row)
        new = g.score(view, gold[row["id"]])
        if errors:
            if new["extractive_eligible"]:
                new["verified_reference_complete"] = False
                new["best_verified_reference_span_fraction"] = 0.0
            if new["strict_short_eligible"]:
                new["strict_short_exact_match"] = False
            new["contract_errors"].append("invalid_focus_projection")
        original.append(old)
        visible.append(new)
        details.append(
            {
                "id": row["id"],
                "arm": row["arm"],
                "focus_count": n,
                "focus_structural_errors": errors,
                "original_reference_complete": old["verified_reference_complete"],
                "visible_reference_complete": new["verified_reference_complete"]
                if not errors
                else False,
                "original_short_exact": old["strict_short_exact_match"],
                "visible_short_exact": new["strict_short_exact_match"]
                if not errors
                else False,
                "original_claims_sha256": hashlib.sha256(
                    json.dumps(
                        [
                            {k: v for k, v in c.items() if k != "focus"}
                            for c in row.get("claims", [])
                        ],
                        sort_keys=True,
                        ensure_ascii=False,
                    ).encode()
                ).hexdigest(),
                "original_quote_bytes": sum(
                    len(c["text"].encode()) for c in row.get("claims", [])
                ),
                "visible_quote_bytes": sum(
                    len(c["text"].encode()) for c in view.get("claims", [])
                ),
            }
        )
    pairs = []
    if len(g.ARMS) == 2:
        arms = sorted(g.ARMS)
        by = {(r["id"], r["arm"].upper()): r for r in details}
        for id in gold:
            x = by[id, arms[0]]
            y = by[id, arms[1]]
            pairs.append(
                {
                    "id": id,
                    "arms": arms,
                    "original_claims_and_citations_identical": x[
                        "original_claims_sha256"
                    ]
                    == y["original_claims_sha256"],
                }
            )
    report = {
        "paired_original_claim_preservation": pairs,
        "scope": "Supplementary display-focus projection only. Original full-quote/citation scores are preserved and separately reported; no claim of semantic completeness from byte membership. Derived visible citations inherit only a verified exact parent subrange. Invalidfocus is explicitly failed, not silently counted.",
        "frozen_original_scorer_sha256": FROZEN,
        "selection_sha256": hashlib.sha256(a.selection.read_bytes()).hexdigest(),
        "original_summary": g.summarize(original),
        "visible_focus_summary": g.summarize(visible),
        "details": details,
        "limitations": [
            "A focus can be byte-valid yet drop essential negation/date/version/condition or select the wrong entity; manual semantic review remains necessary.",
            "Multiple disjoint source names cannot be stitched into one quotation. This schema permits one contiguous focus per existing claim.",
            "An answer-change/recovery arm is not a focus-only effect unless ordered original claim texts and all citation data hashes match.",
        ],
    }
    a.output.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
