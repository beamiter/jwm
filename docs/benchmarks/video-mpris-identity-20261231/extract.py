#!/usr/bin/env python3
"""Extract exact before/after Source metadata and FileVersion for the GIO ABI pilot."""
import argparse
from pathlib import Path

p=argparse.ArgumentParser(description=__doc__)
p.add_argument("--before",type=Path,required=True)
p.add_argument("--after",type=Path,required=True)
p.add_argument("--content-core",type=Path,required=True)
p.add_argument("--resume",type=Path,required=True)
args=p.parse_args()
source=args.content_core.read_text()
a=source.index("#[cfg(unix)]\nuse std")
b=source.index("\n}",source.index("impl From<&Metadata> for FileVersion"))+3
Path("file_version.rs").write_text(source[a:b])
resume=args.resume.read_text()
stamp=resume[resume.index("pub fn stamp("):resume.index("\npub struct ResumeStore")]
for name,src in [("baseline",args.before),("candidate",args.after)]:
    s=src.read_text()
    code=s[s.index("struct LocalSource {"):s.index("#[derive(Clone, Copy)]\nstruct PlaybackControl")]
    init="mpris: OnceLock::new()," if name=="candidate" else ""
    snap=('let identity=source.mpris_identity();(identity.track_id.clone(),identity.uri.clone(),identity.title.clone())'
          if name=="candidate" else
          '(format!("/org/jwm/Video/process_{}/track_{}",std::process::id(),source.id),source.uri(),source.title())')
    code=code.replace("struct Source {","pub struct Source {",1)
    code+=f"""
pub fn make(id:u64,path:&Path,remote:Option<&str>,display:bool)->Source{{
    let file=File::open(std::env::current_exe().unwrap()).unwrap();
    let metadata=file.metadata().unwrap();
    let media=if let Some(uri)=remote {{MediaSource::Remote(uri.into())}} else {{
        MediaSource::Local(LocalSource{{file,path:path.to_owned(),version:FileVersion::from(&metadata),stamp:FileVersion::from(&metadata).cache_key_bytes().to_vec(),display_path_only:display}})
    }};
    Source{{id,media,recent_recorded:false,{init}}}
}}
pub fn observe(source:&Source)->(String,String,String){{ {snap} }}
"""
    if name=="candidate":
        start=s.index("    #[test]\n    fn mpris_identity_is_scoped_to_source_and_preserves_uri_policy")
        end=s.index("    #[test]\n    fn timeline_checks_the_live_plugin_version",start)
        code+="\n#[cfg(test)] mod resume { use std::{fs,os::unix::fs::MetadataExt};"+stamp+"}\n"
        code+="\n#[cfg(test)] mod tests {\n"+s[start:end]+"}\n"
    Path(name+".rs").write_text("use super::{File,Path,PathBuf,FileVersion,gtk,OnceLock};\n"+code)
