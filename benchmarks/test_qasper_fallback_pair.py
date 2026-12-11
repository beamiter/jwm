import importlib.util,unittest
from pathlib import Path
s=importlib.util.spec_from_file_location('pair',Path(__file__).with_name('audit-qasper-fallback-pair.py'));m=importlib.util.module_from_spec(s);s.loader.exec_module(m)
class Tests(unittest.TestCase):
 def test_frozen_unchanged(self):self.assertEqual(m.hashlib.sha256(m.SCORER.read_bytes()).hexdigest(),m.FROZEN_SHA)
 def test_added_numeric_sensitivity(self):
  for ref,text in [('5','5 %'),('5','- 5'),('.5','-.5')]:self.assertFalse(m.numeric_sensitivity(ref,text))
  for ref,text in [('5','value 5 points'),('5%','value 5%')]:self.assertTrue(m.numeric_sensitivity(ref,text))
 def test_errors_not_abstention(self):self.assertEqual(m.adapt({'status':'invalid_answer'})['status'],'model_error')
 def test_context_order_hash(self):self.assertNotEqual(m.digest(['a','b']),m.digest(['b','a']))
 def test_zero_effect_cluster(self):
  p=[{'paper':'p','baseline':{'x':True},'candidate':{'x':True}}];r=m.cluster_interval(p,'x');self.assertEqual(r['delta'],0);self.assertEqual(r['paper_cluster_percentile95'],[0,0])
if __name__=='__main__':unittest.main()
