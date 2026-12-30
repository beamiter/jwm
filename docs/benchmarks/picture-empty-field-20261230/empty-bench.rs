use std::sync::Condvar;
use std::{fs::{self,File,OpenOptions},os::unix::fs::OpenOptionsExt,path::{Path,PathBuf},time::{Duration,Instant},sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}},borrow::Cow};
#[cfg(unix)]
use std::{fs::Metadata, os::unix::fs::MetadataExt};

/// Version of a Unix file suitable for comparing a recorded selection with
/// fresh metadata from an open descriptor. This does not authorize a write.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FileVersion {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl FileVersion {
    pub fn identity(self) -> (u64, u64) {
        (self.device, self.inode)
    }

    pub fn byte_len(self) -> u64 {
        self.length
    }

    /// Read the recorded length from a replaceable cache key.
    pub fn cached_byte_len(key: &[u8; 56]) -> u64 {
        u64::from_le_bytes(key.as_chunks::<8>().0[2])
    }

    /// Stable little-endian key material for replaceable cache formats.
    pub fn cache_key_bytes(self) -> [u8; 56] {
        let words = [
            self.device,
            self.inode,
            self.length,
            self.modified.0 as u64,
            self.modified.1 as u64,
            self.changed.0 as u64,
            self.changed.1 as u64,
        ];
        let mut bytes = [0; 56];
        for (slot, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *slot = word.to_le_bytes();
        }
        bytes
    }
}

#[cfg(unix)]
impl From<&Metadata> for FileVersion {
    fn from(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}
const CHANGED_IMAGE: &str = "图片在载入期间已更改，请重新打开。";

fn open_image_file(path: &Path) -> Result<(File, FileVersion), String> {
    let ordinary_version = |metadata: fs::Metadata| {
        if metadata.is_file() {
            Ok(FileVersion::from(&metadata))
        } else {
            Err("请选择普通图片文件。".to_string())
        }
    };
    let selected = ordinary_version(fs::metadata(path).map_err(|error| error.to_string())?)?;
    // A replacement between metadata and open may no longer be a file.
    // In particular, opening a FIFO without a writer must not stall this
    // window's single decoder. Validate the already opened descriptor.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(0x800)
        .open(path)
        .map_err(|error| error.to_string())?;
    let opened = ordinary_version(file.metadata().map_err(|error| error.to_string())?)?;
    if selected != opened {
        return Err(CHANGED_IMAGE.into());
    }
    Ok((file, opened))
}

fn verify_image_source(file: &File, path: &Path, version: FileVersion) -> Result<(), String> {
    let opened = file.metadata().map_err(|error| error.to_string())?;
    if FileVersion::from(&opened) != version
        || !fs::metadata(path).is_ok_and(|current| FileVersion::from(&current) == version)
    {
        return Err(CHANGED_IMAGE.into());
    }
    Ok(())
}


struct PhotoMetadata {camera:Option<String>,lens:Option<String>,captured_at:Option<String>,location:Option<(f64,f64)>,color_profile:ColorProfile}
enum ColorProfile{Embedded{color_space:String},None}
mod worker {use super::*; pub(super) fn metadata_from_source(_: &File,_:FileVersion,_:&AtomicBool)->Result<PhotoMetadata,String>{Ok(PhotoMetadata{camera:Some("Orchid".into()),lens:None,captured_at:None,location:None,color_profile:ColorProfile::None})}}

mod a {include!("base-extract.rs");}
mod b {include!("candidate-extract.rs");}

fn main() {
 let aa=std::env::args().nth(1).as_deref()==Some("aa");
 println!("scope,query,pair,arm,ns,scanned,matches,unavailable,hits,rows");
 for n in [1000,100000] {
 let files:Vec<_>=(0..n).map(|i|PathBuf::from(format!("/nonexistent-fixture/{i:08}-{}",["lowercase.png","UPPERCASE.PNG","檔案-İ-ΟΣ-K-ß.png"][i%3]))).collect();
 for (id,q) in ["camera:","name:花 camera:","orchid icc:","name:nonmatch"].iter().enumerate(){
 let expected=a::exercise(&files,q,1,false).1;assert_eq!(expected,(n,0,0,0,0));assert_eq!(b::exercise(&files,q,1,true).1,(0,0,0,0,0));
 for pair in 0..24 {for candidate in if pair%2==0{[false,true]}else{[true,false]}{
 let (time,r)=if candidate&&!aa{b::exercise(&files,q,1,false)}else{a::exercise(&files,q,1,false)};
 assert_eq!(r,expected);println!("{n},{id},{pair},{},{time},{},{},{},{},{}",if candidate{"B"}else{"A"},r.0,r.1,r.2,r.3,r.4);
 }}}
 }
}
