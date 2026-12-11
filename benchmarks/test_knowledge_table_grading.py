"""Independent grading invariants: source/field/value mistakes cannot pass."""
import copy
import importlib.util
from pathlib import Path
import unittest

spec=importlib.util.spec_from_file_location('table_grading',Path(__file__).with_name('score-knowledge-table-fixtures.py'))
g=importlib.util.module_from_spec(spec);spec.loader.exec_module(g)

class TableGrading(unittest.TestCase):
 def setUp(self):
  self.case={'id':'test','cohort':'human_adjudicated_official_pdf','sources':['paper.pdf'],'expected':{'kind':'cell','physical_page':5,'row_label':'Logistic Regression','column_path':['A'],'value':'0.674'}}
  self.row={'id':'test','mode':'lexical','status':'supported','claims':[{'text':'0.674','table_field':{'row':'Logistic Regression','column':'A'},'citations':[{'quote':'0.674','path':'paper.pdf','verified':True,'part':{'pdf-table':{'page':5,'table':0,'byte_range':{'start':10,'end':15}}}}]}]}
 def result(self):return g.grade(self.case,self.row)['outcome']
 def test_precise_numeric_field_passes(self):self.assertEqual(self.result(),'correct_exact_cell')
 def test_whole_table_containing_gold_digits_does_not_pass(self):
  self.row['claims'][0]['text']='Classifier P R F A\nLogistic Regression 0.715 0.759 0.736 0.674'
  self.assertNotEqual(self.result(),'correct_exact_cell')
 def test_wrong_column_cannot_pass_matching_number(self):
  self.row['claims'][0]['table_field']['column']='STRENGTH R';self.assertNotEqual(self.result(),'correct_exact_cell')
 def test_wrong_row_cannot_pass_matching_number(self):
  self.row['claims'][0]['table_field']['row']='Linear SVM';self.assertNotEqual(self.result(),'correct_exact_cell')
 def test_expired_or_foreign_or_wrong_page_citation_fails(self):
  original=copy.deepcopy(self.row)
  for key,val in [('verified',False),('path','other.pdf'),('part',{'pdf-table':{'page':6,'table':0}})]:
   self.row=copy.deepcopy(original);self.row['claims'][0]['citations'][0][key]=val;self.assertNotEqual(self.result(),'correct_exact_cell')
 def test_extra_wrong_claim_is_not_hidden_by_one_correct_answer(self):
  extra=copy.deepcopy(self.row['claims'][0]);extra['text']='0.999';self.row['claims'].append(extra);self.assertNotEqual(self.result(),'correct_exact_cell')
 def test_verified_caption_context_can_supplement_typed_value(self):
  self.row['claims'][0]['citations'].append({'quote':'Table 1 accuracy','path':'paper.pdf','verified':True,'part':{'pdf':{'page':5,'byte_range':{'start':0,'end':16}}}})
  self.assertEqual(self.result(),'correct_exact_cell')
  self.row['claims'][0]['citations'][-1]['verified']=False;self.assertNotEqual(self.result(),'correct_exact_cell')
 def test_no_model_is_separate_from_successful_negative_abstention(self):
  self.case['expected']={'kind':'abstain'};self.row['status']='no_model';self.row['claims']=[];self.assertEqual(self.result(),'unhandled_no_model')
  self.row['status']='insufficient';self.assertEqual(self.result(),'correct_abstention')

if __name__=='__main__':unittest.main()
