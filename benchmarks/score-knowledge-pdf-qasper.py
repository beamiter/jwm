#!/usr/bin/env python3
"""Describe exact citation/provenance and extractive reference occurrence, not semantic QA accuracy."""
import argparse,collections,hashlib,json,re
from pathlib import Path

def norm(s):
 if isinstance(s,dict):s=s['text']
 return re.sub(r'\s+',' ',s.casefold()).strip()
def summarize(path):
 s=json.loads(path.read_text()); out=[]
 for r in s['rows']:
  pp=r.get('prepared_passages',[]);claims=[citation for claim in r.get('claims',[]) for citation in claim.get('citations',[])]
  annotations=r.get('qasper_annotations',[])
  spans=[a['extractive_spans'] for a in annotations if a.get('extractive_spans')]
  prep='\n'.join(p['text'] for p in pp);cited='\n'.join(c['quote'] for c in claims if c['verified'])
  out.append({'paper':r['group'],'id':r['id'],'mode':r['mode'],'question':r['question'],'status':r['status'],'retrieved':len(r['retrieved_paths']),'prepared_bytes':sum(len(p['text'].encode()) for p in pp),'parts':[p['part']for p in pp],'prepared_table_view':any('pdf-table'in p['part']for p in pp),'accepted_citations':len(claims),'all_accepted_citations_verified':all(c['verified']for c in claims),'has_extractive_expert_annotation':bool(spans),'best_original_extractive_annotation_all_spans_prepared':any(all(norm(x)in norm(prep)for x in a)for a in spans)if spans else None,'best_original_extractive_annotation_all_spans_cited':any(all(norm(x)in norm(cited)for x in a)for a in spans)if spans else None,'original_expert_answers':[{'free_form_answer':a.get('free_form_answer'),'extractive_spans':a.get('extractive_spans'),'yes_no':a.get('yes_no'),'unanswerable':a.get('unanswerable')}for a in annotations],'generation_ms':r.get('generation_ms')})
 return {'artifact':str(path),'artifact_sha256':hashlib.sha256(path.read_bytes()).hexdigest(),'per_mode':{m:{'cases':len(rs),'retrieved_cases':sum(bool(r['retrieved'])for r in rs),'prepared_table_view_cases':sum(r['prepared_table_view']for r in rs),'statuses':dict(collections.Counter(r['status']for r in rs)),'accepted_citations':sum(r['accepted_citations']for r in rs),'all_accepted_citations_verified':all(r['all_accepted_citations_verified']for r in rs)}for m in sorted({r['mode']for r in out})for rs in [[r for r in out if r['mode']==m]]},'rows':out}
if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('artifacts',type=Path,nargs='+');p.add_argument('--output',type=Path,required=True);a=p.parse_args();a.output.write_text(json.dumps({'metric_scope':'Exact production hits, preparation and source-byte verified citations. Extractive reference occurrence uses only casefold plus whitespace collapse, an auxiliary diagnostic. Free-form, arithmetic, yes/no, completeness, unsupported support and silent-conflict correctness are not inferred from citation validity or token overlap. Expert annotations remain unchanged and manual table-coordinate labels belong to a separate cohort.','version_mismatch':{'id':'09a1173e971e0fcdbf2fbecb1b077158ab08f497','paper':'1911.10049v2','physical_page':6,'expert':'5 percentage points / .05 F1, QASPER Table4','rendered_pdf':'Table5 Estonian fastText .79, EFML .89, EMBEDDIA .91; difference2pp overEFML or12pp overfastText','policy':'Retain original question in fixed17 retrieval/prep. Exclude mismatched expert numeric correctness from currentv2 generation scoring.'},'runs':[summarize(x)for x in a.artifacts]},ensure_ascii=False,indent=2)+'\n')
