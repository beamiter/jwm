"""Actual GStreamer appsink buffer/position pilot (not GTK or GL presentation)."""
import csv, ctypes as C, pathlib, subprocess, tempfile, time, statistics
from subtitle_pixel_region import fixture_filter
from ctypes import c_void_p as P,c_int as I,c_uint64 as U,c_char_p as S,c_size_t as Z,c_int64 as L
G=C.CDLL('libgstreamer-1.0.so.0');A=C.CDLL('libgstapp-1.0.so.0');O=C.CDLL('libgobject-2.0.so.0')
def bind(lib,name,r,args):
 f=getattr(lib,name);f.restype=r;f.argtypes=args;return f
bind(G,'gst_init',None,[P,P])(None,None)
make=bind(G,'gst_element_factory_make',P,[S,S]);ref_sink=bind(G,'gst_object_ref_sink',P,[P]);unref=bind(G,'gst_object_unref',None,[P]);drop=bind(G,'gst_mini_object_unref',None,[P])
caps_new=bind(G,'gst_caps_from_string',P,[S]);set_caps=bind(A,'gst_app_sink_set_caps',None,[P,P])
getbuf=bind(G,'gst_sample_get_buffer',P,[P]);size=bind(G,'gst_buffer_get_size',Z,[P]);extract=bind(G,'gst_buffer_extract',Z,[P,Z,P,Z])
state=bind(G,'gst_element_set_state',I,[P,I]);get_state=bind(G,'gst_element_get_state',I,[P,P,P,U]);seek=bind(G,'gst_element_seek_simple',I,[P,I,I,L])
query=bind(G,'gst_element_query_position',I,[P,I,P])
prop=O.g_object_set;prop.restype=None;prop.argtypes=[P,S]
get=O.g_object_get;get.restype=None;get.argtypes=[P,S]
def ready(p,target,timeout=3):
 until=time.monotonic()+timeout
 while time.monotonic()<until:
  current=I();pending=I()
  result=get_state(p,C.byref(current),C.byref(pending),20_000_000)
  if not result:raise RuntimeError("state failure")
  if current.value==target:return
 raise TimeoutError("state")
def position(p):
 value=L()
 return value.value if query(p,3,C.byref(value)) else None
def frame(sink):
 sample=P();get(sink,b'last-sample',C.byref(sample),P())
 if not sample.value:return "unavailable"
 try:
  buf=getbuf(sample);n=size(buf);assert n==320*180*4,n
  # A sample from the actual frame is read without popping a queue.
  dest=C.create_string_buffer(n);assert extract(buf,0,dest,n)==n
  codes=[]
  for dy in (-2,0,2):
   for dx in (-2,0,2):
    i=((32+dy)*320+156+dx)*4;r,g,b=dest.raw[i:i+3]
    h=tuple(x>185 for x in (r,g,b))
    codes.append("in-cue" if h==(True,True,False) else "early" if h==(True,False,True) else "outside-seek" if h==(False,True,True) else "unknown")
  return codes[0] if len(set(codes))==1 else "unknown"
 finally:drop(sample)
def trial(path,toggle):
 p=make(b'playbin',None);sink=make(b'appsink',None);assert p and sink
 ref_sink(sink)
 caps=caps_new(b'video/x-raw,format=RGBA,width=320,height=180,pixel-aspect-ratio=1/1');assert caps
 set_caps(sink,caps);drop(caps)
 prop(sink,b'max-buffers',C.c_uint(1),b'drop',I(1),b'sync',I(1),b'enable-last-sample',I(1),P())
 prop(p,b'video-sink',P(sink),b'uri',S(path.as_uri().encode()),P())
 try:
  assert state(p,4)!=0;ready(p,4);assert state(p,3)!=0;ready(p,3)
  initial=frame(sink)
  t=time.monotonic_ns()
  if toggle:
   prop(p,b'mute',I(1),P());assert state(p,4)!=0
  assert seek(p,3,3,2_400_000_000)
  if toggle:
   assert state(p,3)!=0;prop(p,b'mute',I(0),P())
  until=time.monotonic()+3
  while time.monotonic()<until:
   pos=position(p);cur=I();get_state(p,C.byref(cur),None,0)
   if pos is not None and abs(pos-2_400_000_000)<60_000_000 and cur.value==3:break
   time.sleep(.02)
  else:raise RuntimeError("position not settled")
  observed=(time.monotonic_ns()-t)/1e6
  time.sleep(.12);first=frame(sink);firstpos=position(p)
  time.sleep(.20);later=frame(sink);laterpos=position(p)
  return initial,observed,first,firstpos,later,laterpos
 finally:state(p,1);unref(p);unref(sink)
with tempfile.TemporaryDirectory(prefix="jwm-frame-pilot-") as tmp:
 path=pathlib.Path(tmp)/"fixture.mp4"
 subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i",fixture_filter(),"-t","8","-c:v","libx264","-preset","ultrafast","-pix_fmt","yuv420p",str(path)],check=True)
 rows=[]
 for i,kind in enumerate("ABBA"*8):
  r=trial(path,kind=="B");rows.append((i,kind,*r));print(rows[-1],flush=True)
 with open("raw.csv","x") as f:
  w=csv.writer(f);w.writerow(["i","kind","initial_band","position_ms","first_band","first_pos_ns","later_band","later_pos_ns"]);w.writerows(rows)
 for kind in "AB":
  rr=[r for r in rows if r[1]==kind]
  print(kind,len(rr),"first cue",sum(r[4]=="in-cue" for r in rr),"later cue",sum(r[6]=="in-cue" for r in rr),"position med",statistics.median(r[3] for r in rr))
