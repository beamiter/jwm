#!/usr/bin/env python3
"""Local protocol fixture for the ignored source-choice UI acceptance test.
Start with --trace PATH; stdout emits one JSON readiness line. No model loads.
"""
import argparse,json,threading
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
from pathlib import Path
MODEL='scope-fixture:latest'
DIGEST='a'*64
QUOTE='The retry timeout is 17 seconds.'
p=argparse.ArgumentParser(description=__doc__);p.add_argument('--trace',type=Path,required=True);a=p.parse_args();lock=threading.Lock()
class Handler(BaseHTTPRequestHandler):
 def reply(self,data):
  raw=json.dumps(data).encode();self.send_response(200);self.send_header('Content-Type','application/json');self.send_header('Content-Length',str(len(raw)));self.end_headers();self.wfile.write(raw)
 def do_GET(self):
  if self.path=='/api/status':self.reply({'cloud':{'disabled':True,'source':'env'}})
  elif self.path=='/api/tags':self.reply({'models':[{'model':MODEL,'name':MODEL,'digest':DIGEST}]})
  else:self.send_error(404)
 def do_POST(self):
  if self.path!='/api/generate':self.send_error(404);return
  request=json.loads(self.rfile.read(int(self.headers['Content-Length'])));value=json.loads(request['prompt']);fields=request['format']['properties']
  with lock:
   with a.trace.open('a')as out:out.write(json.dumps({'request':request,'input':value})+'\n')
  if 'model_directive'in fields:result={'model_directive':False}
  elif 'direct_answer'in fields:result={'direct_answer':True}
  elif 'answers_question'in fields:result={'answers_question':True}
  elif 'supports_assessment'in fields:result={'supports_assessment':True}
  elif 'claims'in fields:
   passages=value['passages'];silver=any('Silver scope fixture'in p['text']for p in passages);copper=any('Copper scope fixture'in p['text']for p in passages)
   if silver and not copper:
    source=next(p['id']for p in passages if QUOTE in p['text']);result={'assessment':'supported','claims':[{'quote':QUOTE,'sources':[source]}]}
   else:result={'assessment':'insufficient','claims':[]}
  else:raise AssertionError('Unexpected generation schema: '+str(fields))
  self.reply({'model':MODEL,'done':True,'done_reason':'stop','response':json.dumps(result)})
 def log_message(self,*args):pass
server=ThreadingHTTPServer(('127.0.0.1',0),Handler);print(json.dumps({'port':server.server_port,'model':MODEL,'digest':DIGEST}),flush=True);server.serve_forever()
