#!/usr/bin/env python3
"""Offline publisher-style multipart variants; no product imports or model calls."""
import argparse,hashlib,json,shutil
from pathlib import Path
from reportlab.pdfgen import canvas
from reportlab.lib.pagesizes import letter

def rows(vals,start=0):return [['Sensor '+chr(65+start+i),v]for i,v in enumerate(vals)]
def make(path,parts,total=None,unit='Score (points)',end=True,style='normal',**flags):
 total=total if total is not None else sum(len(p['rows'])for p in parts);c=canvas.Canvas(str(path),pagesize=letter,invariant=1);c.setTitle(path.stem)
 for physical,p in enumerate(parts,1):
  ordinal=p.get('ordinal',physical);count=p.get('of',len(parts));column=p.get('column',unit)
  c.setFont('Helvetica-Bold',14);c.drawString(72,748,'Sensor score summary, observation OBS42')
  c.setFont('Helvetica',9);c.drawString(72,730,'Synthetic exact-value record for source interpretation testing.')
  if style=='marker':caption='Table 1. Sensor score summary'+(' (continued).'if physical>1 else'; continued on the next page.')
  elif style=='upper':caption=f'TABLE 1. Sensor score summary, {total} rows total (PART {ordinal} OF {count}).'
  elif style=='plain-end':caption=f'Table 1. Complete {total}-row sensor score summary (Part {ordinal} of {count}).'
  else:caption=f'Table 1. Sensor score summary, {total} rows total (Part {ordinal} of {count}).'
  c.setFont('Helvetica',10);c.drawString(72,700,caption)
  c.setFont('Helvetica-Bold',11);c.drawString(90,671,'Sensor');c.drawCentredString(420,671,column);c.line(72,663,510,663)
  c.setFont('Helvetica',11)
  for i,(label,value)in enumerate(p['rows']):
   y=646-22*i;c.drawString(90,y,label)
   if value is not None:c.drawRightString(447,y,value)
  bottom=646-22*(len(p['rows'])-1)-12;c.line(72,bottom,510,bottom)
  if p.get('orphan'):c.drawRightString(447,613,'1000')
  if p.get('figure'):
   c.setFont('Helvetica',10);c.drawString(72,bottom-30,'Figure 2: Unrelated score illustration, not part of Table 1.')
   c.drawString(90,bottom-49,'Reference');c.drawRightString(447,bottom-49,'10000')
   c.drawString(90,bottom-68,'Support');c.drawRightString(447,bottom-68,'10001')
  c.setFont('Helvetica',10)
  is_last_logical=ordinal==count
  if p.get('end')is not None:terminal=p['end']
  elif is_last_logical and end:terminal='End of Table 1.'if style=='plain-end'else f'End of Table 1 ({total} rows total).'
  else:terminal=None
  if terminal:c.drawString(72,450,terminal)
  if p.get('contradict'):c.drawString(72,430,'Table 1 continues in Part 3 on the next page.')
  c.setFont('Helvetica',9);c.drawString(72,45,f'Physical page {physical}');c.showPage()
 c.save()
if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--output',type=Path,required=True);a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
 base=[{'rows':rows(['1','2','3'])},{'rows':rows(['4','5','6'],3)}]
 variants={
 'late-min':([{'rows':rows(['1','2','3'])},{'rows':rows(['-4','-5','-6'],3)}],{'style':'upper'}),
 'tie-max':([{'rows':rows(['1','9','3'])},{'rows':rows(['9','5','-1'],3)}],{}),
 'tie-min':([{'rows':rows(['-5','0','3'])},{'rows':rows(['2','-5','1'],3)}],{'style':'plain-end'}),
 'scale-ties':([{'rows':rows(['1.2','1.10'])},{'rows':rows(['1.20','-0.5'],2)},{'rows':rows(['1.200','0'],4)}],{}),
 'precise-decimals':([{'rows':rows(['1.00000000000000001','1.00000000000000000'])},{'rows':rows(['1.00000000000000002','0.99999999999999999'],2)}],{}),
 'missing-part':([{'rows':rows(['1','2','3']),'ordinal':1,'of':3},{'rows':rows(['7','8','9'],6),'ordinal':3,'of':3}],{'total':9}),
 'duplicate-part':([{'rows':rows(['1','2','3']),'ordinal':1,'of':2},{'rows':rows(['100','2','3']),'ordinal':1,'of':2},{'rows':rows(['4','5','6'],3),'ordinal':2,'of':2}],{'total':6}),
 'reordered':([{'rows':rows(['4','5','6'],3),'ordinal':2,'of':2},{'rows':rows(['1','2','3']),'ordinal':1,'of':2}],{'total':6}),
 'changed-unit':([{'rows':rows(['1','2','3'])},{'rows':rows(['4','5','6'],3),'column':'Score (ms)'}],{}),
 'changed-metric':([{'rows':rows(['10%','20%','30%']),'column':'Accuracy (%)'},{'rows':rows(['40%','50%','60%'],3),'column':'Precision (%)'}],{}),
 'row-total-mismatch':(base,{'total':7}),
 'numeric-hole':([{'rows':rows(['1','N/A','3'])},{'rows':rows(['4','5','6'],3)}],{}),
 'unassigned-lane':([{'rows':rows(['1',None,'3']),'orphan':True},{'rows':rows(['4','5','6'],3)}],{}),
 'contradictory-end':([{'rows':rows(['1','2','3'])},{'rows':rows(['4','5','6'],3),'contradict':True}],{}),
 'marker-only':(base,{'style':'marker'}),
 'nearby-figure':([{'rows':rows(['1','2','3']),'figure':True},{'rows':rows(['4','5','6'],3)}],{}),
 'mp-source-A-v1':(base,{}),
 'mp-source-B-v1':([{'rows':rows(['100','2','3'])},{'rows':rows(['4','5','6'],3)}],{})}
 for name,(parts,kw)in variants.items():make(a.output/(name+'.pdf'),parts,**kw)
 shutil.copyfile('/tmp/jwm-table-selection-sources-v1/selection-long-v1.pdf',a.output/'selection-long-v1.pdf')
 spec={'origin':'Assistant-authored fictional multipart scope controls, not independently human/expert labeled public benchmarks. Original80-row source preserved byte-for-byte.','files':{f.name:hashlib.sha256(f.read_bytes()).hexdigest()for f in a.output.glob('*.pdf')}}
 (a.output/'sources.json').write_text(json.dumps(spec,indent=2)+'\n');print(len(spec['files']))
