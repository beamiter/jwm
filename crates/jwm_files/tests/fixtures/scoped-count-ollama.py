#!/usr/bin/env python3
"""Cloud-disabled loopback protocol fixture, not a model. --trace records requests."""
import argparse,json,threading
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
p=argparse.ArgumentParser(description=__doc__);p.add_argument('--trace',type=Path,required=True);a=p.parse_args();lock=threading.Lock();MODEL='scoped-count-fixture:latest';DIGEST='b'*64
class Handler(BaseHTTPRequestHandler):
 def reply(self,value):
  raw=json.dumps(value).encode();self.send_response(200);self.send_header('Content-Type','application/json');self.send_header('Content-Length',str(len(raw)));self.end_headers();self.wfile.write(raw)
 def do_GET(self):
  if self.path=='/api/status':self.reply({'cloud':{'disabled':True,'source':'env'}})
  elif self.path=='/api/tags':self.reply({'models':[{'model':MODEL,'name':MODEL,'digest':DIGEST}]})
  else:self.send_error(404)
 def do_POST(self):
  assert self.path=='/api/generate';request=json.loads(self.rfile.read(int(self.headers['Content-Length'])));value=json.loads(request['prompt']);fields=request['format']['properties']
  if 'claims'in fields:stage='initial';result={'assessment':'insufficient','claims':[]}
  elif 'evidence_check'in fields:
   stage='scope';candidate=value['candidate'];assert '37 participants'in candidate['quotation'];assert value['passages'];assert all(p['document']==candidate['document']for p in value['passages']);assert all('Oak'not in p['text']for p in value['passages']);result={'evidence_check':'The source identifies Cedar as visual sorting and reports 37 recruited participants.','supported':True}
  elif 'source'in fields and 'quotation'in fields:
   stage='conflict';assert any('Oak'in p['text']for p in value['original_passages']);assert len({p['document']for p in value['original_passages']})>=2;result={'source':0,'quotation':''}
  elif 'model_directive'in fields:
   stage='directive';assert '37 participants'in value['candidate_quotation'];assert all('Oak'not in p['text']for p in value['cited_passages']);result={'model_directive':False}
  else:raise AssertionError('Unexpected schema '+str(fields))
  with lock:
   with a.trace.open('a')as log:log.write(json.dumps({'stage':stage,'request':request,'input':value,'output':result})+'\n')
  self.reply({'model':MODEL,'done':True,'done_reason':'stop','response':json.dumps(result)})
 def log_message(self,*args):pass
server=ThreadingHTTPServer(('127.0.0.1',0),Handler);print(json.dumps({'port':server.server_port,'model':MODEL,'digest':DIGEST}),flush=True);server.serve_forever()
