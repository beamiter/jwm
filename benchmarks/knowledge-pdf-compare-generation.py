#!/usr/bin/env python3
"""Replay frozen PDF passages through one verified JWM generator."""

import argparse
import hashlib
import itertools
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


ARM_FILES = {
    "M3": "knowledge-qasper-heldout20-M3-prep.json",
    "R3": "knowledge-qasper-heldout20-R3-prep.json",
    "BM25": "knowledge-qasper-heldout20-bm25-preparation.json",
}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def source_manifest(directory):
    return {
        str(path.relative_to(directory)): digest(path)
        for path in sorted((directory / "crates").rglob("*"))
        if path.is_file() and path.suffix in {".rs", ".toml", ".sql"}
    }


def replace_once(text, old, new):
    if text.count(old) != 1:
        raise ValueError(f"Frozen SDK seam changed: {old[:100]!r}")
    return text.replace(old, new, 1)


def add_benchmark_seam(snapshot):
    semantic = snapshot / "crates/jwm_knowledge/src/text_index/semantic.rs"
    text = semantic.read_text()
    target = "    /// Reread a selected retrieval passage against the current, exact source.\n"
    semantic.write_text(replace_once(text, target, '''    #[doc(hidden)]
    pub fn benchmark_verify_part(&self, store: &Store, space: SpaceId, hit: &TextHit,
        part: SemanticPart, cancel: &Cancellation) -> Result<(EvidenceLocator, String), TextIndexError> {
        let evidence = SemanticEvidence { hit: hit.clone(), part };
        self.locate_evidence(store, space, &evidence, cancel)
    }

''' + target))
    answer = snapshot / "crates/jwm_knowledge/src/answer.rs"
    text = answer.read_text()
    if "pub fn focused_text(" not in text:
        marker = "    pub fn citations(&self) -> &[Citation] {"
        text = replace_once(text, marker, '''    #[doc(hidden)]
    pub fn focused_text(&self) -> Option<&str> { None }

    #[doc(hidden)]
    pub fn focus_range_in_quote(&self) -> Option<Range<usize>> { None }

''' + marker)
    supports_reserve = "pub fn reserve_source_id(" in text
    separate_supplement = "pub fn display_passages(" in text
    marker = "    pub fn passages(&self) -> &[VerifiedPassage] {"
    if not supports_reserve:
        text = replace_once(text, marker, '''    #[doc(hidden)]
    pub fn reserve_source_id(&self) -> Option<u32> { None }

''' + marker)
    if not separate_supplement:
        text = replace_once(text, marker, '''    #[doc(hidden)]
    pub fn display_passages(&self) -> impl Iterator<Item = &VerifiedPassage> {
        self.passages.iter()
    }

''' + marker)
    begin = "        self.run(context, task, generator, |output| {\n            let draft: AnswerDraft = parse(output)?;"
    seam = '''        self.benchmark_answer_after_dispatch(context, task, generator)
    }

    #[doc(hidden)]
    pub fn benchmark_from_parts(
        index: &SemanticIndex<'_>, store: &Store, space: SpaceId,
        parts: &[(&TextHit, crate::semantic_index::SemanticPart, String)],
        reserve_source_id: Option<u32>, cancel: &Cancellation,
    ) -> Result<Self, AnswerError> {
        if parts.len() > MAX_SOURCES
            || parts.iter().map(|(_, _, text)| text.len()).sum::<usize>() > MAX_SOURCE_BYTES
            || reserve_source_id.is_some_and(|id| !SUPPORTS_RESERVE || id as usize != parts.len() || id < 2)
        {
            return Err(AnswerError::InvalidAnswer);
        }
        let mut passages = Vec::with_capacity(parts.len());
        for (hit, part, captured) in parts {
            check_active(cancel)?;
            let (location, text) = index.benchmark_verify_part(store, space, hit, part.clone(), cancel)?;
            if &text != captured {
                return Err(AnswerError::CitationExpired);
            }
            passages.push(VerifiedPassage { location, text });
        }
        CONSTRUCT_PREPARED
    }

    #[doc(hidden)]
    pub fn benchmark_answer_with_model(
        &self, index: &SemanticIndex<'_>, store: &Store, space: SpaceId,
        question: &str, model: &mut dyn LocalGenerator, cancel: &Cancellation,
    ) -> Result<Generation<Vec<Claim>>, AnswerError> {
        validate_question(question)?;
        self.benchmark_answer_after_dispatch(
            EvidenceContext { index, store, space, cancel },
            GenerationTask::Answer { question: question.trim() }, Some(model),
        )
    }

    fn benchmark_answer_after_dispatch(
        &self, context: EvidenceContext<'_>, task: GenerationTask<'_>,
        generator: Option<&mut dyn LocalGenerator>,
    ) -> Result<Generation<Vec<Claim>>, AnswerError> {
'''
    if separate_supplement:
        constructor = """let supplement = reserve_source_id.and_then(|_| passages.pop());
        Ok(Self { passages, supplement })"""
    elif supports_reserve:
        constructor = "Ok(Self { passages, has_reserve: reserve_source_id.is_some() })"
    else:
        constructor = "Ok(Self { passages })"
    seam = seam.replace("SUPPORTS_RESERVE", str(supports_reserve).lower())
    text = replace_once(text, begin, seam.replace("CONSTRUCT_PREPARED", constructor) + begin)
    answer.write_text(text)
    ollama = snapshot / "crates/jwm_knowledge/src/answer/ollama.rs"
    text = ollama.read_text()
    for old, new in [
        ("    #[cfg(test)]\n    trace: Vec<Value>,", "    trace: Vec<Value>,"),
        ("            #[cfg(test)]\n            trace: Vec::new(),", "            trace: Vec::new(),"),
        ("    #[cfg(test)]\n    pub(super) fn take_trace", "    #[doc(hidden)]\n    pub fn take_trace"),
        ("        #[cfg(test)]\n        self.trace\n", "        self.trace\n"),
        ("            done_reason: String,\n        }\n        let response: Output", """            done_reason: String,
            #[serde(default)]
            total_duration: Option<u64>,
            #[serde(default)]
            prompt_eval_count: Option<u64>,
            #[serde(default)]
            eval_count: Option<u64>,
            #[serde(default)]
            eval_duration: Option<u64>,
        }
        let response: Output"""),
    ]:
        text = replace_once(text, old, new)
    ollama.write_text(text)


def prepare_questions(context_files, fixture, selection_path, pdfs, owner, shared_corpus=False):
    selection = json.loads(selection_path.read_text())
    inputs = {
        arm: json.loads(path.read_text())
        for arm, path in context_files.items()
    }
    by_arm = {arm: {row["id"]: row for row in inp["rows"]} for arm, inp in inputs.items()}
    keys = {case["id"] for paper in selection["papers"] for case in paper["questions"]}
    for arm, rows in by_arm.items():
        assert rows.keys() == keys and len(inputs[arm]["rows"]) == len(keys)
        if "source_pdf_sha256" in inputs[arm]:
            assert inputs[arm]["selection_sha256"] == digest(selection_path)
    indexed = [item["run"] for item in inputs.values() if "run" in item]
    if indexed:
        assert all(x["documents"] == indexed[0]["documents"] for x in indexed)
        assert all(x["fixed_cases_sha256"] == indexed[0]["fixed_cases_sha256"] for x in indexed)
    cases = []
    paper_hashes = {}
    orderings = tuple(itertools.permutations(context_files))
    declared_files = {}
    if shared_corpus:
        assert len(indexed) == len(inputs), "Shared replay requires a corpus manifest for each arm"
        declared = indexed[0]["documents"]
        for key, expected in declared.items():
            name = key.removeprefix("shared/")
            assert key == "shared/" + Path(name).name and name.endswith(".pdf")
            assert name not in declared_files
            declared_files[name] = expected
    for paper in selection["papers"]:
        name = paper["id"] + "v" + str(paper["version"]).removeprefix("v") + ".pdf"
        assert Path(name).name == name
        if shared_corpus:
            assert name in declared_files
        else:
            declared_files[name] = None
    for name, declared_hash in declared_files.items():
        source = pdfs / name
        expected = digest(source)
        if shared_corpus:
            assert expected == declared_hash
        paper_hashes[name] = expected
        folder = fixture / "corpus" / ("shared" if shared_corpus else name.removesuffix(".pdf"))
        folder.mkdir(parents=True, exist_ok=shared_corpus)
        shutil.copyfile(source, folder / name)
    if shared_corpus:
        for receipt in inputs.values():
            assert receipt["run"]["shared_corpus"] is True
    for paper in selection["papers"]:
        name = paper["id"] + "v" + str(paper["version"]).removeprefix("v") + ".pdf"
        expected = paper_hashes[name]
        for question in paper["questions"]:
            key, text = question["id"], question["question"]
            order = orderings[int(hashlib.sha256(key.encode()).hexdigest()[:4], 16) % len(orderings)]
            arms = []
            for arm in order:
                captured = by_arm[arm][key]
                assert captured["question"] == text
                receipt = inputs[arm]
                if not shared_corpus:
                    if "source_pdf_sha256" in receipt:
                        assert receipt["source_pdf_sha256"][name] == expected
                    else:
                        assert receipt["run"]["documents"][key + "/" + name] == expected
                passages = []
                for snippet in captured["prepared_passages"]:
                    path = snippet["path"]
                    assert path in (paper_hashes if shared_corpus else (name,))
                    part = snippet["part"] if "part" in snippet else {"pdf": {
                        "page": snippet["page"], "byte_range": {"start": snippet["start"], "end": snippet["end"]},
                    }}
                    passages.append({"path": path, "part": part, "text": snippet["text"]})
                # Retain retrieval misses. The product returns NoEvidence
                # without requesting the model for an empty set.
                assert len(passages) <= 6 and sum(len(p["text"].encode()) for p in passages) <= 4800
                reserve = captured.get("reserve_source_id")
                assert reserve is None or 2 <= reserve == len(passages)
                arms.append({"name": arm, "passages": passages, "reserve_source_id": reserve})
            cases.append({"id": key, "question": text, "pdf": name, "arms": arms})
    assert len(cases) == len(keys)
    fixture.joinpath("input.json").write_text(json.dumps({
        "model": owner["model"], "digest": owner["model_manifest_sha256"], "port": owner["port"],
        "workers": owner["parallel"], "cases": cases, "shared_corpus": shared_corpus,
        "shared_pdfs": list(paper_hashes) if shared_corpus else [],
    }, ensure_ascii=False))
    return paper_hashes, len(cases), len(cases) * len(context_files)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-root", type=Path, required=True)
    parser.add_argument("--target-dir", type=Path, required=True)
    parser.add_argument("--artifacts", type=Path, default=Path("artifacts"))
    parser.add_argument("--selection", type=Path, required=True)
    parser.add_argument("--pdfs", type=Path, required=True)
    parser.add_argument("--owner", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--preflight-only", action="store_true")
    parser.add_argument("--shared-corpus", action="store_true",
                        help="Verify passage paths in one common authorized PDF collection")
    parser.add_argument("--context", nargs=2, action="append", metavar=("ARM", "RECEIPT"))
    parser.add_argument("--lockfile", type=Path)
    args = parser.parse_args()

    owner = json.loads(args.owner.read_text())
    fixture = Path(tempfile.mkdtemp(prefix="jwm-pdf-causal-generation-"))
    if args.context:
        context_files = {arm: Path(path) for arm, path in args.context}
        if len(context_files) != len(args.context) or len(context_files) > 6:
            raise ValueError("Provide one to six unique arm names")
    else:
        context_files = {arm: args.artifacts / name for arm, name in ARM_FILES.items()}
    files, questions, expected_rows = prepare_questions(
        context_files, fixture, args.selection, args.pdfs, owner, args.shared_corpus,
    )
    sdk = fixture / "sdk"
    shutil.copytree(args.source_root / "crates", sdk / "crates", ignore=shutil.ignore_patterns("target", ".git"))
    product = source_manifest(sdk)
    assert product == source_manifest(args.source_root)
    add_benchmark_seam(sdk)
    instrumented = source_manifest(sdk)
    package = fixture / "probe"
    package.mkdir()
    harness = Path(__file__).with_suffix(".rs")
    shutil.copyfile(harness, package / "main.rs")
    (package / "Cargo.toml").write_text('''[package]
name = "jwm-pdf-causal-generation"
version = "0.1.0"
edition = "2024"
[workspace]
[[bin]]
name = "jwm-pdf-causal-generation"
path = "main.rs"
[dependencies]
jwm_knowledge = { path = "../sdk/crates/jwm_knowledge", features = ["semantic-index"] }
jwm_file_core = { path = "../sdk/crates/jwm_file_core" }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
''')
    args.output.parent.mkdir(parents=True, exist_ok=True)
    receipt = {
        "fixture": str(fixture), "selection_sha256": digest(args.selection),
        "input_sha256": digest(fixture / "input.json"), "source_pdf_sha256": files,
        "contexts_sha256": {arm: digest(path) for arm, path in context_files.items()},
        "questions": questions, "expected_rows": expected_rows,
        "shared_corpus": args.shared_corpus,
        "product_source_manifest": product,
        "benchmark_only_source_diffs": {path: sha for path, sha in instrumented.items() if product.get(path) != sha},
        "driver_sha256": digest(Path(__file__)), "probe_sha256": digest(harness), "owner": owner,
        "protocol": "Frozen questions and PDF contexts. No gold is in input.json. Each recorded context is preflighted against original page-local bytes. One pinned model digest and the frozen SDK's provider and citation verifier. Native dispatch is recorded and forced model comparison bypasses it. Arm order is permuted per question by SHA256. Raw rows flush to a journal before aggregation.",
    }
    manifest = args.output.with_suffix(".manifest.json")
    manifest.write_text(json.dumps(receipt, ensure_ascii=False, indent=2) + "\n")
    print(json.dumps({"fixture": str(fixture), "target": str(args.target_dir.resolve()), "phase": "compile"}), flush=True)
    env = dict(os.environ, CARGO_NET_OFFLINE="true")
    build = ["cargo", "build", "--release", "--manifest-path", str(package / "Cargo.toml"), "--target-dir", str(args.target_dir.resolve())]
    if args.lockfile:
        shutil.copyfile(args.lockfile, package / "Cargo.lock")
        build.append("--locked")
    subprocess.run(build, env=env, check=True)
    binary = args.target_dir.resolve() / "release/jwm-pdf-causal-generation"
    isolated_binary = fixture / "jwm-pdf-causal-generation"
    shutil.copyfile(binary, isolated_binary)
    isolated_binary.chmod(0o700)
    receipt["lock_sha256"] = digest(package / "Cargo.lock")
    receipt["binary_sha256"] = digest(isolated_binary)
    shutil.copyfile(package / "Cargo.lock", args.output.with_suffix(".Cargo.lock"))
    manifest.write_text(json.dumps(receipt, ensure_ascii=False, indent=2) + "\n")
    cmd = [str(isolated_binary), str(fixture)]
    if args.preflight_only:
        cmd.append("--preflight-only")
        subprocess.run(cmd, check=True)
        return
    journal = args.output.with_suffix(".jsonl")
    if journal.exists():
        raise FileExistsError(f"Refusing to replace previous runtime evidence {journal}")
    print(json.dumps({"journal": str(journal), "phase": "verified replay"}), flush=True)
    with journal.open("x") as output:
        subprocess.run(cmd, stdout=output, check=True)
    rows = [json.loads(line) for line in journal.read_text().splitlines()]
    if len(rows) != expected_rows or len({(row["id"], row["arm"]) for row in rows}) != len(rows):
        raise ValueError("Frozen cases dropped or duplicated")
    args.output.write_text(json.dumps({"rows": rows, "run": receipt}, ensure_ascii=False, indent=2) + "\n")
    print(json.dumps({"output": str(args.output), "rows": len(rows)}))


if __name__ == "__main__":
    main()
