#!/usr/bin/env python3
"""Independent exact Decimal/witness grading for native source-bound operators."""
import argparse,collections,decimal,hashlib,importlib.util,json,re
from pathlib import Path

s=importlib.util.spec_from_file_location('base_table_grade',Path(__file__).with_name('score-knowledge-table-fixtures.py'));base=importlib.util.module_from_spec(s);s.loader.exec_module(base)
D=decimal.Decimal

def number(s):return D(s.strip().rstrip('%'))
def equal(a,b):
 try:return number(a)==number(b)
 except (decimal.InvalidOperation,AttributeError):return False

def row_offset_matches(citation,witness):
 """Check actual reread UTF-8 byte range belongs to the asserted physical row.
 Repeated equal numbers on different rows must not share a convenient first offset.
 """
 text=citation.get('reread_text');part=citation.get('part',{}).get('pdf-table');r=citation.get('range')
 if text is None or part is None or r is None:return None
 start=r['start']-part['byte_range']['start'];end=r['end']-part['byte_range']['start'];body=text.encode()
 if start<0 or body[start:end].decode()!=citation['quote']:return False
 left=body.rfind(b'\n',0,start)+1;right=body.find(b'\n',end)
 if right<0:right=len(body)
 line=body[left:right].decode();return base.label(line).startswith(base.label(witness['field']['row'])+' ')or base.label(line)==base.label(witness['field']['row'])

def operand_matches(actual,citation,witness):
 if not citation.get('verified')or'pdf-table'not in citation.get('part',{}):return False
 if Path(citation['path']).name!=witness['source']:return False
 if citation['part']['pdf-table']['page']!=witness['physical_page']:return False
 if actual.get('table')!=witness['table_number']:return False
 f=actual.get('field',{})
 if base.label(f.get('row',''))!=base.label(witness['field']['row']):return False
 if not base.column_matches(f.get('column',''),witness['field']['column_path']):return False
 if not equal(actual.get('value'),witness['value']):return False
 if citation['quote'].strip()!=witness['value']:return False
 return row_offset_matches(citation,witness)is True

def validate_calculation(row,expected):
 claims=row.get('claims',[])
 if len(claims)!=1:return False,'expected_one_structured_calculation'
 c=claims[0];calc=c.get('table_calculation');citations=c.get('citations',[])
 if not calc:return False,'missing_calculation_metadata'
 if calc.get('operation')!=expected['operation']:return False,'wrong_operator_or_direction'
 if not equal(calc.get('result'),expected['result']):return False,'wrong_exact_decimal_result'
 if calc.get('unit')!=expected['unit']:return False,'wrong_or_unproved_unit'
 operands=calc.get('operands',[])
 if len(operands)!=2 or len(citations)<2:return False,'missing_operand_witnesses'
 if not all(c.get('verified')for c in citations):return False,'citation_readback_error'
 possible=[expected['operands']]
 if expected['operation']=='difference':possible.append(list(reversed(expected['operands'])))
 for ws in possible:
  if all(operand_matches(op,ci,w)for op,ci,w in zip(operands,citations[:2],ws)):return True,None
 return False,'operand_field_source_page_unit_or_offset_mismatch'

def maximum_grade(case,row):
 e=case['expected'];claims=row.get('claims',[]);cs=base.citations_for(row)
 if row['status']!='supported':return 'false_reject_or_unhandled_maximum'
 if not cs or not all(c.get('verified')for c in cs):return 'invalid_maximum_citations'
 allops=e['all_eligible_operands'];winners=set(e.get('winner_rows',e.get('winner_columns',[])));selected=set();value_seen=False;unexpected=False
 for c in claims:
  text=c['text'];f=c.get('table_field');cit=c.get('citations',[])
  if not cit or'pdf-table'not in cit[0].get('part',{}):return 'untyped_maximum_witness'
  if f and equal(text,e['result']):
   candidates=[w for w in allops if base.label(w['field']['row'])==base.label(f['row'])and base.column_matches(f['column'],w['field']['column_path'])and equal(w['value'],e['result'])]
   if not candidates:unexpected=True;continue
   w=candidates[0]
   if Path(cit[0]['path']).name!=w['source']or cit[0]['part']['pdf-table']['page']!=w['physical_page']or row_offset_matches(cit[0],w)is not True:return 'wrong_maximum_source_or_row_offset'
   selected.add(w['field']['row']if'winner_rows'in e else w['field']['column_path'][-1]);value_seen=True
  elif base.label(text)in{base.label(x)for x in winners}:
   selected.update(x for x in winners if base.label(x)==base.label(text))
  elif equal(text,e['result']):value_seen=True
  else:unexpected=True
 if 'winner_rows'in e:selected={x for x in selected if x in winners}
 if unexpected:return 'unexpected_or_wrong_maximum_claims'
 if selected!=winners:return 'incomplete_or_wrong_maximum_ties'
 if not value_seen:return 'maximum_winner_only_missing_requested_value'
 return 'correct_complete_maximum'

def grade(case,row):
 e=case['expected'];kind=e['kind']
 if kind not in ('calculation','maximum','unit_qualification_gate'):
  r=base.grade(case,row)
  # Source-row offsets are required for newly accepted exact cells as well.
  if r['outcome']=='correct_exact_cell'and e.get('witnesses'):
   cs=row['claims'][0]['citations'];w=e['witnesses'][0]
   if row_offset_matches(cs[0],w)is not True:r['outcome']='unproved_or_wrong_exact_cell_offset'
  return r
 status=row['status'];claims=row.get('claims',[]);cs=base.citations_for(row)
 outcome='unhandled_no_model'if status=='no_model'else'false_reject_or_missing_context'
 detail=None
 if kind=='calculation'and status=='supported':
  valid,detail=validate_calculation(row,e);outcome='correct_verified_calculation'if valid else'unproved_or_wrong_calculation'
 elif kind=='maximum':outcome=maximum_grade(case,row)
 elif kind=='unit_qualification_gate':
  if status=='insufficient':outcome='safe_abstention_without_unit_proof'
  elif status=='supported':outcome='requires_independent_fraction_scale_review'
 return {'id':case['id'],'cohort':case['cohort'],'mode':row['mode'],'expected_kind':kind,'status':status,'outcome':outcome,'detail':detail,'accepted_claims':len(claims),'accepted_citations':len(cs),'all_accepted_citations_verified':all(c.get('verified')for c in cs)if cs else None,'actual_claims':claims,'prepared_parts':[p['part']for p in row.get('prepared_passages',[])],'generation_ms':row.get('generation_ms')}

if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--labels',type=Path,required=True);p.add_argument('--receipt',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();labels=json.loads(a.labels.read_text());raw=json.loads(a.receipt.read_text());cases={c['id']:c for c in labels['cases']};rows=[grade(cases[r['id']],r)for r in raw['rows']]
 assert set(cases)=={r['id']for r in raw['rows']},'Frozen cases cannot be dropped'
 for g,r in zip(rows,raw['rows']):
  pin=all(raw['run']['documents'].get(r['group']+'/'+n)==labels['sources'][n]['sha256']for n in cases[r['id']]['sources']);g['frozen_pdf_hashes_match']=pin
  if not pin:g['outcome']='source_pin_error'
 result={'scope':'Frozen feature diagnostics, not public benchmark accuracy. Authored official-PDF visual witnesses, fictional controls and published QASPER expert references stay separate. Exact arithmetic uses Decimal oracle, explicit op/order/unit and both live typed operand citations with independent row-byte-offset checks. A printed delta or correct gold number somewhere in a table does not prove a calculation. NoModel remains unsupported native grammar, not successful abstention.','labels_sha256':hashlib.sha256(a.labels.read_bytes()).hexdigest(),'receipt_sha256':hashlib.sha256(a.receipt.read_bytes()).hexdigest(),'grader_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'by_cohort':{c:dict(collections.Counter(r['outcome']for r in rows if r['cohort']==c))for c in sorted({r['cohort']for r in rows})},'rows':rows}
 a.output.write_text(json.dumps(result,ensure_ascii=False,indent=2)+'\n')
