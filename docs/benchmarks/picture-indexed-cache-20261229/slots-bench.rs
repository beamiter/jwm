mod byte_cache;
mod version { include!("version.rs"); }
use byte_cache::ByteCache;
use version::FileVersion;
include!("slots.rs");
use std::{path::{Path,PathBuf},fs::{self,File,OpenOptions},os::unix::fs::OpenOptionsExt,sync::Arc,hint::black_box,time::Instant};
const BUDGET:usize=4*1024*1024;
const LIMIT:usize=4096;
const CHANGE:&str="changed";
fn open_image_file(path:&Path)->Result<(File,FileVersion),String>{
    let version=|m:fs::Metadata| if m.is_file(){Ok(FileVersion::from(&m))}else{Err("not a file".to_string())};
    let selected=version(fs::metadata(path).map_err(|e|e.to_string())?)?;
    // Linux O_NONBLOCK, equal to original flag.
    let file=OpenOptions::new().read(true).custom_flags(0x800).open(path).map_err(|e|e.to_string())?;
    let opened=version(file.metadata().map_err(|e|e.to_string())?)?;
    if selected!=opened{return Err(CHANGE.into())}
    Ok((file,opened))
}
fn verify_image_source(file:&File,path:&Path,version:FileVersion)->Result<(),String>{
 let opened=file.metadata().map_err(|e|e.to_string())?;
 if FileVersion::from(&opened)!=version||!fs::metadata(path).is_ok_and(|current|FileVersion::from(&current)==version){return Err(CHANGE.into())}Ok(())
}
type V=Arc<(String,u64)>;
fn old_get(cache:&mut ByteCache<(FileVersion,V)>,key:FileVersion)->Option<V>{
 let index=cache.iter().position(|(stamp,_)|*stamp==key)?;
 cache.touch(index).map(|(_,fields)|Arc::clone(fields))
}
fn next_random(state:&mut u64)->u64{*state=state.wrapping_mul(6364136223846793005).wrapping_add(1);*state}
fn main(){
 let path=PathBuf::from(std::env::args().nth(1).unwrap());
 let files:Vec<_>=(0..LIMIT+128).map(|i|path.join(format!("{i:05}.png"))).collect();
 let keys:Vec<_>=files.iter().map(|p|open_image_file(p).unwrap().1).collect();
 let rows:Vec<_>=(0..LIMIT+128).map(|i|Arc::new((format!("Camera ORCHID #{i:05} · Lens · 2026"),i as u64))).collect();
 let sizes:Vec<_>=(0..rows.len()).map(|i|256+i%64).collect();
 let mut rand=23u64;
 // Differential compare exact order, values, byte budget and duplicate FIFO semantics.
 for (budget,limit) in [(0,0),(10,3),(170,11),(BUDGET,LIMIT)] {
  let mut a=ByteCache::new(budget,limit);let mut b=IndexedByteCache::new(budget,limit);
  for i in 0..50000 {
   let key=keys[(next_random(&mut rand)%(if i%2==0 {17}else{keys.len()} as u64)) as usize];
   if next_random(&mut rand)%3==0 {let n=(next_random(&mut rand)%350) as usize; assert_eq!(a.insert((key,i),n),b.insert(key,i,n));}
   else {let aa=a.iter().position(|(k,_)|*k==key); assert_eq!(aa.and_then(|j|a.touch(j)).map(|(_,v)|*v),b.get(key).copied());}
   assert_eq!(a.len(),b.len);assert_eq!(a.bytes(),b.bytes);
   if i%257==0 {assert!(a.iter().copied().eq(b.iter().map(|(k,v)|(*k,*v))));}
  }
 }
 let aa=std::env::args().nth(2).as_deref()==Some("aa");
 println!("mode,pair,arm,ns,visited,hits");
 for mode in ["key-forward","key-reverse","key-random","key-miss","file-forward","file-reverse","file-random","file-subset-history"]{
 let n=if mode.starts_with("file"){4096}else{32768};
 let mut plan=Vec::with_capacity(n);
 let mut r=13u64;
 for i in 0..n{plan.push(if mode.ends_with("forward")||mode.ends_with("history"){i%LIMIT}else if mode.ends_with("reverse"){LIMIT-1-i%LIMIT}else if mode.ends_with("miss"){LIMIT+i%128}else{(next_random(&mut r)>>32) as usize%LIMIT});}
 for pair in 0..20 {
  for cand in if pair%2==0{[false,true]}else{[true,false]}{
   let mut a=ByteCache::new(BUDGET,LIMIT);let mut b=IndexedByteCache::new(BUDGET,LIMIT);
   for i in 0..LIMIT{a.insert((keys[i],rows[i].clone()),sizes[i]);b.insert(keys[i],rows[i].clone(),sizes[i]);}
   if mode.ends_with("history") {
    for stride in [3,5,7] {
     for i in (0..LIMIT).step_by(stride) {assert_eq!(old_get(&mut a,keys[i]).unwrap().1,b.get(keys[i]).unwrap().1);}
    }
   }
   let t=Instant::now();let mut hits=0;
   for &i in &plan{
    let (file,k)=if mode.starts_with("file"){let (f,k)=open_image_file(&files[i]).unwrap();(Some(f),k)}else{(None,keys[i])};
    let value=if cand&&!aa {b.get(k).cloned()}else{old_get(&mut a,k)};
    if let Some(value)=value{if let Some(file)=file.as_ref(){verify_image_source(file,&files[i],k).unwrap();}assert_eq!(black_box(value.1),i as u64);hits+=1}
    else {assert!(i>=LIMIT)}
   }
   assert_eq!(hits,if mode.ends_with("miss"){0}else{n});
   println!("{mode},{pair},{},{},{n},{hits}",if cand{"B"}else{"A"},t.elapsed().as_nanos());
  }
 }
}
}
