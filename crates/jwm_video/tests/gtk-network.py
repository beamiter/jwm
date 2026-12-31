#!/usr/bin/python3
"""Exercise explicit network Video entry on a private D-Bus and X11 session."""
import argparse
from collections import deque
import os
import re
from pathlib import Path
import subprocess
import sys
import shutil
import tempfile
import time

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--binary", type=Path, required=True)
parser.add_argument("--private-bus-child", action="store_true", help=argparse.SUPPRESS)
args = parser.parse_args()
if not args.private_bus_child:
    with tempfile.TemporaryDirectory(prefix="jwm-video-session-") as session:
        session_root=Path(session)
        runtime=session_root/"runtime";runtime.mkdir(mode=0o700)
        environment={**os.environ,"XDG_STATE_HOME":str(session_root/"state"),
            "XDG_CONFIG_HOME":str(session_root/"config"),"XDG_DATA_HOME":str(session_root/"data"),"XDG_CACHE_HOME":str(session_root/"cache"),
            "XDG_RUNTIME_DIR":str(runtime),"GIO_USE_VFS":"local","GTK_USE_PORTAL":"0",
            "GTK_A11Y":"atspi","NO_AT_BRIDGE":"0","GDK_BACKEND":"x11"}
        try:
            result=subprocess.call(["xvfb-run", "-a", "dbus-run-session", "--", sys.executable,
                __file__, "--private-bus-child", "--binary", str(args.binary.resolve())],env=environment)
        finally:
            # Portal and GVfs services may leave disconnected FUSE mounts
            # after the private bus exits. Release only this test's mounts.
            unmount=shutil.which("fusermount3") or shutil.which("fusermount")
            if unmount:
                for mount in ("doc", "gvfs"):
                    subprocess.run([unmount, "-u", "-z", str(runtime / mount)],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        raise SystemExit(result)

import pyatspi,json
from gi.repository import Gio,GLib,GdkPixbuf
with tempfile.TemporaryDirectory(prefix='jwm-video-http-ui-') as temporary:
 root=Path(temporary);runtime=root/'runtime';runtime.mkdir(mode=0o700)
 env={**os.environ,'XDG_RUNTIME_DIR':str(runtime),'XDG_STATE_HOME':str(root/'state'),'XDG_CONFIG_HOME':str(root/'config'),'XDG_DATA_HOME':str(root/'data'),'XDG_CACHE_HOME':str(root/'cache'),'GIO_USE_VFS':'local','GTK_USE_PORTAL':'0','GTK_A11Y':'atspi','NO_AT_BRIDGE':'0','GDK_BACKEND':'x11'}
 # Keep the usual NVDEC exclusions unless the caller selects a decoder.
 env.setdefault('GST_PLUGIN_FEATURE_RANK','nvh264sldec:NONE,nvh264dec:NONE')
 for name in ('PULSE_SERVER','WAYLAND_DISPLAY','WAYLAND_SOCKET'):env.pop(name,None)
 movie=root/'video.mp4'
 subprocess.run(['ffmpeg','-v','error','-y','-f','lavfi','-i','color=c=red:size=320x180:rate=30:duration=6','-f','lavfi','-i','color=c=blue:size=320x180:rate=30:duration=6','-filter_complex','[0:v][1:v]concat=n=2:v=1:a=0[out]','-map','[out]','-c:v','libx264','-preset','ultrafast','-g','30','-pix_fmt','yuv420p','-movflags','+faststart',str(movie)],check=True)
 subprocess.run(['ffmpeg','-v','error','-y','-f','lavfi','-i','color=c=lime:size=320x180:rate=30','-t','4','-c:v','libx264','-preset','ultrafast','-f','mpegts',str(root/'live.ts')],check=True)
 server=subprocess.Popen(['python3',str(Path(__file__).with_name('http_fixture.py')),'--root',str(root)],stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True);ports=json.loads(server.stdout.readline());base=f'http://127.0.0.1:{ports["http"]}'
 log=(root/'video.log').open('w+');process=subprocess.Popen([str(args.binary)],env=env,stdout=log,stderr=log);bus=Gio.bus_get_sync(Gio.BusType.SESSION,None);destination='org.mpris.MediaPlayer2.jwm_video';path='/org/mpris/MediaPlayer2';interface='org.mpris.MediaPlayer2.Player'
 def call(iface,method,parameters=None):return bus.call_sync(destination,path,iface,method,parameters,None,Gio.DBusCallFlags.NONE,3000,None)
 def value(name):return call('org.freedesktop.DBus.Properties','Get',GLib.Variant('(ss)',(interface,name))).get_child_value(0).get_variant().unpack()
 def windows(title, *, timeout=None):return subprocess.run(['xdotool','search','--onlyvisible','--name',title],capture_output=True,text=True,timeout=timeout).stdout.split()
 def nodes(*, locations=None):
  # Keep the same DFS, child/PID calls and partial-child exception behavior.
  # When requested, retain only bounded structural ordinals from that walk.
  # These are locations within a sample, never persistent proxy identities.
  pending=[(pyatspi.Registry.getDesktop(0),0,(),None)];found=[]
  while pending and len(found)<2000:
   node,depth,ordinals,parent_visit=pending.pop();visit=len(found)
   found.append((node,depth,ordinals,parent_visit))
   try:
    pending.extend((node[i],depth+1,(ordinals+(i,)) if len(ordinals)<8 else ordinals[:2]+ordinals[-5:]+(i,),visit)
                   for i in range(min(node.childCount,100)))
   except Exception:pass
  owned=[]
  for node,depth,ordinals,parent_visit in found:
   if node.get_process_id()!=process.pid:continue
   owned.append(node)
   if locations is not None:
    locations.append({'depth':depth,'ordinals':ordinals,'parent_visit':parent_visit,'ordinals_truncated':depth>8})
  return owned
 def wait(predicate, *, stage=None, watched=(), samples=None, context=None):
  deadline=time.monotonic()+12
  while time.monotonic()<deadline:
   assert process.poll() is None,'Video exited early'
   for _ in range(100):
    if not GLib.MainContext.default().pending():break
    GLib.MainContext.default().iteration(False)
   try:
    result=predicate()
    if result:return result
   except GLib.Error:pass
   time.sleep(.02)
  receipt = {'stage': stage, 'controls': {name: [] for name in watched}}
  if context is not None:receipt['context'] = dict(context)
  if samples is not None:
   receipt['last_predicate_samples'] = list(samples)
   receipt['controls_sample'] = 'separate post-timeout tree'
  try:
   observed = nodes()
  except Exception as error:
   observed = []
   receipt['tree_error'] = type(error).__name__
  for node in observed:
   try:
    name=node.name
    if name not in receipt['controls'] or len(receipt['controls'][name])>=8:continue
    state=node.getState()
    receipt['controls'][name].append({'role':node.getRoleName(),'sensitive':state.contains(pyatspi.STATE_SENSITIVE),'showing':state.contains(pyatspi.STATE_SHOWING),'enabled':state.contains(pyatspi.STATE_ENABLED)})
   except Exception:
    receipt['unreadable_nodes'] = receipt.get('unreadable_nodes', 0)+1
  if samples is not None:
   try:receipt['post_timeout_window_visible'] = bool(windows('^JWM Video$',timeout=1))
   except Exception as error:receipt['post_timeout_window_error'] = type(error).__name__
  if stage is not None:
   print('NETWORK_UI_TIMEOUT '+json.dumps(receipt,sort_keys=True),flush=True)
  tail=[]
  for node in observed:
   try:
    if node.name:tail.append((node.getRoleName(),node.name))
   except Exception:pass
  log.flush();log.seek(0);raise AssertionError('Network UI timeout '+str(tail[-25:])+'\n'+log.read())
 def lookup_failure(sample, error):
  sample['lookup_error']=type(error).__name__
  # Record only bounded error metadata; never log the error message,
  # object path, environment, or accessible name from an unrelated node.
  domain=getattr(error,'domain',None);code=getattr(error,'code',None)
  if domain in ('atspi_error','g-io-error-quark','g-dbus-error-quark'):
   sample['error_domain']=domain
  if isinstance(code,int):sample['error_code']=code
  message=getattr(error,'message','')
  if isinstance(message,str):
   path=r"/org/a11y/atspi/accessible/[0-9]+/[0-9]+"
   sample['retired_object_shape']=bool(re.fullmatch(path,message) or re.fullmatch(rf"Unknown object '{path}'",message))
 def button(name, *, samples=None):
  if samples is None:return next((n for n in nodes() if n.getRoleName()=='push button' and n.name==name),None)
  # Observe the exact owned tree and first-match predicate without another
  # accessibility query on the successful or unsuccessful polling path.
  started=time.monotonic();sample={};locations=[]
  try:
   sample['phase']='tree'
   observed=nodes(locations=locations);sample['owned_nodes']=len(observed)
   sample['tree_ms']=round((time.monotonic()-started)*1000,3)
   for index,node in enumerate(observed):
    sample['node_index']=index;sample['phase']='role'
    try:
     role = node.getRoleName()
    except GLib.Error:
     # A failed role lookup on an unrelated node cannot decide the
     # conjunction. Only a known, nonempty different name proves it
     # cannot be the first exact target; otherwise keep the error and
     # the original polling/deadline behavior.
     other = node.name
     if not isinstance(other, str) or not other or other == name:
      raise
     sample['nonmatching_role_errors'] = sample.get('nonmatching_role_errors', 0) + 1
     continue
    if role!='push button':continue
    sample['phase']='name'
    if node.name==name:
     sample['matched']=True;sample['phase']='matched'
     return node
   sample['matched']=False;sample['phase']='exhausted'
   return None
  except Exception as error:
   lookup_failure(sample,error)
   if sample['phase'] in ('role','name'):
    index=sample['node_index']
    if index<len(locations):sample['node_location']=locations[index]
   raise
  finally:
   sample['lookup_ms']=round((time.monotonic()-started)*1000,3)
   samples.append(sample)
 def click(name):assert wait(lambda:button(name),stage='find control for click',watched=(name,)).queryAction().doAction(0)
 local_controls = ('Enqueue videos…', 'Restore queue', 'Load subtitles…')
 def local_controls_disabled(*, samples=None):
  # Keep the existing single-tree, exact-name and fresh-state gate.
  # Retain only bounded predicate results, not a second tree during polling.
  started=time.monotonic()
  sample={'present': [], 'sensitive': {}}
  try:
   required = set(local_controls)
   sample['phase']='tree'
   observed=nodes();sample['owned_nodes']=len(observed)
   controls={}
   for index,node in enumerate(observed):
    sample['node_index']=index;sample['phase']='role'
    if node.getRoleName()!='push button':continue
    sample['phase']='name_filter'
    if node.name not in required:continue
    sample['phase']='name_key'
    controls[node.name]=node
   sample['present'] = sorted(controls)
   if controls.keys() != required:
    sample['result'] = 'missing'
    return False
   sample.pop('node_index',None)
   for name, node in controls.items():
    sample['control']=name
    sample['phase']='clear_cache'
    node.clear_cache()
    sample['phase']='state'
    sensitive = node.getState().contains(pyatspi.STATE_SENSITIVE)
    sample['sensitive'][name] = sensitive
    if sensitive:
     sample['result'] = 'sensitive'
     return False
   sample['result'] = 'disabled'
   return True
  except Exception as error:
   lookup_failure(sample,error)
   raise
  finally:
   sample['lookup_ms'] = round((time.monotonic()-started)*1000, 3)
   if samples is not None:samples.append(sample)
 def open_dialog(url, *, attempt, previous_closed=None):
  samples=deque(maxlen=8)
  context={'open_attempt':attempt,'prior_dialog_closed_observed':previous_closed}
  control=wait(lambda:button('Open URL…',samples=samples),stage='find Open URL for click',
               watched=('Open URL…',),samples=samples,context=context)
  assert control.queryAction().doAction(0)
  dialog=wait(lambda:windows('^Open network video$'))[0];subprocess.run(['xdotool','windowfocus','--sync',dialog],check=True);subprocess.run(['xdotool','type','--clearmodifiers',url],check=True);return dialog
 def open_url(url, *, attempt, previous_closed=None):open_dialog(url,attempt=attempt,previous_closed=previous_closed);subprocess.run(['xdotool','key','Return'],check=True);wait(lambda:not windows('^Open network video$'))
 def assert_single_start(path):
  # Decoder setup must not reconnect. A later seek can request a byte range.
  requests=[json.loads(line) for line in (root/'requests.jsonl').read_text().splitlines()]
  starts=[r for r in requests if r['method']=='GET' and r['path']==path
          and (r['range'] is None or r['range'].startswith('bytes=0-'))]
  assert len(starts)==1,(path,starts)
 def pixels(color):
  main=wait(lambda:windows('^JWM Video$'))[0];image=root/f'{color}.png';subprocess.run(['import','-window',main,str(image)],check=True);p=GdkPixbuf.Pixbuf.new_from_file(str(image));data=p.get_pixels();count=0
  for y in range(p.get_height()):
   for x in range(p.get_width()):
    i=y*p.get_rowstride()+x*p.get_n_channels();r,g,b=data[i:i+3];count+=((r>220 and g<30 and b<30)if color=='red'else(b>220 and r<30 and g<30))
  print(f'HTTP_NATIVE_PIXELS {color}={count}',flush=True);return count
 try:
  startup_samples=deque(maxlen=8)
  wait(lambda:button('Open URL…',samples=startup_samples),stage='initial Open URL readiness',watched=('Open URL…',),samples=startup_samples)
  open_dialog(base+'/video.mp4',attempt=1);time.sleep(.2);assert not (root/'requests.jsonl').exists(),'typing caused a fetch';subprocess.run(['xdotool','key','Escape'],check=True);wait(lambda:not windows('^Open network video$'));assert not (root/'requests.jsonl').exists()
  open_dialog('file:///etc/passwd',attempt=2,previous_closed=True);subprocess.run(['xdotool','key','Return'],check=True);wait(lambda:any('Use HTTP(S)' in n.name for n in nodes()));assert not (root/'requests.jsonl').exists();subprocess.run(['xdotool','key','Escape'],check=True)
  open_url(base+'/video.mp4',attempt=3);wait(lambda:value('PlaybackStatus')=='Playing' and value('CanSeek'));assert value('Metadata')['xesam:url']==base+'/video.mp4';call(interface,'Pause');wait(lambda:value('PlaybackStatus')=='Paused');wait(lambda:pixels('red')>20_000)
  assert_single_start('/video.mp4')
  disabled_samples=deque(maxlen=8)
  wait(lambda:local_controls_disabled(samples=disabled_samples),stage='local controls disabled during HTTP playback',watched=local_controls,samples=disabled_samples)
  track=value('Metadata')['mpris:trackid'];call(interface,'SetPosition',GLib.Variant('(ox)',(track,8_000_000)));wait(lambda:abs(value('Position')-8_000_000)<100_000);wait(lambda:pixels('blue')>20_000)
  open_url(base+'/live.ts',attempt=4,previous_closed=True);wait(lambda:value('PlaybackStatus')=='Playing' and any('Length unavailable' in n.name and 'Not seekable' in n.name for n in nodes()));assert not value('CanSeek') and 'mpris:length' not in value('Metadata')
  assert_single_start('/live.ts')
  click('Cancel network video');wait(lambda:value('PlaybackStatus')=='Stopped')
  open_url(base+'/stall',attempt=5,previous_closed=True);wait(lambda:any('Connecting' in n.name for n in nodes()))
  cancel_samples=deque(maxlen=8)
  began=time.monotonic()
  cancel=wait(lambda:button('Cancel network video',samples=cancel_samples),stage='find control for click',watched=('Cancel network video',),samples=cancel_samples)
  found=time.monotonic()
  assert cancel.queryAction().doAction(0)
  dispatched=time.monotonic()
  wait(lambda:value('PlaybackStatus')=='Stopped')
  stopped=time.monotonic()
  print(f'HTTP_NATIVE_CANCEL ms={(stopped-began)*1000:.1f} find_ms={(found-began)*1000:.1f} dispatch_ms={(dispatched-found)*1000:.1f} observe_ms={(stopped-dispatched)*1000:.1f}',flush=True)
  if stopped-began>=1.:
   print('NETWORK_CANCEL_SLOW '+json.dumps({'last_predicate_samples':list(cancel_samples)},sort_keys=True),flush=True)
  assert stopped-began<1.
  open_url(base+'/missing',attempt=6,previous_closed=True);wait(lambda:value('PlaybackStatus')=='Stopped' and any('Not Found' in n.name for n in nodes()))
  subprocess.run([str(args.binary),'--',base+'/video.mp4'],env=env,check=True,timeout=8,stdout=log,stderr=log);wait(lambda:value('PlaybackStatus')=='Playing' and value('Metadata')['xesam:url']==base+'/video.mp4')
  call('org.mpris.MediaPlayer2','Quit');code=process.wait(timeout=5);log.flush();log.seek(0);assert code==0,f'Video exit {code}\n'+log.read()
  requests=(root/'requests.jsonl').read_text();assert '/forbidden' not in requests
  print('PASS explicit HTTP URL consent, native red/blue frames and range seek, live capabilities, disabled local-only controls, stall cancel, errors, normal URI entry, Quit')
 finally:
  print(f'NETWORK_APP_EXIT {process.poll()}',flush=True)
  if process.poll() is None:process.terminate();process.wait(timeout=5)
  server.terminate();server.wait(timeout=5);log.close()
