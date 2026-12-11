"""Tie, scope, precision and exact-source winner-pointer grading invariants."""
import copy,importlib.util,unittest
from pathlib import Path
s=importlib.util.spec_from_file_location('sel_grade',Path(__file__).with_name('score-knowledge-table-selection.py'));g=importlib.util.module_from_spec(s);s.loader.exec_module(g)
class SelectionGrading(unittest.TestCase):
 def setUp(self):
  self.text='Table 1. Signed gain\nBoard Gain\nFalcon A -5\nFalcon B 0\nFalcon C -5'
  self.w=[{'source':'paper.pdf','physical_page':1,'table_number':1,'field':{'row':r,'column_path':['Gain']},'value':'-5'}for r in ['Falcon A','Falcon C']]
  self.case={'expected':{'kind':'selection','operation':'minimum','scope':'whole-column','compared':3,'winners':2,'winner_witnesses':self.w}}
  meta={'operation':'minimum','scope':'whole-column','compared':3,'winners':2,'table':1};claims=[]
  for w in self.w:
   at=self.text.index(w['field']['row']+' -5')+len(w['field']['row'])+1
   c={'quote':'-5','path':'paper.pdf','verified':True,'reread_text':self.text,'range':{'start':at,'end':at+2},'part':{'pdf-table':{'page':1,'table':0,'byte_range':{'start':0,'end':len(self.text)}}}}
   claims.append({'text':'-5','table_field':{'row':w['field']['row'],'column':'Gain'},'table_selection':copy.deepcopy(meta),'citations':[c]})
  self.row={'status':'supported','claims':claims}
 def result(self):return g.selection_grade(self.case,self.row)[0]
 def test_complete_distinct_ties_pass(self):self.assertEqual(self.result(),'correct_verified_selection')
 def test_missing_tied_winner_fails(self):
  self.row['claims'].pop();self.assertNotEqual(self.result(),'correct_verified_selection')
 def test_same_digit_range_cannot_be_reused_for_other_row(self):
  self.row['claims'][1]['citations'][0]['range']=self.row['claims'][0]['citations'][0]['range'];self.assertNotEqual(self.result(),'correct_verified_selection')
 def test_correct_value_does_not_hide_wrong_scope_count_or_operator(self):
  original=copy.deepcopy(self.row)
  for k,v in [('scope','named-values'),('compared',2),('operation','maximum'),('table',2)]:
   self.row=copy.deepcopy(original)
   for c in self.row['claims']:c['table_selection'][k]=v
   self.assertNotEqual(self.result(),'correct_verified_selection')
 def test_expired_or_foreign_pointer_fails(self):
  self.row['claims'][0]['citations'][0]['verified']=False;self.assertNotEqual(self.result(),'correct_verified_selection')
  self.row['claims'][0]['citations'][0]['verified']=True;self.row['claims'][0]['citations'][0]['path']='other.pdf';self.assertNotEqual(self.result(),'correct_verified_selection')
 def test_source_value_must_be_full_printed_cell(self):
  self.row['claims'][0]['text']='-5.0';self.assertNotEqual(self.result(),'correct_verified_selection')
 def test_tied_value_with_inconsistent_metadata_fails(self):
  self.row['claims'][1]['table_selection']['compared']=4;self.assertNotEqual(self.result(),'correct_verified_selection')
 def test_refusal_is_not_counted_as_verified_selection(self):
  self.row={'status':'insufficient','claims':[]};self.assertEqual(self.result(),'false_reject_or_unhandled_scope')
if __name__=='__main__':unittest.main()
