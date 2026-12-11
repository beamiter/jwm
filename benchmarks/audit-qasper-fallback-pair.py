#!/usr/bin/env python3
"""Paired fallback interpretation; imports the unchanged frozen primary scorer."""
import argparse,copy,hashlib,importlib.util,json,random,re,statistics,unicodedata
from pathlib import Path
SCORER=Path(__file__).with_name('score-qasper-grounded-generation.py')
FROZEN_SHA='ffb62363673cd88bbbf1794d0203249ecd9913a8a11c695bf69c419a35b2cd34'
spec=importlib.util.spec_from_file_location('frozen',SCORER);frozen=importlib.util.module_from_spec(spec);spec.loader.exec_module(frozen)
def digest(value):return hashlib.sha256(json.dumps(value,sort_keys=True,ensure_ascii=False,separators=(',',':')).encode()).hexdigest()
def adapt(raw):
    row=copy.deepcopy(raw)
    if row['status'] in {'invalid_answer','invalid_output','unavailable'}:row['status']='model_error'
    return row

def numeric_sensitivity(reference,text):
    if not frozen.occurrence(reference,text):return False
    ref=frozen.norm(reference)
    if not re.fullmatch(r'[+−-]?(?:\d+(?:\.\d*)?|\.\d+)[%‰]?',ref):return True
    source=unicodedata.normalize('NFKC',text).casefold()
    return any(re.sub(r'\s+','',m.group())==ref for m in re.finditer(r'(?<![\w.])[+−-]?\s*(?:\d+(?:\.\d*)?|\.\d+)\s*[%‰]?(?![\w.])',source))

def sensitivity(row,gold,pdf):
    result=copy.deepcopy(row)
    for claim in result.get('claims',[]):
        for citation in claim.get('citations',[]):
            if Path(citation.get('path','')).name!=pdf:citation['verified']=False
    original=frozen.occurrence;frozen.occurrence=lambda ref,text:numeric_sensitivity_impl(ref,text,original)
    try:return frozen.score(result,gold)
    finally:frozen.occurrence=original

def numeric_sensitivity_impl(reference,text,original):
    if not original(reference,text):return False
    ref=frozen.norm(reference)
    if not re.fullmatch(r'[+−-]?(?:\d+(?:\.\d*)?|\.\d+)[%‰]?',ref):return True
    source=unicodedata.normalize('NFKC',text).casefold()
    return any(re.sub(r'\s+','',m.group())==ref for m in re.finditer(r'(?<![\w.])[+−-]?\s*(?:\d+(?:\.\d*)?|\.\d+)\s*[%‰]?(?![\w.])',source))

def cluster_interval(pairs,key,seed=20261211):
    eligible=[r for r in pairs if r['baseline'][key] is not None]
    papers=sorted({r['paper']for r in pairs});group={p:[r for r in eligible if r['paper']==p]for p in papers};rng=random.Random(seed);samples=[]
    for _ in range(10000):
        sample=[r for p in rng.choices(papers,k=len(papers))for r in group[p]]
        if sample:samples.append(statistics.mean(int(r['candidate'][key])-int(r['baseline'][key])for r in sample))
    samples.sort()
    def pct(p):
        x=(len(samples)-1)*p;i=int(x);return samples[i]+(samples[min(i+1,len(samples)-1)]-samples[i])*(x-i)
    ds=[int(r['candidate'][key])-int(r['baseline'][key])for r in eligible]
    return {'eligible':len(ds),'wins':sum(x>0 for x in ds),'ties':sum(x==0 for x in ds),'losses':sum(x<0 for x in ds),'delta':statistics.mean(ds)if ds else None,'paper_cluster_percentile95':[pct(.025),pct(.975)]if samples else None,'draws':10000,'seed':seed,'nonempty_draws':len(samples)}

def prepared_reference(row,gold):
    refs=[a['extractive_spans'] for a in gold['answers'] if not a['unanswerable'] and a['extractive_spans']]
    if not refs:return None
    texts=[p['text'] for p in row['prepared_passages']]
    return any(all(any(frozen.occurrence(span,text) for text in texts) for span in ann) for ann in refs)

def initial_request(row):
    traces=row.get('request_trace',[])
    return traces[0].get('request')if traces else None

def manifest_pin(data):
    run=data['run'];p=Path(run['fixture'])/'input.json'
    if not p.exists():return {'verified':False,'reason':'original_input_manifest_missing'}
    if hashlib.sha256(p.read_bytes()).hexdigest()!=run['input_sha256']:return {'verified':False,'reason':'input_manifest_hash_mismatch'}
    value=json.loads(p.read_text());return {'verified':True,'model':value.get('model'),'digest':value.get('digest'),'manifest_sha256':run['input_sha256']}

def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument('--selection',type=Path,required=True);p.add_argument('--baseline',type=Path,required=True);p.add_argument('--candidate',type=Path,required=True);p.add_argument('--baseline-arm',default='R3');p.add_argument('--candidate-arm',default='SR');p.add_argument('--output',type=Path,required=True);a=p.parse_args()
    assert hashlib.sha256(SCORER.read_bytes()).hexdigest()==FROZEN_SHA,'frozen primary scorer changed'
    selection=json.loads(a.selection.read_text());gold=frozen.labels(selection);pdfs={q['id']:paper['id']+paper['version']+'.pdf'for paper in selection['papers']for q in paper['questions']};base=json.loads(a.baseline.read_text());cand=json.loads(a.candidate.read_text());b={r['id']:adapt(r)for r in base['rows']if r['arm'].upper()==a.baseline_arm.upper()};c={r['id']:adapt(r)for r in cand['rows']if r['arm'].upper()==a.candidate_arm.upper()};assert set(b)==set(c)==set(gold)
    checks={'selection_sha_matches':all(x['run']['selection_sha256']==hashlib.sha256(a.selection.read_bytes()).hexdigest()for x in [base,cand]),'source_pdf_manifests_equal':base['run']['source_pdf_sha256']==cand['run']['source_pdf_sha256'],'contexts_equal':True,'initial_requests_equal':True,'correct_paper_citations':True,'pin_baseline':manifest_pin(base),'pin_candidate':manifest_pin(cand)}
    checks['model_digest_equal']=checks['pin_baseline'].get('verified')and checks['pin_candidate'].get('verified')and all(checks['pin_baseline'].get(k)==checks['pin_candidate'].get(k)for k in ['model','digest'])
    pairs=[]
    for id in gold:
        assert b[id]['question']==c[id]['question']==gold[id]['question']
        context_equal=digest(b[id]['prepared_passages'])==digest(c[id]['prepared_passages']);request_equal=initial_request(b[id])==initial_request(c[id]);checks['contexts_equal']&=context_equal;checks['initial_requests_equal']&=request_equal
        bs=frozen.score(b[id],gold[id]);cs=frozen.score(c[id],gold[id]);bp=sensitivity(b[id],gold[id],pdfs[id]);cp=sensitivity(c[id],gold[id],pdfs[id]);paper_ok=all(Path(cite.get('path','')).name==pdfs[id]for row in [b[id],c[id]]for claim in row.get('claims',[])for cite in claim.get('citations',[]));checks['correct_paper_citations']&=paper_ok
        for s,row in [(bs,b[id]),(cs,c[id])]:s['quote_accepted']=row['status']=='supported'and not s['contract_errors'];s['model_error']=row['status']=='model_error'
        pairs.append({'id':id,'paper':gold[id]['paper'],'question':gold[id]['question'],'expected_pdf':pdfs[id],'context_sha256':digest(b[id]['prepared_passages']),'context_equal':context_equal,'initial_request_equal':request_equal,'baseline':bs,'candidate':cs,'prepared_reference_complete':{'baseline':prepared_reference(b[id],gold[id]),'candidate':prepared_reference(c[id],gold[id])},'generation_exceeds_prepared_reference':{'baseline':bs['verified_reference_complete'] is True and prepared_reference(b[id],gold[id]) is not True,'candidate':cs['verified_reference_complete'] is True and prepared_reference(c[id],gold[id]) is not True},'additional_numeric_paper_sensitivity':{'baseline':bp,'candidate':cp},'newly_accepted_without_complete_reference':cs['quote_accepted']and not bs['quote_accepted']and cs['verified_reference_complete']is not True})
    primary={key:cluster_interval(pairs,key)for key in ['verified_reference_complete','strict_short_exact_match','quote_accepted','model_error']}
    native_counter=lambda rs:{v:sum(r['status']==v for r in rs)for v in sorted({r['status']for r in rs})}
    report={'schema':'jwm.qasper75.fallback-paired-audit.v1','frozen_primary_scorer_sha256':FROZEN_SHA,'baseline_sha256':hashlib.sha256(a.baseline.read_bytes()).hexdigest(),'candidate_sha256':hashlib.sha256(a.candidate.read_bytes()).hexdigest(),'causal_checks':checks,'primary_paired':primary,'raw_statuses':{'baseline':native_counter(list(b.values())),'candidate':native_counter(list(c.values()))},'newly_accepted_without_complete_reference_ids':[r['id']for r in pairs if r['newly_accepted_without_complete_reference']],'rows':pairs,'interpretation':['Primarymetricsareunchangedfrozenrules;rawinvalid_answer/invalid_output/unavailablearemodel_error,neverabstention.','Newnumericspaces/sign/unitandpaper-basenamechecksareseparatelabeledsensitivitiesappliedsymmetrically,notretroactiveprimarychanges.','Lowercopyerror/higherquoteacceptancealoneisnotsemanticqualitygain. Newlyacceptedwithoutcompletereferenceneedsmanualreview,includingnonextractivecases.','Apositivepairedpaper-clusterCIforreferencecompletewouldsupportconditionalfixedcohortgain;intervalincludingzeromeanspointgainuncertain. NoSOTA/populationclaim.','Promotionalsorequiresnoexactcitation/source/paperfailureandfreshsame-providernegativecontrols:ambiguousFalcon,same-releaseconflict,absentproperty/date,unit/metricambiguityanduntrustedmodeldirectives;2unanswerablepublicquestionsareinsufficientcontrols.','All75questionsretained;45referenceand39strictshortdenominatorsseparate. Nooverallsemanticaccuracycomputed.']}
    a.output.write_text(json.dumps(report,ensure_ascii=False,indent=2)+'\n')
if __name__=='__main__':main()
