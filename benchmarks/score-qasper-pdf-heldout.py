#!/usr/bin/env python3
"""Frozen lexical evidence/answer coverage, separate from semantic QA accuracy."""
import argparse,collections,hashlib,json,random,re,statistics,subprocess,unicodedata
from pathlib import Path

def compact(s):return ''.join(c for c in unicodedata.normalize('NFKC',s).casefold()if c.isalnum())
def evidence_norm(s):
 s=unicodedata.normalize('NFKC',s).casefold();s=re.sub(r'float\s+selected\s*:',' ',s);s=re.sub(r'(?:bibref|tabref|figref|eqref)\d+',' ',s);s=re.sub(r'\[(?:\d+[\s,;–-]*)+\]',' ',s);s=re.sub(r'\b(table|figure|fig|equation|eq)\s*[.:]?\s*\d+[a-z]?\b',r'\1',s);return compact(s)
def white(s):return ' '.join(s.casefold().split())
def boundary(span,text):
 target=''.join(unicodedata.normalize('NFKC',span).casefold().split())
 if not target:return False
 for original in [unicodedata.normalize('NFKC',text).casefold(),re.sub(r'(?<=\w)-\s*\n\s*(?=\w)','',unicodedata.normalize('NFKC',text).casefold())]:
  pos=[i for i,c in enumerate(original)if not c.isspace()];stream=''.join(original[i]for i in pos);at=stream.find(target)
  while at>=0:
   left=pos[at];right=pos[at+len(target)-1]+1
   if (not target[0].isalnum()or left==0 or not original[left-1].isalnum())and(not target[-1].isalnum()or right==len(original)or not original[right].isalnum()):return True
   at=stream.find(target,at+1)
 return False

def windows(s):
 if len(s)<32:return []
 starts=list(range(0,max(1,len(s)-79),40));last=max(0,len(s)-80)
 if last not in starts:starts.append(last)
 return [(i,s[i:i+80])for i in sorted(starts)]
def fraction(intervals,length):
 if not intervals:return 0.0
 intervals=sorted(intervals);total=0;left,right=intervals[0]
 for a,b in intervals[1:]:
  if a<=right:right=max(right,b)
  else:total+=right-left;left,right=a,b
 return (total+right-left)/length

def align(raw,source):
 gold=evidence_norm(raw);ws=windows(gold);occ=[]
 for i,(start,w)in enumerate(ws):
  at=source.find(w);n=0
  while at>=0 and n<32:occ.append((at-start,i));n+=1;at=source.find(w,at+1)
 if not occ:return {'aligned':False,'fraction':0,'anchors':[],'kind':'caption'if'FLOAT SELECTED'in raw else'paragraph'}
 tol=max(96,len(gold)//5);best=[];score=0
 for offset,_ in occ:
  ids=sorted({i for p,i in occ if abs(p-offset)<=tol});f=fraction([(ws[i][0],ws[i][0]+len(ws[i][1]))for i in ids],len(gold))
  if f>score:best=ids;score=f
 return {'aligned':score>=.8,'fraction':score,'anchors':[ws[i][1]for i in best],'kind':'caption'if'FLOAT SELECTED'in raw else'paragraph'}

def extractive(annotations,texts,mode):
 refs=[a['answer']['extractive_spans']for a in annotations if not a['answer']['unanswerable']and a['answer']['extractive_spans']]
 if not refs:return None
 def present(span):
  if mode=='compact':return any(compact(span)in compact(t)for t in texts)
  if mode=='boundary':return any(boundary(span,t)for t in texts)
  return any(white(span)in white(t)for t in texts)
 fractions=[sum(present(x)for x in spans)/len(spans)for spans in refs]
 return {'complete':any(x==1 for x in fractions),'best_span_recall':max(fractions)}

def bootstrap(rows,metric,seed=20261211):
 papers=sorted({r['paper']for r in rows});group={p:[r for r in rows if r['paper']==p and r['baseline'][metric]is not None]for p in papers};rng=random.Random(seed);ds=[]
 for _ in range(10000):
  sample=[r for p in rng.choices(papers,k=len(papers))for r in group[p]]
  if sample:ds.append(sum(int(r['candidate'][metric]['complete'])-int(r['baseline'][metric]['complete'])for r in sample)/len(sample))
 ds.sort()
 def pct(p):
  k=(len(ds)-1)*p;i=int(k);return ds[i]+(ds[min(i+1,len(ds)-1)]-ds[i])*(k-i)
 eligible=[r for r in rows if r['baseline'][metric]is not None];delta=sum(int(r['candidate'][metric]['complete'])-int(r['baseline'][metric]['complete'])for r in eligible)/len(eligible)
 return {'papers':len(papers),'questions':len(eligible),'resamples':10000,'seed':seed,'delta':delta,'percentile95':[pct(.025),pct(.975)],'limit':'Conditional paper-cluster resampling of20deterministicallychosenpapers, not population coverage. Exact lexical support is not semantic correctness.'}

if __name__=='__main__':
 p=argparse.ArgumentParser();p.add_argument('--cohort',type=Path,required=True);p.add_argument('--baseline',type=Path,required=True);p.add_argument('--candidate',type=Path,required=True);p.add_argument('--bm25',type=Path);p.add_argument('--output',type=Path,required=True);a=p.parse_args();selection=json.load(open(a.cohort/'selection.json'));base=json.load(open(a.baseline));cand=json.load(open(a.candidate));b={r['id']:r for r in base['rows']};c={r['id']:r for r in cand['rows']};bm={r['id']:r for r in json.load(open(a.bm25))['rows']}if a.bm25 else{};cache=a.cohort/'independent-text';cache.mkdir(exist_ok=True);rows=[];alignment=collections.Counter()
 assert set(b)==set(c)=={q['id']for p in selection['papers']for q in p['questions']}
 for paper in selection['papers']:
  id=paper['id'];file=a.cohort/'pdfs'/(id+'v1.pdf');txt=cache/(id+'.txt')
  if not txt.exists():subprocess.run(['pdftotext',str(file),str(txt)],check=True)
  source=txt.read_text(errors='replace');norm_source=evidence_norm(source);unit_cache={}
  for q in paper['questions']:
   rid=q['id'];record={'paper':id,'id':rid,'question':q['question'],'original_annotation_count':len(q['annotations']),'baseline':{},'candidate':{},'bm25':{},'source_available':{},'reference_alignment':[]}
   for mode in ['compact','boundary','whitespace']:
    record['source_available'][mode]=extractive(q['annotations'],[source],mode)
   refs=[]
   for ann in q['annotations']:
    units=[]
    for text in ann['answer']['evidence']:
     if text not in unit_cache:unit_cache[text]=align(text,norm_source)
     u=unit_cache[text];units.append(u);alignment['aligned_units'if u['aligned']else'unaligned_units']+=1;alignment[u['kind']+'_units']+=1
    refs.append((not ann['answer']['unanswerable'],units));record['reference_alignment'].append({'answerable':not ann['answer']['unanswerable'],'units':len(units),'all_units_aligned':bool(units)and all(u['aligned']for u in units),'fractions':[u['fraction']for u in units]})
   for name,raw in [('baseline',b[rid]),('candidate',c[rid])]+([('bm25',bm[rid])]if rid in bm else[]):
    texts=[x['text']for x in raw.get('prepared_passages',[])];norms=[evidence_norm(x)for x in texts]
    for mode in ['compact','boundary','whitespace']:record[name][mode]=extractive(q['annotations'],texts,mode)
    valid=[us for yes,us in refs if yes and us and all(u['aligned']for u in us)]
    if valid:
     recalls=[]
     for us in valid:
      covered=[sum(any(anchor in t for t in norms)for anchor in u['anchors'])/len(u['anchors'])for u in us];recalls.append({'unit_recall':sum(x==1 for x in covered)/len(us),'anchor_recall':statistics.mean(covered),'all_scored_units':all(x==1 for x in covered)})
     record[name]['evidence']=max(recalls,key=lambda x:(x['unit_recall'],x['anchor_recall']))
    else:record[name]['evidence']=None
    record[name]['prepared_bytes']=sum(len(x.encode())for x in texts)
   rows.append(record)
 summary={}
 for name in ['baseline','candidate']+(['bm25']if bm else[]):
  summary[name]={}
  for mode in ['compact','boundary','whitespace']:
   rs=[r for r in rows if r[name].get(mode)is not None];summary[name][mode]={'eligible_questions':len(rs),'complete':sum(r[name][mode]['complete']for r in rs),'source_available_complete':sum(r['source_available'][mode]['complete']for r in rs),'mean_span_recall':statistics.mean(r[name][mode]['best_span_recall']for r in rs)}
  es=[r[name]['evidence']for r in rows if r[name]['evidence']is not None];summary[name]['evidence']={'fully_aligned_reference_questions':len(es),'all_scored_units_covered':sum(x['all_scored_units']for x in es),'mean_unit_recall':statistics.mean(x['unit_recall']for x in es)if es else None,'mean_anchor_recall':statistics.mean(x['anchor_recall']for x in es)if es else None};summary[name]['mean_prepared_bytes']=statistics.mean(r[name]['prepared_bytes']for r in rows)
 transitions={}
 for mode in ['compact','boundary','whitespace']:
  ts=[]
  for r in rows:
   if r['baseline'][mode]is None:continue
   old=r['baseline'][mode]['complete'];new=r['candidate'][mode]['complete'];ts.append({'paper':r['paper'],'id':r['id'],'transition':'improved'if new and not old else'regressed'if old and not new else'unchanged','baseline':old,'candidate':new})
  transitions[mode]={'counts':dict(collections.Counter(x['transition']for x in ts)),'rows':ts}
 result={'scope':'No model. Same75originalquestions/20previouslyunusedpapers andpinnedofficialv1PDFs. Inputs contain no goldlabels/pages. Compact primary follows frozen policy; boundary sensitivity preserves scientific punctuation and token boundaries. Whitespace strict measure enables exact independent BM25 comparison. Anchor evidence uses independent full Poppler source alignment, not product-selected source pages. Caption coverage is not table/figure answer correctness.','selection_sha256':hashlib.sha256((a.cohort/'selection.json').read_bytes()).hexdigest(),'policy_sha256':hashlib.sha256(Path('artifacts/knowledge-qasper-heldout20-scoring-policy.json').read_bytes()).hexdigest(),'availability':{'papers_selected':20,'papers_available':20,'questions_selected':75,'questions_executed':75,'omitted':0},'reference_alignment':dict(alignment),'summary':summary,'transitions':transitions,'paper_cluster_intervals':{m:bootstrap(rows,m)for m in ['compact','boundary','whitespace']},'rows':rows,'limitations':['An unalignable original evidence annotation is not scored as a retrieval miss; potentialversion/extractor/refactoringdifferences remain explicit.','Evidence paragraph/caption anchors measure lexical reference coverage, not answer completeness or semantic support.','Exact spans may repeat in irrelevant contexts; boundary sensitivity reduces substring falsepositives but does not solve relation verification.','All v1 PDFs were fetched from pinned official endpoints, but originalQASPER source-text versions may differ.','This fixed deterministic20paper sample and cluster interval do not establish population/SOTA performance.']};a.output.write_text(json.dumps(result,ensure_ascii=False,indent=2)+'\n');print(json.dumps(summary,indent=2));print({m:v['counts']for m,v in transitions.items()})
