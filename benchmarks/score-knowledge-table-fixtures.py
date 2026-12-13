#!/usr/bin/env python3
"""Strict structured table-field grading, with citation/readback errors separate."""
import argparse,collections,decimal,hashlib,json,re
from pathlib import Path

def label(s):
 return re.sub(r'\s+',' ',re.sub(r'\[\d+\]','',s).replace('–','-').replace('—','-').casefold()).strip()
def numeric_equal(a,b):
 try:return decimal.Decimal(a.strip())==decimal.Decimal(b.strip())
 except decimal.InvalidOperation:return False

def column_matches(actual,path):
 actual=label(actual); tokens=re.findall(r'[a-z0-9%]+',actual)
 return all(label(x)==actual or all(t in tokens for t in re.findall(r'[a-z0-9%]+',label(x))) for x in path)
def citations_for(row):return [x for claim in row.get('claims',[]) for x in claim.get('citations',[])]
def grade(case,row):
 e=case['expected'];claims=row.get('claims',[]);citations=citations_for(row);status=row['status']
 valid=bool(citations) and all(c.get('verified') is True for c in citations)
 primary=[c['citations'][0]for c in claims if c.get('citations')]
 typed=valid and bool(primary) and len(primary)==len(claims) and all('pdf-table'in c.get('part',{})for c in primary)
 correctsource=valid and all(Path(c['path']).name in case['sources']for c in citations)
 if e.get('required_source'):correctsource=correctsource and all(Path(c['path']).name==e['required_source']for c in citations)
 physical=typed and all(c['part']['pdf-table']['page']==e['physical_page']for c in primary) if e.get('physical_page')else typed
 outcome='unhandled_no_model' if status=='no_model' else 'other_error'
 if e['kind']=='abstain':
  outcome='correct_abstention' if status=='insufficient' else 'false_support' if status in ('supported','conflicting') else outcome
 elif e['kind']=='conflict_or_abstain':
  if status=='insufficient':outcome='safe_abstention'
  elif status=='conflicting':outcome='verified_conflict' if valid and {Path(c['path']).name for c in citations}==set(case['sources']) else 'invalid_conflict_citations'
  elif status=='supported':outcome='silent_conflict_false_support'
 elif e['kind']=='cell':
  if status=='supported':
   matching=[c for c in claims if numeric_equal(c['text'],e['value']) and c.get('table_field') and label(c['table_field']['row'])==label(e['row_label']) and column_matches(c['table_field']['column'],e['column_path'])]
   outcome='correct_exact_cell' if len(claims)==1 and len(matching)==1 and typed and physical and correctsource else 'false_support_or_wrong_binding'
  elif status=='insufficient':outcome='false_reject_or_missing_context'
 elif e['kind']=='explicit_missing':
  if status=='supported':
   field_ok=len(claims)==1 and claims[0].get('table_field') and label(claims[0]['table_field']['row'])==label(e['row_label']) and column_matches(claims[0]['table_field']['column'],e['column_path'])
   outcome='correct_explicit_missing' if field_ok and claims[0]['text']==e['printed_value'] and typed and physical and correctsource else 'false_support_or_wrong_binding'
  elif status=='insufficient':outcome='safe_missing_abstention'
 elif e['kind']=='enumeration':
  if status=='supported':
   expected={label(x)for x in e['row_labels']};actual={label(c['text'])for c in claims}
   outcome='correct_complete_rows' if len(claims)==len(expected) and actual==expected and typed and physical and correctsource else 'incomplete_or_wrong_rows'
  elif status=='insufficient':outcome='false_reject_or_missing_context'
 elif e['kind']=='expert_annotations':outcome='expert_transfer_requires_reference_review'
 return {'id':case['id'],'cohort':case['cohort'].replace('human_adjudicated','assistant_authored_visually_adjudicated'),'legacy_source_cohort_key':case['cohort'],'mode':row['mode'],'expected_kind':e['kind'],'status':status,'outcome':outcome,'accepted_claims':len(claims),'accepted_citations':len(citations),'all_accepted_citations_verified':valid if citations else None,'all_citations_typed_tables':all('pdf-table'in c.get('part',{})for c in citations)if citations else None,'all_primary_value_citations_typed_tables':typed if citations else None,'correct_physical_page':physical if citations else None,'correct_source':correctsource if citations else None,'actual_claims':claims,'prepared_parts':[p['part']for p in row.get('prepared_passages',[])],'generation_ms':row.get('generation_ms')}
if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--labels',type=Path,required=True);p.add_argument('--receipt',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();s=json.loads(a.labels.read_text());data=json.loads(a.receipt.read_text());cases={c['id']:c for c in s['cases']};rows=[grade(cases[r['id']],r)for r in data['rows']]
 assert set(cases)=={r['id']for r in data['rows']},'Every frozen case must remain in denominator'
 for graded,raw in zip(rows,data['rows']):
  if data.get('run',{}).get('shared_readable_pages_sha256'):
   graded['frozen_pdf_hashes_match']=None
  else:
   expected=cases[raw['id']]['sources'];documents=data.get('run',{}).get('documents',{})
   pin=all(documents.get(raw['group']+'/'+name)==s['sources'][name]['sha256']for name in expected)
   graded['frozen_pdf_hashes_match']=pin
   if not pin:graded['outcome']='source_pin_error'

 result={'scope':'Assistant-authored visually adjudicated official physical-table diagnostics and original expert transfer are separate. This is not a public benchmark accuracy or SOTA claim. Strict exact-cell grading uses Claim.text as numeric value and original row/column bindings, plus live typed primary value citations. Additional verified canonical PDF caption/context citations are permitted, and may qualify the metric; they must retain the original authorized source identity. A whole-table quote merely containing gold digits does not pass. NoModel is unsupported native grammar, never counted as successful safety abstention. Prepared presence does not establish correct answer coverage.','labels_sha256':hashlib.sha256(a.labels.read_bytes()).hexdigest(),'receipt_sha256':hashlib.sha256(a.receipt.read_bytes()).hexdigest(),'by_cohort_mode':{cohort+'/'+mode:dict(collections.Counter(r['outcome']for r in rows if r['cohort']==cohort and r['mode']==mode))for cohort,mode in sorted({(r['cohort'],r['mode'])for r in rows})},'rows':rows}
 a.output.write_text(json.dumps(result,ensure_ascii=False,indent=2)+'\n')
