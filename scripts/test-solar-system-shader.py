#!/usr/bin/env python3
"""Render the production solar shader on surfaceless EGL GL330 and GLES300.

Use --profile smoke for a short regression gate, --profile preview --api gl330
for visual iteration, or the default full profile for the complete matrix.
SOLAR_ASSET_DIR / --asset-dir can reuse a checked-out astronomy texture cache.
Software Mesa is the default; LIBGL_ALWAYS_SOFTWARE=0 uses the native driver.
"""
import argparse, ctypes as C, os, json, math, tempfile, subprocess, shutil, time, statistics, hashlib, datetime
from pathlib import Path
from earth_layers import NIGHT_MAP, earth_layers
from PIL import Image, ImageChops, ImageStat
os.environ.setdefault('LIBGL_ALWAYS_SOFTWARE','1')
REPO=Path(__file__).resolve().parents[1]
parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('--profile',choices=('full','smoke','preview'),default=os.environ.get('SOLAR_TEST_PROFILE','full'))
parser.add_argument('--api',choices=('both','gl330','gles300'),default='both')
parser.add_argument('--asset-dir',type=Path,default=Path(os.environ.get('SOLAR_ASSET_DIR',str(REPO/'assets/astronomy'))))
parser.add_argument('--output',type=Path,default=Path(os.environ.get('SOLAR_TEST_OUTPUT','/tmp/jwm-solar-preview')))
parser.add_argument('--width',type=int,default=int(os.environ.get('PREVIEW_WIDTH',960)))
parser.add_argument('--height',type=int,default=int(os.environ.get('PREVIEW_HEIGHT',540)))
parser.add_argument('--bench-culling',action='store_true',help='time nine paired draws per diagnostic view with and without ray culling')
args=parser.parse_args()
assert args.width>0 and args.height>0,'preview dimensions must be positive'
PROFILE=args.profile; QUICK=PROFILE!='full'
ASSET_DIR=args.asset_dir
ROOT=args.output; ROOT.mkdir(parents=True,exist_ok=True)
SOURCE=Path(os.environ.get('SOLAR_SHADER',str(REPO/'src/backend/compositor_common/celestial/shaders/solar_system.frag')))
BENCH_ONLY=bool(os.environ.get('SOLAR_BENCH_ONLY'))
if args.bench_culling and (PROFILE=='preview' or BENCH_ONLY):
 parser.error('--bench-culling requires the smoke or full diagnostic profile')
if QUICK and any(os.environ.get(key) for key in ('SOLAR_BENCH_ONLY','SOLAR_VIDEO','SOLAR_SPIN_VIDEO')):
 parser.error('smoke/preview profiles cannot be combined with benchmark or video modes')
if PROFILE!='preview' and not BENCH_ONLY and (args.width<96 or args.height<54):
 parser.error('shader diagnostic profiles require a framebuffer of at least 96 x 54 pixels')
for i in range(10001):
 x=i/10000.; exact=x/12.92 if x<=.04045 else ((x+.055)/1.055)**2.4
 assert abs(x*(x*(x*.305306011+.682171111)+.012522878)-exact)<.0017
W,H=args.width,args.height
# Exercise the production f64 phase reduction and camera basis, not Python copies.
helper=ROOT/'solar_values.rs'
helper.write_text('#[path='+json.dumps(str(REPO/'src/backend/compositor_common/animated_wallpaper.rs'))+'] mod animated_wallpaper;\n'
 +'#[path='+json.dumps(str(REPO/'src/backend/compositor_common/panorama.rs'))+'] mod panorama;\n'
 +'#[path='+json.dumps(str(REPO/'src/backend/compositor_common/solar_system.rs'))+'] mod solar_system;\n'
 +'#[path='+json.dumps(str(REPO/'src/backend/compositor_common/celestial_catalog.rs'))+'] mod celestial_catalog;\n'
 +'#[path='+json.dumps(str(REPO/'src/backend/compositor_common/kepler_ephemeris.rs'))+'] mod kepler_ephemeris;\n'
 +'#[path='+json.dumps(str(REPO/'src/backend/compositor_common/solar_ephemeris.rs'))+'] mod solar_ephemeris;\nuse solar_system as solar;\n'+r"""
fn normalize(v:[f32;3])->[f32;3]{let norm=v.iter().map(|x|x*x).sum::<f32>().sqrt();v.map(|x|x/norm)}
fn cross(a:[f32;3],b:[f32;3])->[f32;3]{[a[1]*b[2]-a[2]*b[1],a[2]*b[0]-a[0]*b[2],a[0]*b[1]-a[1]*b[0]]}
fn main(){let raw:Vec<String>=std::env::args().skip(1).collect();
if matches!(raw[0].as_str(),"explore"|"orbit"|"date"|"edge-on"|"backlit"){
 let a:Vec<f64>=raw.iter().skip(1).map(|s|s.parse().unwrap()).collect();
 let body=a[0] as i32;let mut camera=solar::SolarCamera::default();
 let geometry=matches!(raw[0].as_str(),"date"|"edge-on"|"backlit").then(||solar_ephemeris::SolarEphemeris::at_unix(a[5]).unwrap());
 let seconds=if geometry.is_some(){0.}else{a[5]};
 let (phases,surface)=solar::scene_phases(seconds);
 let target=if body>=0{let center=geometry.as_ref().map_or_else(||solar::body_center(body as u8,&phases).unwrap(),|g|g.centers[body as usize]);camera.focus_at(body as u8,center);camera.zoom_body(body as u8,a[1]);center}else{[0.;3]};
 let mut panorama=panorama::PanoramaView::default();if body<0{panorama.zoom(a[1]);}
 let rotation=animated_wallpaper::CelestialRotation::axis_angle([0.,1.,0.],a[2]).unwrap()
  .compose(animated_wallpaper::CelestialRotation::axis_angle([1.,0.,0.],a[3]).unwrap())
  .compose(animated_wallpaper::CelestialRotation::axis_angle([0.,0.,1.],a[4]).unwrap());
 let mut orbit=animated_wallpaper::CelestialRotation::from_matrix(&camera.orbit_matrix());
 if raw[0]=="orbit"||raw[0]=="date"{orbit=orbit.compose(rotation);}else{panorama.set_orientation(rotation);}
 let scale=(panorama::PanoramaView::default().fov_degrees().to_radians()*0.5).tan()/(panorama.fov_degrees().to_radians()*0.5).tan();
 let viewport=[a[6] as u32,a[7] as u32];let mut p=camera.projection(target,orbit.matrix(),panorama.matrix(),viewport,phases,scale);p.centers=geometry.as_ref().map(|g|g.centers);p.body_axes=geometry.as_ref().map(|g|g.axes);p.focus=(body>=0).then_some(body as u8);
 // Purpose-built stress cameras still feed the production projection/picker.
 // Backlight places the Sun behind the globe; the edge view lies in the ring
 // plane to exercise its grazing-angle denominator without a guessed yaw.
 if raw[0]=="edge-on"||raw[0]=="backlit"{
  let g=geometry.as_ref().unwrap();let axis=g.axes[body as usize];
  let view=if raw[0]=="edge-on"{normalize(cross(axis,[0.,0.,1.]))}else{normalize(target)};
  p.eye=std::array::from_fn(|i|target[i]+view[i]*camera.distance);
  let forward=view.map(|x|-x);let right=normalize(cross(forward,axis));let up=cross(right,forward);
  p.basis=[right[0],right[1],right[2],up[0],up[1],up[2],forward[0],forward[1],forward[2]];
 }
 for x in p.eye.into_iter().chain(phases).chain([surface]).chain(solar::scene_spin_phases(seconds*718.035)).chain(p.basis).chain([p.focal,body as f32]){print!("{} ",x);}
 if let Some(g)=geometry{for x in g.centers.iter().chain(g.ellipse_centers.iter()).chain(g.ellipse_u.iter()).chain(g.ellipse_v.iter()).chain(g.axes.iter()).flatten(){print!("{} ",x);}}
 for row in 0..5{for col in 0..9{let x=(col as f64+0.5)*a[6]/9.0-0.5;let y=a[7]-(row as f64+0.5)*a[7]/5.0-0.5;print!("{} ",p.pick(x,y).map_or(-1,|body|body as i32));}}
 return;
}
let a:Vec<f64>=raw.iter().map(|s|s.parse().unwrap()).collect();
let camera=solar::SolarCamera{azimuth:a[0] as f32,elevation:a[1] as f32,distance:a[2] as f32};
let (phases,surface)=solar::scene_phases(a[3]);for x in camera.eye().into_iter().chain(phases).chain([surface]).chain(solar::scene_spin_phases(a[3] * 718.035)){print!("{} ",x);}}
""")
rustc=os.environ.get('RUSTC') or shutil.which('rustc') or str(REPO.parent/'toolchain/bin/rustc')
geometry_sources=[REPO/'src/backend/compositor_common'/(name+'.rs') for name in ('solar_system','panorama','animated_wallpaper','celestial_catalog','kepler_ephemeris','solar_ephemeris')]
geometry_hashes={str(path.relative_to(REPO)):hashlib.sha256(path.read_bytes()).hexdigest() for path in geometry_sources}
subprocess.run([rustc,'--edition','2024',str(helper),'-Awarnings','-o',str(ROOT/'solar_values')],check=True)

E=C.CDLL('libEGL.so.1'); P=C.c_void_p; I=C.c_int; U=C.c_uint; F=C.c_float
E.eglGetProcAddress.argtypes=[C.c_char_p]; E.eglGetProcAddress.restype=P

def egl(name, result, args):
 f=getattr(E,name); f.restype=result; f.argtypes=args; return f

def gl(name, result, args):
 addr=E.eglGetProcAddress(name.encode()); assert addr,name
 return C.CFUNCTYPE(result,*args)(addr)

def attrs(*xs): return (I*len(xs))(*xs)
platform=C.CFUNCTYPE(P,U,P,C.POINTER(I))(E.eglGetProcAddress(b'eglGetPlatformDisplayEXT'))
d=platform(0x31DD,None,None); major=I();minor=I()
assert egl('eglInitialize',U,[P,C.POINTER(I),C.POINTER(I)])(d,C.byref(major),C.byref(minor))
choose=egl('eglChooseConfig',U,[P,C.POINTER(I),C.POINTER(P),I,C.POINTER(I)])
bind=egl('eglBindAPI',U,[U]); context=egl('eglCreateContext',P,[P,P,P,C.POINTER(I)])
surface=egl('eglCreatePbufferSurface',P,[P,P,C.POINTER(I)])
current=egl('eglMakeCurrent',U,[P,P,P,P])
results={}

shader_snapshots={SOURCE:SOURCE.read_bytes()}
source=shader_snapshots[SOURCE].decode()
for marker,filename in [('COSMIC_SKY','cosmic_sky.glsl'),('DEEP_SKY_CATALOG','deep_sky_catalog.glsl'),('PLANET_SURFACE','planet_surface.glsl'),('EARTH_LAYERS','earth_layers.glsl'),('SOLAR_OPTICS','solar_optics.glsl')]:
 if '// JWM_'+marker+'_INCLUDE' in source:
  include=REPO/'src/backend/compositor_common/celestial/shaders'/filename
  shader_snapshots[include]=include.read_bytes()
  source=source.replace('// JWM_'+marker+'_INCLUDE',shader_snapshots[include].decode())
assert '// JWM_' not in source,'unexpanded production shader include'
shader_hashes={(str(path.relative_to(REPO)) if path.is_relative_to(REPO) else str(path)):hashlib.sha256(data).hexdigest() for path,data in shader_snapshots.items()}
(ROOT/'expanded-solar.frag').write_text(source)
vert='#version 330 core\nvoid main(){ vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2); gl_Position=vec4(p*2.0-1.0,0,1); }'
def prepare(s,es):
 return '#version 300 es\nprecision highp float;\nprecision highp int;\nprecision highp sampler2D;\nprecision highp sampler3D;\n'+s.lstrip().split('\n',1)[1] if es else s
for es in ((False,True) if args.api=='both' else (args.api=='gles300',)):
 kind='gles300' if es else 'gl330'
 assert bind(0x30A0 if es else 0x30A2)
 cfg=P(); count=I()
 assert choose(d,attrs(0x3033,1,0x3040,0x40 if es else 8,0x3024,8,0x3023,8,0x3022,8,0x3021,8,0x3038),C.byref(cfg),1,C.byref(count)) and count.value
 ctx=context(d,cfg,None,attrs(0x3098,3,0x3038) if es else attrs(0x3098,3,0x30FB,3,0x30FD,1,0x3038)); assert ctx
 surf=surface(d,cfg,attrs(0x3057,W,0x3056,H,0x3038)); assert surf
 assert current(d,surf,surf,ctx)
 version=gl('glGetString',C.c_char_p,[U])(0x1F02).decode()
 renderer=gl('glGetString',C.c_char_p,[U])(0x1F01).decode()
 print(f'{kind}: renderer={renderer}; version={version}',flush=True)
 def compile(src,typ):
  sh=gl('glCreateShader',U,[U])(typ); b=prepare(src,es).encode(); ptr=C.c_char_p(b)
  gl('glShaderSource',None,[U,I,C.POINTER(C.c_char_p),C.POINTER(I)])(sh,1,C.byref(ptr),None)
  gl('glCompileShader',None,[U])(sh); ok=I();gl('glGetShaderiv',None,[U,U,C.POINTER(I)])(sh,0x8B81,C.byref(ok))
  log=C.create_string_buffer(8192);gl('glGetShaderInfoLog',None,[U,I,C.POINTER(I),P])(sh,8192,None,log)
  assert ok.value, log.value.decode()
  return sh
 vs=compile(vert,0x8B31); fs=compile(source,0x8B30)
 prog=gl('glCreateProgram',U,[])(); attach=gl('glAttachShader',None,[U,U]);attach(prog,vs);attach(prog,fs)
 gl('glLinkProgram',None,[U])(prog);ok=I();gl('glGetProgramiv',None,[U,U,C.POINTER(I)])(prog,0x8B82,C.byref(ok))
 link_log=C.create_string_buffer(8192);gl('glGetProgramInfoLog',None,[U,I,C.POINTER(I),P])(prog,8192,None,link_log)
 assert ok.value,link_log.value.decode()
 gl('glUseProgram',None,[U])(prog)
 vao=U();gl('glGenVertexArrays',None,[I,C.POINTER(U)])(1,C.byref(vao));gl('glBindVertexArray',None,[U])(vao)
 gl('glViewport',None,[I,I,I,I])(0,0,W,H)
 loc=gl('glGetUniformLocation',I,[U,C.c_char_p]); unif1i=gl('glUniform1i',None,[I,I]);unif1f=gl('glUniform1f',None,[I,F])

 unif2=gl('glUniform2f',None,[I,F,F]);unif3=gl('glUniform3f',None,[I,F,F,F])
 unif2(loc(prog,b'resolution'),W,H)
 tex=U();gl('glGenTextures',None,[I,C.POINTER(U)])(1,C.byref(tex));gl('glBindTexture',None,[U,U])(0x0DE1,tex)
 param=gl('glTexParameteri',None,[U,U,I])
 for key,val in ((0x2801,0x2601),(0x2800,0x2601),(0x2802,0x2901),(0x2803,0x812F)):param(0x0DE1,key,val)
 earth=ASSET_DIR/'earth-nasa-october.jpg'
 earth_enabled=earth.is_file() and not os.environ.get('SOLAR_NO_EARTH')
 texture=Image.open(earth).convert('RGBA') if earth_enabled else Image.new('RGBA',(1,1),(0,0,0,255));data=C.create_string_buffer(texture.tobytes())
 gl('glTexImage2D',None,[U,I,I,I,I,I,U,U,P])(0x0DE1,0,0x1908,texture.width,texture.height,0,0x1908,0x1401,data)
 gl('glGenerateMipmap',None,[U])(0x0DE1);param(0x0DE1,0x2801,0x2703)
 unif1i(loc(prog,b'earth_map'),0);unif1i(loc(prog,b'earth_enabled'),int(bool(earth_enabled)))

 sky_filename='galaxy-nasa-4k.png' if (ASSET_DIR/'galaxy-nasa-4k.png').is_file() else 'milkyway-nasa-gaia.jpg'
 planet_files={'mercury':'mercury-nasa-messenger.jpg','venus':'venus-nasa-clouds.jpg','mars':'mars-nasa-viking.jpg','jupiter':'jupiter-nasa-cassini.jpg','saturn':'saturn-nasa-cassini.jpg','uranus':'uranus-nasa-voyager.jpg','neptune':'neptune-nasa-voyager.jpg',
               'moon':'moon-nasa-lroc.jpg'}
 material_files={'earth':'earth-nasa-october.jpg','cloud':'earth-nasa-clouds.jpg','sky':sky_filename,**planet_files,
                 'mars_height':'mars-nasa-mola.png'}
 material_units={key:i for i,key in enumerate(material_files)}
 night_path=ASSET_DIR/NIGHT_MAP
 night_enabled=night_path.is_file() and not os.environ.get('SOLAR_NO_NIGHT')
 material_enabled={'earth':earth_enabled}
 for unit,key,filename in [(i,key,filename) for i,(key,filename) in enumerate(material_files.items()) if i]:
  tex=U();gl('glGenTextures',None,[I,C.POINTER(U)])(1,C.byref(tex))
  gl('glActiveTexture',None,[U])(0x84C0+unit);gl('glBindTexture',None,[U,U])(0x0DE1,tex)
  for keyparam,val in ((0x2801,0x2601),(0x2800,0x2601),(0x2802,0x2901),(0x2803,0x812F)):param(0x0DE1,keyparam,val)
  path=ASSET_DIR/filename
  enabled=path.is_file() and not os.environ.get('SOLAR_NO_'+key.upper())
  if key=='cloud':
   texture=earth_layers(path if enabled else None,night_path if night_enabled else None)
   enabled=enabled or night_enabled
  elif key in ('mars','mars_height'):
   # The final unit holds the native MOLA grid independently of the Viking map.
   # The shared terrain taps read alpha, so match the R8 upload's swizzle.
   relief=key=='mars_height'
   if relief:
    enabled=enabled and material_enabled['mars'] and native_viking
    param(0x0DE1,0x8E45,0x1903) # GL_TEXTURE_SWIZZLE_A = GL_RED
   texture=Image.new('L' if relief else 'RGBA',(1,1))
   if enabled:
    try:
     with Image.open(path) as image:
      if relief:enabled=path.stat().st_size<=8*1024*1024 and image.mode=='L' and image.size==(5760,2880) and image.getextrema()[1]<255
      if enabled:texture=image.copy() if relief else image.convert('RGBA')
    except OSError:
     enabled=False
   if not relief:native_viking=texture.size==(1440,720)
  else:
   texture=Image.open(path).convert('RGBA') if enabled else Image.new('RGBA',(1,1),(0,0,0,255))
  material_enabled[key]=enabled
  data=C.create_string_buffer(texture.tobytes())
  internal,fmt=(0x8229,0x1903) if key=='mars_height' else (0x1908,0x1908) # R8 / RED or RGBA
  gl('glTexImage2D',None,[U,I,I,I,I,I,U,U,P])(0x0DE1,0,internal,texture.width,texture.height,0,fmt,0x1401,data)
  del data,texture
  gl('glGenerateMipmap',None,[U])(0x0DE1);param(0x0DE1,0x2801,0x2703)
  unif1i(loc(prog,(key+'_map').encode()),unit);unif1i(loc(prog,(key+'_enabled').encode()),int(enabled))
 gl('glActiveTexture',None,[U])(0x84C0)

 samples=[]
 scenes= [('default',.4,.65,35,0),('orbit',1.2,.85,35,0),('below',2.,-.6,35,0),('zoom',.4,.65,13,0),('motion',.4,.65,35,20),('north',.4,1.45,35,0),('south',.4,-1.45,35,0),('near',.4,0.,5,0),('far',.4,.65,60,0),('ring-sun',-0.262,0.016,35,0),('phase-before',.4,.65,35,2.39996/.12-.0001),('phase-after',.4,.65,35,2.39996/.12+.0001),('surface-before',.4,.65,35,2*math.pi/.015-.0001),('surface-after',.4,.65,35,2*math.pi/.015+.0001)]
 if not BENCH_ONLY:
  scenes += [('spin-still',.4,.65,35,0),('spin-quarter',.4,.65,35,30),('spin-wrap-before',.4,.65,35,119.9999),('spin-wrap-after',.4,.65,35,120.0001)]
 if os.environ.get('SOLAR_SPIN_VIDEO') and not es:
  scenes += [(f'spin-frame-{i:03d}',.4,.65,35,i*3.) for i in range(40)]
 if BENCH_ONLY: scenes=[scenes[7] if os.environ.get("SOLAR_BENCH_NEAR") else scenes[0]]
 if QUICK: scenes=[scenes[0]]
 if os.environ.get('SOLAR_VIDEO') and not es:
  scenes += [(f'frame-{i:03d}',.4+i*.025,.65+.2*math.sin(i/20),35-6*math.sin(i/35),i*.15) for i in range(90)]
 for name,yaw,pitch,distance,t in scenes:
  values=list(map(float,subprocess.check_output([str(ROOT/'solar_values'),*map(str,[yaw,pitch,distance,t])]).split()))
  if name.startswith('spin-'):
   fixed=list(map(float,subprocess.check_output([str(ROOT/'solar_values'),*map(str,[yaw,pitch,distance,0])]).split()))
   values[3:12]=fixed[3:12]
  unif3(loc(prog,b'camera_eye'),*values[:3])
  for i,phase in enumerate(values[3:11]): unif1f(loc(prog,f'orbit_phase[{i}]'.encode()),phase)
  unif1f(loc(prog,b'surface_phase'),values[11])
  for i,phase in enumerate(values[12:20]): unif1f(loc(prog,f'spin_phase[{i}]'.encode()),phase)
  gl('glDrawArrays',None,[U,I,I])(4,0,3)
  buf=(C.c_ubyte*(W*H*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,buf)
  assert gl('glGetError',U,[])()==0
  im=Image.frombytes('RGBA',(W,H),bytes(buf)).transpose(Image.Transpose.FLIP_TOP_BOTTOM)
  assert im.getchannel('A').getextrema()==(255,255)
  im.save(ROOT/f'{kind}-{name}.png');samples.append(im)
 for im in samples[1:9]: assert sum(ImageStat.Stat(ImageChops.difference(samples[0],im)).mean[:3])>.1
 for prefix in ([] if BENCH_ONLY or QUICK else ['phase','surface','spin-wrap']):
  before=Image.open(ROOT/f'{kind}-{prefix}-before.png');after=Image.open(ROOT/f'{kind}-{prefix}-after.png')
  assert sum(ImageStat.Stat(ImageChops.difference(before,after)).mean[:3])<.03
 if not BENCH_ONLY and not QUICK:
  a=Image.open(ROOT/f'{kind}-spin-still.png');b=Image.open(ROOT/f'{kind}-spin-quarter.png')
  assert sum(ImageStat.Stat(ImageChops.difference(a,b)).mean[:3])>.01, 'self-rotation must move surfaces at fixed orbit/camera'

 exploration_values=[]
 mars_height_delta={}
 if not BENCH_ONLY:
  matrix3=gl('glUniformMatrix3fv',None,[I,I,C.c_ubyte,C.POINTER(F)])
  def exploration_uniforms(program,values):
   unif2(loc(program,b'resolution'),W,H)
   unif2(loc(program,b'canvas_origin'),0,0)
   dated=len(values)==202
   unif1i(loc(program,b'ephemeris_enabled'),int(dated))
   unif1i(loc(program,b'scientific_mode'),int(dated))
   unif1i(loc(program,b'cosmic_scientific'),int(dated))
   if dated:
    offset=31
    for key,count in [('body_centers',9),('ellipse_centers',8),('ellipse_u',8),('ellipse_v',8),('body_axes',9)]:
     for i in range(count):unif3(loc(program,f'{key}[{i}]'.encode()),*values[offset+i*3:offset+i*3+3])
     offset+=count*3
   for key,filename in material_files.items():
    unif1i(loc(program,(key+'_map').encode()),material_units[key])
    enabled=material_enabled[key]
    unif1i(loc(program,(key+'_enabled').encode()),int(enabled))
   unif3(loc(program,b'camera_eye'),*values[:3])
   for i,phase in enumerate(values[3:11]):unif1f(loc(program,f'orbit_phase[{i}]'.encode()),phase)
   unif1f(loc(program,b'surface_phase'),values[11])
   for i,phase in enumerate(values[12:20]):unif1f(loc(program,f'spin_phase[{i}]'.encode()),phase)
   matrix3(loc(program,b'camera_basis'),1,0,(F*9)(*values[20:29]))
   unif1i(loc(program,b'camera_basis_enabled'),1)
   unif1f(loc(program,b'camera_focal'),values[29])
   unif1i(loc(program,b'focus_enabled'),int(values[30]>=0))
   unif1i(loc(program,b'focused_body'),int(max(0,values[30])))
  exploration_scenes=[]
  for body,name in enumerate(['sun','mercury','venus','earth','mars','jupiter','saturn','uranus','neptune']):
   exploration_scenes += [(f'focus-{name}','explore',body,0.,0.,0.,0.,0.),(f'near-{name}','orbit',body,4.,.45,-.35,.15,0.)]
  exploration_scenes += [
   ('sky-front','explore',-1,0.,0.,0.,0.,0.),
   ('sky-right','explore',-1,0.,math.pi/2,0.,0.,0.),
   ('sky-rear','explore',-1,0.,math.pi,0.,0.,0.),
   ('sky-north','explore',-1,0.,0.,math.pi/2,0.,0.),
   ('sky-south','explore',-1,0.,0.,-math.pi/2,0.,0.),
   ('sky-rolled-zoom','explore',-1,4.,1.1,.8,1.3,0.),
  ]
  dated_unix=datetime.datetime(2026,10,17,tzinfo=datetime.timezone.utc).timestamp()
  exploration_scenes += [('dated-j2000','date',-1,0.,0.,0.,0.,946728000.),('dated-2026','date',-1,0.,0.,0.,0.,dated_unix)]
  exploration_scenes += [(f'dated-{name}','date',body,0.,0.,0.,0.,dated_unix) for body,name in enumerate(['sun','mercury','venus','earth','mars','jupiter','saturn','uranus','neptune'])]
  stress_scenes=[
   ('earth-night','backlit',3,0.,0.,0.,0.,dated_unix),
   ('saturn-ring-closeup','date',6,2.,.45,-.35,.15,dated_unix),
   ('saturn-edge-on','edge-on',6,1.,0.,0.,0.,dated_unix),
   ('saturn-backlit','backlit',6,1.,0.,0.,0.,dated_unix),
  ]
  exploration_scenes+=stress_scenes
  if QUICK:
   exploration_scenes=[
    ('dated-j2000','date',-1,0.,0.,0.,0.,946728000.),
    ('dated-2026','date',-1,0.,0.,0.,0.,dated_unix),
    ('dated-sun','date',0,0.,0.,0.,0.,dated_unix),
    ('dated-saturn','date',6,0.,0.,0.,0.,dated_unix),
    ('dated-earth','date',3,0.,0.,0.,0.,dated_unix),
    ('dated-mars','date',4,0.,0.,0.,0.,dated_unix),
    ('dated-jupiter','date',5,0.,0.,0.,0.,dated_unix),
   ]+stress_scenes
  for name,mode,body,zoom,yaw,pitch,roll,seconds in exploration_scenes:
   values=list(map(float,subprocess.check_output([str(ROOT/'solar_values'),mode,*map(str,[body,zoom,yaw,pitch,roll,seconds,W,H])]).split()))
   assert len(values)==(202 if mode in ('date','edge-on','backlit') else 76),(name,len(values))
   assert all(math.isfinite(value) for value in values),(name,'nonfinite production camera/ephemeris')
   exploration_uniforms(prog,values)
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   buf=(C.c_ubyte*(W*H*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,buf)
   assert gl('glGetError',U,[])()==0
   im=Image.frombytes('RGBA',(W,H),bytes(buf)).transpose(Image.Transpose.FLIP_TOP_BOTTOM)
   assert im.getchannel('A').getextrema()==(255,255)
   im.save(ROOT/f'{kind}-{name}.png')
   if name in ('focus-mars','near-mars','dated-mars'):
    # Keep the camera, albedo, atmosphere and Sun identical. Removing
    # elevation alone must affect RGB only when both maps were available.
    unif1i(loc(prog,b'mars_height_enabled'),0)
    gl('glDrawArrays',None,[U,I,I])(4,0,3)
    gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,buf)
    assert gl('glGetError',U,[])()==0,(name,'MOLA control')
    flat=Image.frombytes('RGBA',(W,H),bytes(buf)).transpose(Image.Transpose.FLIP_TOP_BOTTOM)
    flat.save(ROOT/f'{kind}-{name}-no-mola.png')
    delta=ImageChops.difference(im,flat).convert('RGB')
    peak=max(hi for lo,hi in delta.getextrema())
    if material_enabled['mars_height']:assert peak>1,(name,'Mars relief missing',peak)
    else:assert peak==0,(name,'Mars relief without maps',peak)
    mars_height_delta[name]=peak
   exploration_values.append((name,values))
   print(f'{kind}: {name}',flush=True)
  for name in ([] if QUICK else ['mercury','earth','mars','jupiter','saturn','uranus','neptune']):
   before=Image.open(ROOT/f'{kind}-focus-{name}.png');after=Image.open(ROOT/f'{kind}-near-{name}.png')
   assert sum(ImageStat.Stat(ImageChops.difference(before,after)).mean[:3])>1., ('focus approach/orbit',name)
  dated_a=Image.open(ROOT/f'{kind}-dated-j2000.png');dated_b=Image.open(ROOT/f'{kind}-dated-2026.png')
  assert sum(ImageStat.Stat(ImageChops.difference(dated_a,dated_b)).mean[:3])>.05, 'dated orbital positions must change the rendered system'
  # A solar canvas must have the same pixels after moving to another output;
  # rendering it must leave a neighbouring theme's pixels untouched.
  half=W//2
  translated=list(map(float,subprocess.check_output([str(ROOT/'solar_values'),'date',*map(str,[3,0.,0.,0.,0.,dated_unix,half,H])]).split()))
  exploration_uniforms(prog,translated)
  unif2(loc(prog,b'resolution'),half,H)
  gl('glEnable',None,[U])(0x0C11);gl('glScissor',None,[I,I,I,I])(0,0,half,H)
  gl('glDrawArrays',None,[U,I,I])(4,0,3)
  canvas_pixels=(C.c_ubyte*(W*H*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,canvas_pixels)
  reference=Image.frombytes('RGBA',(W,H),bytes(canvas_pixels)).crop((0,0,half,H))
  gl('glDisable',None,[U])(0x0C11)
  gl('glClearColor',None,[F,F,F,F])(1.,0.,1.,1.);gl('glClear',None,[U])(0x4000)
  unif2(loc(prog,b'canvas_origin'),W-half,0)
  gl('glEnable',None,[U])(0x0C11);gl('glScissor',None,[I,I,I,I])(W-half,0,half,H)
  gl('glDrawArrays',None,[U,I,I])(4,0,3)
  gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,canvas_pixels)
  moved=Image.frombytes('RGBA',(W,H),bytes(canvas_pixels))
  assert moved.crop((W-half,0,W,H)).tobytes()==reference.tobytes(), 'canvas origin must preserve camera rays and material gradients'
  assert moved.crop((0,0,W-half,H)).getextrema()==((255,255),(0,0),(255,255),(255,255)), 'solar canvas overwrote an adjacent theme'
  moved.transpose(Image.Transpose.FLIP_TOP_BOTTOM).save(ROOT/f'{kind}-independent-output.png')
  gl('glDisable',None,[U])(0x0C11)
  unif2(loc(prog,b'canvas_origin'),0,0);unif2(loc(prog,b'resolution'),W,H)
  # Restore the original overview before partial-damage and performance checks.
  for key in [b'ephemeris_enabled',b'scientific_mode',b'cosmic_scientific',b'focus_enabled']:unif1i(loc(prog,key),0)
  unif1i(loc(prog,b'camera_basis_enabled'),0)
  values=list(map(float,subprocess.check_output([str(ROOT/'solar_values'),'.4','.65','35','0']).split()))
  unif3(loc(prog,b'camera_eye'),*values[:3])
  for i,phase in enumerate(values[3:11]):unif1f(loc(prog,f'orbit_phase[{i}]'.encode()),phase)
  unif1f(loc(prog,b'surface_phase'),values[11])
  for i,phase in enumerate(values[12:20]):unif1f(loc(prog,f'spin_phase[{i}]'.encode()),phase)
 # A partial repair must not touch pixels outside the compositor scissor.
 gl('glClearColor',None,[F,F,F,F])(1.,0.,1.,1.);gl('glClear',None,[U])(0x4000)
 gl('glEnable',None,[U])(0x0C11);gl('glScissor',None,[I,I,I,I])(W//4,H//4,W//2,H//2)
 gl('glDrawArrays',None,[U,I,I])(4,0,3)
 buf=(C.c_ubyte*(W*H*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,buf)
 sc=Image.frombytes('RGBA',(W,H),bytes(buf));assert sc.getpixel((0,0))==(255,0,255,255);assert sc.getpixel((W//2,H//2))!=(255,0,255,255)
 gl('glDisable',None,[U])(0x0C11)
 finish=gl('glFinish',None,[]);finish();timings=[]
 for _ in range(0 if QUICK else 6):
  start=time.perf_counter();gl('glDrawArrays',None,[U,I,I])(4,0,3);finish();timings.append((time.perf_counter()-start)*1000.)
 results[kind]={'renderer':renderer,'version':version,'profile':PROFILE,'samples':len(samples),'exploration_frames':len(exploration_values),'scissor_preserved':True,'independent_canvas_translation_preserved':not BENCH_ONLY,'resolution':[W,H]}
 if timings:results[kind]['median_full_frame_ms']=statistics.median(timings)
 if mars_height_delta:results[kind]['mars_height_peak_delta']=mars_height_delta

 # Compile diagnostics from the actual production functions, not Python copies.
 if not BENCH_ONLY and PROFILE!='preview':
  def diagnostic_program(fragment):
   shader=compile(fragment,0x8B30);program=gl('glCreateProgram',U,[])()
   attach(program,vs);attach(program,shader);gl('glLinkProgram',None,[U])(program)
   ok=I();gl('glGetProgramiv',None,[U,U,C.POINTER(I)])(program,0x8B82,C.byref(ok));assert ok.value
   gl('glUseProgram',None,[U])(program)
   return program

  # Re-render each camera with every body admitted. This exercises the full
  # silhouette classifier and atmospheric integration, including subpixel
  # samples outside the solid surface and light beyond the ringed planet.
  if 'bool body_candidate(' in source:
   start=source.index('{',source.index('bool body_candidate('))+1
   unculled=diagnostic_program(source[:start]+'return true;'+source[start:])
   for name,values in exploration_values:
    exploration_uniforms(unculled,values)
    gl('glDrawArrays',None,[U,I,I])(4,0,3)
    pixels=(C.c_ubyte*(W*H*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,pixels)
    assert gl('glGetError',U,[])()==0,(name,'GL error rendering unculled reference')
    with Image.open(ROOT/f'{kind}-{name}.png') as frame:
     assert frame.transpose(Image.Transpose.FLIP_TOP_BOTTOM).tobytes()==bytes(pixels),(name,'solar culling changed the frame')
    if args.bench_culling:
     # Warm both programs and alternate which goes first. Synchronize outside
     # readback, uploads and context setup. Performance is reported, never gated.
     times={prog:[],unculled:[]}
     use=gl('glUseProgram',None,[U])
     draw=gl('glDrawArrays',None,[U,I,I])
     use(prog);exploration_uniforms(prog,values)
     for index in range(10):
      for program in ((prog,unculled) if index%2 else (unculled,prog)):
       use(program);finish()
       t=time.perf_counter();draw(4,0,3);finish()
       if index: times[program].append((time.perf_counter()-t)*1000)
     results[kind].setdefault('median_draw_ms',{})[name]={
      'all_bodies':statistics.median(times[unculled]),'culled':statistics.median(times[prog])}
     use(unculled)
   results[kind]['unculled_reference_frames']=len(exploration_values)

  # A ray parallel to -Z at projected x = f times the half-width hits
  # exactly when |f| < 1. Its half-chord follows directly from that ellipse.
  # Vary camera distance independently: near the limb b² - ac used to lose
  # the small difference between two large squared eye distances.
  # Older revisions supplied through SOLAR_SHADER use a different signature.
  stable_projection='SOLAR_SHADER' not in os.environ or 'out float along,out float impact2' in source
  if stable_projection:
   diagnostic_program(source[:source.index('void main(){')]+r"""
void main(){
 int row=int(gl_FragCoord.y);
 int id=int[6](1,2,5,6,7,8)[row%6];
 float r=radius[id],k=polar_ratio[id];
 float distance=float[3](27.5,35.,60.)[row/18];
 float angle=float[3](0.,.75,1.57)[(row/6)%3];
 vec3 axis=vec3(sin(angle),0.,cos(angle));
 float scale=sqrt(k*k+(1.-k*k)*axis.z*axis.z);
 float f=1.+(gl_FragCoord.x-48.)*.0002;
 vec3 q=vec3(r*scale*f,0.,distance);
 float along,impact2;
 vec2 interval=spheroid_interval(q,vec3(0,0,-1),vec3(0),r,axis,k,along,impact2);
 bool hit=interval.x<interval.y;
 float expected=r*k*sqrt(max(0.,1.-f*f))/scale;
 float half_chord=hit?(interval.y-interval.x)*.5:0.;
 bool valid=(f<1.)==hit && abs(expected-half_chord)<.0001;
 frag_color=valid?vec4(0,1,0,1):vec4(1,0,0,1);
}
""")
   gl('glViewport',None,[I,I,I,I])(0,0,96,54)
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   pixels=(C.c_ubyte*(96*54*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,96,54,0x1908,0x1401,pixels)
   assert gl('glGetError',U,[])()==0,'GL error during distant limb probes'
   assert bytes(pixels)==bytes([0,255,0,255])*(96*54),('inaccurate distant limb intersections',sum(pixels[::4])//255)
   results[kind]['distant_limb_probes']=96*54

  # CPU hit tests and the actual GLSL ray/sphere/ring functions must agree for
  # the complete 360-degree camera, close-up tracking, lens and polar poses.
  hit_call='body_intersection(i,camera_eye,ray)' if 'float body_intersection(' in source else 'sphere(camera_eye,ray,center(i),radius[i])'
  if stable_projection:hit_call='body_intersection(i,camera_eye,ray,along,impact2)'
  picking=diagnostic_program(source[:source.index('void main(){')]+r"""
void main(){
 vec2 pixel=gl_FragCoord.xy*resolution/vec2(9.,5.);
 float inverse_length;vec3 right,up;
 vec3 ray=solar_ray(pixel,inverse_length,right,up);
 float nearest=1e5,along,impact2;int body=-1;
 for(int i=0;i<9;i++){if(focus_enabled!=0&&focused_body!=i)continue;float distance=BODY_INTERSECTION_CALL;if(distance<nearest){nearest=distance;body=i;}}
 vec3 normal=body_axis(6),saturn=center(6);float denominator=dot(ray,normal);
 if((focus_enabled==0||focused_body==6)&&abs(denominator)>.0001){float distance=dot(saturn-camera_eye,normal)/denominator;
  if(distance>0.&&distance<nearest){float opacity=ring_opacity(length(camera_eye+ray*distance-saturn));if(opacity>.001)body=6;}}
 frag_color=vec4(vec3(float(body+1)/10.),1.);
}
""".replace('BODY_INTERSECTION_CALL',hit_call))
  gl('glViewport',None,[I,I,I,I])(0,0,9,5)
  for name,values in exploration_values:
   exploration_uniforms(picking,values)
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   pixels=(C.c_ubyte*(9*5*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,9,5,0x1908,0x1401,pixels)
   expected=[round((body+1)*255/10) for body in values[-45:]]
   actual=list(pixels)[::4]
   assert all(abs(a-b)<=1 for a,b in zip(actual,expected)),('CPU/GLSL scene picks',name,actual,expected)
  results[kind]['exploration_pick_probes']=45*len(exploration_values)
  assert gl('glGetError',U,[])()==0,'GL error during production picking probes'

  # Test HDR values before tone mapping: an 8-bit opaque PNG cannot reveal a
  # NaN that the driver clamped to black. Exercise the actual shade function at
  # the same dated, grazing-ring and backlit cameras as the reviewable images.
  filtered_limb='SOLAR_SHADER' not in os.environ or 'struct LimbFilter' in source
  finite=diagnostic_program(source[:source.index('void main(){')]+r"""
void main(){
 vec2 pixel=gl_FragCoord.xy*resolution/vec2(96.,54.);
 EDGE_RESULT unused;vec3 linear=shade(pixel,false,FOCUS_ARG unused);
 vec3 displayed=pow(tone(linear),vec3(1./2.2));
 bool valid=!any(isnan(linear))&&!any(isinf(linear));
 valid=valid&&!any(isnan(displayed))&&!any(isinf(displayed));
 valid=valid&&all(greaterThanEqual(linear,vec3(-.00001)));
 frag_color=valid?vec4(0.,1.,0.,1.):vec4(1.,0.,0.,1.);
}
""".replace('EDGE_RESULT','LimbFilter' if filtered_limb else 'bool')
   .replace('FOCUS_ARG','focus_enabled!=0,' if 'uniform float flight_overview;' in source else ''))
  gl('glViewport',None,[I,I,I,I])(0,0,96,54)
  for name,values in exploration_values:
   exploration_uniforms(finite,values)
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   pixels=(C.c_ubyte*(96*54*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,96,54,0x1908,0x1401,pixels)
   assert bytes(pixels)==bytes([0,255,0,255])*(96*54),(name,'nonfinite or negative HDR shading')
   assert gl('glGetError',U,[])()==0,(name,'GL error during HDR probes')
  results[kind]['finite_hdr_probes']=96*54*len(exploration_values)

  # One row per moon. At constant incidence and emission only resolved
  # illustrative material may vary. Sample the auroral oval in blue.
  # Older SOLAR_SHADER comparisons lack the filtered shading signatures.
  if 'SOLAR_SHADER' not in os.environ or 'vec3 moon_material(' in source:
   moon_probe=diagnostic_program(source[:source.index('void main(){')]+r"""
void main(){
 int m=int(gl_FragCoord.y);
 float a=2.*PI*gl_FragCoord.x/96.;
 vec3 n=vec3(.6*cos(a),.6*sin(a),.8),p=moon_centers[m],ray=vec3(0,0,-1);
 vec3 fine=shade_moon(m,p,n,ray,.0007);
 vec3 far_color=shade_moon(m,p,n,ray,.25);
 vec3 pole=normalize(vec3(-.1544,.9868,.048)),east=normalize(cross(pole,vec3(0,0,1)));
 float r=.20+.05*gl_FragCoord.y;
 vec3 oval=pole*sqrt(1.-r*r)+r*(cos(a)*east+sin(a)*cross(east,pole));
 vec3 glow=earth_aurora(oval,-pole,.78,scientific_mode!=0,.0007);
 bool valid=earth_aurora(oval,pole,.78,false,.0007)==vec3(0)
         && earth_aurora(east,-east,.78,false,.0007)==vec3(0)
         && all(greaterThanEqual(min(fine,far_color),vec3(0)))
         && all(greaterThanEqual(glow,vec3(0)))
         && !any(isnan(fine+far_color+glow)) && !any(isinf(fine+far_color+glow));
 frag_color=vec4(.5*length(fine),.5*length(far_color),glow.g,valid?1.:0.);
}
""")
   for m in range(6):unif3(loc(moon_probe,f'moon_centers[{m}]'.encode()),0.,0.,-6.)
   unif1i(loc(moon_probe,b'moon_map'),material_units['moon'])
   gl('glViewport',None,[I,I,I,I])(0,0,96,6)
   probe_pixels=(C.c_ubyte*(96*6*4))()
   modes=[(0,0),(0,1),(1,1)] if material_enabled['moon'] else [(0,0),(1,0)]
   for scientific,mapped in modes:
    unif1i(loc(moon_probe,b'scientific_mode'),scientific)
    unif1i(loc(moon_probe,b'moon_enabled'),mapped)
    gl('glDrawArrays',None,[U,I,I])(4,0,3)
    gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,96,6,0x1908,0x1401,probe_pixels)
    assert gl('glGetError',U,[])()==0 and min(probe_pixels[3::4])==255,'invalid moon or aurora shading'
    for m in range(6):
     row=probe_pixels[m*384:(m+1)*384]
     assert max(row[1::4])-min(row[1::4])<=1,('unfiltered distant satellite',m)
     if scientific:assert row[::4]==row[1::4],('invented scientific moon detail',m)
     else:assert max(row[::4])-min(row[::4])>3,('missing close satellite detail',m)
    if not scientific:
     peak=max(probe_pixels[2::4])
     if not mapped:fallback=probe_pixels[:384:4]
     else:
      delta=max(abs(a-b) for a,b in zip(fallback,probe_pixels[:384:4]))
      assert delta>3,('LROC map had no effect on a resolved Moon',delta)
      results[kind]['lunar_map_peak_delta']=delta
    else:assert 0<max(probe_pixels[2::4])<peak,('missing or unattenuated aurora',peak)
   results[kind]['moon_aurora_probes']=96*6*len(modes)
   gl('glViewport',None,[I,I,I,I])(0,0,96,54)

  if filtered_limb:
   # Test the actual tone-mapped silhouette while the globe moves and
   # grows past the framebuffer. A uniform sky isolates the curved edge
   # and the ring seen behind it from the far brighter catalogue stars.
   gl('glUseProgram',None,[U])(prog)
   peaks={}
   for scene in ('saturn-edge-on','saturn-backlit','saturn-ring-closeup'):
    camera=next(values for name,values in exploration_values if name==scene)
    exploration_uniforms(prog,camera)
    unif2(loc(prog,b'resolution'),96,54)
    unif1i(loc(prog,b'sky_enabled'),0)
    peaks[scene]=[]
    for focal in (1.5,2.7,4.8):
     unif1f(loc(prog,b'camera_focal'),focal)
     previous=None
     peak=0
     for step in range(9):
      unif2(loc(prog,b'canvas_origin'),0.,step/8)
      gl('glDrawArrays',None,[U,I,I])(4,0,3)
      gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,96,54,0x1908,0x1401,pixels)
      green=Image.frombytes('RGBA',(96,54),bytes(pixels)).getchannel('G')
      if previous is not None:peak=max(peak,ImageChops.difference(green,previous).getextrema()[1])
      previous=green
     assert 4<peak<42,('partial silhouette peak per 1/8 pixel',scene,focal,peak)
     peaks[scene].append(peak)
   assert gl('glGetError',U,[])()==0,'GL error during silhouette motion probes'
   results[kind]['silhouette_peak_step']=peaks

  if 'vec4 solar_ring_scatter(' in source:
   optics_source=source[:source.index('void main(){')]+r"""
void main(){
 int column=int(gl_FragCoord.x),row=int(gl_FragCoord.y);
 float r=1.22+float(column)/31.0*1.07;
 float mu=float(row%8)/7.0;
 // Include exactly equal and nearly equal opposite-side direction cosines.
 float sun_mu=clamp(mu+(column%3==0?0.000001:0.0),0.0,1.0);
 vec3 axis=vec3(0,1,0);
 vec3 view=vec3(sqrt(max(0.0,1.0-mu*mu)),mu,0);
 vec3 sun=vec3(-sqrt(max(0.0,1.0-sun_mu*sun_mu)),sun_mu*(row<8?1.0:-1.0),0);
 vec4 ring=solar_ring_scatter(vec3(r,0,0),axis,view,sun,.0001,.0005,true,.90203756);
 bool valid=!any(isnan(ring))&&!any(isinf(ring));
 valid=valid&&all(greaterThanEqual(ring,vec4(0)))&&ring.a<=1.0;
 vec4 gap=solar_ring_scatter(vec3(2.0,0,0),axis,view,sun,.0001,.0005,true,.90203756);
 valid=valid&&gap==vec4(0);
 // At grazing incidence the dense B ring is opaque. Two samples mirrored
 // around its outer edge must then transmit exactly one pixel's background,
 // even when one centre falls inside the empty Cassini division.
 vec3 grazing=normalize(vec3(0,.01,1));
 float offset=(float(column)-15.5)*.002;
 vec4 left=solar_ring_scatter(vec3(1.951-offset,0,0),axis,grazing,sun,.06,.0005,true,.90203756);
 vec4 right=solar_ring_scatter(vec3(1.951+offset,0,0),axis,grazing,sun,.06,.0005,true,.90203756);
 valid=valid&&abs(left.a+right.a-1.)<.003;
 if(abs(offset)<.004)valid=valid&&abs(left.a-.5)<.1;
 float hidden=solar_ring_body_shadow(vec3(1.8,0,0),axis,vec3(-1,0,0),.0001,.0005,.90203756);
 float exposed=solar_ring_body_shadow(vec3(-1.8,0,0),axis,vec3(-1,0,0),.0001,.0005,.90203756);
 valid=valid&&hidden==0.0&&exposed==1.0;
 vec3 corona_ray=normalize(vec3(1.5,0,-8));
 vec3 masked=solar_corona(vec3(0,0,8),corona_ray,vec3(0),1.0,4.0,.001,true);
 vec3 visible=solar_corona(vec3(0,0,8),corona_ray,vec3(0),1.0,10000.0,.001,true);
 valid=valid&&masked==vec3(0)&&all(greaterThan(visible,vec3(0)));
 // SOLAR_IMAGING_CHECK
 vec3 disc=solar_photosphere(vec3(0,0,1),1.0,.001,true);
 vec3 limb=solar_photosphere(vec3(0,0,1),0.0,.001,true);
 valid=valid&&all(greaterThan(disc,limb))&&all(greaterThan(limb,vec3(0)));
 frag_color=valid?vec4(0,1,0,1):vec4(1,0,0,1);
}
"""
   if 'vec3 solar_imaging_glow(' in source:
    optics_source=optics_source.replace('// SOLAR_IMAGING_CHECK',r"""
 vec3 masked_glow=solar_imaging_glow(vec3(0,0,8),corona_ray,vec3(0),1.0,4.0,.001,true);
 vec3 visible_glow=solar_imaging_glow(vec3(0,0,8),corona_ray,vec3(0),1.0,10000.0,.001,true);
 valid=valid&&masked_glow==vec3(0)&&all(greaterThan(visible_glow,vec3(0)));
""")
   optics=diagnostic_program(optics_source)
   gl('glViewport',None,[I,I,I,I])(0,0,32,16)
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   pixels=(C.c_ubyte*(32*16*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,32,16,0x1908,0x1401,pixels)
   assert bytes(pixels)==bytes([0,255,0,255])*(32*16),'ring transmission, Cassini gap, shadow, corona or limb-darkening regression'
   assert gl('glGetError',U,[])()==0,'GL error during solar optics probes'
   results[kind]['solar_optics_probes']=32*16

   # Probe the same patch at two pixel footprints. Red and green carry
   # granulation and ring brightness, blue flags an invalid lighting result.
   detail_source=source[:source.index('void main(){')]+r"""
void main(){
 float footprint=gl_FragCoord.y<1. ? .0005 : .16;
 vec3 n=normalize(vec3((gl_FragCoord.x-48.)*.0015,.08,1.));
 float grain=solar_granulation(n,footprint,true);
 float r=1.56+gl_FragCoord.x*.0037;
 vec3 axis=vec3(0,1,0);
 vec4 ring=solar_ring_scatter(vec3(r,0,0),axis,axis,axis,footprint,.0005,true,.90203756);
 float ice=solar_optics_tone(ring.rgb*ring.a).g;
 vec3 base=vec3(.70,.65,.51);
 vec3 direct=planet_cloud_light(5,base,1.,1.);
 vec3 night=planet_cloud_light(5,base,0.,.04);
 vec3 limb=planet_cloud_light(5,base,1.,.04);
 bool valid=distance(direct,base)<.0001 && night==vec3(0)
         && all(lessThan(limb,direct)) && all(greaterThan(limb,vec3(0)));
 frag_color=vec4(grain*.5,ice,valid?0.:1.,1.);
}
"""
   diagnostic_program(detail_source)
   gl('glViewport',None,[I,I,I,I])(0,0,96,2)
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   pixels=(C.c_ubyte*(96*2*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,96,2,0x1908,0x1401,pixels)
   assert gl('glGetError',U,[])()==0,'GL error during filtered optical detail probes'
   assert not any(pixels[2::4]),'cloud lighting lost its unlit side or limb attenuation'
   assert max(pixels[384::4])-min(pixels[384::4])<=1,'unresolved solar grain did not average away'
   assert statistics.pstdev(pixels[:384:4])>8,'resolved solar granulation disappeared'
   assert statistics.pstdev(pixels[1:384:4])>statistics.pstdev(pixels[385::4])+2,'ringlets lost detail or alias at distance'

  # Put all eight tracks on a single known ellipse and move the bodies out
  # of view. Check contrast and width in the actual tone-mapped framebuffer.
  # Edge-on, the projected guide must still end at the orbit, not span the sky.
  gl('glUseProgram',None,[U])(prog)
  gl('glViewport',None,[I,I,I,I])(0,0,96,54)
  guide_camera=next(values for name,values in exploration_values if name=='dated-2026')
  exploration_uniforms(prog,guide_camera)
  unif2(loc(prog,b'resolution'),96,54)
  unif3(loc(prog,b'camera_eye'),0.,0.,28.)
  unif1i(loc(prog,b'camera_basis_enabled'),0)
  unif1i(loc(prog,b'sky_enabled'),0)
  for i in range(9):unif3(loc(prog,f'body_centers[{i}]'.encode()),100.+10.*i,0.,0.)
  previous_guide=None
  guide_peak=0
  # Cross the orbit plane, moving the projected edge about 1/8 pixel per
  # sample. At precisely zero inclination both sides project onto one line.
  for tilt in [1.,*(step/162. for step in range(-6,7))]:
   for i in range(8):
    unif3(loc(prog,f'ellipse_centers[{i}]'.encode()),0.,0.,0.)
    unif3(loc(prog,f'ellipse_u[{i}]'.encode()),7.,0.,0.)
    unif3(loc(prog,f'ellipse_v[{i}]'.encode()),0.,7.*tilt,7.*math.sqrt(1.-tilt*tilt))
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   pixels=(C.c_ubyte*(96*54*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,96,54,0x1908,0x1401,pixels)
   image=Image.frombytes('RGBA',(96,54),bytes(pixels)).convert('L')
   guide={(x,y) for x in range(96) for y in range(54) if image.getpixel((x,y))>30}
   if tilt==1.:
    # 7 units at distance 28 with a 1.5 lens on the 54-pixel short side.
    assert 105<len(guide)<280 and all(abs(math.hypot(x-47.5,y-26.5)-20.25)<1.5 for x,y in guide),'missing or imprecise face-on guide'
   else:
    assert len(guide)>30 and all(abs(x-47.5)<23 and abs(y-26.5)<2.5 for x,y in guide),'unbounded or missing edge-on guide'
    if previous_guide is not None:
     guide_peak=max(guide_peak,ImageChops.difference(image,previous_guide).getextrema()[1])
    previous_guide=image
  assert 0<guide_peak<24,('grazing orbit flashed or stopped moving',guide_peak)
  results[kind]['grazing_guide_peak_step']=guide_peak

  # A real foreground globe must erase the Sun behind it, including the Sun's
  # corona. Compare the actual production frame against an isolated foreground
  # frame; retain a Sun-only control so a missing/black Sun cannot pass the test.
  fixture=list(guide_camera)
  fixture[:3]=[0.,0.,8.]
  fixture[20:29]=[1.,0.,0.,0.,1.,0.,0.,0.,-1.]
  fixture[29]=1.5
  fixture[31:34]=[0.,0.,0.]
  fixture[34:37]=[0.,0.,4.]
  for body in range(2,9):fixture[31+3*body:34+3*body]=[100.+10.*body,0.,0.]
  gl('glUseProgram',None,[U])(prog)
  gl('glViewport',None,[I,I,I,I])(0,0,W,H)
  occultation=[]
  for focus in (1,-1,0):
   fixture[30]=focus
   exploration_uniforms(prog,fixture)
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   pixels=(C.c_ubyte*(W*H*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,pixels)
   occultation.append(Image.frombytes('RGBA',(W,H),bytes(pixels)))
   assert gl('glGetError',U,[])()==0,'GL error during foreground occultation'
  patch=(W//2-2,H//2-2,W//2+2,H//2+2)
  assert occultation[0].crop(patch).tobytes()==occultation[1].crop(patch).tobytes(),'Sun/corona leaked through the foreground globe'
  assert min(ImageStat.Stat(occultation[2].crop(patch)).mean[:3])>100.,'occultation control must contain an illuminated Sun'
  assert sum(ImageStat.Stat(ImageChops.difference(occultation[1].crop(patch),occultation[2].crop(patch))).mean[:3])>100.,'foreground globe failed to occult the Sun'
  occultation[1].transpose(Image.Transpose.FLIP_TOP_BOTTOM).save(ROOT/f'{kind}-foreground-occultation.png')
  results[kind]['foreground_solar_occultation']=True

  # In flight the same rays render both the occluded system and the isolated
  # Sun. Compare the production output against both endpoints, including the
  # foreground silhouette. Revisiting a weight must not depend on direction.
  if 'uniform float flight_overview;' in source:
   weight=loc(prog,b'flight_overview')
   assert weight>=0
   flight_hashes={}
   peak=0
   for fraction in (1.,.75,.5,.25,.5,1.,0.):
    unif1f(weight,fraction)
    gl('glDrawArrays',None,[U,I,I])(4,0,3)
    gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,pixels)
    actual=bytes(pixels)
    if fraction in flight_hashes:
     assert flight_hashes[fraction]==hashlib.sha256(actual).digest(),'reversing a flight changed a repeated view'
    if fraction in (0.,1.):
     assert actual==occultation[2-int(fraction)].tobytes(),'solar flight endpoint changed'
    else:
     # Sample the centre, sunlit annulus and sky in display-linear light.
     for y in range(0,H,max(1,H//48)):
      for x in range(0,W,max(1,W//80)):
       for channel,(wide,close) in enumerate(zip(occultation[1].getpixel((x,y))[:3],occultation[2].getpixel((x,y))[:3])):
        expected=(fraction*wide**2.2+(1.-fraction)*close**2.2)**(1/2.2)
        peak=max(peak,abs(actual[4*(y*W+x)+channel]-expected))
    flight_hashes[fraction]=hashlib.sha256(actual).digest()
   assert peak<1.1,('solar flight blend error',peak)
   assert gl('glGetError',U,[])()==0,'GL error during solar flight'
   results[kind]['flight_blend_peak_error']=peak

  # Move the focused Earth and camera together across the Sun. Override
  # only the packed alpha lookup, preserving actual clouds and mip levels.
  if earth_enabled and night_enabled and 'earth_night_emission(' in source:
   fixture[30]=3
   gl('glActiveTexture',None,[U])(0x84C0+material_units['cloud'])
   for side,center_z in (('night',4.),('day',-8.)):
    fixture[40:43]=[0.,0.,center_z]
    fixture[:3]=[0.,0.,center_z+4.]
    exploration_uniforms(prog,fixture)
    frames=[]
    for alpha in (1,0x1906): # GL_ONE, then restore GL_ALPHA
     param(0x0DE1,0x8E45,alpha) # GL_TEXTURE_SWIZZLE_A
     gl('glDrawArrays',None,[U,I,I])(4,0,3)
     gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,pixels)
     assert gl('glGetError',U,[])()==0,'Earth night texture control'
     frames.append(Image.frombytes('RGBA',(W,H),bytes(pixels)).convert('RGB'))
    delta=ImageChops.difference(*frames)
    if side=='day':
     assert delta.getbbox() is None,'night lights changed the illuminated hemisphere'
    else:
     peak=delta.getextrema()[0][1]
     assert peak>5,('night hemisphere missing Earth lights',peak)
     results[kind]['earth_night_peak_delta']=peak
   gl('glActiveTexture',None,[U])(0x84C0)

  # Keep albedo and cloud density fixed while exercising the actual normals,
  # illumination, atmospheric shell and shadows. Rotating body-fixed clouds is
  # intentional; it must not make this world-lighting control a moving material.
  material_call=next((call for call in ('material(body,direction,direction_dx,direction_dy)','material(body,n,normal_dx,normal_dy)') if call in source),None)
  assert material_call,'world-lighting control must replace the production material call'
  lighting=diagnostic_program(source.replace(material_call,'vec3(.5)'))
  gl('glViewport',None,[I,I,I,I])(0,0,W,H)
  unif2(loc(lighting,b'resolution'),W,H)
  unif1i(loc(lighting,b'scientific_mode'),1)
  unif1i(loc(lighting,b'cloud_enabled'),0)
  v=list(map(float,subprocess.check_output([str(ROOT/'solar_values'),'.4','.65','35','0']).split()))
  unif3(loc(lighting,b'camera_eye'),*v[:3])
  for i,phase in enumerate(v[3:11]):unif1f(loc(lighting,f'orbit_phase[{i}]'.encode()),phase)
  images=[]
  for phase in (0.,2.):
   for i in range(8):unif1f(loc(lighting,f'spin_phase[{i}]'.encode()),phase)
   gl('glDrawArrays',None,[U,I,I])(4,0,3)
   pixels=(C.c_ubyte*(W*H*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,pixels)
   images.append(bytes(pixels))
  assert images[0]==images[1],'self-rotation must not move world-space illumination'
  assert gl('glGetError',U,[])()==0,'GL error during world-lighting control'
  results[kind]['spin_independent_world_lighting']=True

 if not BENCH_ONLY and not QUICK:
  detail=diagnostic_program(source[:source.index('void main(){')]+r"""
void main(){
 vec3 q=normalize(vec3(gl_FragCoord.x*.037-.3,.51,.79));
 float coarse=surface_detail(q,.1),fine=surface_detail(q,.000001);
 bool ok=abs(coarse)<.000001&&detail_weight(.1,32.)==0.&&detail_weight(.000001,32.)==1.;
 ok=ok&&!isnan(fine)&&!isinf(fine)&&abs(fine)<1.;
 float crater=crater_detail(q,.000001);
 ok=ok&&!isnan(crater)&&!isinf(crater)&&abs(crater)<1.;
 frag_color=ok?vec4(0.,clamp(.5+fine,0.,1.),0.,1.):vec4(1.,0.,0.,1.);
}
""")
  gl('glViewport',None,[I,I,I,I])(0,0,16,1);gl('glDrawArrays',None,[U,I,I])(4,0,3)
  pixels=(C.c_ubyte*64)();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,16,1,0x1908,0x1401,pixels)
  assert all(pixels[i*4]==0 and pixels[i*4+2]==0 and pixels[i*4+3]==255 for i in range(16)),('filtered surface detail',list(pixels))
  assert max(pixels[1::4])-min(pixels[1::4])>4,'zoom must reveal spatial surface structure'
  results[kind]['surface_detail_probes']=16
  gl('glViewport',None,[I,I,I,I])(0,0,W,H)

  # Actual production materials on diagnostic close-up spheres (not a camera view).
  atlas=diagnostic_program(source[:source.index('void main(){')]+r"""
void main(){
 vec2 cell=vec2(resolution.x/4.,resolution.y/2.);
 ivec2 index=ivec2(gl_FragCoord.xy/cell);
 int body=index.x+4*index.y+1;
 vec2 uv=(mod(gl_FragCoord.xy,cell)-cell*.5)/(min(cell.x,cell.y)*.43);
 float rr=dot(uv,uv);vec3 color=vec3(.003);
 if(rr<1.){vec3 n=vec3(uv,sqrt(1.-rr));vec3 albedo=material(body,n,vec3(0),vec3(0));
  float diffuse=max(0.,dot(n,normalize(vec3(-.45,.55,1.))));
  color=pow(albedo,vec3(2.2))*(.13+2.3*diffuse);}
 frag_color=vec4(pow(tone(color),vec3(1./2.2)),1.);
}
""")
  unif2(loc(atlas,b'resolution'),W,H)
  for key,unit in material_units.items():
   unif1i(loc(atlas,(key+'_map').encode()),unit)
   enabled=material_enabled[key]
   unif1i(loc(atlas,(key+'_enabled').encode()),int(enabled))
  gl('glDrawArrays',None,[U,I,I])(4,0,3)
  buf=(C.c_ubyte*(W*H*4))();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,W,H,0x1908,0x1401,buf)
  Image.frombytes('RGBA',(W,H),bytes(buf)).transpose(Image.Transpose.FLIP_TOP_BOTTOM).save(ROOT/f'{kind}-material-closeups.png')
  probe_source=source[:source.index('void main(){')].replace('uniform float orbit_phase[8];','float orbit_phase[8];')+'''
uniform float orbit_before[8];
uniform float orbit_after[8];
void main(){
 int body=int(gl_FragCoord.x)+1;
 for(int i=0;i<8;i++)orbit_phase[i]=orbit_before[i];
 vec3 p=center(body);
 for(int i=0;i<8;i++)orbit_phase[i]=orbit_after[i];
 vec3 angular=normalize(cross(p,center(body)-p));
 vec3 axis=body_axis(body), x=normalize(cross(axis,vec3(0,0,1))),z=cross(x,axis);
 float expected=cos(obliquity[body-1]*PI/180.);
 bool ok=abs(dot(angular,axis)-expected)<.002;
 ok=ok&&length(surface_point(body,axis)-vec3(0,1,0))<.0001;
 vec3 local=normalize(vec3(.3,.4,.5));
 vec3 turned=rotate_y(local,-spin_phase[body-1]);
 vec3 world=x*turned.x+axis*turned.y+z*turned.z;
 ok=ok&&length(surface_point(body,world)-local)<.0001;
 // Positive body rotation has angular momentum along the chosen physical axis.
 vec3 moved=rotate_y(local,-spin_phase[body-1]-.001);
 vec3 next=x*moved.x+axis*moved.y+z*moved.z;
 ok=ok&&dot(cross(world,next-world),axis)>0.;
 frag_color=ok?vec4(0,1,0,1):vec4(1,0,0,1);
}
'''
  probe=diagnostic_program(probe_source)
  for label,t in [('orbit_before',0),('orbit_after',.1)]:
   v=list(map(float,subprocess.check_output([str(ROOT/'solar_values'),'0','0','35',str(t)]).split()))
   for i,phase in enumerate(v[3:11]):unif1f(loc(probe,f'{label}[{i}]'.encode()),phase)
  for i in range(8):unif1f(loc(probe,f'spin_phase[{i}]'.encode()),.7+i*.4)
  gl('glViewport',None,[I,I,I,I])(0,0,8,1);gl('glDrawArrays',None,[U,I,I])(4,0,3)
  pixels=(C.c_ubyte*32)();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,8,1,0x1908,0x1401,pixels)
  assert list(pixels)==[0,255,0,255]*8, ('actual axis/direction/rigid UV probes',list(pixels))
  results[kind]['rigid_axis_direction_probes']=8
  # Production spherical UV gradients must keep longitude detail across atan's
  # wrap, including close to both poles, independently of derivative quads.
  gradient_source=source[:source.index('void main(){')]+r"""
void main(){
 float longitude=PI+(gl_FragCoord.x-3.3)*.001;
 float latitude=gl_FragCoord.x<2.?-1.56:gl_FragCoord.x>6.?1.56:0.;
 float sl=sin(longitude),cl=cos(longitude),sp=sin(latitude),cp=cos(latitude);
 vec3 n=vec3(cp*sl,sp,cp*cl);
 vec3 dx=cross(vec3(0,1,0),n)*.001;
 vec3 dy=vec3(-sp*sl,cp,-sp*cl)*.001;
 vec2 gx=equirect_gradient(n,dx),gy=equirect_gradient(n,dy);
 bool ok=length(gx-vec2(.001/(2.*PI),0.))<.000001;
 ok=ok&&length(gy-vec2(0.,-.001/PI))<.000001;
 vec2 uv=planet_uv(n);
 ok=ok&&textureGrad(earth_map,uv,gx,gy).r>.85;
 // A symmetric seam fixture alone cannot catch a reversed continent. With
 // zero spin, the red channel is darker east of the central meridian.
 int body=int(gl_FragCoord.x)+1;
 vec3 east=normalize(cross(body_axis(body),vec3(0,0,1)));
 vec3 zero=vec3(0);
 ok=ok&&material(body,east,zero,zero).r<.38&&material(body,-east,zero,zero).r>.62;
 if(body==3)ok=ok&&earth_clouds(east,zero,zero).x<.35&&earth_clouds(-east,zero,zero).x>.65;
 frag_color=ok?vec4(0,1,0,1):vec4(1,0,0,1);
}
"""
  gradient_program=diagnostic_program(gradient_source)
  gl('glActiveTexture',None,[U])(0x84C0)
  wrap_texture=U();gl('glGenTextures',None,[I,C.POINTER(U)])(1,C.byref(wrap_texture))
  gl('glBindTexture',None,[U,U])(0x0DE1,wrap_texture)
  for key,val in ((0x2801,0x2703),(0x2800,0x2601),(0x2802,0x2901),(0x2803,0x812F)):param(0x0DE1,key,val)
  angles=(2*math.pi*(x+.5)/1024 for x in range(1024))
  wrap_row=bytes(v for a in angles for v in (round(128+96*math.cos(a)+48*math.sin(a)),128,128,255))
  data=C.create_string_buffer(wrap_row*512)
  gl('glTexImage2D',None,[U,I,I,I,I,I,U,U,P])(0x0DE1,0,0x8058,1024,512,0,0x1908,0x1401,data)
  gl('glGenerateMipmap',None,[U])(0x0DE1)
  for key in material_files:
   unif1i(loc(gradient_program,(key+'_map').encode()),0)
   unif1i(loc(gradient_program,(key+'_enabled').encode()),1)
  gl('glViewport',None,[I,I,I,I])(0,0,8,1);gl('glDrawArrays',None,[U,I,I])(4,0,3)
  pixels=(C.c_ubyte*32)();gl('glReadPixels',None,[I,I,I,I,U,U,P])(0,0,8,1,0x1908,0x1401,pixels)
  assert list(pixels)==[0,255,0,255]*8, ('seam, poles and eastward map orientation',list(pixels))
  assert gl('glGetError',U,[])()==0
  gl('glDeleteTextures',None,[I,C.POINTER(U)])(1,C.byref(wrap_texture))
  results[kind]['gradient_wrap_probes']=8
  results[kind]['eastward_material_probes']=8

 current(d,None,None,None)
 egl('eglDestroySurface',U,[P,P])(d,surf);egl('eglDestroyContext',U,[P,P])(d,ctx)
comparison_names=(['near' if os.environ.get('SOLAR_BENCH_NEAR') else 'default'] if BENCH_ONLY else (['default'] if QUICK else ['default','orbit','below','zoom','motion','north','south','near','far','ring-sun','material-closeups'])+[scene[0] for scene in exploration_scenes])
comparison_names+=[f'{name}-no-mola' for name in mars_height_delta]
if not BENCH_ONLY and PROFILE!='preview':comparison_names+=['foreground-occultation']
max_channel_difference=0
for name in (comparison_names if args.api=='both' else []):
 a=Image.open(ROOT/f'gl330-{name}.png');b=Image.open(ROOT/f'gles300-{name}.png')
 difference=max(v[1] for v in ImageChops.difference(a,b).getextrema())
 max_channel_difference=max(max_channel_difference,difference)
 assert difference<=2,(name,difference)
for kind in results:
 if args.api=='both':results[kind]['gl_gles_max_channel_difference']=max_channel_difference
 results[kind]['expanded_shader_sha256']=hashlib.sha256(source.encode()).hexdigest()
 results[kind]['source_sha256']={**shader_hashes,**geometry_hashes}
 results[kind]['texture_sha256']={filename:hashlib.sha256((ASSET_DIR/filename).read_bytes()).hexdigest() for key,filename in material_files.items() if material_enabled[key] and (ASSET_DIR/filename).is_file() and not os.environ.get('SOLAR_NO_'+key.upper())}
 if night_enabled:results[kind]['texture_sha256'][night_path.name]=hashlib.sha256(night_path.read_bytes()).hexdigest()
 if not BENCH_ONLY:
  from PIL import ImageDraw
  tile=(320,180);sheet=Image.new('RGB',(tile[0]*4,(tile[1]+22)*math.ceil(len(exploration_scenes)/4)),(7,11,19));draw=ImageDraw.Draw(sheet)
  for i,scene in enumerate(exploration_scenes):
   name=scene[0];thumb=Image.open(ROOT/f'{kind}-{name}.png').convert('RGB').resize(tile,Image.Resampling.LANCZOS)
   x=(i%4)*tile[0];y=(i//4)*(tile[1]+22)
   sheet.paste(thumb,(x,y));draw.text((x+7,y+tile[1]+4),name,fill=(222,230,244))
  sheet.save(ROOT/f'{kind}-exploration-contact-sheet.png')
(ROOT/'metrics.json').write_text(json.dumps(results,indent=2));print(json.dumps(results,indent=2))
