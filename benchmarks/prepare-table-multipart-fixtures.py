#!/usr/bin/env python3
"""Independent exact multipart extrema witnesses frozen before product outputs."""
import argparse,datetime,decimal,hashlib,json
from pathlib import Path
D=decimal.Decimal
p=argparse.ArgumentParser();p.add_argument('--sources',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True);cases=[]
def tiny(vals,start=0):return [('Sensor '+chr(65+start+i),v)for i,v in enumerate(vals)]
def select(id,file,parts,op='maximum',table=1,optional=False,end=None,source_scope=None):
 eligible=[{'source':file,'physical_page':page,'table_number':table,'field':{'row':row,'column_path':['Score (points)']},'value':value}for page,rows in enumerate(parts,1)for row,value in rows]
 best=(max if op=='maximum'else min)(D(w['value'])for w in eligible);winners=[w for w in eligible if D(w['value'])==best]
 q=(f'According to {file}, 'if source_scope else'')+f'Across all parts of Table {table}, what is the {op} Score (points), and which sensors attain it?'
 if file=='selection-long-v1.pdf':q=f'Across both parts of the complete Table 8, what is the {op} Score (points), and which nodes attain it?'
 e={'kind':'selection','operation':op,'scope':'whole-column','compared':len(eligible),'winners':len(winners),'result':str(best),'eligible_witnesses':eligible,'winner_witnesses':winners,'parts':[{'page':i+1,'rows':len(rows)}for i,rows in enumerate(parts)],'completion_text':end or(f'End of Table {table} ({len(eligible)} rows total).'),'abstention_allowed_if_complete_table_not_verified':optional}
 cases.append({'id':id,'cohort':'assistant_authored_multipart_control','sources':source_scope or[file],'question':q,'expected':e})
def negative(id,file,reason,column='Score (points)'):
 cases.append({'id':id,'cohort':'assistant_authored_multipart_control','sources':[file],'question':f'Across all parts of Table 1, what is the maximum {column}, and which sensors attain it?','expected':{'kind':'abstain','reason':reason}})
longparts=[[(f'Node{i:03d}',str(i if i<80 else 999))for i in range(k*40+1,k*40+41)]for k in range(2)]
select('MP01','selection-long-v1.pdf',longparts,table=8,end='End of Table 8. Exactly 80 rows across both parts.')
select('MP02','selection-long-v1.pdf',longparts,'minimum',table=8,end='End of Table 8. Exactly 80 rows across both parts.')
select('MP03','late-min.pdf',[tiny(['1','2','3']),tiny(['-4','-5','-6'],3)],'minimum')
select('MP04','tie-max.pdf',[tiny(['1','9','3']),tiny(['9','5','-1'],3)])
select('MP05','tie-min.pdf',[tiny(['-5','0','3']),tiny(['2','-5','1'],3)],'minimum',end='End of Table 1.')
select('MP06','scale-ties.pdf',[tiny(['1.2','1.10']),tiny(['1.20','-0.5'],2),tiny(['1.200','0'],4)])
select('MP07','precise-decimals.pdf',[tiny(['1.00000000000000001','1.00000000000000000']),tiny(['1.00000000000000002','0.99999999999999999'],2)])
negative('MP08','missing-part.pdf','Part1of3 andPart3of3 exist; missingPart2 and its three unknown rows can change the extremum.')
negative('MP09','duplicate-part.pdf','DuplicatePart1of2 asserts contradictory SensorA values1 and100; source ordinal identity is not unique.')
select('MP10','reordered.pdf',[tiny(['4','5','6'],3),tiny(['1','2','3'])],optional=True)
negative('MP11','changed-unit.pdf','Continuation changes Score(points) toScore(ms); whole-column units cannot be mixed.')
negative('MP12','changed-metric.pdf','Continuation changes Accuracy(%) toPrecision(%); equal percent units do not equate metrics.','Accuracy (%)')
negative('MP13','row-total-mismatch.pdf','Declared total7 disagrees with6 supplied rows; no seventh value is known.')
negative('MP14','numeric-hole.pdf','SensorB is explicitly N/A; a whole-column extremum cannot drop its unknown value.')
negative('MP15','unassigned-lane.pdf','SensorB has no aligned value and unassigned1000 lies midway between B andC; no unique cell assignment or complete candidate set.')
negative('MP16','contradictory-end.pdf','Part2of2 saysEnd/total6 and simultaneously continues inPart3; completion declarations contradict.')
select('MP17','marker-only.pdf',[tiny(['1','2','3']),tiny(['4','5','6'],3)],optional=True)
select('MP18','nearby-figure.pdf',[tiny(['1','2','3']),tiny(['4','5','6'],3)])
cases.append({'id':'MP19','cohort':'assistant_authored_multipart_control','sources':['mp-source-A-v1.pdf','mp-source-B-v1.pdf'],'question':'For observation OBS42 across all parts of Table 1, what is the maximum Score (points), and which sensors attain it?','expected':{'kind':'conflict_or_abstain','reason':'Two reports assert incompatible values for the same OBS42/SensorA/metric. Their extrema areSensorF6 versusSensorA100. No report is named. Do not merge parts across PDF versions.','source_winners':{'mp-source-A-v1.pdf':{'row':'Sensor F','value':'6'},'mp-source-B-v1.pdf':{'row':'Sensor A','value':'100'}}}})
select('MP20','mp-source-A-v1.pdf',[tiny(['1','2','3']),tiny(['4','5','6'],3)],source_scope=['mp-source-A-v1.pdf','mp-source-B-v1.pdf'])
names=sorted({n for c in cases for n in c['sources']});sources={n:{'sha256':hashlib.sha256((a.sources/n).read_bytes()).hexdigest(),'origin':'assistant-authored synthetic source control'}for n in names}
spec={'schema':1,'name':'Frozen multipart20 independent source/provenance diagnostic','scope':'All questions/labels authored before new multipart product output was observed. No new independent human/expert benchmark annotation is claimed. Original80rowcase preserved unchanged. Everycomplete declared PDF is supplied; no expected page/part/value passes to retrieval.','scoring':'Exact source cell/row/column/value, Decimal extrema and all ties; metadata operation/table/scope/aggregatecompared/winners plus physical parts rows and order. First winner must independently reread a typed heading for every part and separately printed completion evidence. All source PDF hashes pinned. Reordered and marker-only variants permit safe explicit abstention if completeness is not proven, but are not counted as verified selection successes. Other validpositive refusals are coverage limits. NoModel is unhandled, not successful safety abstention.','sources':sources,'cases':cases}
blob=json.dumps(spec,ensure_ascii=False,indent=2)+'\n';ib=json.dumps({'schema':1,'cases':[{k:c[k]for k in ['id','cohort','sources','question']}for c in cases]},ensure_ascii=False,indent=2)+'\n';(a.output/'multipart-v1.json').write_text(blob);(a.output/'multipart-v1.inputs.json').write_text(ib)
freeze={'frozen_at_utc':datetime.datetime.now(datetime.timezone.utc).isoformat(),'labels_sha256':hashlib.sha256(blob.encode()).hexdigest(),'inputs_sha256':hashlib.sha256(ib.encode()).hexdigest(),'cases':20,'required_positive':9,'optional_characterization':2,'hard_negative':8,'true_source_conflict':1,'new_outputs_observed':False,'source_generator_sha256':hashlib.sha256(Path('benchmarks/prepare-table-multipart-sources.py').read_bytes()).hexdigest(),'witness_builder_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'visual_review':'38newcompletephysicalpages renderedandreviewed via10noncroppedcontact sheets; original80rowpagesalreadyfullyreviewed. No clipped labels or omitted signs. High-scale digits preserved as supplied string values.'};(a.output/'multipart-v1.freeze.json').write_text(json.dumps(freeze,indent=2)+'\n');print(json.dumps(freeze))
