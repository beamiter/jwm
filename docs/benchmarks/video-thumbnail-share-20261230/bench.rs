use std::{alloc::{GlobalAlloc,Layout,System},collections::VecDeque,fs::File,path::PathBuf,sync::{Arc,atomic::{AtomicU64,Ordering}},time::Instant};
#[derive(Clone,Copy,PartialEq,Eq)]
struct FileVersion(u64);
mod baseline;
mod candidate;
struct Count;
static ALLOC:AtomicU64=AtomicU64::new(0);
static BYTES:AtomicU64=AtomicU64::new(0);
unsafe impl GlobalAlloc for Count{
    unsafe fn alloc(&self,l:Layout)->*mut u8{ALLOC.fetch_add(1,Ordering::Relaxed);BYTES.fetch_add(l.size() as u64,Ordering::Relaxed);unsafe{System.alloc(l)}}
    unsafe fn dealloc(&self,p:*mut u8,l:Layout){unsafe{System.dealloc(p,l)}}
    unsafe fn realloc(&self,p:*mut u8,l:Layout,n:usize)->*mut u8{ALLOC.fetch_add(1,Ordering::Relaxed);BYTES.fetch_add(n as u64,Ordering::Relaxed);unsafe{System.realloc(p,l,n)}}
}
#[global_allocator]
static GLOBAL:Count=Count;
fn timed(f:fn(bool,usize,&[u8],bool)->u64,cold:bool,p:&[u8])->(u128,u64,u64,u64){
    ALLOC.store(0,Ordering::Relaxed);BYTES.store(0,Ordering::Relaxed);
    let t=Instant::now();let sum=f(cold,1024,p,false);let elapsed=t.elapsed().as_nanos();
    (elapsed,ALLOC.load(Ordering::Relaxed),BYTES.load(Ordering::Relaxed),sum)
}
fn main(){
    let mut packet=vec![0u8;24+160*90*4];
    packet[..8].copy_from_slice(b"JWMTILE1");packet[8..12].copy_from_slice(&160_u32.to_le_bytes());packet[12..16].copy_from_slice(&90_u32.to_le_bytes());
    packet[16..24].copy_from_slice(&3_125_000_000_u64.to_le_bytes());
    for(i,x)in packet[24..].iter_mut().enumerate(){*x=(i%251)as u8}
    for cold in [true,false]{
        assert_eq!(baseline::exercise(cold,1024,&packet,true),candidate::exercise(cold,1024,&packet,true));
    }
    println!("case,group,kind,order,before_ns,after_ns,before_alloc,after_alloc,before_bytes,after_bytes");
    for group in 0..24{
        for cold in [true,false]{
            for trial in 0..8{
                for same in [false,true]{
                    let newer=if same{baseline::exercise}else{candidate::exercise};
                    let reverse=(group+trial)%2==1;
                    let(a,b)=if reverse{let b=timed(newer,cold,&packet);(timed(baseline::exercise,cold,&packet),b)}else{(timed(baseline::exercise,cold,&packet),timed(newer,cold,&packet))};
                    assert_eq!(a.3,b.3);
                    println!("{},{},{},{},{},{},{},{},{},{}",if cold{"decode-remember"}else{"take-remember"},group,if same{"AA"}else{"AB"},if reverse{"BA"}else{"AB"},a.0,b.0,a.1,b.1,a.2,b.2);
                }
            }
        }
    }
}
