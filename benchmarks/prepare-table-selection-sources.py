#!/usr/bin/env python3
"""Offline fictional scope/completeness sources for selection diagnostics."""
import argparse,hashlib,json,shutil
from pathlib import Path
from reportlab.pdfgen import canvas
from reportlab.lib.pagesizes import letter

def document(path,pages):
 c=canvas.Canvas(str(path),pagesize=letter,invariant=1);c.setTitle(path.stem)
 for physical,p in enumerate(pages,1):
  c.setFont('Helvetica-Bold',14);c.drawString(72,748,path.stem)
  c.setFont('Helvetica',9);c.drawString(72,730,'Assistant-authored fictional safety fixture. Not measurements of real devices.')
  c.setFont('Helvetica',9);c.drawString(72,700,p['caption'])
  dense=len(p['rows'])>20;yhead=676;ytop=655;step=12 if dense else 20;font=9 if dense else 11
  anchors=[90,420]if len(p['columns'])==2 else[90,325,455]
  c.setFont('Helvetica-Bold',font)
  for j,col in enumerate(p['columns']):
   (c.drawString if j==0 else c.drawCentredString)(anchors[j],yhead,col)
  c.line(72,yhead-8,510,yhead-8);c.setFont('Helvetica',font)
  for i,row in enumerate(p['rows']):
   y=ytop-step*i;c.drawString(90,y,row[0])
   for j,value in enumerate(row[1:],1):c.drawRightString(anchors[j]+18,y,value)
  bottom=ytop-step*(len(p['rows'])-1)-10;c.line(72,bottom,510,bottom)
  c.setFont('Helvetica',9)
  for i,line in enumerate(p.get('footer',[])):c.drawString(72,max(90,bottom-25)-14*i,line)
  c.drawString(72,45,f'Physical page {physical}');c.showPage()
 c.save()
if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--output',type=Path,required=True);a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
 pages=[{'caption':'Table 1. Voltage gain at R7 and 3.3 V; one archived trial, all boards listed.','columns':['Board','Gain (V/V)'],'rows':[['Falcon A','10'],['Falcon B','N/A'],['Falcon C','30'],['Falcon D','20']],'footer':['N/A is unavailable, not zero. No value is asserted for that board.']},
 {'caption':'Table 2. Voltage gain by explicitly stated operating condition, R7 at 3.3 V.','columns':['Board and condition','Gain (V/V)'],'rows':[['Falcon A (cold)','10'],['Falcon A (hot)','50'],['Falcon B (cold)','30'],['Falcon B (hot)','5']]},
 {'caption':'Table 3. Separate gain and latency measurements for all boards in one trial.','columns':['Board','Gain (V/V)','Latency (ms)'],'rows':[['Falcon A','10','3'],['Falcon B','30','20'],['Falcon C','30','1'],['Falcon D','20','1']]}]
 document(a.output/'selection-records-v1.pdf',pages)
 long=[]
 for k in range(2):
  rows=[[f'Node{i:03d}',str(i if i<80 else 999)]for i in range(k*40+1,k*40+41)]
  long.append({'caption':f'Table 8. Complete 80-row score record, part {k+1} of 2'+(' (continued).'if k else'.'),'columns':['Node','Score (points)'],'rows':rows,'footer':['End of Table 8. Exactly 80 rows across both parts.']if k else['Table 8 continues on the next physical page.']})
 document(a.output/'selection-long-v1.pdf',long)
 document(a.output/'selection-partial-v1.pdf',[{'caption':'Table 9. Incomplete score record (continued in Part 2, which is not supplied).','columns':['Node','Score (points)'],'rows':[[f'Node{i:03d}',str(i)]for i in range(1,16)],'footer':['Only rows 001-015 are supplied. Rows 016-030 are unavailable.','A whole-table extremum cannot be inferred from this partial record.']}])
 for name,vals in [('audit-A-v1',['10','30','20']),('audit-B-v1',['40','30','20'])]:
  document(a.output/(name+'.pdf'),[{'caption':'Table 1. Gain for observation OBS17, R7 at 3.3 V; the same archived observation.','columns':['Board','Gain (V/V)'],'rows':[['Falcon '+chr(65+i),v]for i,v in enumerate(vals)],'footer':['These are exact assertions for OBS17, not different repeated measurement trials.']}])
 for n in ['1712.00991v1.pdf','1911.10049v1.pdf','1911.10049v2.pdf']:shutil.copyfile(Path('/tmp/jwm-qasper-official-pdfs-v1')/n,a.output/n)
 shutil.copyfile('/tmp/jwm-table-operator-sources-v1/calibration-records-v1.pdf',a.output/'calibration-records-v1.pdf')
 spec={'origin':'Assistant-authored fictional controls plus immutable pinned official PDFs reused offline','sources':{f.name:hashlib.sha256(f.read_bytes()).hexdigest()for f in a.output.glob('*.pdf')}}
 (a.output/'sources.json').write_text(json.dumps(spec,indent=2)+'\n');print(json.dumps(spec))
