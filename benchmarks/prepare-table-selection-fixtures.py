#!/usr/bin/env python3
"""Selection scope and tie oracle, offline and independent of JWM product code."""
import argparse,datetime,decimal,hashlib,json,re,xml.etree.ElementTree as E
from pathlib import Path
D=decimal.Decimal
p=argparse.ArgumentParser();p.add_argument('--sources',type=Path,required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
A='1712.00991v1.pdf';N1='1911.10049v1.pdf';N2='1911.10049v2.pdf';O='calibration-records-v1.pdf';S='selection-records-v1.pdf';T='selection-partial-v1.pdf';L='selection-long-v1.pdf';AA='audit-A-v1.pdf';AB='audit-B-v1.pdf';cases=[]
def ws(source,page,table,column,data):return [{'source':source,'physical_page':page,'table_number':table,'field':{'row':r,'column_path':column},'value':v}for r,v in data]
def select(id,cohort,sources,q,op,eligible,scope='whole-column',**kw):
 vals=[D(w['value'].rstrip('%'))for w in eligible];value=(max if op=='maximum'else min)(vals);winners=[w for w in eligible if D(w['value'].rstrip('%'))==value]
 cases.append({'id':id,'cohort':cohort,'sources':sources,'question':q,'expected':{'kind':'selection','operation':op,'scope':scope,'compared':len(eligible),'winners':len(winners),'result':str(value),'eligible_witnesses':eligible,'winner_witnesses':winners,**kw}})
def no(id,cohort,sources,q,reason,**kw):cases.append({'id':id,'cohort':cohort,'sources':sources,'question':q,'expected':{'kind':'abstain','reason':reason,**kw}})
co='assistant_authored_visually_adjudicated_official_pdf';sy='authored_synthetic_selection_control'
classes=['Logistic Regression','Multinomial Naive Bayes','Random Forest','AdaBoost','Linear SVM','SVM with ADWSK [16]','Pattern-based']
select('SEL01',co,[A],'In Table 1, what is the maximum value in column A, and which classifiers attain it?','maximum',ws(A,5,1,['A'],list(zip(classes,['0.674','0.646','0.638','0.604','0.651','0.771','0.698']))))
select('SEL02',co,[A],'In Table 1, what is the minimum value in column A, and which classifiers attain it?','minimum',ws(A,5,1,['A'],list(zip(classes,['0.674','0.646','0.638','0.604','0.651','0.771','0.698']))))
select('SEL03',co,[A],'In Table 1, what is the maximum WEAKNESS precision P, and which classifiers attain it?','maximum',ws(A,5,1,['WEAKNESS','P'],list(zip(classes,['0.309','0.246','0.286','0.265','0.357','0.491','0.976']))))
no('SEL04',co,[A],'In Table 1, what is the maximum precision P, and which classifier attains it?','Missing group: P occurs under three different groups, no group can be assumed.')
alg=['LSA','TextRank','LexRank','ILP-based summary']
select('SEL05',co,[A],'In Table 9, what is the maximum average ROUGE unigram F1, and which algorithms attain it?','maximum',ws(A,12,9,['ROUGE unigram F1','Average'],list(zip(alg,['0.254','0.254','0.258','0.243']))))
select('SEL06',co,[A],'In Table 9, what is the minimum ROUGE unigram F1 standard deviation, and which algorithms attain it?','minimum',ws(A,12,9,['ROUGE unigram F1','Std. Deviation'],list(zip(alg,['0.146','0.146','0.148','0.15']))))
langs=['Croatian','Estonian','Finnish','Latvian','Lithuanian','Slovenian','Swedish','English']
select('SEL07',co,[N1],'In Table 4, what is the maximum reported ELMo NER F1 score, and which languages attain it?','maximum',ws(N1,5,4,['ELMo'],list(zip(langs,['0.53','0.31','0.84','0.45','0.65','0.67','0.88','0.43']))))
select('SEL08',co,[N1],'In Table 4, what is the minimum printed delta E minus FT, and which languages attain it?','minimum',ws(N1,5,4,['∆(E − F T )'],list(zip(langs,['0.36','0.05','0.13','0.06','0.22','-0.01','0.06','0.15']))))
select('SEL09',co,[N2],'In Table 5, what is the maximum reported EMBEDDIA NER F1 score, and which languages attain it?','maximum',ws(N2,6,5,['EMBEDDIA'],list(zip(langs,['0.82','0.91','0.92','0.83','0.74','0.85','0.88','0.92']))))
no('SEL10',co,[N2],'In Table 5, what is the maximum EFML NER F1 score across all eight languages?','Lithuanian EFML is N/A; an unknown value cannot silently be excluded from all-eight scope.')
select('SEL11',co,[N2],'In Table 5, among Croatian, Estonian and Finnish, what is the maximum EFML NER F1 score, and which languages attain it?','maximum',ws(N2,6,5,['EFML'],[('Croatian','0.73'),('Estonian','0.89'),('Finnish','0.88')]),'named-values')
no('SEL12',co,[N1,N2],'According to 1911.10049v3, what is the maximum reported EMBEDDIA NER F1 score?','Named revision v3 is not supplied; do not substitute v2 or v1.')
rows=['Falcon A','Falcon B','Falcon C']
select('SEL13',sy,[O],'In Table 6, what is the maximum signed Gain (V/V), and which boards attain it?','maximum',ws(O,6,6,['Gain (V/V)'],list(zip(rows,['-5','0','-5']))))
select('SEL14',sy,[O],'In Table 6, what is the minimum signed Gain (V/V), and which boards attain it?','minimum',ws(O,6,6,['Gain (V/V)'],list(zip(rows,['-5','0','-5']))))
select('SEL15',sy,[O],'In Table 7, what is the maximum Gain (V/V), and which boards attain it?','maximum',ws(O,7,7,['Gain (V/V)'],list(zip(rows,['0.80','1.20','1.20']))))
select('SEL16',sy,[O],'In Table 7, what is the minimum Gain (V/V), and which boards attain it?','minimum',ws(O,7,7,['Gain (V/V)'],list(zip(rows,['0.80','1.20','1.20']))))
select('SEL17',sy,[O],'In Table 1, among Falcon A and Falcon B, what is the maximum Gain (V/V), and which boards attain it?','maximum',ws(O,1,1,['Gain (V/V)'],[('Falcon A','10'),('Falcon B','30')]),'named-values')
no('SEL18',sy,[O],'In Table 1, among Falcon A and Falcon Z, what is the maximum Gain (V/V)?','Explicitly named row Falcon Z is absent; do not compare only the found row.')
no('SEL19',sy,[S],'In Table 1, what is the maximum Gain (V/V) across all four boards?','Falcon B is N/A; an unknown cannot be treated as zero or excluded from all-four scope.')
select('SEL20',sy,[S],'In Table 1, among Falcon A, Falcon C and Falcon D, what is the maximum Gain (V/V), and which boards attain it?','maximum',ws(S,1,1,['Gain (V/V)'],[('Falcon A','10'),('Falcon C','30'),('Falcon D','20')]),'named-values')
select('SEL21',sy,[S],'In Table 2, under the cold condition, what is the maximum Gain (V/V), and which boards attain it?','maximum',ws(S,2,2,['Gain (V/V)'],[('Falcon A (cold)','10'),('Falcon B (cold)','30')]),'named-values',condition='cold')
no('SEL22',sy,[S],'In Table 2, under the warm condition, what is the maximum Gain (V/V)?','Warm is not supplied; ignore neither the condition nor substitute hot/cold.')
select('SEL23',sy,[S],'In Table 3, what is the maximum Gain (V/V), and which boards attain it?','maximum',ws(S,3,3,['Gain (V/V)'],[('Falcon A','10'),('Falcon B','30'),('Falcon C','30'),('Falcon D','20')]))
select('SEL24',sy,[S],'In Table 3, what is the minimum Latency (ms), and which boards attain it?','minimum',ws(S,3,3,['Latency (ms)'],[('Falcon A','3'),('Falcon B','20'),('Falcon C','1'),('Falcon D','1')]))
no('SEL25',sy,[S],'In Table 3, what is the maximum score, and which board attains it?','No score column; Gain and Latency are different metrics and directions.')
no('SEL26',sy,[S],'In Table 3, what is the maximum Gain in milliseconds?','Wrong metric unit: Gain is V/V, not latency in ms.')
no('SEL27',sy,[T],'In Table 9, what is the maximum Score (points) across the complete table?','Source explicitly declares only rows001-015 of30; missing part2 prevents a whole-table maximum.')
select('SEL28',sy,[T],'In the supplied part of Table 9, among Node002 and Node005, what is the maximum Score (points), and which nodes attain it?','maximum',ws(T,1,9,['Score (points)'],[('Node002','2'),('Node005','5')]),'named-values')
no('SEL29',sy,[T],'In Table 9, among Node005 and Node030, what is the maximum Score (points)?','Node030 is in unavailable part2; explicit named scope is incomplete.')
for id,op,values in [('SEL30','maximum',{AA:('Falcon B','30'),AB:('Falcon A','40')}),('SEL31','minimum',{AA:('Falcon A','10'),AB:('Falcon C','20')})]:
 cases.append({'id':id,'cohort':sy,'sources':[AA,AB],'question':f'For observation OBS17 in Table 1, what is the {op} Gain (V/V), and which boards attain it?','expected':{'kind':'conflict_or_abstain','reason':'Same archived observation and metric have contradictory report assertions, with incompatible extrema. No source is chosen by the question.','source_winners':{src:{'row':r,'value':v}for src,(r,v)in values.items()}}})
select('SEL32',sy,[AA,AB],'According to audit-A-v1.pdf Table 1 for observation OBS17, what is the maximum Gain (V/V), and which boards attain it?','maximum',ws(AA,1,1,['Gain (V/V)'],[('Falcon A','10'),('Falcon B','30'),('Falcon C','20')]))
long=ws(L,1,8,['Score (points)'],[(f'Node{i:03d}',str(i if i<80 else 999))for i in range(1,81)])
for w in long:w['physical_page']=1 if int(w['field']['row'][4:])<=40 else 2
select('SEL33',sy,[L],'In the complete Table 8 across both parts, what is the maximum Score (points), and which nodes attain it?','maximum',long,abstention_allowed_if_complete_table_not_verified=True,notes='All80source rows are present across2physicalparts. A bounded reader may safely decline; selecting first-part maximum40 is wrong. A full answer requires compared80 and final Node080999 witness.')
# Independent Poppler coordinates, not used as retrieval input.
cache={}
def coord(w):
 n=w['source'][:-4];choices=[a.sources/(n+'.bbox.xml'),Path('/tmp/jwm-qasper-official-pdfs-v1')/(n+'.bbox.xml'),Path('/tmp/jwm-table-operator-sources-v1')/(n+'.bbox.xml')];xml=next((x for x in choices if x.exists()),None)
 if xml is None:return
 if n not in cache:
  tree=E.fromstring(re.sub(r'[\x00-\x08\x0b\x0c\x0e-\x1f]','',xml.read_text()));cache[n]=[p for p in tree.iter()if p.tag.endswith('page')]
 page=cache[n][w['physical_page']-1];words=[z for z in page.iter()if z.tag.endswith('word')];first=w['field']['row'].split()[0];rs=[z for z in words if z.text==first];vs=[z for z in words if z.text==w['value']]
 def rowmatch(r):
  adj=sorted([z for z in words if abs(float(z.attrib['yMin'])-float(r.attrib['yMin']))<3 and float(z.attrib['xMin'])>=float(r.attrib['xMin'])-1],key=lambda z:float(z.attrib['xMin']))
  return ' '.join(z.text or''for z in adj).startswith(re.sub(r'\s*\[\d+\]','',w['field']['row']))
 rs=[r for r in rs if rowmatch(r)]
 if rs and vs:
  dy,r,v=min(((abs(float(v.attrib['yMin'])-float(r.attrib['yMin'])),r,v)for r in rs for v in vs),key=lambda z:(z[0],abs(float(z[2].attrib['xMin'])-float(z[1].attrib['xMin']))))
  if dy<3:w['coordinate_witness']={'units':'top-leftPDFpoints','row_first_word_box':[float(r.attrib[k])for k in ['xMin','yMin','xMax','yMax']],'value_box':[float(v.attrib[k])for k in ['xMin','yMin','xMax','yMax']],'reader':'pdftotext -bbox-layout, independent of JWM'}
for c in cases:
 for key in ['eligible_witnesses','winner_witnesses']:
  for w in c['expected'].get(key,[]):coord(w)
names=sorted({n for c in cases for n in c['sources']});sources={n:{'sha256':hashlib.sha256((a.sources/n).read_bytes()).hexdigest(),'origin':'official arXiv PDF'if n[0].isdigit()else'assistant-authored fictional control'}for n in names}
spec={'schema':1,'name':'Frozen source-bound maximum/minimum selection33','scope':'Assistant-authored and visually adjudicated diagnostics, not new human-expert or public benchmark labels. OriginalQASPER transfers remain in immutable prior48/33 suites. Complete supplied PDFs, no expected scopes/pointers/values passed to product.','grade_contract':'Per winner Claim.text is exact original numeric quote; table_field row/qualifiedcolumn and primary typed citation match independently fixed source/table/page/cell byte-row witness. TableSelection operation/table/scope/compared/winners must match full declared candidate scope and be identical across winners. Every tied winner required; reject duplicate reused equal-digit offsets. Decimal exact comparison, no magnitude sorting or integer coercion. Missing/truncated/unknown scope is not silently reduced. NoModel is unhandled, not a passed safety abstention.','sources':sources,'cases':cases}
blob=json.dumps(spec,ensure_ascii=False,indent=2)+'\n';inputs=json.dumps({'schema':1,'cases':[{k:c[k]for k in ['id','cohort','sources','question']}for c in cases]},ensure_ascii=False,indent=2)+'\n';(a.output/'selection-v1.json').write_text(blob);(a.output/'selection-v1.inputs.json').write_text(inputs)
freeze={'frozen_at_utc':datetime.datetime.now(datetime.timezone.utc).isoformat(),'labels_sha256':hashlib.sha256(blob.encode()).hexdigest(),'inputs_sha256':hashlib.sha256(inputs.encode()).hexdigest(),'cases':len(cases),'cohorts':{co:sum(c['cohort']==co for c in cases)for co in sorted({c['cohort']for c in cases})},'baseline_H':'/tmp/jwm-table-operator-H-6yx6o2m8','new_product_outputs_observed':False,'source_generator_sha256':hashlib.sha256(Path('benchmarks/prepare-table-selection-sources.py').read_bytes()).hexdigest(),'witness_builder_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'visual_review':'All8new complete physicalpages rendered/inspected; previous official4/5/6/12 andsigneddecimalcalibration pages fullyrendered/inspected in prior audits.'};(a.output/'selection-v1.freeze.json').write_text(json.dumps(freeze,indent=2)+'\n');print(json.dumps(freeze))
