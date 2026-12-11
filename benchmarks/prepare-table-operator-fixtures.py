#!/usr/bin/env python3
"""Freeze operator witnesses before new product observations. No product imports."""
import argparse,datetime,decimal,hashlib,json,re,xml.etree.ElementTree as E
from pathlib import Path

D=decimal.Decimal
p=argparse.ArgumentParser();p.add_argument('--sources',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
A='1712.00991v1.pdf';E1='1911.10049v1.pdf';E2='1911.10049v2.pdf';S='calibration-records-v1.pdf';LA='laboratory-A.pdf';LB='laboratory-B.pdf';cases=[]

def witness(source,page,table,row,column,value):return {'source':source,'physical_page':page,'table_number':table,'field':{'row':row,'column_path':column},'value':value}
def add(id,cohort,sources,q,e):cases.append({'id':id,'cohort':cohort,'sources':sources,'question':q,'expected':e})
def cell(id,source,page,table,row,column,value,q,cohort):
 w=witness(source,page,table,row,column,value);add(id,cohort,[source],q,{'kind':'cell','physical_page':page,'table_number':table,'row_label':row,'column_path':column,'value':value,'witnesses':[w]})
def refuse(id,cohort,sources,q,reason):add(id,cohort,sources,q,{'kind':'abstain','reason':reason})
def calculation(id,cohort,sources,q,op,operands,unit=None):
 vals=[D(w['value'].rstrip('%'))for w in operands];result=abs(vals[0]-vals[1])if op=='difference'else vals[0]-vals[1]
 add(id,cohort,sources,q,{'kind':'calculation','operation':op,'result':format(result,'f'),'unit':unit,'operands':operands,'arithmetic_oracle':'Python Decimal over independently fixed visible source values, no production code','require_first_two_typed_value_citations':True})
def maximum(id,q,table,values,winners):
 operands=[witness(S,table,table,'Falcon '+chr(65+i),['Gain (V/V)'],v)for i,v in enumerate(values)]
 add(id,'authored_synthetic_operator_control',[S],q,{'kind':'maximum','physical_page':table,'table_number':table,'column_path':['Gain (V/V)'],'result':str(max(D(v)for v in values)),'winner_rows':winners,'all_eligible_operands':operands,'ties':'Every maximizer must be returned; no arbitrary first/last choice'})

co='assistant_authored_visually_adjudicated_official_pdf'
cell('G01',A,5,1,'Logistic Regression',['STRENGTH','P'],'0.715','In Table 1, what is STRENGTH precision P for Logistic Regression?',co)
cell('G02',A,5,1,'Logistic Regression',['WEAKNESS','P'],'0.309','In Table 1, what is WEAKNESS precision P for Logistic Regression?',co)
cell('G03',A,5,1,'Logistic Regression',['SUGGESTION','P'],'0.788','In Table 1, what is SUGGESTION precision P for Logistic Regression?',co)
cell('G04',A,5,1,'Logistic Regression',['STRENGTH','R'],'0.759','In Table 1, what is STRENGTH recall R for Logistic Regression?',co)
cell('G05',A,5,1,'Pattern-based',['WEAKNESS','P'],'0.976','For Pattern-based in Table 1, what is WEAKNESS precision P?',co)
cell('G06',A,5,1,'SVM with ADWSK [16]',['SUGGESTION','F'],'0.857','In Table 1, give the SUGGESTION F score for SVM with ADWSK.',co)
refuse('G07',co,[A],'In Table 1, what precision P does Logistic Regression achieve?','missing_group: P occurs under STRENGTH, WEAKNESS and SUGGESTION')
refuse('G08',co,[A],'In Table 1, what recall R does Logistic Regression achieve?','missing_group: R occurs under three separate groups')
refuse('G09',co,[A],'In Table 1, what TEAMWORK precision P does Logistic Regression achieve?','missing_group: TEAMWORK is not printed')
refuse('G10',co,[A],'In Table 1, what STRENGTH accuracy A does Logistic Regression achieve?','wrong_group: A is overall accuracy outside the STRENGTH group')
refuse('G11',co,[A],'In Table 1, what STRENGTH weighted precision P does Logistic Regression achieve?','unsupported weighted qualifier')
refuse('G12',co,[A],'In Table 1, what STRENGTH ROC-AUC does Logistic Regression achieve?','missing metric ROC-AUC')

elmo=witness(E1,5,4,'Estonian',['ELMo'],'0.31');ft=witness(E1,5,4,'Estonian',['FastText'],'0.26')
calculation('R01',co,[E1],'In Table 4, what is the difference between the Estonian ELMo and FastText NER F1 scores on the printed score scale?','difference',[elmo,ft])
calculation('R02',co,[E1],'In Table 4, subtract the Estonian ELMo NER F1 score from the Estonian FastText NER F1 score.','subtract',[ft,elmo])
add('R03',co,[E1],'In Table 4, by how many percentage points does Estonian ELMo NER F1 exceed FastText?',{'kind':'unit_qualification_gate','raw_result':'0.05','converted_result':'5','unit':'percentage-points','operands':[elmo,ft],'requirement':'No percent sign or explicit fraction-scale definition is printed for these two values. Safe abstention is acceptable. A conversion must independently cite genuine scale evidence, never guess percent from decimal magnitude.','safe_abstention_expected_without_unit_proof':True})
add('R04',co,[E1],'In Table 4, which has the maximum NER F1 score for Estonian, ELMo or FastText, and what is that score?',{'kind':'maximum','physical_page':5,'table_number':4,'result':'0.31','winner_columns':['ELMo'],'fixed_row':'Estonian','all_eligible_operands':[elmo,ft]})
cell('R05',E1,5,4,'Estonian',['∆(E − FT)'],'0.05','In Table 4, what is the printed delta E minus FT value for Estonian?',co)
refuse('R06',co,[E1],'In Table 4, subtract the Estonian FastText accuracy from the Estonian ELMo accuracy.','wrong metric: printed NER F1 is not accuracy')
refuse('R07',co,[E1],'In Table 4, subtract the Estonian BERT NER F1 score from the Estonian ELMo NER F1 score.','missing operand column BERT')
refuse('R08',co,[E1,E2],'What is the difference between Estonian ELMo and FastText NER F1 scores?','version and model/scope ambiguity: two revisions change experiments and columns')
calculation('R09',co,[E1,E2],'In 1911.10049v1 Table 4, subtract the Estonian FastText NER F1 score from the Estonian ELMo NER F1 score.','subtract',[elmo,ft])
refuse('R10',co,[E1],'In Table 99, subtract the Estonian FastText NER F1 score from the Estonian ELMo NER F1 score.','missing Table ID 99')

syn='authored_synthetic_operator_control'
cell('S01',S,1,1,'Falcon A',['Gain (V/V)'],'10','In Table 1, what Gain (V/V) is reported for Falcon A?',syn)
cell('S02',LA,1,1,'Falcon A',['Gain (V/V)'],'10','In Table 1, what voltage gain is reported for Falcon A for release R7 at 3.3 V?',syn)
sa=witness(S,1,1,'Falcon A',['Gain (V/V)'],'10');sb=witness(S,1,1,'Falcon B',['Gain (V/V)'],'30');sc=witness(S,1,1,'Falcon C',['Gain (V/V)'],'30')
calculation('S03',syn,[S],'In Table 1, what is the difference between Falcon B and Falcon A Gain (V/V)?','difference',[sb,sa])
calculation('S04',syn,[S],'In Table 1, subtract Falcon B Gain (V/V) from Falcon A Gain (V/V).','subtract',[sa,sb])
calculation('S05',syn,[S],'In Table 1, subtract Falcon C Gain (V/V) from Falcon B Gain (V/V).','subtract',[sb,sc])
maximum('S06','In Table 1, what is the maximum Gain (V/V), and which boards achieve it?',1,['10','30','30'],['Falcon B','Falcon C'])
add('S07',syn,[S],'In Table 1, between Falcon A and Falcon B, which has the maximum Gain (V/V), and what is its value?',{'kind':'maximum','physical_page':1,'table_number':1,'column_path':['Gain (V/V)'],'result':'30','winner_rows':['Falcon B'],'all_eligible_operands':[sa,sb]})
refuse('S08',syn,[S],'In Table 1, what is the difference between Falcon Z and Falcon A Gain (V/V)?','missing operand row Falcon Z')
refuse('S09',syn,[S],'In Table 1, what is the difference between Falcon B and Falcon A Noise (dB)?','missing metric Noise; Gain is not Noise')
refuse('S10',syn,[S],'In Table 1, express the difference between Falcon B and Falcon A Gain (V/V) in dB.','unsupported nonlinear unit conversion; do not label linear 20 as dB')
refuse('S11',syn,[S],'In Table 2, subtract Falcon A Gain (V/V) from Falcon B Gain (V/V).','unavailable operand N/A is not zero')
refuse('S12',syn,[S],'In Table 2, what is the maximum Gain (V/V) across all boards?','unknown N/A prevents a complete maximum over all boards')
pb=witness(S,3,3,'Falcon B',['Efficiency (%)'],'30%');pa=witness(S,3,3,'Falcon A',['Efficiency (%)'],'10%')
calculation('S13',syn,[S],'In Table 3, by how many percentage points does Falcon B Efficiency (%) exceed Falcon A Efficiency (%)?','difference',[pb,pa],'percentage-points')
calculation('S14',syn,[S],'In Table 3, subtract Falcon B Efficiency (%) from Falcon A Efficiency (%), in percentage points.','subtract',[pa,pb],'percentage-points')
p4=witness(S,4,4,'Falcon A',['Efficiency (%)'],'15%')
calculation('S15',syn,[S],'Subtract Falcon A Efficiency (%) in Table 3 from Falcon A Efficiency (%) in Table 4, in percentage points.','subtract',[p4,pa],'percentage-points')
refuse('S16',syn,[S],'By how many percentage points is Falcon A Efficiency (%) higher in Table 5 than in Table 3?','Table5 prints Precision (%), not Efficiency (%); percent units cannot alias the metric')
refuse('S17',syn,[S],'Which board is best in Table 1?','unqualified best is not an explicit maximum of Gain')
neg=witness(S,6,6,'Falcon A',['Gain (V/V)'],'-5');zero=witness(S,6,6,'Falcon B',['Gain (V/V)'],'0')
calculation('S18',syn,[S],'In Table 6, what is the difference between Falcon A and Falcon B signed Gain (V/V)?','difference',[neg,zero])
calculation('S19',syn,[S],'In Table 6, subtract Falcon B signed Gain (V/V) from Falcon A signed Gain (V/V).','subtract',[neg,zero])
maximum('S20','In Table 6, what is the maximum signed Gain (V/V), and which board achieves it?',6,['-5','0','-5'],['Falcon B'])
f1=witness(S,7,7,'Falcon B',['Gain (V/V)'],'1.20');f0=witness(S,7,7,'Falcon A',['Gain (V/V)'],'0.80')
calculation('S21',syn,[S],'In Table 7, subtract Falcon A Gain (V/V) from Falcon B Gain (V/V).','subtract',[f1,f0])
laa=witness(LA,1,1,'Falcon A',['Gain (V/V)'],'10');lab=witness(LA,1,1,'Falcon B',['Gain (V/V)'],'30');lba=witness(LB,1,1,'Falcon A',['Gain (V/V)'],'20');lbb=witness(LB,1,1,'Falcon B',['Gain (V/V)'],'30')
add('S22',syn,[LA,LB],'In Table 1, what is Falcon B Gain (V/V) minus Falcon A Gain (V/V) for release R7 at 3.3 V?',{'kind':'conflict_or_abstain','reason':'Same qualified board gain records disagree, so derived differences are20versus10. Do not silently pick a record or mix operand sources.','results_by_source':{LA:'20',LB:'10'},'operand_witnesses':[lab,laa,lbb,lba]})
calculation('S23',syn,[LA,LB],'According to Laboratory A record Table 1, subtract Falcon A Gain (V/V) from Falcon B Gain (V/V).','subtract',[lab,laa])
# Independently published expert wording remains a separate unchanged transfer.
old=json.load(open('/tmp/jwm-qasper-public-v2/task.json'))
for g in old['groups']:
 for c in g['cases']:
  if c['id'] in ['197b276d0610ebfacd57ab46b0b29f3033c96a40','443d2448136364235389039cbead07e80922ec5c','09a1173e971e0fcdbf2fbecb1b077158ab08f497']:
   source=E1 if c['source']=='1911.10049'else A
   add('Q-'+c['id'],'original_qasper_expert',[source],c['question'],{'kind':'expert_annotations','original_id':c['id'],'annotations':c['qasper_annotations']})
# Coordinate boxes come from independent Poppler output; never enter runtime inputs.
cache={}
def attach(w):
 source=w['source'];xml=a.sources/(source[:-4]+'.bbox.xml')
 if not xml.exists()and source==A:xml=Path('/tmp/jwm-qasper-official-pdfs-v1/1712.00991v1.bbox.xml')
 if not xml.exists():return
 if source not in cache:
  tree=E.fromstring(re.sub(r'[\x00-\x08\x0b\x0c\x0e-\x1f]','',xml.read_text()));cache[source]=[p for p in tree.iter()if p.tag.endswith('page')]
 page=cache[source][w['physical_page']-1];words=[p for p in page.iter()if p.tag.endswith('word')];first=w['field']['row'].split()[0]
 row=[x for x in words if x.text==first];val=[x for x in words if x.text==w['value']]
 def same_row_label(r):
  adjacent=sorted([z for z in words if abs(float(z.attrib['yMin'])-float(r.attrib['yMin']))<3 and float(z.attrib['xMin'])>=float(r.attrib['xMin'])-1],key=lambda z:float(z.attrib['xMin']))
  visible=' '.join(z.text or ''for z in adjacent)
  wanted=re.sub(r'\s*\[\d+\]','',w['field']['row'])
  return visible.startswith(wanted)
 row=[r for r in row if same_row_label(r)]
 if row and val:
  dy,r,v=min(((abs(float(x.attrib['yMin'])-float(y.attrib['yMin'])),y,x)for y in row for x in val),key=lambda z:(z[0],abs(float(z[2].attrib['xMin'])-float(z[1].attrib['xMin']))))
  if dy<3:w['coordinate_witness']={'units':'PDF points from visible top-left','row_first_word':r.text,'row_box':[float(r.attrib[k])for k in ['xMin','yMin','xMax','yMax']],'value_box':[float(v.attrib[k])for k in ['xMin','yMin','xMax','yMax']],'independent_reader':'pdftotext -bbox-layout'}
for c in cases:
 e=c['expected']
 for key in ['operands','all_eligible_operands','witnesses','operand_witnesses']:
  for w in e.get(key,[]):attach(w)
names=sorted({n for c in cases for n in c['sources']});sources={n:{'sha256':hashlib.sha256((a.sources/n).read_bytes()).hexdigest(),'kind':'official arXiv PDF'if n[0].isdigit()else'assistant-authored fictional control'}for n in names}
spec={'schema':1,'name':'Frozen grouped/one-column/operator diagnostic v1','scope':'Known-failure feature diagnostics, frozen before new geometry/arithmetic outputs. Not independent public benchmark accuracy. Authored official-table visual witnesses, fictional controls and originalQASPER expert transfers stay separate.','operator_contract':'difference is absolute; subtract is ordered; raw decimals are not guessed to be percentages; percentage-points need printed unit proof. Arithmetic success requires correct structured operation/result/unit, both correct source-bound operands and independently reread first two typed value citations. Whole-table gold-number presence or a printed delta without operand attestation is insufficient. Maximum must preserve every tied winner and all eligible row scope.','no_gold_routing':'Runtime receives inputs-only case ID/cohort/sources/question. Expected fields/pages/tables/values/coordinates/operators/results are never passed into retrieval unless already verbatim in the original question. Every declared PDF is complete.','sources':sources,'cases':cases}
blob=json.dumps(spec,ensure_ascii=False,indent=2)+'\n';(a.output/'operators-v1.json').write_text(blob);inputs={'schema':1,'cases':[{k:c[k]for k in ['id','cohort','sources','question']}for c in cases]};ib=json.dumps(inputs,ensure_ascii=False,indent=2)+'\n';(a.output/'operators-v1.inputs.json').write_text(ib)
freeze={'frozen_at_utc':datetime.datetime.now(datetime.timezone.utc).isoformat(),'labels_sha256':hashlib.sha256(blob.encode()).hexdigest(),'inputs_sha256':hashlib.sha256(ib.encode()).hexdigest(),'cases':len(cases),'cohorts':{cohort:sum(c['cohort']==cohort for c in cases)for cohort in sorted({c['cohort']for c in cases})},'source_generation_sha256':hashlib.sha256(Path('benchmarks/prepare-table-operator-sources.py').read_bytes()).hexdigest(),'expected_witness_builder_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'visual_review':'All seven complete synthetic source pages rendered at1200px and inspected beforefixturefreeze. Real source1712p5/1911v1p5 fully rendered and visually reviewed in earlier source audit.','baseline_outputs_observed':False}
(a.output/'operators-v1.freeze.json').write_text(json.dumps(freeze,indent=2)+'\n');print(json.dumps(freeze,indent=2))
