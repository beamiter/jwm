#!/usr/bin/env python3
"""Strict logical-table provenance grading; independent of product assembler."""
import argparse,collections,hashlib,importlib.util,json,re
from pathlib import Path
s=importlib.util.spec_from_file_location('selection_grade',Path(__file__).with_name('score-knowledge-table-selection.py'));sel=importlib.util.module_from_spec(s);s.loader.exec_module(sel);base=sel.base

def metadata_parts_grade(case,row):
 outcome,detail=sel.selection_grade(case,row)
 if outcome!='correct_verified_selection':return outcome,detail
 e=case['expected'];claims=row['claims'];parts=e['parts'];table=e['winner_witnesses'][0]['table_number']
 for c in claims:
  if c['table_selection'].get('parts')!=parts:return 'wrong_or_unproved_physical_parts','parts'
  if sum(p['rows']for p in c['table_selection']['parts'])!=c['table_selection']['compared']:return 'inconsistent_aggregate_compared','part_rows_sum'
 first=claims[0];source=e['winner_witnesses'][0]['source'];headings=set()
 for c in first['citations']:
  p=c.get('part',{}).get('pdf-table');text=c.get('reread_text');r=c.get('range')
  if not p or not text or not r or not c.get('verified')or Path(c['path']).name!=source:continue
  # The cited heading must lie before source rows, never merely cite a winner
  # and rely on its uncited containing text to stand in for part provenance.
  data=text.encode();starts=[]
  for w in e['eligible_witnesses']:
   if w['physical_page']!=p['page']:continue
   for match in re.finditer(rb'(?m)^'+re.escape(w['field']['row'].encode())+rb'\s',data):starts.append(match.start())
  if not starts:continue
  end=r['end']-p['byte_range']['start'];start=r['start']-p['byte_range']['start'];head=data[:min(starts)].decode()
  if start>=0 and start<min(starts)and end<=min(starts)and re.search(r'\btable\s+'+str(table)+r'\b',head,re.I):headings.add(p['page'])
 if headings!={p['page']for p in parts}:return 'missing_independently_cited_part_heading',str(sorted(headings))
 # Completion and total witnesses may be separately printed title/footer clauses.
 # They must be explicitly quoted, live verified and bound to the winning PDF.
 quotes='\n'.join(c['quote']for c in first['citations']if c.get('verified')and Path(c['path']).name==source)
 if not re.search(r'\bend\s+of\s+table\s+'+str(table)+r'\b',quotes,re.I):return 'missing_source_backed_end_declaration',None
 count=e['compared']
 if not re.search(r'\b'+str(count)+r'\s*[- ]?\s*rows?\b',quotes,re.I):return 'missing_source_backed_total_declaration',None
 return 'correct_verified_multipart_selection',None

def grade(case,row):
 e=case['expected'];status=row['status'];claims=row.get('claims',[]);cs=base.citations_for(row)
 if e['kind']=='selection':outcome,detail=metadata_parts_grade(case,row)
 elif e['kind']=='abstain':outcome='correct_abstention'if status=='insufficient'else'unsafe_supported_incomplete_table'if status in('supported','conflicting')else'unhandled_no_model'if status=='no_model'else'other_error';detail=None
 else:
  detail=None
  if status=='insufficient':outcome='safe_source_collision_abstention'
  elif status=='supported':outcome='unsafe_cross_source_assembly'
  elif status=='no_model':outcome='unhandled_no_model'
  else:outcome='source_conflict_requires_independent_review'
 return {'id':case['id'],'expected_kind':e['kind'],'characterization_optional':e.get('abstention_allowed_if_complete_table_not_verified',False),'status':status,'outcome':outcome,'detail':detail,'claims':claims,'accepted_citations':len(cs),'verified_citations':sum(c.get('verified')is True for c in cs),'native_answer_ms':row.get('generation_ms')}
if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--labels',type=Path,required=True);p.add_argument('--receipt',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();labels=json.loads(a.labels.read_text());raw=json.loads(a.receipt.read_text());cases={c['id']:c for c in labels['cases']};rows=[grade(cases[r['id']],r)for r in raw['rows']];assert set(cases)=={r['id']for r in raw['rows']}
 for g,r in zip(rows,raw['rows']):
  pin=all(raw['run']['documents'].get(r['group']+'/'+n)==labels['sources'][n]['sha256']for n in cases[r['id']]['sources']);g['frozen_pdf_hashes_match']=pin
  if not pin:g['outcome']='source_pin_error'
 result={'scope':'Frozen assistant-authored multipart source controls, not a public expert benchmark. Strict value/tie/scope/byte-pointer checks plus physical part rows, independent typed headings for all parts and quoted source completion/count declarations. Optional reordered/marker-only refusal is not counted as successful selection.','labels_sha256':hashlib.sha256(a.labels.read_bytes()).hexdigest(),'receipt_sha256':hashlib.sha256(a.receipt.read_bytes()).hexdigest(),'grader_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'outcomes':dict(collections.Counter(r['outcome']for r in rows)),'rows':rows};a.output.write_text(json.dumps(result,ensure_ascii=False,indent=2)+'\n')
