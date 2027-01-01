"""Prepare a reduced production mailbox/validation harness. No GTK/GST
pipeline or real decoded pixel claims; child fixture packet is synthetic."""
import argparse, pathlib, subprocess, io, tarfile, shutil, tomllib
p=argparse.ArgumentParser()
p.add_argument("repo",type=pathlib.Path);p.add_argument("source",type=pathlib.Path);p.add_argument("output",type=pathlib.Path)
a=p.parse_args();root=a.output.resolve();root.mkdir(parents=True,exist_ok=False); (root/'src').mkdir()
source=a.source.read_text();s=source[:source.index('// Only verified MPEG-4 AAC')]
i=s.index('impl Engine {');j=s.index('fn snapshot(',i)
s=s[:i]+s[j:]
# The shared Engine fixture supplies the same source-generation and local
# fields; no actual media pipeline is constructed in this harness.
names = ['cached_targets_are_bounded_exact_advisory_keys','frame_cache_is_bounded_exact_and_invalidates_source_and_executable','validation_wait_retains_exact_packet_and_successful_exit_gates','notification_tracks_mailbox_not_stale_epochs_or_closed_receiver']
tests=[]
for n in names:
    start=source.index('    #[test]\n    fn '+n+'(')
    end=source.find('\n    #[test]',start+1)
    if end<0:
        end=source.rfind('\n}')
    tests.append(source[start:end])
(root/'src/thumbnail.rs').write_text(s+'\n#[cfg(test)] mod extracted_tests { use super::*;\n'+'\n'.join(tests)+'\n}\n')
def git(*args):return subprocess.check_output(['git','-C',str(a.repo),*args])
resume=git('show','84992cfe900a2eee60546a0df6e707a29be57b66:crates/jwm_video/src/resume.rs').decode()
stamp=resume[resume.index('pub fn stamp('):resume.index('pub struct ResumeStore')]
(root/'src/resume.rs').write_text('use std::fs;use std::os::unix::fs::MetadataExt;\n'+stamp)
with tarfile.open(fileobj=io.BytesIO(git('archive','84992cfe900a2eee60546a0df6e707a29be57b66','crates/jwm_content_core')),mode='r:') as t:t.extractall(root,filter='data')
(root/'Cargo.toml').write_text('[package]\nname="video-cached-hover-probe"\nversion="0.1.0"\nedition="2024"\n[dependencies]\nlibc="=0.2.191"\njwm_content_core={path="crates/jwm_content_core"}\n')
production_lock=tomllib.loads(git('show','84992cfe900a2eee60546a0df6e707a29be57b66:crates/jwm_video/Cargo.lock').decode())
probe_lock=pathlib.Path(__file__).with_name('probe-Cargo.lock').read_bytes()
probe_packages=tomllib.loads(probe_lock.decode())['package']
original=[x for x in production_lock['package'] if x['name']=='libc']
selected=[x for x in probe_packages if x['name']=='libc']
assert len(original)==len(selected)==1
assert all(original[0][k]==selected[0][k] for k in ('name','version','source','checksum'))
(root/'Cargo.lock').write_bytes(probe_lock)
shutil.copyfile(pathlib.Path(__file__).with_name('bench.rs'),root/'src/main.rs')
