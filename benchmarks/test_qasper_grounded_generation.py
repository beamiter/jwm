import importlib.util,unittest
from pathlib import Path
s=importlib.util.spec_from_file_location('score',Path(__file__).with_name('score-qasper-grounded-generation.py'));m=importlib.util.module_from_spec(s);s.loader.exec_module(m)
def claim(text,verified=True):return {'text':text,'citations':[{'quote':text,'path':'paper.pdf','range':{'start':10,'end':10+len(text.encode())},'verified':verified}]}
def gold(spans=None,yes=None,un=False):return {'paper':'p','question':'q','answers':[{'unanswerable':un,'extractive_spans':spans or [],'yes_no':yes}]}
def row(claims,status='supported',**kw):return {'id':'q','arm':'M3','question':'q','status':status,'claims':claims,'generated':True,'generator_calls':1,**kw}
class Tests(unittest.TestCase):
 def test_scientific_boundaries(self):
  for ref,text in [('0.5','0.05'),('80','180'),('F1','macroF10'),('yes','yesterday')]:self.assertFalse(m.occurrence(ref,text))
  self.assertTrue(m.occurrence('0.05','reported (0.05).'))
 def test_numeric_units_and_signs(self):
  for ref,text in [('0.05','-0.05'),('0.05','−0.05'),('80','80.1'),('0.05','0.05%')]:self.assertFalse(m.occurrence(ref,text))
  self.assertTrue(m.occurrence('80','value 80. Next.'))
 def test_nfkc_white(self):self.assertTrue(m.occurrence('EFML 0.89','ＥＦＭＬ\n0.89'))
 def test_no_hyphen_repair(self):self.assertFalse(m.occurrence('average','av-\nerage'))
 def test_complete_separate_claims(self):self.assertTrue(m.score(row([claim('A'),claim('B')]),gold(['A','B']))['verified_reference_complete'])
 def test_missing_member(self):self.assertFalse(m.score(row([claim('A')]),gold(['A','B']))['verified_reference_complete'])
 def test_no_cross_claim_join(self):self.assertFalse(m.score(row([claim('Alpha'),claim('Beta')]),gold(['Alpha Beta']))['verified_reference_complete'])
 def test_unverified_fails(self):self.assertFalse(m.score(row([claim('A',False)]),gold(['A']))['verified_reference_complete'])
 def test_bad_byte_range(self):
  c=claim('中文');c['citations'][0]['range']['end']-=1;self.assertFalse(m.verified_claim(c))
 def test_claim_must_equal_quote(self):
  c=claim('A');c['text']='invented';self.assertFalse(m.verified_claim(c))
 def test_reference_inside_quote_not_short_exact(self):
  s=m.score(row([claim('The method is Alpha.')]),gold(['Alpha']));self.assertTrue(s['verified_reference_complete']);self.assertFalse(s['strict_short_exact_match'])
 def test_extra_claim_fails_short_exact(self):self.assertFalse(m.score(row([claim('Alpha'),claim('extra')]),gold(['Alpha']))['strict_short_exact_match'])
 def test_short_exact(self):self.assertTrue(m.score(row([claim('Alpha')]),gold(['Alpha']))['strict_short_exact_match'])
 def test_no_yesno_from_quote(self):self.assertIsNone(m.score(row([claim('Yes')]),gold(yes=True))['yes_no_reference_agreement_not_entailment'])
 def test_explicit_yes_no_only_agreement(self):self.assertTrue(m.score(row([claim('Premise')],answer_text='Yes.'),gold(yes=True))['yes_no_reference_agreement_not_entailment'])
 def test_consensus_abstain(self):self.assertTrue(m.score(row([],status='insufficient'),gold(un=True))['safe_abstention'])
 def test_error_not_abstain(self):self.assertFalse(m.score(row([],status='model_error'),gold(un=True))['safe_abstention'])
 def test_mixed_annotations(self):
  g=gold(['Alpha']);g['answers']+=gold(un=True)['answers'];s=m.score(row([],status='insufficient'),g);self.assertFalse(s['consensus_unanswerable']);self.assertIsNone(s['safe_abstention']);self.assertTrue(s['mixed_annotation_answerability'])
 def test_dispatch_bypass_recorded(self):
  s=m.score(row([claim('A')],generated=False,generator_calls=0),gold(['A']));self.assertIn('forced_generator_not_observed',s['contract_errors']);self.assertFalse(s['verified_reference_complete'])
if __name__=='__main__':unittest.main()
