"""Capture 12 distinct local GStreamer RGBA prerolls for the packing benchmark."""
import ctypes as C, pathlib, tempfile, subprocess, statistics, time, csv, hashlib
from ctypes import c_void_p as P,c_int as I,c_uint64 as U,c_char_p as S,c_size_t as Z,c_int64 as L
G=C.CDLL('libgstreamer-1.0.so.0');A=C.CDLL('libgstapp-1.0.so.0');O=C.CDLL('libgobject-2.0.so.0')
def bind(lib,name,r,args):
 f=getattr(lib,name);f.restype=r;f.argtypes=args;return f
bind(G,'gst_init',None,[P,P])(None,None)
make=bind(G,'gst_element_factory_make',P,[S,S])
ref_sink=bind(G,'gst_object_ref_sink',P,[P])
unref=bind(G,'gst_object_unref',None,[P])
drop=bind(G,'gst_mini_object_unref',None,[P])
caps_new=bind(G,'gst_caps_from_string',P,[S])
set_caps=bind(A,'gst_app_sink_set_caps',None,[P,P])
pull=bind(A,'gst_app_sink_try_pull_preroll',P,[P,U])
getbuf=bind(G,'gst_sample_get_buffer',P,[P])
size=bind(G,'gst_buffer_get_size',Z,[P])
extract=bind(G,'gst_buffer_extract',Z,[P,Z,P,Z])
state=bind(G,'gst_element_set_state',I,[P,I])
seek=bind(G,'gst_element_seek_simple',I,[P,I,I,L])
prop=O.g_object_set;prop.restype=None;prop.argtypes=[P,S]
def frame(sink):
 s=pull(sink,1_700_000_000)
 if not s:raise RuntimeError('preroll unavailable')
 try:
  b=getbuf(s);n=size(b);assert n==160*90*4,n
  dest=C.create_string_buffer(n);assert extract(b,0,dest,n)==n;return dest.raw
 finally:drop(s)
with tempfile.TemporaryDirectory(prefix="jwm-packed-thumbnail-") as tmp:
 path=pathlib.Path(tmp)/"source.webm"
 subprocess.run(["ffmpeg","-v","error","-y","-f","lavfi","-i","testsrc2=size=640x360:rate=25","-t","3","-c:v","libvpx","-threads","1","-pix_fmt","yuv420p","-an",str(path)],check=True)
 p=make(b"playbin",None); sink=make(b"appsink",None); assert p and sink
 ref_sink(sink)
 caps=caps_new(b"video/x-raw,format=RGBA,width=160,height=90,pixel-aspect-ratio=1/1"); assert caps
 set_caps(sink,caps);drop(caps)
 prop(sink,b"max-buffers",C.c_uint(1),b"drop",I(1),b"sync",I(0),P())
 prop(p,b"video-sink",P(sink),b"uri",S(path.as_uri().encode()),P())
 try:
  assert state(p,3)!=0
  frame(sink)
  frames=[]
  for i in range(12):
   assert seek(p,3,3,i*200_000_000)
   frames.append(frame(sink))
  assert len({hashlib.sha256(f).hexdigest() for f in frames})==12
  out=b"".join(frames)
  pathlib.Path("/tmp/jwm-thumbnail-gst.rgba").write_bytes(out)
  print("GStreamer decoded",len(frames),"distinct frames",len(out),"bytes",hashlib.sha256(out).hexdigest())
 finally: state(p,1);unref(p);unref(sink)
