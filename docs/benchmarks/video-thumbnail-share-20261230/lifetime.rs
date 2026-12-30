use std::{collections::VecDeque,fs::File,path::{Path,PathBuf},sync::Arc};
#[derive(Clone,Copy,PartialEq,Eq)]
struct FileVersion(u64);
impl From<&std::fs::Metadata> for FileVersion{
    fn from(m:&std::fs::Metadata)->Self{
        use std::os::unix::fs::MetadataExt;
        Self(m.ino())
    }
}
// Real GBytes C ABI, with the same owner/free callback boundary as
// glib::Bytes::from_owned. No GTK/Gdk display or Rust binding is claimed.
mod gtk{
    pub mod glib{
        use std::ffi::c_void;
        unsafe extern "C"{
            fn g_bytes_new_with_free_func(data:*const u8,len:usize,free:unsafe extern "C" fn(*mut c_void),owner:*mut c_void)->*mut c_void;
            fn g_bytes_get_data(bytes:*mut c_void,len:*mut usize)->*const u8;
            fn g_bytes_unref(bytes:*mut c_void);
        }
        pub struct Bytes(*mut c_void);
        impl Bytes{
            pub fn from_owned<T:AsRef<[u8]>+Send+'static>(value:T)->Self{
                unsafe extern "C" fn drop_box<T>(ptr:*mut c_void){unsafe{drop(Box::from_raw(ptr.cast::<T>()))}}
                let owner=Box::new(value);
                let slice=owner.as_ref().as_ref();
                let (ptr,len)=(slice.as_ptr(),slice.len());
                Self(unsafe{g_bytes_new_with_free_func(ptr,len,drop_box::<T>,Box::into_raw(owner).cast())})
            }
        }
        impl AsRef<[u8]> for Bytes{
            fn as_ref(&self)->&[u8]{let mut len=0;unsafe{let ptr=g_bytes_get_data(self.0,&mut len);std::slice::from_raw_parts(ptr,len)}}
        }
        impl Drop for Bytes{fn drop(&mut self){unsafe{g_bytes_unref(self.0)}}}
    }
}
mod candidate{
    include!("candidate.rs.test");
}
