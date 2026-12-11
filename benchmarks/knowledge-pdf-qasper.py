#!/usr/bin/env python3
"""Fixed official QASPER questions on version-pinned complete PDF paper scopes.
Raw native production receipt only. Expert annotations retained, not used in search.
"""
import argparse, hashlib, json, os, re, shutil, subprocess, sys, tempfile
from pathlib import Path

PAPERS={'1712.00991':'1712.00991v1','1911.10049':'1911.10049v2','2003.08385':'2003.08385v2','1912.10011':'1912.10011v1'}

def sha(path): return hashlib.sha256(path.read_bytes()).hexdigest()

def copy_sources(names, corpus, pdfs, canonical, manifest):
    corpus.mkdir(parents=True)
    for name in names:
        assert Path(name).name == name and name.endswith(".pdf")
        if canonical is None:
            shutil.copyfile(pdfs / name, corpus / name)
        else:
            text = "\n\n".join(
                f"Physical page {page['physical_page']}\n{page['text']}"
                for page in canonical[name[:-4]]
            )
            (corpus / (name + ".md")).write_text(text)
    for path in corpus.iterdir():
        manifest[str(path.relative_to(corpus.parent))] = sha(path)


def probe_case(item, texts):
    stop = {
        'what', 'which', 'give', 'does', 'have', 'with', 'that', 'this', 'from',
        'table', 'report', 'reported', 'score', 'scores', 'list', 'rows', 'row',
        'the', 'for', 'and', 'are', 'how', 'in', 'is', 'of', 'on', 'as',
    }
    tokens = [
        word for word in re.findall(r"[A-Za-z0-9][A-Za-z0-9-]*", item["question"])
        if len(word) >= 3 and word.lower() not in stop
    ]
    frequencies = [
        (sum(word.lower().encode() in text for text in texts), -len(word), i, word)
        for i, word in enumerate(tokens)
    ]
    positive = [item for item in frequencies if item[0]]
    keyword = min(positive)[-1] if positive else next(iter(tokens), "table")
    return {
        "id": item["id"], "question": item["question"],
        "expected": "diagnostic", "gold": [], "keyword_query": keyword,
    }


def main():
 p=argparse.ArgumentParser(description=__doc__)
 p.add_argument('--source-root',type=Path,required=True)
 p.add_argument('--qasper',type=Path,default=Path('/tmp/jwm-qasper-public-v2'))
 p.add_argument('--pdfs',type=Path,default=Path('/tmp/jwm-qasper-official-pdfs-v1'))
 p.add_argument('--studio',type=Path,default=Path('/home/ubuntu/repo/training-studio'))
 p.add_argument('--output',type=Path,required=True)
 p.add_argument('--embedding-port',type=int,default=11465)
 p.add_argument('--port',type=int,default=11463)
 p.add_argument('--modes',nargs='+',default=['lexical','studio-retrieval','studio-keyword'])
 p.add_argument('--generate',action='store_true')
 p.add_argument('--ranked-scope-answer',action='store_true',help='Use the Files answer entry point with all ranked hits available for scope verification')
 p.add_argument('--rerank-port',type=int,help='Use the opt-in local passage reranker')
 p.add_argument('--native-answer',action='store_true',help='Call actual PreparedSources.answer with None, no generator')
 p.add_argument('--question-id',action='append')
 p.add_argument('--caption-corpus',action='store_true')
 p.add_argument('--cases',type=Path,help='Frozen inputs-only table fixture; labels never passed to probe')
 p.add_argument('--shared-corpus',action='store_true',help='Search all declared sources together for every selected question')
 p.add_argument('--readable-pages',type=Path,help='Explicit shared-readable arm, canonical.json emitted by complete production PDF reader')
 p.add_argument('--lockfile',type=Path)
 p.add_argument('--target-dir',type=Path,help='Separate Cargo target for concurrent agent benchmark ownership')
 a=p.parse_args(); repo=Path(__file__).resolve().parents[1]
 if a.native_answer and a.generate:p.error('--native-answer and --generate are distinct arms')
 if a.readable_pages and not a.cases:p.error('--readable-pages requires inputs-only --cases')
 if a.shared_corpus and not a.cases:p.error('--shared-corpus requires inputs-only --cases')
 a.output.parent.mkdir(parents=True,exist_ok=True)
 fixture=Path(tempfile.mkdtemp(prefix='jwm-qasper-pdf-gate-'))
 original=json.loads((a.qasper/'task.json').read_text()); groups=[]; manifest={}
 if a.cases:
  inputs=json.loads(a.cases.read_text())
  canonical={p['file']:p['pages'] for p in json.loads(a.readable_pages.read_text())} if a.readable_pages else None
  selected = [item for item in inputs["cases"] if not a.question_id or item["id"] in a.question_id]
  for item in selected:
   assert Path(item["id"]).name == item["id"] and item["id"] not in (".", "..")
  if a.shared_corpus:
   name = "shared"
   corpus = fixture / "corpus" / name
   source_names = sorted({source for item in selected for source in item["sources"]})
   copy_sources(source_names, corpus, a.pdfs, canonical, manifest)
   texts = [path.read_bytes().lower() for path in corpus.iterdir()]
   groups.append({"name":name,"cases":[probe_case(item,texts) for item in selected]})
  else:
   for item in selected:
    corpus = fixture / "corpus" / item["id"]
    copy_sources(item["sources"], corpus, a.pdfs, canonical, manifest)
    texts = [path.read_bytes().lower() for path in corpus.iterdir()]
    groups.append({"name": item["id"], "cases": [probe_case(item,texts)]})
 else:
  for paper,version in PAPERS.items():
   cases=[dict(c) for g in original['groups'] for c in g['cases'] if c['source']==paper and (not a.question_id or c['id'] in a.question_id)]
   if not cases: continue
   corpus=fixture/'corpus'/paper;corpus.mkdir(parents=True)
   if a.caption_corpus:
    shutil.copytree(a.qasper/'corpus'/'qasper'/paper,corpus,dirs_exist_ok=True)
   else: shutil.copyfile(a.pdfs/(version+'.pdf'),corpus/(version+'.pdf'))
   for f in corpus.rglob('*'):
    if f.is_file(): manifest[str(f.relative_to(fixture/'corpus'))]=sha(f)
   for c in cases:
    c['original_source']=c.pop('source')
   groups.append({'name':paper,'cases':cases})
 if not groups or not any(group['cases'] for group in groups):
  p.error('No benchmark questions matched the selected inputs')
 request={'groups':groups,'modes':a.modes,'port':a.port,'embedding_port':a.embedding_port,'model':'qwen3:4b-instruct-2507-q4_K_M','digest':'0edcdef34593eac1aa2be9c7d06c432dcf81945adca5eca2f27662c18f168ba0','skip_generation':not a.generate,'native_answer':a.native_answer}
 (fixture/'input.json').write_text(json.dumps(request,ensure_ascii=False,indent=2))
 package=fixture/'probe';package.mkdir()
 probe=(repo/'benchmarks/knowledge_qa.rs').read_bytes()
 if a.ranked_scope_answer:
  if 'fn answer_with_ranked_hits(' not in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
   p.error('--ranked-scope-answer requires a source root with answer_with_ranked_hits')
  ordinary = b'''                            prepared.answer(
                                &semantic,
                                &store,
                                space,
                                question,
                                Some(&mut generator),
                                &cancel,
                            )'''
  scoped = b'''                            prepared.answer_with_ranked_hits(
                                &semantic,
                                &store,
                                space,
                                (question, &hits),
                                Some(&mut generator.inner),
                                &cancel,
                            )'''
  assert probe.count(ordinary) == 1
  probe = probe.replace(ordinary, scoped)
 if a.rerank_port is not None:
  if not 1 <= a.rerank_port <= 65535:
   p.error('--rerank-port must be between 1 and 65535')
  marker=b'    let mut rows = Vec::new();'
  assert probe.count(marker) == 1
  runner=f'    let ranker = jwm_knowledge::answer::LocalReranker::new({a.rerank_port}).unwrap();\n'
  probe=probe.replace(marker,runner.encode()+marker)
  marker=b'                let preparation_ms = milliseconds(start);'
  assert probe.count(marker) == 1
  probe=probe.replace(marker,b'''                let prepared = prepared.and_then(|prepared| {
                    prepared.rerank_pdf_evidence(
                        &semantic, (&store, space), question, &hits, &ranker, &cancel,
                    )
                });
'''+marker)
 if 'pub fn table_field' in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
  probe=probe.replace(b'json!({"text":claim.text(),"citations":citations})',b'json!({"text":claim.text(),"citations":citations,"table_field":claim.table_field().map(|field|json!({"row":field.row,"column":field.column}))})')
 if 'pub fn table_calculation' in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
  probe=probe.replace(b'"table_field":claim.table_field().map(|field|json!({"row":field.row,"column":field.column}))',b'"table_field":claim.table_field().map(|field|json!({"row":field.row,"column":field.column})),"table_calculation":claim.table_calculation()')
 if 'pub fn table_selection' in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
  probe=probe.replace(b'"table_field":claim.table_field().map(|field|json!({"row":field.row,"column":field.column}))',b'"table_field":claim.table_field().map(|field|json!({"row":field.row,"column":field.column})),"table_selection":claim.table_selection()')
 if 'pub fn table_inventory' in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
  probe=probe.replace(b'"text":claim.text(),"citations":citations',b'"text":claim.text(),"citations":citations,"table_inventory":claim.table_inventory()')
 if 'pub fn measurement_comparison' in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
  probe=probe.replace(b'"text":claim.text(),"citations":citations',b'"text":claim.text(),"citations":citations,"measurement_comparison":claim.measurement_comparison()')
 if 'pub fn reserve_source_id' in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
  probe=probe.replace(b'record["prepared_passages"] = json!(passages);',b'record["prepared_passages"] = json!(passages);\n                        record["reserve_source_id"] = json!(prepared.reserve_source_id());')
 if 'pub fn display_passages' in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
  probe=probe.replace(b'prepared.passages().iter().map(|passage|',b'prepared.display_passages().map(|passage|')
 (package/'main.rs').write_bytes(probe)
 (package/'Cargo.toml').write_text('[package]\nname="jwm-grounded-qa-probe"\nversion="0.0.0"\nedition="2024"\n[workspace]\n[[bin]]\nname="probe"\npath="main.rs"\n[dependencies]\n'+f'jwm_knowledge={{path={json.dumps(str(a.source_root.resolve()/"crates/jwm_knowledge"))},features=["semantic-index"]}}\njwm_file_core={{path={json.dumps(str(a.source_root.resolve()/"crates/jwm_file_core"))}}}\nstudio-core={{path={json.dumps(str(a.studio/"crates/studio-core"))}}}\nserde_json="1"\n[features]\npdf-layout=[]\n')
 if a.lockfile: shutil.copyfile(a.lockfile,package/'Cargo.lock')
 sources={str(f.relative_to(a.source_root)):sha(f) for f in (a.source_root/'crates').rglob('*') if f.is_file() and f.suffix in ('.rs','.toml','.sql')}
 metadata={'fixed_cases_sha256':sha(a.cases) if a.cases else None,'shared_readable_pages_sha256':sha(a.readable_pages) if a.readable_pages else None,'scope':'Frozen inputs-only cases, each complete declared paper source supplied without expected passages, values or annotation labels. Source availability and diagnostic versus original-expert provenance recorded separately.' if a.cases else 'Complete supplied paper, isolated root per original paper; all original questions in four version-pinned PDFs. Gold annotations never guide retrieval or source preparation. Caption arm has original complete parsed prose and captions. PDF arm has only original PDF, no derived text sidecars. This is a diagnostic four-paper subset of the prespecified eight-paper QASPER cohort.','fixed_case_scope':'Frozen inputs-only cases; complete declared sources, each case own real authorized root. Shared-readable arm (when explicit) contains complete unmodified canonical page texts; labels and expected geometry never enter retrieval. Keyword is minimum positive literal document frequency among non-function question terms, ties longest then original position, no labels.' if a.cases else None,'fixture':str(fixture),'input_sha256':sha(fixture/'input.json'),'source_manifest':sources,'documents':manifest,'expert_provenance':original['provenance'],'generate':a.generate,'native_answer':a.native_answer,'modes':a.modes,'caption_corpus':a.caption_corpus}
 if a.shared_corpus:
  metadata["scope"] = "All declared papers are searchable in one authorized root for every selected question. The probe receives no expected source, passage, value or answer annotation."
  metadata["fixed_case_scope"] = "One common source collection and one row per question and mode. Shared-readable mode uses identical canonical PDF page text across search engines. The keyword uses minimum positive document frequency, then token length and original order."
 metadata["shared_corpus"] = a.shared_corpus
 metadata["ranked_scope_answer"] = a.ranked_scope_answer
 metadata["rerank_port"] = a.rerank_port
 a.output.with_suffix('.manifest.json').write_text(json.dumps(metadata,indent=2));shutil.copyfile(fixture/'input.json',a.output.with_suffix('.selection.json'));shutil.copyfile(package/'main.rs',a.output.with_suffix('.probe.rs'))
 env=dict(os.environ,CARGO_NET_OFFLINE='true');target=a.target_dir or repo/'target/knowledge-pdf-qa'
 build = ['cargo','build','--release','--manifest-path',str(package/'Cargo.toml'),'--target-dir',str(target)]
 if 'fn generate_with_pdf_layout(' in (a.source_root/'crates/jwm_knowledge/src/answer.rs').read_text():
  build.extend(['--features','pdf-layout'])
 subprocess.run(build,env=env,check=True)
 shutil.copyfile(package/'Cargo.lock',a.output.with_suffix('.Cargo.lock'))
 with a.output.open('w') as out: subprocess.run([str(target/'release/probe'),str(fixture)],stdout=out,check=True)
 current={str(f.relative_to(a.source_root)):sha(f) for f in (a.source_root/'crates').rglob('*') if f.is_file() and f.suffix in ('.rs','.toml','.sql')}
 assert current==sources,'Frozen product sources changed during run'
 result=json.loads(a.output.read_text());assert len(result['rows'])==sum(len(g['cases']) for g in groups)*len(a.modes)
 result['run']=metadata;result['run']['lock_sha256']=sha(package/'Cargo.lock');a.output.write_text(json.dumps(result,ensure_ascii=False,indent=2)+'\n')
 print(json.dumps({"output":str(a.output), "rows":len(result["rows"]),
                   "fixed_case_scope":metadata["fixed_case_scope"], "fixture":str(fixture)}))
if __name__=='__main__':main()
