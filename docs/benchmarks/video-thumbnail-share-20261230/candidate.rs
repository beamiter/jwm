#![allow(dead_code)]
use super::*;
const WIDTH: u32 = 160;
const HEIGHT: u32 = 90;
const BYTES: usize = 160 * 90 * 4;
const HEADER: usize = 24;
// Exactly eight decoded 160×90 RGBA frames (460,800 pixel bytes, plus
// their fixed packet headers). Consumers share the immutable packet.
const CACHE_FRAMES: usize = 8;
const MAGIC: &[u8; 8] = b"JWMTILE1";
/// Immutable, shared decoded RGBA pixels. Retain the validated packet rather
/// than allocating and copying its payload for both the cache and GTK.
#[derive(Clone, Debug)]
pub struct ThumbnailPixels(Arc<PixelPacket>);

#[derive(Debug)]
struct PixelPacket {
    bytes: Box<[u8]>,
}

impl ThumbnailPixels {
    fn from_packet(bytes: Vec<u8>) -> Self {
        debug_assert_eq!(bytes.len(), HEADER + BYTES);
        Self(Arc::new(PixelPacket {
            bytes: bytes.into_boxed_slice(),
        }))
    }
}

impl AsRef<[u8]> for ThumbnailPixels {
    fn as_ref(&self) -> &[u8] {
        &self.0.bytes[HEADER..]
    }
}

impl std::ops::Deref for ThumbnailPixels {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_ref()
    }
}

#[derive(Clone, Debug)]
pub struct Thumbnail {
    pub source_id: u64,
    pub requested_seconds: f64,
    pub actual_seconds: f64,
    pub width: u32,
    pub height: u32,
    pub rgba: ThumbnailPixels,
}
struct Selection {
    id: u64,
    path: PathBuf,
    version: FileVersion,
    stamp: Vec<u8>,
    file: File,
}
struct Request {
    epoch: u64,
    selection: Selection,
    seconds: f64,
    validation: bool,
}
// Worker-local only: never persist previews or reuse across source or
// executable generations. A hit still requires the bounded validation child.
struct CacheSource {
    id: u64,
    path: PathBuf,
    version: FileVersion,
    stamp: Vec<u8>,
    executable: FileVersion,
}
#[derive(Default)]
struct FrameCache {
    source: Option<CacheSource>,
    frames: VecDeque<Thumbnail>,
}
impl FrameCache {
    fn prepare(&mut self, selection: &Selection, executable: Option<FileVersion>) {
        let same = self.source.as_ref().is_some_and(|source| {
            Some(source.executable) == executable
                && source.id == selection.id
                && source.path.as_os_str() == selection.path.as_os_str()
                && source.version == selection.version
                && source.stamp == selection.stamp
        });
        if !same {
            self.clear();
            self.source = executable.map(|executable| CacheSource {
                id: selection.id,
                path: selection.path.clone(),
                version: selection.version,
                stamp: selection.stamp.clone(),
                executable,
            });
        }
    }

    fn clear(&mut self) {
        self.source = None;
        self.frames.clear();
    }

    fn take(&mut self, seconds: f64) -> Option<Thumbnail> {
        let index = self
            .frames
            .iter()
            .position(|frame| frame.requested_seconds.to_bits() == seconds.to_bits())?;
        self.frames.remove(index)
    }

    fn remember(&mut self, frame: &Thumbnail) {
        if self
            .source
            .as_ref()
            .is_none_or(|source| source.id != frame.source_id)
            || frame.width != WIDTH
            || frame.height != HEIGHT
            || frame.rgba.len() != BYTES
        {
            return;
        }
        let _ = self.take(frame.requested_seconds);
        if self.frames.len() == CACHE_FRAMES {
            self.frames.pop_back();
        }
        self.frames.push_front(frame.clone());
    }
}

fn decode_result(request: &Request, bytes: Vec<u8>) -> Result<Thumbnail, String> {
    if bytes.len() != HEADER + BYTES || &bytes[..8] != MAGIC {
        return Err("Invalid preview response".into());
    }
    let width = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let height = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    if width != WIDTH || height != HEIGHT {
        return Err("Invalid preview dimensions".into());
    }
    let time = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    Ok(Thumbnail {
        source_id: request.selection.id,
        requested_seconds: request.seconds,
        actual_seconds: time as f64 / 1e9,
        width,
        height,
        rgba: ThumbnailPixels::from_packet(bytes),
    })
}


pub fn exercise(cold: bool, count: usize, packet: &[u8], check: bool) -> u64 {
    let file=File::open("/dev/null").unwrap();
    let mut request=Request{epoch:1,selection:Selection{id:1,path:"/dev/null".into(),
                       version:FileVersion(1),stamp:vec![1],file},seconds:0.,validation:false};
    let mut cache=FrameCache::default();
    cache.prepare(&request.selection,Some(FileVersion(2)));
    if !cold {
        for i in 0..CACHE_FRAMES {
            request.seconds=i as f64;
            let frame=decode_result(&request,packet.to_vec()).unwrap();
            cache.remember(&frame);
        }
    }
    let mut sum=0;
    for i in 0..count {
        request.seconds=(i%CACHE_FRAMES) as f64;
        let frame=if cold {decode_result(&request,packet.to_vec()).unwrap()}
            else {cache.take(request.seconds).unwrap()};
        cache.remember(&frame);
        if check {
            assert_eq!(&frame.rgba[..],&packet[HEADER..]);
            assert_eq!(frame.actual_seconds,3.125);
            assert_eq!(frame.source_id,1);
            assert_eq!(frame.requested_seconds,request.seconds);
        }
        sum += u64::from(frame.rgba[(i*113)%BYTES]);
        std::hint::black_box(&frame);
    }
    assert_eq!(cache.frames.len(),CACHE_FRAMES);
    sum
}
