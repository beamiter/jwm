use std::{ffi::{c_char,c_int,c_void,CStr,CString},ptr,time::Instant,hint::black_box};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64,Ordering};
struct Counter;
static CALLS:AtomicU64=AtomicU64::new(0);
static REQ:AtomicU64=AtomicU64::new(0);
static COUNT:bool=cfg!(counting);
#[global_allocator] static ALLOC:Counter=Counter;
unsafe impl GlobalAlloc for Counter {
 unsafe fn alloc(&self,l:Layout)->*mut u8 {if COUNT {CALLS.fetch_add(1,Ordering::Relaxed);REQ.fetch_add(l.size() as u64,Ordering::Relaxed);} unsafe{System.alloc(l)}}
 unsafe fn dealloc(&self,p:*mut u8,l:Layout){unsafe{System.dealloc(p,l)}}
 unsafe fn realloc(&self,p:*mut u8,l:Layout,n:usize)->*mut u8{if COUNT {CALLS.fetch_add(1,Ordering::Relaxed);REQ.fetch_add(n as u64,Ordering::Relaxed);} unsafe{System.realloc(p,l,n)}}
}
unsafe extern "C" {
 fn gst_init(argc:*mut c_int,argv:*mut *mut *mut c_char);
 fn gst_parse_launch(desc:*const c_char,error:*mut *mut c_void)->*mut c_void;
 fn gst_element_set_state(e:*mut c_void,state:c_int)->c_int;
 fn gst_element_get_state(e:*mut c_void,state:*mut c_int,pending:*mut c_int,timeout:u64)->c_int;
 fn gst_mini_object_unref(p:*mut c_void);
 fn gst_object_unref(p:*mut c_void);
 fn gst_tag_list_peek_string_index(p:*const c_void,tag:*const c_char,index:u32,out:*mut *const c_char)->c_int;
 fn g_object_get(p:*mut c_void,name:*const c_char,...);
 fn g_signal_emit_by_name(p:*mut c_void,name:*const c_char,...);
}
include!("helper.rs");
fn old_label(index:usize,title:Option<&str>,language:Option<&str>)->String {
 let title=title.map(str::to_owned); let language=language.map(str::to_owned);
 let name=title.unwrap_or_else(||format!("Track {}",index+1));
 language.map_or_else(||name.clone(),|language|format!("{name} · {language}"))
}
struct Tags(*mut c_void);
impl Tags {
 fn get(&self, tag:&CStr)->Option<&str>{
  if self.0.is_null(){return None;}
  let mut out=ptr::null();
  if unsafe{gst_tag_list_peek_string_index(self.0,tag.as_ptr(),0,&mut out)}==0{return None;}
  Some(unsafe{CStr::from_ptr(out)}.to_str().unwrap())
 }
}
impl Drop for Tags {fn drop(&mut self){if !self.0.is_null(){unsafe{gst_mini_object_unref(self.0)}}}}
fn count(p:*mut c_void,prop:&CStr)->usize {let mut n=0i32;unsafe{g_object_get(p,prop.as_ptr(),&mut n,ptr::null::<c_void>())};n.max(0) as usize}
fn tags(p:*mut c_void,signal:&CStr,i:usize)->Tags {let mut out=ptr::null_mut();unsafe{g_signal_emit_by_name(p,signal.as_ptr(),i as i32,&mut out)};Tags(out)}
fn tracks_old(p:*mut c_void,kind:&str)->Vec<String>{
 let prop=CString::new(format!("n-{kind}")).unwrap();
 (0..count(p,&prop)).map(|i|{
  let signal=CString::new(format!("get-{kind}-tags")).unwrap();
  let t=tags(p,&signal,i);
  old_label(i,t.get(c"title"),t.get(c"language-code"))
 }).collect()
}
fn tracks_new(p:*mut c_void,prop:&CStr,signal:&CStr,labels:&mut Vec<String>){
 labels.resize_with(count(p,prop),String::new);
 for (i,label) in labels.iter_mut().enumerate(){let t=tags(p,signal,i);write_track_label(label,i,t.get(c"title"),t.get(c"language-code"));}
}
fn verify_labels(){
 let cases=[None,Some(""),Some("中文"),Some(" · "),Some("a\n\0b"),Some("İΣ"),Some("English"),Some("❤️")];
 let mut scratch=String::new();
 for i in [0,1,9,99,999, i32::MAX as usize] {for t in cases {for l in cases {write_track_label(&mut scratch,i,t,l);assert_eq!(scratch,old_label(i,t,l));}}}
}
fn main(){
 verify_labels();
 unsafe{gst_init(ptr::null_mut(),ptr::null_mut());}
 let path=std::env::args().nth(1).unwrap();
 let desc=CString::new(format!("playbin uri=file://{path} video-sink=fakesink audio-sink=fakesink text-sink=fakesink")).unwrap();
 let p=unsafe{gst_parse_launch(desc.as_ptr(),ptr::null_mut())};assert!(!p.is_null());
 let mut state=0;assert_ne!(unsafe{gst_element_set_state(p,3)},0);assert_ne!(unsafe{gst_element_get_state(p,&mut state,ptr::null_mut(),15_000_000_000)},0);assert_eq!(state,3);
 let a=tracks_old(p,"audio");let s=tracks_old(p,"text");assert_eq!(a.len(),4);assert_eq!(s.len(),4);eprintln!("{a:?} {s:?}");
 let mut na=Vec::new();let mut ns=Vec::new();
 tracks_new(p,c"n-audio",c"get-audio-tags",&mut na);tracks_new(p,c"n-text",c"get-text-tags",&mut ns);assert_eq!(a,na);assert_eq!(s,ns);
 let aa=std::env::args().nth(2).as_deref()==Some("aa");
 let repeats=if COUNT {1000} else {5000};
 println!("pair,order,arm,ns,calls,bytes");
 for pair in 0..if COUNT{4}else{28} {
  let order=if pair%2==0{[false,true]}else{[true,false]};
  for candidate in order{
   let before=CALLS.load(Ordering::Relaxed);let bytes=REQ.load(Ordering::Relaxed);
   let start=Instant::now();
   for _ in 0..repeats{
    if candidate&&!aa {tracks_new(p,c"n-audio",c"get-audio-tags",&mut na);tracks_new(p,c"n-text",c"get-text-tags",&mut ns);assert_eq!(black_box(&na),&a);assert_eq!(black_box(&ns),&s);}
    else {let na=tracks_old(p,"audio");let ns=tracks_old(p,"text");assert_eq!(black_box(&na),&a);assert_eq!(black_box(&ns),&s);}
   }
   let ns=start.elapsed().as_nanos();let c=CALLS.load(Ordering::Relaxed)-before;let b=REQ.load(Ordering::Relaxed)-bytes;
   println!("{pair},{},{},{ns},{c},{b}",if pair%2==0{"AB"}else{"BA"},if candidate{"B"}else{"A"});
  }
 }
 unsafe{gst_element_set_state(p,1);gst_object_unref(p)}
}
