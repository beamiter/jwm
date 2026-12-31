// Exact extracted source metadata methods. Only the gtk::gio wrapper is
// replaced by equivalent direct calls to the installed libgio runtime.
#![allow(dead_code,unused_imports)]
use std::{ffi::{c_char,c_void,CString,CStr,OsString},fmt,fs::File,hint::black_box,os::unix::ffi::{OsStrExt,OsStringExt},path::{Path,PathBuf},sync::{OnceLock,atomic::{AtomicUsize,Ordering}},time::Instant};
mod file_version;
use file_version::FileVersion;
mod baseline;
mod candidate;
static GIO_CALLS:AtomicUsize=AtomicUsize::new(0);
mod gtk {
 pub mod gio {
  use super::super::*;
  #[link(name="libgio-2.0.so.0", modifiers="+verbatim")]
  unsafe extern "C" {
   fn g_file_new_for_path(path:*const c_char)->*mut c_void;
   fn g_file_get_uri(file:*mut c_void)->*mut c_char;
  }
  #[link(name="libgobject-2.0.so.0", modifiers="+verbatim")]
  unsafe extern "C" {fn g_object_unref(p:*mut c_void);}
  #[link(name="libglib-2.0.so.0", modifiers="+verbatim")]
  unsafe extern "C" {fn g_free(p:*mut c_void);}
  pub struct File(*mut c_void);
  impl File {
   pub fn for_path(path:impl AsRef<Path>)->Self {
    let path=CString::new(path.as_ref().as_os_str().as_bytes()).unwrap();
    let file=unsafe{g_file_new_for_path(path.as_ptr())};
    assert!(!file.is_null());Self(file)
   }
   pub fn uri(&self)->GString {
    GIO_CALLS.fetch_add(1,Ordering::Relaxed);
    let uri=unsafe{g_file_get_uri(self.0)};assert!(!uri.is_null());GString(uri)
   }
  }
  impl Drop for File{fn drop(&mut self){unsafe{g_object_unref(self.0)}}}
  pub struct GString(*mut c_char);
  impl fmt::Display for GString {fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{f.write_str(unsafe{CStr::from_ptr(self.0)}.to_str().unwrap())}}
  impl Drop for GString{fn drop(&mut self){unsafe{g_free(self.0.cast())}}}
 }
}
fn run(mut f:impl FnMut()->(String,String,String), n:usize)->(u128,usize) {
 let calls_before=GIO_CALLS.load(Ordering::Relaxed);let start=Instant::now();
 for _ in 0..n{black_box(f());}
 let ns=start.elapsed().as_nanos()/n as u128;let calls=GIO_CALLS.load(Ordering::Relaxed)-calls_before;
 (ns,calls)
}
fn cold(cases:&[(&str,PathBuf,Option<&str>,bool)]) {
 println!("case,i,kind,first_ns,second_ns,first_gio_calls,second_gio_calls");
 for (name,path,remote,display) in cases {
   let n=128usize;
   let a_run=||{
     let sources=(0..n).map(|i|baseline::make(i as u64,path,*remote,*display)).collect::<Vec<_>>();
     let mut index=0;run(||{let result=baseline::observe(&sources[index]);index+=1;result},n)
   };
   let b_run=||{
     let sources=(0..n).map(|i|candidate::make(i as u64,path,*remote,*display)).collect::<Vec<_>>();
     let mut index=0;run(||{let result=candidate::observe(&sources[index]);index+=1;result},n)
   };
   for i in 0..24{
    let (kind,x,y)=match i%6{0|3=>("AB",a_run(),b_run()),1|4=>("BA",b_run(),a_run()),_=>("AA",a_run(),a_run())};
    let calls=if remote.is_none()&&!display{n}else{0};
    assert_eq!((x.1,y.1),(calls,calls));
    println!("{name},{i},{kind},{},{},{},{}",x.0,y.0,x.1,y.1);
   }
 }
}
fn main(){
 let cases=[
 ("ascii",PathBuf::from("/home/user/Videos/Example video 1.mp4"),None,false),
 ("unicode",PathBuf::from("/home/user/Videos/中文 #? emoji🎞️.mp4"),None,false),
 ("nonutf8",PathBuf::from(OsString::from_vec(b"/tmp/raw-\xff-\xfe video.mp4".to_vec())),None,false),
 ("deep",PathBuf::from(format!("/tmp/{}movie #%.mp4","路径 long#? segment/".repeat(120))),None,false),
 ("verified",PathBuf::from("/tmp/Notes Source 中文.mp4"),None,true),
 ("remote",PathBuf::new(),Some("https://example.invalid/a%20b?x=%e4%b8%ad#marker"),false),
 ];
 for i in 0..4096u64 {
  let mut bytes=b"/tmp/".to_vec();bytes.extend((1..=32).map(|b|((i*17+b*29)%255+1) as u8));bytes.push(b'/');bytes.extend_from_slice(b"file #?.mp4");
  let p=PathBuf::from(OsString::from_vec(bytes));
  for display in [true,false]{
   let a=baseline::make(i,&p,None,display);let b=candidate::make(i,&p,None,display);
   let expected=baseline::observe(&a);assert_eq!(candidate::observe(&b),expected);assert_eq!(candidate::observe(&b),expected);
   assert_eq!(expected.1.is_empty(),display);
  }
 }
 eprintln!("8192 local/verified source pairs, 16384 cached observations exact");
 if std::env::args().any(|arg|arg=="--cold"){cold(&cases);return;}
 println!("case,i,kind,first_ns,second_ns,first_gio_calls,second_gio_calls");
 for (name,path,remote,display) in &cases {
  let a=baseline::make(7,path,*remote,*display);let b=candidate::make(7,path,*remote,*display);
  let expected=baseline::observe(&a);assert_eq!(candidate::observe(&b),expected);
  let new=candidate::make(8,path,*remote,*display);assert_ne!(candidate::observe(&new).0,expected.0);assert_eq!(candidate::observe(&new).1,expected.1);
  let cnt=6000usize;
  for i in 0..24{
   let a_run=||run(||baseline::observe(black_box(&a)),cnt);
   let b_run=||run(||candidate::observe(black_box(&b)),cnt);
   let (kind,x,y)=match i%6{0|3=>("AB",a_run(),b_run()),1|4=>("BA",b_run(),a_run()),_=>("AA",a_run(),a_run())};
   assert_eq!(candidate::observe(&b),expected);
   if remote.is_none()&& !display {
    assert_eq!(x.1,if kind=="BA"{0}else{cnt});assert_eq!(y.1,if kind=="AB"{0}else{cnt});
   }else{assert_eq!(x.1,0);assert_eq!(y.1,0);}
   println!("{name},{i},{kind},{},{},{},{}",x.0,y.0,x.1,y.1);
  }
 }
}
