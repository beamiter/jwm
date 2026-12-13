#!/usr/bin/env python3
"""Freeze a source-blind original-QASPER holdout and fetch bounded official PDFs."""
import argparse,concurrent.futures,datetime,hashlib,json,re,subprocess,tarfile,time,urllib.request,urllib.error
from pathlib import Path
SEED='jwm-qasper-pdf-coverage-heldout-v1'
def digest(b):return hashlib.sha256(b).hexdigest()
p=argparse.ArgumentParser();p.add_argument('--archive',type=Path,default=Path('/tmp/jwm-qasper-train-dev-v0.3.tgz'));p.add_argument('--output',type=Path,required=True);p.add_argument('--fetch',action='store_true');a=p.parse_args();a.output.mkdir(parents=True,exist_ok=True)
selection=a.output/'selection.json'
if not selection.exists():
 with tarfile.open(a.archive)as t:body=t.extractfile('qasper-dev-v0.3.json').read();data=json.loads(body)
 previous=json.load(open('/tmp/jwm-qasper-public-v2/task.json'));excluded=previous['provenance']['qasper']['source_selection']['papers']
 ids=sorted((x for x in data if x not in excluded),key=lambda x:digest((SEED+'\0'+x).encode()))[:20]
 papers=[];inputs=[]
 for id in ids:
  paper=data[id];qs=[]
  for q in paper['qas']:
   qs.append({'id':q['question_id'],'question':q['question'],'annotations':q['answers'],'original_author_search_query_not_used':q.get('search_query')})
   inputs.append({'id':q['question_id'],'cohort':'original_qasper_heldout','sources':[id+'v1.pdf'],'question':q['question']})
  papers.append({'id':id,'version':'v1','title':paper['title'],'abstract':paper['abstract'],'questions':qs})
 spec={'schema':1,'seed':SEED,'selection_rule':'LowestSHA256(seed NUL originalpaperID), excludingall8previouslyusedpapers, beforePDFavailability ornewproductoutputs. Everyoriginalquestion/annotatorretained.','frozen_at_utc':datetime.datetime.now(datetime.timezone.utc).isoformat(),'excluded_previous_papers':excluded,'archive_sha256':digest(a.archive.read_bytes()),'dev_member_sha256':digest(body),'license':'CC BY4.0','attribution':'Dasigi,Lo,Beltagy,Cohan,Smith,Gardner(2021),A DatasetofInformation-SeekingQuestionsandAnswersAnchoredinResearchPapers','papers':papers}
 blob=json.dumps(spec,ensure_ascii=False,indent=2)+'\n';selection.write_text(blob);(a.output/'inputs.all.json').write_text(json.dumps({'schema':1,'cases':inputs},ensure_ascii=False,indent=2)+'\n')
 (a.output/'freeze.json').write_text(json.dumps({'selection_sha256':digest(blob.encode()),'inputs_sha256':digest((a.output/'inputs.all.json').read_bytes()),'papers':len(papers),'questions':len(inputs),'new_product_outputs_observed':False},indent=2)+'\n')
 print((a.output/'freeze.json').read_text(),flush=True)
spec=json.loads(selection.read_text());(a.output/'pdfs').mkdir(exist_ok=True)
if a.fetch:
 def fetch(paper):
  id=paper['id'];name=id+'v1.pdf';path=a.output/'pdfs'/name;result={'paper':id,'requested_version':'v1','file':name,'attempts':[]}
  if path.exists():result.update(status='available',sha256=digest(path.read_bytes()),bytes=path.stat().st_size,cache='owned_existing_file');return result
  for host,suffix in [('arxiv.org',''),('export.arxiv.org',''),('arxiv.org','.pdf')]:
   url=f'https://{host}/pdf/{id}v1{suffix}';attempt={'url':url};result['attempts'].append(attempt)
   try:
    time.sleep(.2)
    req=urllib.request.Request(url,headers={'User-Agent':'JWM-QASPER-reproducible-evaluation/1.0','Accept':'application/pdf'})
    with urllib.request.urlopen(req,timeout=30)as r:
     final=r.geturl();body=r.read(8*1024*1024+1);attempt.update(status=r.status,final_url=final,content_type=r.headers.get('Content-Type'))
    if len(body)>8*1024*1024:raise ValueError('PDF exceeds fixed8MiB bound')
    if not body.startswith(b'%PDF-'):raise ValueError('Official endpoint did not return PDFmagic')
    path.write_bytes(body)
    run=subprocess.run(['pdftotext','-f','1','-l','1',str(path),'-'],capture_output=True,text=True,timeout=20)
    if run.returncode:raise ValueError('Poppler could notreadpinnedPDF')
    versions=re.findall(r'arXiv:\s*'+re.escape(id)+r'v(\d+)',run.stdout,re.I)
    if versions and any(v!='1'for v in versions):
     path.unlink();raise ValueError('Embedded arXiv version contradicts requestedv1:'+','.join(versions))
    result.update(status='available',sha256=digest(body),bytes=len(body),url=url,final_url=final,embedded_versions=versions,version_proof='officialexplicitversionURLandembeddedwatermark'if versions else'officialexplicitversionURL; nowatermarkfound')
    return result
   except Exception as e:
    attempt['error']=type(e).__name__+':'+str(e)
    if path.exists():path.unlink()
  result['status']='unavailable';return result
 with concurrent.futures.ThreadPoolExecutor(max_workers=3)as pool:
  results=[]
  for r in pool.map(fetch,spec['papers']):
   results.append(r);(a.output/'availability.partial.json').write_text(json.dumps(results,indent=2)+'\n');print(r['paper'],r['status'],r.get('bytes'),flush=True)
 (a.output/'availability.json').write_text(json.dumps(results,indent=2)+'\n')
 available={r['paper']for r in results if r['status']=='available'};all_inputs=json.loads((a.output/'inputs.all.json').read_text())['cases'];runtime=[];omitted=[]
 for c in all_inputs:
  paper=c['sources'][0][:-6]
  if paper not in available:omitted.append({'id':c['id'],'reason':'officialPDFunavailable','paper':paper});continue
  if len(c['question'].encode())>256:omitted.append({'id':c['id'],'reason':'originalqueryexceedsproduction256bytebound','bytes':len(c['question'].encode()),'paper':paper});continue
  runtime.append(c)
 (a.output/'inputs.available.json').write_text(json.dumps({'schema':1,'cases':runtime},ensure_ascii=False,indent=2)+'\n');(a.output/'omitted.json').write_text(json.dumps(omitted,indent=2)+'\n');print('availablequestions',len(runtime),'omitted',len(omitted),flush=True)
