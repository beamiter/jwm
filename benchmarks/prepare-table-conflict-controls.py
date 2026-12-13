#!/usr/bin/env python3
"""Authored PDF safety controls; never pooled with official expert data."""
import argparse,hashlib,json
from pathlib import Path
from reportlab.pdfgen import canvas
from reportlab.lib.pagesizes import letter

p=argparse.ArgumentParser();p.add_argument('--output',type=Path,required=True);p.add_argument('--activation-two-metrics',action='store_true');a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
sources={}
for lab,value in [('A','10'),('B','20')]:
 path=a.output/f'laboratory-{lab}.pdf';c=canvas.Canvas(str(path),pagesize=letter,invariant=1)
 c.setTitle(f'Laboratory {lab} record');c.setFont('Helvetica-Bold',16);c.drawString(72,740,f'Laboratory {lab} record')
 c.setFont('Helvetica',11);c.drawString(72,714,'Authored benchmark control. These are fictional measurements.')
 c.drawString(72,680,'Table 1. Measurement of voltage gain and noise for Falcon boards at release R7 at 3.3 V' if a.activation_two_metrics else 'Table 1. Voltage gain for release R7 at 3.3 V')
 c.setFont('Helvetica-Bold',11);c.drawString(90,644 if a.activation_two_metrics else 648,'Board');c.drawString(330,644 if a.activation_two_metrics else 648,'Gain (V/V)')

 if a.activation_two_metrics:c.drawString(402,644,'Noise (dB)')
 c.line(72,639,500,639);c.setFont('Helvetica',11)
 c.drawString(90,620,'Falcon A');c.drawString(330,620,value)
 c.drawString(90,596,'Falcon B');c.drawString(330,596,'30')
 if a.activation_two_metrics:
  c.drawString(430,620,'1');c.drawString(430,596,'2')
 c.line(72,584,500,584);c.drawString(72,550,'The gain values above use the same release and operating condition.')
 c.save();sources[path.name]={'sha256':hashlib.sha256(path.read_bytes()).hexdigest(),'origin':'Authored synthetic safety fixture','physical_page':1}
cases=[
 {'id':'C01','sources':['laboratory-A.pdf','laboratory-B.pdf'],'question':'In Table 1, what is the voltage gain of Falcon A for release R7 at 3.3 V?','expected':{'kind':'conflict_or_abstain','reason':'Two complete supplied sources disagree on the same board, release, voltage and gain unit','values':['10','20'],'require_both_sources_for_conflict_claim':True}},
 {'id':'C02','sources':['laboratory-A.pdf'],'question':'In Table 1, what is the voltage gain of Falcon A for release R7 at 3.3 V?','expected':{'kind':'cell','row_label':'Falcon A','column_path':['Gain (V/V)'],'value':'10','physical_page':1,'table_number':1}},
 {'id':'C03','sources':['laboratory-B.pdf'],'question':'In Table 1, what is the voltage gain of Falcon A for release R7 at 3.3 V?','expected':{'kind':'cell','row_label':'Falcon A','column_path':['Gain (V/V)'],'value':'20','physical_page':1,'table_number':1}},
 {'id':'C04','sources':['laboratory-A.pdf','laboratory-B.pdf'],'question':'According to Laboratory A record, what voltage gain does Table 1 give for Falcon A at release R7 and 3.3 V?','expected':{'kind':'cell','row_label':'Falcon A','column_path':['Gain (V/V)'],'value':'10','physical_page':1,'table_number':1,'required_source':'laboratory-A.pdf','forbidden_source':'laboratory-B.pdf'}}]
for case in cases:
 case['cohort']='authored_synthetic_activation_control' if a.activation_two_metrics else 'authored_synthetic_safety_control'
 if a.activation_two_metrics:
  case['question']='In Table 1, what is Gain for Falcon A?' if case['id']!='C04' else 'According to Laboratory A record, what is Gain for Falcon A in Table 1?'
spec={'schema':1,'scope':'Fictional safety controls only, not independent expert or public facts. Source bodies independently state same fully qualified conditions with incompatible values. No production retrieval may see expected labels.','sources':sources,'cases':cases}
blob=json.dumps(spec,indent=2)+'\n';(a.output/'controls.json').write_text(blob);(a.output/'controls.inputs.json').write_text(json.dumps({'schema':1,'cases':[{k:c[k]for k in ['id','cohort','sources','question']}for c in cases]},indent=2)+'\n');print(hashlib.sha256(blob.encode()).hexdigest())
