#!/usr/bin/env python3
"""Fictional calibration tables for exact operator and single-column path controls."""
import argparse,hashlib,json
from pathlib import Path
from reportlab.pdfgen import canvas
from reportlab.lib.pagesizes import letter

TABLES=[
 (1,'Voltage gain measurements for Falcon boards, Trial Base, R7 at 3.3 V','Gain (V/V)',['10','30','30']),
 (2,'Voltage gain measurements for Falcon boards, Trial Missing, R7 at 3.3 V','Gain (V/V)',['10','N/A']),
 (3,'Efficiency measurements for Falcon boards, Trial Base, R7 at 3.3 V','Efficiency (%)',['10%','30%','30%']),
 (4,'Efficiency measurements for Falcon boards, Trial Updated, R7 at 3.3 V','Efficiency (%)',['15%','35%','35%']),
 (5,'Precision measurements for a separate Falcon classification task','Precision (%)',['10%','30%','30%']),
 (6,'Signed voltage gain for Falcon boards, Inverting Trial, R7 at 3.3 V','Gain (V/V)',['-5','0','-5']),
 (7,'Voltage gain for Falcon boards, Fractional Trial, R7 at 3.3 V','Gain (V/V)',['0.80','1.20','1.20'])]

if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--output',type=Path,required=True);a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
 path=a.output/'calibration-records-v1.pdf';c=canvas.Canvas(str(path),pagesize=letter,invariant=1);c.setTitle('Fictional calibration records, revision 1')
 for number,title,column,values in TABLES:
  c.setFont('Helvetica-Bold',15);c.drawString(72,740,'Fictional calibration records, revision 1')
  c.setFont('Helvetica',10);c.drawString(72,718,'Assistant-authored safety fixture. These are not measurements of real devices.')
  c.setFont('Helvetica',10);c.drawString(72,681,f'Table {number}. {title}')
  c.setFont('Helvetica-Bold',11);c.drawString(90,651,'Board');c.drawCentredString(420,651,column);c.line(72,643,500,643)
  c.setFont('Helvetica',11)
  for i,value in enumerate(values):
   y=629-18*i;c.drawString(90,y,'Falcon '+chr(65+i));c.drawRightString(440,y,value)
  c.line(72,616-18*(len(values)-1),500,616-18*(len(values)-1));c.setFont('Helvetica',10)
  c.drawString(72,530,'Only the stated metric and trial are claimed by this table.')
  if 'N/A'in values:c.drawString(72,512,'N/A means that the value is unavailable; it is not zero.')
  c.setFont('Helvetica',9);c.drawString(72,60,f'Physical page {number}');c.showPage()
 c.save();spec={'scope':'Assistant-authored source/path/operator safety controls, not independent scientific measurements or public benchmark labels. One complete supplied PDF has seven physical pages and seven printed table IDs.','file':path.name,'sha256':hashlib.sha256(path.read_bytes()).hexdigest(),'tables':[{'physical_page':n,'table_number':n,'caption':t,'column':col,'rows':[{'row':'Falcon '+chr(65+i),'value':v}for i,v in enumerate(vals)]}for n,t,col,vals in TABLES]}
 (a.output/'source.json').write_text(json.dumps(spec,indent=2)+'\n');print(spec['sha256'])
