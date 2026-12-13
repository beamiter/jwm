"""Independent numerical and source-binding invariants for arithmetic grading."""
import copy,importlib.util,unittest
from pathlib import Path
s=importlib.util.spec_from_file_location('operator_grade',Path(__file__).with_name('score-knowledge-table-operators.py'));g=importlib.util.module_from_spec(s);s.loader.exec_module(g)

class OperatorGrading(unittest.TestCase):
 def setUp(self):
  self.text='Table 1. Voltage gain\nBoard Gain\nFalcon A 10\nFalcon B 30\nFalcon C 30'
  self.ws=[{'source':'paper.pdf','physical_page':1,'table_number':1,'field':{'row':row,'column_path':['Gain']},'value':v}for row,v in [('Falcon B','30'),('Falcon A','10')]]
  self.e={'operation':'difference','result':'20','unit':None,'operands':self.ws}
  self.row={'id':'test','mode':'lexical','status':'supported','claims':[{'text':'30','table_calculation':{'operation':'difference','result':'20','unit':None,'operands':[{'table':1,'field':{'row':w['field']['row'],'column':'Gain'},'value':w['value']}for w in self.ws]},'citations':[self.cite(w)for w in self.ws]}]}
 def cite(self,w):
  marker=w['field']['row']+' '+w['value'];start=self.text.index(marker)+len(w['field']['row'])+1
  return {'path':'paper.pdf','quote':w['value'],'verified':True,'reread_text':self.text,'range':{'start':start,'end':start+len(w['value'])},'part':{'pdf-table':{'page':1,'table':0,'byte_range':{'start':0,'end':len(self.text)}}}}
 def test_two_verified_bound_operands_and_exact_result_pass(self):self.assertTrue(g.validate_calculation(self.row,self.e)[0])
 def test_result_alone_without_calculation_proof_fails(self):
  del self.row['claims'][0]['table_calculation'];self.assertFalse(g.validate_calculation(self.row,self.e)[0])
 def test_wrong_result_wrong_unit_or_operator_fails(self):
  for key,val in [('result','19.999999999'),('unit','percentage-points'),('operation','subtract')]:
   row=copy.deepcopy(self.row);row['claims'][0]['table_calculation'][key]=val;self.assertFalse(g.validate_calculation(row,self.e)[0])
 def test_absolute_difference_can_commute_operands(self):
  c=self.row['claims'][0];c['table_calculation']['operands'].reverse();c['citations'].reverse();self.assertTrue(g.validate_calculation(self.row,self.e)[0])
 def test_subtract_cannot_commute_operands(self):
  self.e['operation']='subtract';c=self.row['claims'][0];c['table_calculation']['operation']='subtract';c['table_calculation']['operands'].reverse();c['citations'].reverse();self.assertFalse(g.validate_calculation(self.row,self.e)[0])
 def test_readback_failure_or_wrong_page_or_table_fails(self):
  row=copy.deepcopy(self.row);row['claims'][0]['citations'][0]['verified']=False;self.assertFalse(g.validate_calculation(row,self.e)[0])
  row=copy.deepcopy(self.row);row['claims'][0]['citations'][0]['part']['pdf-table']['page']=2;self.assertFalse(g.validate_calculation(row,self.e)[0])
  row=copy.deepcopy(self.row);row['claims'][0]['table_calculation']['operands'][0]['table']=2;self.assertFalse(g.validate_calculation(row,self.e)[0])
 def test_repeated_equal_digits_do_not_validate_wrong_row_offset(self):
  w={'source':'paper.pdf','physical_page':1,'table_number':1,'field':{'row':'Falcon C','column_path':['Gain']},'value':'30'}
  good=self.cite(w);self.assertTrue(g.row_offset_matches(good,w))
  bad=copy.deepcopy(good);bad['range']=self.cite(self.ws[0])['range'];self.assertFalse(g.row_offset_matches(bad,w))
 def test_tie_maximum_requires_both_rows_and_numeric_value(self):
  c={'id':'max','cohort':'test','sources':['paper.pdf'],'expected':{'kind':'maximum','result':'30','winner_rows':['Falcon B','Falcon C'],'all_eligible_operands':self.ws+[{'source':'paper.pdf','physical_page':1,'table_number':1,'field':{'row':'Falcon C','column_path':['Gain']},'value':'30'}]}}
  claims=[]
  for row in ['Falcon B','Falcon C']:
   w=next(w for w in c['expected']['all_eligible_operands']if w['field']['row']==row);claims.append({'text':'30','table_field':{'row':row,'column':'Gain'},'citations':[self.cite(w)]})
  r={'status':'supported','claims':claims};self.assertEqual(g.maximum_grade(c,r),'correct_complete_maximum')
  r['claims']=r['claims'][:1];self.assertNotEqual(g.maximum_grade(c,r),'correct_complete_maximum')

if __name__=='__main__':unittest.main()
