"""Prepare the isolated validation subprocess comparison from exact local Git refs."""
import argparse
from pathlib import Path
import shutil
import subprocess
import io
import tarfile

p=argparse.ArgumentParser(description=__doc__)
p.add_argument("repository",type=Path)
p.add_argument("baseline")
p.add_argument("candidate")
p.add_argument("output",type=Path)
p.add_argument("--force-no-pidfd",action="store_true",help="private fallback-only control; not a system setting")
a=p.parse_args()
out=a.output.resolve()
out.mkdir(mode=0o700,parents=False,exist_ok=False)
src=out/"src";src.mkdir()
def git(*args):
    return subprocess.check_output(["git","-C",str(a.repository.resolve()),*args])
for ref in (a.baseline,a.candidate):
    assert git("rev-parse",ref).decode().strip()==ref, "use full exact commit SHA"
for mode,ref in (("baseline",a.baseline),("candidate",a.candidate)):
    source=git("show",f"{ref}:crates/jwm_video/src/thumbnail.rs").decode()
    start=source.index("fn signal(");end=source.index("\nfn decode_result(",start)
    body=source[start:end].replace("fn run_child(","pub(super) fn run_child(",1)
    if mode=="candidate" and a.force_no_pidfd:
        syscall="let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0u32) };"
        assert body.count(syscall)==1
        body=body.replace(syscall,"let fd = -1i64;")
    (src/f"{mode}.rs").write_text("use super::*;\n"+body)
source=git("show",f"{a.candidate}:crates/jwm_video/src/thumbnail.rs").decode()
resume=git("show",f"{a.candidate}:crates/jwm_video/src/resume.rs").decode()
start=resume.index("pub fn stamp(");end=resume.index("\npub struct ResumeStore",start)
stamp=resume[start:end]
start=source.index("fn limits()");end=source.index("// Only verified MPEG-4 AAC",start)
(src/"stamp.rs").write_text("use std::fs;use std::os::unix::fs::MetadataExt;\n"+stamp)
(src/"validation.rs").write_text("use super::*;\nmod resume {use std::fs;use std::os::unix::fs::MetadataExt;\n"+stamp+"\n}\n"+source[start:end])
shutil.copyfile(Path(__file__).with_name("bench.rs"),src/"main.rs")
archive=git("archive",a.candidate,"crates/jwm_content_core")
with tarfile.open(fileobj=io.BytesIO(archive),mode="r:") as t:
    t.extractall(out,filter="data")
(out/"Cargo.lock").write_bytes(git("show",f"{a.candidate}:crates/jwm_video/Cargo.lock"))
(out/"Cargo.toml").write_text('''[package]
name="video_validation_wake"
version="0.1.0"
edition="2024"
[dependencies]
libc="0.2"
jwm_content_core={path="crates/jwm_content_core"}
''')
