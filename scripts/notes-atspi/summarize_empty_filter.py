"""Summarize only complete, same-run ABBA Notes GUI timing receipts."""
import argparse
import json
import math
from pathlib import Path
import re
import statistics

KEYS = ("clear_to_first_actionable_ms", "clear_to_final_visible_ms",
        "activate_to_focused_editor_ms")
BROAD_KEYS = ("broad_to_first_actionable_ms", "broad_to_final_visible_ms", KEYS[2])
BROAD_SUCCESS = "notes-broad-filter-actionable-order-and-replacement-observed"
SINGLE_KEYS = ("x_to_exact_actionable_ms", "y_to_exact_actionable_ms", KEYS[2],
               "x_worker_ms", "y_worker_ms")
SINGLE_SUCCESS = "notes-single-letter-actionable-order-and-replacement-observed"
TAG_LITERAL_KEYS = ("hit_to_exact_actionable_ms", "hit_worker_ms",
                    "miss_to_empty_ms", "miss_worker_ms", KEYS[2])
TAG_LITERAL_SUCCESS = "notes-tag-literal-actionable-order-and-replacement-observed"
TAG_LETTER_SUCCESS = "notes-tag-letter-actionable-order-and-replacement-observed"
TAG = "tag:jwmbroadliteralz"
ORDER = ("baseline","candidate","candidate","baseline")
SUCCESS = "notes-empty-filter-actionable-order-and-replacement-observed"


def summarize(receipts, baseline_sha, candidate_sha, broad=False, casefold=False, tagged=False, short=False, metadata=False, special_fold=False, ascii_prefix=False, case_free=False, code_dense=False, single_letter=False, tag_literal=False, tag_letter=False):
    if tag_letter and not tag_literal:
        raise ValueError("tag letter requires combined query fixture")
    hit_query, miss_query = (TAG + " v", TAG + " x") if tag_letter else (TAG + " !7", TAG + " !8")
    if code_dense and not tagged:
        raise ValueError("code dense requires tagged fixture")
    if ascii_prefix and not special_fold:
        raise ValueError("ASCII prefix requires special fold fixture")
    if special_fold and not short:
        raise ValueError("special fold requires short fixture")
    if (casefold or tagged or short or metadata or case_free or single_letter or tag_literal) and not broad:
        raise ValueError("special fixture requires broad filter")
    if sum((casefold, tagged, short, metadata, case_free, single_letter, tag_literal)) > 1:
        raise ValueError("special fixtures are distinct")
    keys = TAG_LITERAL_KEYS if tag_literal else SINGLE_KEYS if single_letter else BROAD_KEYS if broad else KEYS
    success = TAG_LETTER_SUCCESS if tag_letter else TAG_LITERAL_SUCCESS if tag_literal else SINGLE_SUCCESS if single_letter else BROAD_SUCCESS if broad else SUCCESS
    if not all(re.fullmatch(r"[0-9a-f]{40}", sha) for sha in (baseline_sha,candidate_sha)):
        raise ValueError("require exact source commits")
    if baseline_sha == candidate_sha or len(receipts) != len(ORDER):
        raise ValueError("require four distinct matched ABBA sessions")
    groups = {variant: [] for variant in ("baseline","candidate")}
    expected_matches = 4 if case_free else 2047
    for expected, receipt in zip(ORDER,receipts):
        if (receipt.get("variant") != expected or receipt.get("outcome") != success
                or receipt.get("backend") != "x11" or receipt.get("notes") != 2048
                or receipt.get("warm_index") is not True or len(receipt.get("samples",[])) != 3):
            raise ValueError("incomplete or mislabelled fixture session")
        if receipt.get("tag_letter_fixture", False) is not tag_letter or (
                tag_letter and (receipt.get("ascii_uppercase_hit_witness") is not True
                                or receipt.get("fullwidth_letter_negative") is not True
                                or receipt.get("miss_only_on_code_decoy") is not True)):
            raise ValueError("mislabelled tagged letter fixture or missing fold witnesses")
        if receipt.get("tag_literal_fixture", False) is not tag_literal or (
                tag_literal and (receipt.get("hit_query") != hit_query
                                 or receipt.get("miss_query") != miss_query
                                 or receipt.get("tag_only_query") != TAG
                                 or receipt.get("tag_only_verified_matches") != 2047
                                 or receipt.get("code_decoy_excluded") is not True
                                 or receipt.get("literal_decoy_excluded") is not True
                                 or receipt.get("late_literal_witness") is not True)):
            raise ValueError("mislabelled tag-literal fixture or missing exact witnesses")
        if receipt.get("single_letter_fixture", False) is not single_letter or (
                single_letter and (receipt.get("x_query") != "x" or receipt.get("xy_query") != "xy"
                                   or receipt.get("x_verified_matches") != 2047
                                   or receipt.get("xy_verified_matches") != 2046
                                   or receipt.get("rapid_xy_verified") is not True)):
            raise ValueError("mislabelled single-letter fixture or missing query witnesses")
        if broad and receipt.get("casefold_fixture", False) is not casefold:
            raise ValueError("mislabelled casefold fixture")
        if receipt.get("short_fixture", False) is not short or (
                short and receipt.get("late_casefold_witness") is not True):
            raise ValueError("mislabelled short fixture or missing late casefold witness")
        if receipt.get("special_fold_fixture", False) is not special_fold or (
                special_fold and receipt.get("cross_mapping_witness") is not True):
            raise ValueError("mislabelled special fold fixture or missing cross-mapping witness")
        if receipt.get("ascii_prefix_fixture", False) is not ascii_prefix or (
                ascii_prefix and receipt.get("admission_boundary_witness") is not True):
            raise ValueError("mislabelled ASCII prefix fixture or missing admission witness")
        if receipt.get("tagged_fixture", False) is not tagged or (
                tagged and receipt.get("code_decoy_excluded") is not True):
            raise ValueError("mislabelled tagged fixture or missing code-decoy witness")
        if receipt.get("code_dense_fixture", False) is not code_dense or (
                code_dense and receipt.get("code_dense_rows") != 1024):
            raise ValueError("mislabelled code-dense fixture")
        if receipt.get("metadata_fixture", False) is not metadata or (
                metadata and receipt.get("metadata_touched") != 128):
            raise ValueError("mislabelled metadata fixture")
        if receipt.get("case_free_fixture", False) is not case_free or (
                case_free and (receipt.get("case_free_misses") != 2044
                               or receipt.get("late_literal_witness") is not True)):
            raise ValueError("mislabelled case-free fixture or missing literal witness")
        if broad and not single_letter and not tag_literal and (receipt.get("expected_matches") != expected_matches or receipt.get("prefix_decoy_excluded") is not True):
            raise ValueError("broad fixture lacks exact prefix-decoy witness")
        for sample in receipt["samples"]:
            fields = set(keys) | ({"verified_matches"} if broad and not single_letter and not tag_literal else set()) | ({"metadata_touched"} if metadata else set())
            if tag_literal:
                fields |= {"hit_verified_matches", "miss_verified_matches"}
                if (type(sample.get("hit_verified_matches")) is not int or sample["hit_verified_matches"] != 4
                        or type(sample.get("miss_verified_matches")) is not int or sample["miss_verified_matches"] != 0):
                    raise ValueError("invalid combined hit/miss count")
            if single_letter:
                fields |= {"x_verified_matches", "xy_verified_matches"}
                if sample.get("x_verified_matches") != 2047 or sample.get("xy_verified_matches") != 2046:
                    raise ValueError("invalid single-letter result count")
            if (set(sample) != fields or (broad and not single_letter and not tag_literal and sample["verified_matches"] != expected_matches)
                    or (metadata and sample["metadata_touched"] != 128)
                    or any(type(sample[k]) not in (int,float)
                    or not math.isfinite(sample[k]) or sample[k] <= 0 for k in keys)):
                raise ValueError("invalid sample")
            if single_letter and (sample["x_worker_ms"] > sample["x_to_exact_actionable_ms"]
                                  or sample["y_worker_ms"] > sample["y_to_exact_actionable_ms"]):
                raise ValueError("worker interval exceeds total observed interval")
            if tag_literal and (sample["hit_worker_ms"] > sample["hit_to_exact_actionable_ms"]
                                or sample["miss_worker_ms"] > sample["miss_to_empty_ms"]):
                raise ValueError("worker interval exceeds total observed interval")
            if not single_letter and not tag_literal and sample[keys[0]] > sample[keys[1]]:
                raise ValueError("final viewport was observed before first actionable row")
            groups[expected].append(sample)
    summary = {}
    for k in keys:
        summary[k] = {}
        for variant, samples in groups.items():
            ordered = sorted(s[k] for s in samples)
            summary[k][variant] = {"count":len(ordered),"p50":statistics.median(ordered),
                                   "p95_nearest_rank":ordered[math.ceil(.95*len(ordered))-1]}
    scope = ("warm private X11 keyboard replacement to actionable semantic row and ordered visible viewport; verified full index count and exact opened editor clipboard; not physical scanout" if broad else "warm private X11 keyboard clear to actionable semantic row and ordered visible viewport; exact editor clipboard verified after activation; not physical scanout")
    result = {"baseline_sha":baseline_sha,"candidate_sha":candidate_sha,
            "order":ORDER,"samples_per_variant":6,"sessions":receipts,"metrics_ms":summary,
            "scope":scope,"casefold_fixture":casefold}
    if tag_literal:
        result.update(tag_literal_fixture=True, hit_query=hit_query, miss_query=miss_query,
                      tag_only_query=TAG, tag_only_verified_matches=2047,
                      code_decoy_excluded=True, literal_decoy_excluded=True, late_literal_witness=True)
        if tag_letter:
            result.update(tag_letter_fixture=True, ascii_uppercase_hit_witness=True,
                          fullwidth_letter_negative=True, miss_only_on_code_decoy=True)
        result["scope"] = "warm private X11 pasted tag-plus-literal to exact actionable ordered results, or verified empty result group; exact editor and replacement refusal; not physical scanout"
        result["worker_scope"] = "unique completed warm indexed scan elapsed_ms; outside-worker includes delivery, startup, wake, publication and AT-SPI observation"
        for mode, endpoint in (("hit", "hit_to_exact_actionable_ms"), ("miss", "miss_to_empty_ms")):
            summary[f"{mode}_outside_worker_ms"] = {}
            for variant, samples in groups.items():
                values = sorted(s[endpoint] - s[f"{mode}_worker_ms"] for s in samples)
                summary[f"{mode}_outside_worker_ms"][variant] = {
                    "count": len(values), "p50": statistics.median(values),
                    "p95_nearest_rank": values[math.ceil(.95*len(values))-1]}
    if single_letter:
        result.update(single_letter_fixture=True, x_query="x", xy_query="xy",
                      x_verified_matches=2047, xy_verified_matches=2046, rapid_xy_verified=True)
        result["scope"] = "private X11 empty filter to exact x result, then y to exact xy result; separate untimed rapid xy control; exact editor and replacement refusal; not physical scanout"
        result["worker_scope"] = "completed scan elapsed_ms from the unique new warm snapshot; remainder includes delivery/startup/wake/publication/AT-SPI, not isolated render"
        for letter in ("x", "y"):
            summary[f"{letter}_outside_worker_ms"] = {}
            for variant, samples in groups.items():
                values = sorted(s[f"{letter}_to_exact_actionable_ms"] - s[f"{letter}_worker_ms"]
                                for s in samples)
                summary[f"{letter}_outside_worker_ms"][variant] = {
                    "count": len(values), "p50": statistics.median(values),
                    "p95_nearest_rank": values[math.ceil(.95*len(values))-1] }
    if case_free:
        result.update(case_free_fixture=True, case_free_misses=2044, late_literal_witness=True)
    if metadata:
        result.update(metadata_fixture=True, metadata_touched=128)
        result["scope"] = "private X11 single paste to actionable ordered exact result after 128 metadata-only file updates; not physical scanout"
    if short:
        result.update(short_fixture=True, late_casefold_witness=True)
    if special_fold:
        result.update(special_fold_fixture=True, cross_mapping_witness=True)
    if ascii_prefix:
        result.update(ascii_prefix_fixture=True, admission_boundary_witness=True)
    if tagged:
        result.update(tagged_fixture=True, code_decoy_excluded=True)
    if code_dense:
        result.update(code_dense_fixture=True, code_dense_rows=1024)
    return result


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("receipts",nargs=4,type=Path)
    p.add_argument("--baseline-sha",required=True)
    p.add_argument("--candidate-sha",required=True)
    p.add_argument("--output",type=Path,required=True)
    p.add_argument("--broad",action="store_true")
    special = p.add_mutually_exclusive_group()
    special.add_argument("--casefold",action="store_true")
    special.add_argument("--tagged",action="store_true")
    special.add_argument("--short",action="store_true")
    special.add_argument("--single-letter",action="store_true")
    special.add_argument("--special-fold",action="store_true")
    special.add_argument("--metadata",action="store_true")
    special.add_argument("--case-free",action="store_true")
    special.add_argument("--tag-literal",action="store_true")
    special.add_argument("--tag-letter",action="store_true")
    p.add_argument("--ascii-prefix",action="store_true")
    p.add_argument("--code-dense",action="store_true")
    args = p.parse_args()
    receipts=[]
    for path in args.receipts:
        records = [json.loads(line) for line in path.read_text().splitlines() if line.startswith("{")]
        if len(records)!=1:
            raise ValueError("expected exactly one result from each session")
        receipts.extend(records)
    result=summarize(receipts,args.baseline_sha,args.candidate_sha,broad=args.broad,casefold=args.casefold,tagged=args.tagged,short=args.short or args.special_fold,metadata=args.metadata,special_fold=args.special_fold,ascii_prefix=args.ascii_prefix,case_free=args.case_free,code_dense=args.code_dense,single_letter=args.single_letter,tag_literal=args.tag_literal or args.tag_letter,tag_letter=args.tag_letter)
    with args.output.open("x") as output:
        json.dump(result,output,indent=2)
        output.write("\n")
    print(json.dumps(result["metrics_ms"]))


if __name__=="__main__":
    main()
