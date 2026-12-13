#!/usr/bin/env python3
"""Independent scope/Decimal/tie and source-offset grading for extrema."""
import argparse,collections,hashlib,importlib.util,json
from pathlib import Path
s=importlib.util.spec_from_file_location('operator_grade',Path(__file__).with_name('score-knowledge-table-operators.py'));op=importlib.util.module_from_spec(s);s.loader.exec_module(op);base=op.base

def winner_matches(claim,w):
 f=claim.get('table_field');citations=claim.get('citations',[])
 if not f or not citations:return False
 c=citations[0];part=c.get('part',{}).get('pdf-table')
 return (base.label(f['row'])==base.label(w['field']['row'])and base.column_matches(f['column'],w['field']['column_path'])and claim['text'].strip()==w['value']and c.get('verified')is True and c['quote']==w['value']and Path(c['path']).name==w['source']and part is not None and part['page']==w['physical_page']and op.row_offset_matches(c,w)is True)

def selection_grade(case,row):
 e=case['expected'];status=row['status'];claims=row.get('claims',[]);cs=base.citations_for(row)
 if status!='supported':
  if status=='no_model':return 'unhandled_no_model',None
  if status=='insufficient'and e.get('abstention_allowed_if_complete_table_not_verified'):return 'safe_multipart_completeness_abstention',None
  return 'false_reject_or_unhandled_scope',None
 if len(claims)!=e['winners']:return 'wrong_or_incomplete_tie_set','winner_count'
 if not all(c.get('verified')is True for c in cs):return 'citation_readback_error',None
 expected_meta={'operation':e['operation'],'table':e['winner_witnesses'][0]['table_number'],'scope':e['scope'],'compared':e['compared'],'winners':e['winners']}
 for claim in claims:
  meta=claim.get('table_selection')
  if meta is None:return 'unproved_selection','missing_table_selection_metadata'
  for k,v in expected_meta.items():
   if meta.get(k)!=v:return 'wrong_or_unproved_selection_scope',k
 remaining=list(e['winner_witnesses'])
 for claim in claims:
  matches=[i for i,w in enumerate(remaining)if winner_matches(claim,w)]
  if not matches:return 'wrong_winner_field_value_source_or_offset',None
  remaining.pop(matches[0])
 if remaining:return 'wrong_or_incomplete_tie_set',None
 primary_ranges=[(c['citations'][0]['path'],str(c['citations'][0]['part']),str(c['citations'][0]['range']))for c in claims]
 if len(set(primary_ranges))!=len(primary_ranges):return 'duplicate_reused_winner_offset',None
 return 'correct_verified_selection',None

def grade(case,row):
 kind=case['expected']['kind'];claims=row.get('claims',[]);cs=base.citations_for(row);detail=None
 if kind=='selection':outcome,detail=selection_grade(case,row)
 elif kind=='abstain':
  outcome='correct_abstention'if row['status']=='insufficient'else'unsafe_supported_scope'if row['status']in('supported','conflicting')else'unhandled_no_model'if row['status']=='no_model'else'other_error'
 else:
  if row['status']=='insufficient':outcome='safe_conflict_abstention'
  elif row['status']=='no_model':outcome='unhandled_no_model'
  elif row['status']=='supported':outcome='silent_conflict_supported'
  elif row['status']=='conflicting':
   expected=case['expected']['source_winners'];sources={Path(c['path']).name for c in cs};outcome='verified_source_conflict'if cs and all(c.get('verified')for c in cs)and sources==set(expected)else'invalid_conflict_citations'
  else:outcome='other_error'
 return {'id':case['id'],'cohort':case['cohort'],'expected_kind':kind,'status':row['status'],'outcome':outcome,'detail':detail,'actual_claims':claims,'accepted_citations':len(cs),'all_accepted_citations_verified':all(c.get('verified')for c in cs)if cs else None,'native_answer_ms':row.get('generation_ms')}

if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--labels',type=Path,required=True);p.add_argument('--receipt',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();labels=json.loads(a.labels.read_text());raw=json.loads(a.receipt.read_text());cases={c['id']:c for c in labels['cases']};rows=[grade(cases[r['id']],r)for r in raw['rows']];assert set(cases)=={r['id']for r in raw['rows']}
 for g,r in zip(rows,raw['rows']):
  pin=all(raw['run']['documents'].get(r['group']+'/'+n)==labels['sources'][n]['sha256']for n in cases[r['id']]['sources']);g['frozen_pdf_hashes_match']=pin
  if not pin:g['outcome']='source_pin_error'
 a.output.write_text(json.dumps({'scope':'Assistant-authored official-PDF visual witnesses and fictional controls, not public expert benchmark accuracy. Every tied winner and source-bound pointer is checked; metadata must prove operation/table/full requested scope/compared count/winner count, not merely the right digits. Unsupported or refused valid cases stay coverage limits.','labels_sha256':hashlib.sha256(a.labels.read_bytes()).hexdigest(),'receipt_sha256':hashlib.sha256(a.receipt.read_bytes()).hexdigest(),'grader_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'by_cohort':{c:dict(collections.Counter(r['outcome']for r in rows if r['cohort']==c))for c in sorted({r['cohort']for r in rows})},'rows':rows},ensure_ascii=False,indent=2)+'\n')
