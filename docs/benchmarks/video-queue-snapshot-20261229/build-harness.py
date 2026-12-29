from pathlib import Path
old=Path('queue.old.rs').read_text(); new=Path('queue.rs').read_text()
def block(s, marker):
 a=s.index(marker); start=s.index('{',a); depth=0
 for i in range(start,len(s)):
  if s[i]=='{': depth+=1
  elif s[i]=='}':
   depth-=1
   if not depth: return s[a:i+1]
 raise ValueError(marker)
oldfn=block(old,'    pub fn queued_paths(').replace('pub fn queued_paths','pub fn old_queued_paths',1)
newFns=[block(new,'    pub fn '+name+'(') for name in ('queued_paths','queued_paths_if_changed','has_queued_paths')]
structs=[block(new,'struct Entry'), '#[derive(Default)]\n'+block(new,'pub(crate) struct Queue'),block(new,'impl Queue')]
header='''use std::{collections::VecDeque,path::PathBuf,fs::File,sync::Mutex, hint::black_box, time::Instant};
struct Inner {queue: Mutex<Queue>}
struct Engine {inner: Inner}
'''
Path('extracted.rs').write_text(header+'\n'.join(structs)+'\nimpl Engine {\n'+oldfn+'\n'+'\n'.join(newFns)+'\n}\n')
