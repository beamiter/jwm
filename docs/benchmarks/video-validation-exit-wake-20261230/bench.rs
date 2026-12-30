use std::{fs::{self,File},io::{Read,Write},os::fd::AsRawFd,os::unix::{fs::{PermissionsExt,DirBuilderExt},process::CommandExt},path::{Path,PathBuf},process::{Command,Stdio},sync::{Arc,Mutex,atomic::{AtomicBool,AtomicU64,Ordering}},thread,time::{Duration,Instant}};
use jwm_content_core::FileVersion;
const HEADER:usize=24;
const BYTES:usize=160*90*4;
const VALID:&[u8;8]=b"JWMVALID";
const CHANGED:&[u8;8]=b"JWMVFAIL";
struct Selection {path:PathBuf,stamp:Vec<u8>,file:File}
struct Request {epoch:u64,selection:Selection,seconds:f64}
struct Shared {closed:AtomicBool,epoch:AtomicU64,published:Mutex<Vec<String>>}
fn publish(shared:&Shared,_:&Request,result:Result<(),String>){if let Err(error)=result{shared.published.lock().unwrap().push(error);}}
mod baseline;
mod candidate;
mod validation;
mod stamp;
fn shared()->Shared{Shared{closed:AtomicBool::new(false),epoch:AtomicU64::new(1),published:Mutex::new(Vec::new())}}
fn request(path:&Path)->Request{let file=File::open(path).unwrap();let witness=stamp::stamp(&file.metadata().unwrap());Request{epoch:1,selection:Selection{path:path.to_owned(),stamp:witness,file},seconds:1.0}}
type Run=fn(&Path,&Request,&Shared,bool)->Result<Vec<u8>,String>;
fn controls(root:&Path,run:Run){
 let path=root.join("input");fs::write(&path,b"fixture").unwrap();
 let req=request(&path);let exe=std::env::current_exe().unwrap();let h=shared();
 assert_eq!(run(&exe,&req,&h,true).unwrap(),VALID);
 let replacement=root.join("replacement");fs::write(&replacement,b"fixture").unwrap();fs::rename(&replacement,&path).unwrap();
 assert_eq!(run(&exe,&req,&h,true).unwrap_err(),"Video changed; reopen it to preview");
 let req=request(&path);
 let script=root.join("stub.sh");
 let set=|body:&str|{fs::write(&script,format!("#!/bin/sh\n{body}\n")).unwrap();fs::set_permissions(&script,fs::Permissions::from_mode(0o700)).unwrap();};
 for body in ["printf JWMVALID; exit 1","printf JWMV","printf JWMVALIDX","printf WRONG!!!","exit 0"]{
  set(body);assert!(run(&script,&req,&shared(),true).is_err(),"{body}");
 }
 set("printf JWMVALID; sleep 0.060");
 let t=Instant::now();assert_eq!(run(&script,&req,&shared(),true).unwrap(),VALID);assert!(t.elapsed()>=Duration::from_millis(60));
 set("sleep 3");
 let h=shared();let t=Instant::now();assert!(run(&script,&req,&h,true).unwrap_err().contains("timed out"));assert!(t.elapsed()<Duration::from_secs(3));assert_eq!(h.published.lock().unwrap().len(),1);
 set("sleep 0.3; printf JWMVALID");
 let h=Arc::new(shared());let h2=h.clone();let cancel=thread::spawn(move||{thread::sleep(Duration::from_millis(25));h2.epoch.store(2,Ordering::Release);});
 assert!(run(&script,&req,&h,true).is_err());cancel.join().unwrap();assert!(h.published.lock().unwrap().is_empty());
 let h=Arc::new(shared());let h2=h.clone();let close=thread::spawn(move||{thread::sleep(Duration::from_millis(25));h2.closed.store(true,Ordering::Release);});
 assert_eq!(run(&script,&req,&h,true).unwrap_err(),"Preview closed");close.join().unwrap();
 set(&format!("head -c {} /dev/zero",HEADER+BYTES));
 assert_eq!(run(&script,&req,&shared(),false).unwrap(),vec![0;HEADER+BYTES]);
 println!("CONTROL valid/changed/5 invalid/linger/timeout/cancel/close/frame packet OK");
}
fn main(){
 let args=std::env::args().collect::<Vec<_>>();
 if args.get(1).is_some_and(|s|s=="--thumbnail-validate"){if validation::run_validation(&args[2],Path::new(&args[3])).is_err(){std::process::exit(1)}return;}
 let root=std::env::temp_dir().join(format!("jwm-validation-{}",std::process::id()));fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
 if args.get(1).is_some_and(|s|s=="controls"){controls(&root,baseline::run_child);controls(&root,candidate::run_child);}
 else if args.get(1).is_some_and(|s|s=="fdcheck"){
  let path=root.join("input");fs::write(&path,b"fixture").unwrap();let req=request(&path);let exe=std::env::current_exe().unwrap();
  let before=fs::read_dir("/proc/self/fd").unwrap().count();
  for _ in 0..100 {assert_eq!(candidate::run_child(&exe,&req,&shared(),true).unwrap(),VALID);}
  let after=fs::read_dir("/proc/self/fd").unwrap().count();
  assert_eq!(before,after);println!("FD_CHECK {before} {after} 100 exact worker packets");
 } else {
  let path=root.join("input");fs::write(&path,b"fixture").unwrap();let req=request(&path);let exe=std::env::current_exe().unwrap();
  for pair in 0..40{let aa=pair%4>=2;let mut times=[0;2];for slot in [pair%2,1-pair%2]{let run=if slot==0||aa{baseline::run_child}else{candidate::run_child};let start=Instant::now();for _ in 0..16{assert_eq!(run(&exe,&req,&shared(),true).unwrap(),VALID);}times[slot]=start.elapsed().as_nanos();}println!("PAIR {pair} {} {} {}",if aa{"AA"}else{"AB"},times[0],times[1]);}
 }
 fs::remove_dir_all(root).unwrap();
}
