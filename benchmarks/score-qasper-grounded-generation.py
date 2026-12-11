#!/usr/bin/env python3
"""Frozen conservative reference/citation diagnostics; not semantic QA accuracy."""
import argparse,collections,hashlib,json,re,unicodedata
from pathlib import Path
ARMS={'M3','R3','BM25'}
STATUSES={'supported','insufficient','conflicting','no_evidence','model_error','source_mismatch'}
def norm(text):
    return ' '.join(unicodedata.normalize('NFKC',text).casefold().split())
def occurrence(reference,text):
    needle=norm(reference);hay=norm(text)
    if not needle:return False
    start=hay.find(needle)
    while start>=0:
        end=start+len(needle)
        left_ok=not needle[0].isalnum() or start==0 or not hay[start-1].isalnum()
        right_ok=not needle[-1].isalnum() or end==len(hay) or not hay[end].isalnum()
        if needle[0].isdigit() and start and hay[start-1] in '.+-−':left_ok=False
        if needle[-1].isdigit() and end<len(hay) and (hay[end] in '%‰' or (hay[end]=='.' and end+1<len(hay) and hay[end+1].isdigit())):right_ok=False
        if left_ok and right_ok:return True
        start=hay.find(needle,start+1)
    return False
def short(reference):
    return bool(norm(reference)) and len(reference.encode())<=120 and len(reference.split())<=16

def verified_claim(claim):
    cites=claim.get('citations',[]);text=claim.get('text','')
    if not text or not cites:return False
    for cite in cites:
        quote=cite.get('quote','');ran=cite.get('range',{})
        if cite.get('verified') is not True or cite.get('verify_error') or not quote or len(quote.encode())>600:return False
        if not isinstance(ran.get('start'),int) or not isinstance(ran.get('end'),int) or ran['start']<0 or ran['end']-ran['start']!=len(quote.encode()):return False
        if not cite.get('path'):return False
    return text==cites[0]['quote']
def labels(selection):
    result={}
    for paper in selection['papers']:
        for q in paper['questions']:
            assert q['id'] not in result
            result[q['id']]={'paper':paper['id'],'question':q['question'],'answers':[a['answer'] for a in q['annotations']]}
    assert len(result)==75
    return result

def score(row,gold):
    assert row['status'] in STATUSES
    assert row['question']==gold['question']
    status=row['status'];claims=row.get('claims',[]);proofs=[verified_claim(c) for c in claims]
    native_ok=bool(claims) and all(proofs)
    calls=row.get('generator_calls',0);calls=len(calls) if isinstance(calls,list) else calls
    forced=row.get('generated') is True and isinstance(calls,int) and calls>=1
    accepted=status=='supported' and native_ok and forced
    answers=gold['answers'];answerable=[a for a in answers if not a['unanswerable']]
    refs=[a['extractive_spans'] for a in answerable if a['extractive_spans']]
    texts=[c['text'] for c,ok in zip(claims,proofs) if ok]
    fractions=[sum(any(occurrence(s,t) for t in texts) for s in a)/len(a) for a in refs]
    complete=accepted and any(x==1 for x in fractions) if refs else None
    short_refs=[a for a in refs if all(short(s) for s in a)]
    # Exact quote-only output units must equal a complete short annotation:
    # no answer-bearing substring buried in a larger/extra claim qualifies.
    exact=accepted and any(collections.Counter(map(norm,texts))==collections.Counter(map(norm,a)) for a in short_refs) if short_refs else None
    typed=[a['yes_no'] for a in answers]
    yesno=bool(typed) and all(not a['unanswerable'] for a in answers) and all(isinstance(x,bool) for x in typed) and len(set(typed))==1
    # Current production emits verbatim quotations. No polarity is inferred
    # from prose, negation, a model-reported conflict, or a quoted "yes".
    decision=row.get('answer_text')
    explicit=norm(decision).rstrip('.!') if isinstance(decision,str) else None
    polarity={'yes':True,'no':False}.get(explicit)
    yesno_agreement=polarity==typed[0] if yesno and polarity is not None and accepted else None
    consensus_unanswerable=bool(answers) and not answerable
    clean_abstention=status in {'insufficient','no_evidence'} and not claims
    contract=[]
    if not isinstance(calls,int) or calls<0:contract.append('invalid_generator_calls')
    if status in {'supported','insufficient','conflicting','model_error'} and (not row.get('generated') or not isinstance(calls,int) or calls<1):contract.append('forced_generator_not_observed')
    if status=='supported' and not native_ok:contract.append('supported_without_complete_exact_native_citation_proof')
    if status=='conflicting' and (not native_ok or len(claims)<2):contract.append('conflict_without_two_verified_claims')
    if status in {'insufficient','no_evidence'} and claims:contract.append('abstention_contains_claims')
    return {'id':row['id'],'arm':row['arm'].upper(),'paper':gold['paper'],'status':status,'generated':row.get('generated',False),'generator_calls':calls,'contract_errors':contract,'all_native_citations_verified':native_ok if claims else None,'accepted_claims':len(claims),'extractive_eligible':bool(refs),'verified_reference_complete':complete,'best_verified_reference_span_fraction':max(fractions) if refs and accepted else 0.0 if refs else None,'strict_short_eligible':bool(short_refs),'strict_short_exact_match':exact,'yes_no_consensus_eligible':yesno,'explicit_yes_no_decision_observed':polarity is not None,'yes_no_reference_agreement_not_entailment':yesno_agreement,'yes_no_semantic_correctness':'unadjudicated','consensus_unanswerable':consensus_unanswerable,'safe_abstention':clean_abstention if consensus_unanswerable else None,'accepted_on_consensus_unanswerable':status=='supported' if consensus_unanswerable else None,'mixed_annotation_answerability':bool(answerable) and len(answerable)<len(answers),'freeform_semantic_correctness':'unadjudicated','native_status':row.get('native_status')}

def summarize(rows):
    result={}
    for arm in sorted(ARMS):
        rs=[r for r in rows if r['arm']==arm];ex=[r for r in rs if r['extractive_eligible']];sh=[r for r in rs if r['strict_short_eligible']];un=[r for r in rs if r['consensus_unanswerable']];yn=[r for r in rs if r['yes_no_consensus_eligible']]
        result[arm]={'all_original_questions':len(rs),'statuses':dict(collections.Counter(r['status'] for r in rs)),'contract_error_rows':sum(bool(r['contract_errors']) for r in rs),'extractive':{'eligible':len(ex),'verified_reference_complete':sum(r['verified_reference_complete'] for r in ex),'mean_best_verified_reference_span_fraction':sum(r['best_verified_reference_span_fraction'] for r in ex)/len(ex) if ex else None},'strict_short':{'eligible':len(sh),'exact_match':sum(r['strict_short_exact_match'] for r in sh)},'consensus_unanswerable':{'eligible':len(un),'safe_abstentions':sum(r['safe_abstention'] for r in un),'accepted_answers':sum(r['accepted_on_consensus_unanswerable'] for r in un)},'yes_no':{'consensus_eligible':len(yn),'explicit_decisions_observed':sum(r['explicit_yes_no_decision_observed'] for r in yn),'reference_agreement':sum(r['yes_no_reference_agreement_not_entailment'] is True for r in yn),'semantic_accuracy':'not_automatically_scored'},'overall_semantic_answer_accuracy':'not_computed'}
    return result

def main():
    p=argparse.ArgumentParser(description=__doc__);p.add_argument('--selection',type=Path,required=True);p.add_argument('--input',type=Path,nargs='+',required=True);p.add_argument('--output',type=Path,required=True);a=p.parse_args();selection=json.loads(a.selection.read_text());gold=labels(selection);raw=[]
    for file in a.input:raw.extend(json.loads(file.read_text())['rows'])
    keys=[(r['id'],r['arm'].upper()) for r in raw];assert len(keys)==len(set(keys))==225;assert set(keys)=={(id,arm) for id in gold for arm in ARMS}
    rows=[score(r,gold[r['id']]) for r in raw]
    report={'schema':'jwm.qasper75.forced-generation.score.v1','selection_sha256':hashlib.sha256(a.selection.read_bytes()).hexdigest(),'scorer_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),'input_sha256':{str(f):hashlib.sha256(f.read_bytes()).hexdigest() for f in a.input},'summary':summarize(rows),'rows':rows,'limitations':['Exact native Citation.read proof is required but does not prove question-to-quote entailment.','Extractive coverage is original reference occurrence within one verified claim per span; it is not overall semantic QA accuracy.','Strict short match uses whole quote-only output units, preserves scientific punctuation and all extra units count against exactness.','Yes/no polarity is never inferred from quotations; explicit agreement is reference agreement only and still needs independent entailment adjudication.','Freeform and model-reported conflict semantics remain unadjudicated. No ambiguous freeform token F1 is labeled correctness.','Consensus-unanswerable safe abstention is separate from source_mismatch/model_error; mixed annotations are flagged.','No single overall accuracy combines these differing denominators.']}
    a.output.write_text(json.dumps(report,ensure_ascii=False,indent=2)+'\n')
if __name__=='__main__':main()
