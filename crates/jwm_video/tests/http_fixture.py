#!/usr/bin/python3
"""Owned loopback media server with observable request/redirect controls."""
import argparse,http.server,json,ssl,threading,time
from pathlib import Path
p=argparse.ArgumentParser();p.add_argument('--root',type=Path,required=True);p.add_argument('--cert',type=Path);p.add_argument('--key',type=Path);a=p.parse_args()
class Handler(http.server.BaseHTTPRequestHandler):
 protocol_version='HTTP/1.1'
 def log_message(self,*args):pass
 def do_HEAD(self):self.serve(False)
 def do_GET(self):self.serve(True)
 def serve(self,body):
  with (a.root/'requests.jsonl').open('a') as out:out.write(json.dumps({'path':self.path,'range':self.headers.get('Range'),'method':self.command})+'\n')
  if self.path=='/redirect':self.send_response(302);self.send_header('Location','/forbidden.mp4');self.send_header('Content-Length','0');self.end_headers();return
  if self.path=='/playlist.m3u8':data=b'#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nforbidden.ts\n#EXT-X-ENDLIST\n';self.send_response(200);self.send_header('Content-Type','application/x-hls');self.send_header('Content-Length',str(len(data)));self.end_headers();self.wfile.write(data) if body else None;return
  if self.path=='/stall':time.sleep(8);self.send_error(504);return
  if self.path=='/live.ts':
   self.send_response(200);self.send_header('Content-Type','video/mp2t');self.send_header('Transfer-Encoding','chunked');self.send_header('Accept-Ranges','none');self.end_headers()
   if not body:return
   data=(a.root/'live.ts').read_bytes()
   try:
    while True:
     for i in range(0,len(data),1316):
      chunk=data[i:i+1316];self.wfile.write(f'{len(chunk):x}\r\n'.encode()+chunk+b'\r\n');self.wfile.flush();time.sleep(.03)
   except (BrokenPipeError,ConnectionResetError):return
  if self.path not in ['/video.mp4','/forbidden.mp4','/reference.mov']:self.send_error(404);return
  data=(a.root/('reference.mov' if self.path=='/reference.mov' else 'video.mp4')).read_bytes();start=0;end=len(data)-1
  if self.headers.get('Range'):
   value=self.headers['Range'].removeprefix('bytes=').split('-',1);start=int(value[0] or 0);end=min(int(value[1]) if value[1] else end,end)
   if start>=len(data):self.send_response(416);self.send_header('Content-Length','0');self.end_headers();return
   self.send_response(206);self.send_header('Content-Range',f'bytes {start}-{end}/{len(data)}')
  else:self.send_response(200)
  self.send_header('Content-Type','video/mp4');self.send_header('Accept-Ranges','bytes');self.send_header('Content-Length',str(end-start+1));self.end_headers()
  if body:
   try:self.wfile.write(data[start:end+1])
   except (BrokenPipeError,ConnectionResetError):pass
class Server(http.server.ThreadingHTTPServer):daemon_threads=True
servers=[]
http=Server(('127.0.0.1',0),Handler);servers.append(http)
if a.cert:
 https=Server(('127.0.0.1',0),Handler);ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER);ctx.load_cert_chain(a.cert,a.key);https.socket=ctx.wrap_socket(https.socket,server_side=True);servers.append(https)
for s in servers:threading.Thread(target=s.serve_forever,daemon=True).start()
print(json.dumps({'http':http.server_port,'https':servers[1].server_port if len(servers)>1 else None}),flush=True)
threading.Event().wait()
