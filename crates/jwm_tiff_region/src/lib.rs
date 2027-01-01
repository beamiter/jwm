//! Bounded, single-page, opaque RGB8 TIFF region decoder candidate.
//! Not an integration with Viewer. Run untrusted decoding in an isolated worker.
//! No promise of complete-file integrity: unrequested compressed chunks are not decoded.
//! No paths are opened and no shared file cursor is changed.
#![cfg(target_os = "linux")]

use std::{
    cell::Cell,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
    sync::atomic::{AtomicBool, Ordering},
};
use tiff::{
    ColorType,
    decoder::{ChunkType, Decoder, DecodingResult, DecodingSampleType, Limits},
    tags::{ByteOrder, Tag, Type, ValueBuffer},
};

const MIB: u64 = 1024 * 1024;
const MAX_METADATA_READ: u64 = 4 * MIB;
const MAX_READ: u64 = 64 * MIB;
const MAX_NATIVE_BYTES: u64 = 64 * MIB;
const MAX_BLOCK_BYTES: u64 = 8 * MIB;
const MAX_BLOCKS: u32 = 1024;
const MAX_DIRECTORY_BLOCKS: u32 = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub step: u32,
}
/// Metadata validated against the pinned descriptor, not evidence of a
/// decoded frame or integrity of the unrequested compressed data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceInfo {
    pub width: u32,
    pub height: u32,
    pub block_width: u32,
    pub block_height: u32,
}
impl SourceInfo {
    /// Keep the Viewer fit geometry independent from admission. Never
    /// silently substitute a coarser overview to make a budget check pass.
    pub fn overview(self) -> Region {
        let mut step = 1;
        while self.width.div_ceil(step) > 1024 || self.height.div_ceil(step) > 1024 {
            step *= 2;
        }
        Region {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
            step,
        }
    }
}

// A full overview is a different, bounded job from a single region. Keep
// the established child limits unchanged. Smaller partitions leave room for
// compressed input and metadata; the actual reader still checks both.
const OVERVIEW_NATIVE_BYTES: u64 = 256 * MIB;
const OVERVIEW_CHUNK_NATIVE_BYTES: u64 = 32 * MIB;
const OVERVIEW_CHUNK_BLOCKS: u32 = 512;
const OVERVIEW_MAX_CHUNKS: usize = 16;

/// A partition of the original fit sample lattice. Each request starts on
/// that lattice and touches disjoint native blocks. It is geometry only,
/// not permission to read a source or evidence of successful decoding.
#[derive(Debug, PartialEq, Eq)]
pub struct OverviewPlan {
    source: SourceInfo,
    fit: Region,
    chunks: Vec<Region>,
    native_bytes: u64,
}
impl OverviewPlan {
    pub fn source(&self) -> SourceInfo {
        self.source
    }
    pub fn dimensions(&self) -> (u32, u32) {
        (
            self.fit.width.div_ceil(self.fit.step),
            self.fit.height.div_ceil(self.fit.step),
        )
    }
    pub fn chunks(&self) -> &[Region] {
        &self.chunks
    }
    pub fn native_bytes(&self) -> u64 {
        self.native_bytes
    }
}

/// Partition exact original fit geometry, never silently increase its step.
/// Callers must independently enforce version/cancellation, sequential child
/// admission, an overall deadline, and aggregate output/read credit. The
/// conservative worst-case source read is 16 * the existing 64 MiB cap.
pub fn plan_overview(source: SourceInfo) -> Result<OverviewPlan, Error> {
    let SourceInfo {
        width,
        height,
        block_width: bw,
        block_height: bh,
    } = source;
    if [width, height, bw, bh]
        .iter()
        .any(|n| *n == 0 || *n > 65_536)
    {
        return Err(Error::Bounds);
    }
    let block_bytes = u64::from(bw) * u64::from(bh) * 3;
    if block_bytes > MAX_BLOCK_BYTES
        || u64::from(width.div_ceil(bw)) * u64::from(height.div_ceil(bh))
            > u64::from(MAX_DIRECTORY_BLOCKS)
    {
        return Err(Error::Budget);
    }
    let fit = source.overview();
    let xs = runs(0, width.div_ceil(fit.step), fit.step, bw);
    let ys = runs(0, height.div_ceil(fit.step), fit.step, bh);
    let native_bytes = xs.len() as u64 * ys.len() as u64 * block_bytes;
    if native_bytes > OVERVIEW_NATIVE_BYTES {
        return Err(Error::Budget);
    }
    let blocks =
        (OVERVIEW_CHUNK_NATIVE_BYTES / block_bytes).min(u64::from(OVERVIEW_CHUNK_BLOCKS)) as usize;
    let nx = xs.len().min(blocks);
    let ny = blocks / nx;
    let mut chunks = Vec::new();
    for y in ys.chunks(ny) {
        for x in xs.chunks(nx) {
            if chunks.len() == OVERVIEW_MAX_CHUNKS {
                return Err(Error::Budget);
            }
            let left = x[0].1 * fit.step;
            let top = y[0].1 * fit.step;
            let right = (x[x.len() - 1].2 * fit.step).min(width);
            let bottom = (y[y.len() - 1].2 * fit.step).min(height);
            chunks.push(Region {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
                step: fit.step,
            });
        }
    }
    Ok(OverviewPlan {
        source,
        fit,
        chunks,
        native_bytes,
    })
}

/// Collect exact RGBA samples from sequential, caller-controlled region
/// requests. No partial result is published on cancellation or decoder
/// failure. The callback is where a Viewer must enforce isolated workers,
/// pinned-file identity, deadline and packet credit.
pub fn assemble_overview(
    plan: &OverviewPlan,
    cancel: &AtomicBool,
    mut decode: impl FnMut(Region) -> Result<Pixels, Error>,
) -> Result<Pixels, Error> {
    let (width, height) = plan.dimensions();
    let mut rgba = vec![0; (width * height * 4) as usize];
    let mut bytes_read = 0u64;
    let mut blocks_decoded = 0u32;
    for &region in plan.chunks() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let image = decode(region)?;
        let (w, h) = (
            region.width.div_ceil(region.step),
            region.height.div_ceil(region.step),
        );
        let expected_blocks = runs(region.x, w, region.step, plan.source.block_width).len()
            * runs(region.y, h, region.step, plan.source.block_height).len();
        if (image.width, image.height) != (w, h)
            || image.rgba.len() != (w * h * 4) as usize
            || image.blocks_decoded as usize != expected_blocks
            || image.bytes_read > MAX_READ
        {
            return Err(Error::Decode);
        }
        bytes_read = bytes_read
            .checked_add(image.bytes_read)
            .ok_or(Error::Budget)?;
        blocks_decoded = blocks_decoded
            .checked_add(image.blocks_decoded)
            .ok_or(Error::Budget)?;
        for row in 0..h {
            let dst =
                (((region.y / region.step + row) * width + region.x / region.step) * 4) as usize;
            let src = (row * w * 4) as usize;
            rgba[dst..dst + (w * 4) as usize]
                .copy_from_slice(&image.rgba[src..src + (w * 4) as usize]);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    Ok(Pixels {
        width,
        height,
        rgba,
        bytes_read,
        blocks_decoded,
    })
}

// Group only sampled positions, not all intersecting blocks.
fn runs(start: u32, n: u32, step: u32, block: u32) -> Vec<(u32, u32, u32)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let b = (start + i * step) / block;
        let next = ((b + 1) * block - start).div_ceil(step).min(n);
        out.push((b, i, next));
        i = next;
    }
    out
}

/// Conservative native work and source-byte admission for one region.
/// Does not promise successful decoding or account for process allocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionWork {
    pub source: SourceInfo,
    pub width: u32,
    pub height: u32,
    pub blocks: u32,
    pub native_bytes: u64,
    pub compressed_bytes: u64,
    pub metadata_bytes_read: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub bytes_read: u64,
    pub blocks_decoded: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Cancelled,
    Unsupported,
    Bounds,
    Budget,
    Decode,
}

struct Input<'a> {
    file: &'a File,
    len: u64,
    offset: u64,
    read: &'a Cell<u64>,
    limit: &'a Cell<u64>,
    cancel: &'a AtomicBool,
    budget_exceeded: &'a Cell<bool>,
}
impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        let len = (buf.len() as u64).min(self.len.saturating_sub(self.offset));
        if len > self.limit.get().saturating_sub(self.read.get()) {
            self.budget_exceeded.set(true);
            return Err(io::Error::other("read budget"));
        }
        let n = self.file.read_at(&mut buf[..len as usize], self.offset)?;
        self.offset += n as u64;
        self.read.set(self.read.get() + n as u64);
        Ok(n)
    }
}
impl Seek for Input<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
            SeekFrom::Current(n) => self.offset.checked_add_signed(n),
        }
        .filter(|n| *n <= self.len)
        .ok_or_else(|| io::Error::other("source bounds"))?;
        self.offset = next;
        Ok(next)
    }
}

/// Probe the profile and complete bounded directory, without decoding pixels.
/// Call only inside the isolated worker; verify the pinned source version
/// before and after, just as for actual decoding.
pub fn probe(file: &File, file_len: u64, cancel: &AtomicBool) -> Result<SourceInfo, Error> {
    match execute(file, file_len, Request::Probe, cancel)? {
        Reply::Source(info) => Ok(info),
        _ => unreachable!("probe reply"),
    }
}

/// Assess the exact requested geometry using the same admission gates as
/// read_region. No pixel decoding and no fallback to a different geometry.
pub fn assess_region(
    file: &File,
    file_len: u64,
    region: Region,
    cancel: &AtomicBool,
) -> Result<RegionWork, Error> {
    match execute(file, file_len, Request::Assess(region), cancel)? {
        Reply::Work(work) => Ok(work),
        _ => unreachable!("assessment reply"),
    }
}

/// Read an exact sampled region, preserving the caller's file cursor.
/// `file_len` is the caller's pinned source length. A caller must verify the
/// source version before and after and enforce worker CPU/address-space limits.
pub fn read_region(
    file: &File,
    file_len: u64,
    region: Region,
    cancel: &AtomicBool,
) -> Result<Pixels, Error> {
    match execute(file, file_len, Request::Decode(region), cancel)? {
        Reply::Pixels(pixels) => Ok(pixels),
        _ => unreachable!("decode reply"),
    }
}

enum Request {
    Probe,
    Assess(Region),
    Decode(Region),
}
enum Reply {
    Source(SourceInfo),
    Work(RegionWork),
    Pixels(Pixels),
}
// The decoder already loaded these same table values during initialization.
// For a large ordinary LONG array, keep the second, independent validation
// read but avoid constructing a temporary Vec<ifd::Value> and copying each
// entry into a second vector. Exotic tag types, small arrays and insufficient
// remaining metadata credit use the existing decoder path unmodified.
fn chunk_table(
    decoder: &mut Decoder<Input<'_>>,
    tag: Tag,
    count: u32,
    remaining: u64,
    buffer: &mut ValueBuffer,
) -> tiff::TiffResult<Vec<u64>> {
    let mut ifd = decoder.image_ifd();
    if u64::from(count) * 4 <= remaining
        && ifd.find_entry(tag).is_some_and(|entry| {
            entry.field_type() == Type::LONG && entry.count() == u64::from(count)
        })
    {
        ifd.find_tag_buf(tag, buffer)?;
        buffer.set_byte_order(ByteOrder::native());
        return Ok(buffer
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u64::from(u32::from_ne_bytes(*bytes)))
            .collect());
    }
    ifd.get_tag_u64_vec(tag)
}

fn execute(
    file: &File,
    file_len: u64,
    request: Request,
    cancel: &AtomicBool,
) -> Result<Reply, Error> {
    let check = || {
        if cancel.load(Ordering::Relaxed) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    };
    check()?;
    let read = Cell::new(0);
    let limit = Cell::new(MAX_METADATA_READ);
    let exceeded = Cell::new(false);
    let status_error = || {
        if cancel.load(Ordering::Relaxed) {
            Error::Cancelled
        } else if exceeded.get() {
            Error::Budget
        } else {
            Error::Decode
        }
    };
    let err = |_| status_error();
    let io_err = |_| status_error();
    let mut input = Input {
        file,
        len: file_len,
        offset: 0,
        read: &read,
        limit: &limit,
        cancel,
        budget_exceeded: &exceeded,
    };
    // The initial directory is parsed by Decoder::new before its custom
    // limits take effect. Bound its entry count and extent before invoking
    // the library. BigTIFF and multiple directories are separate profiles.
    let mut header = [0; 8];
    input.read_exact(&mut header).map_err(io_err)?;
    let little = match &header[..4] {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return Err(Error::Unsupported),
    };
    let long = |v: [u8; 4]| {
        if little {
            u32::from_le_bytes(v)
        } else {
            u32::from_be_bytes(v)
        }
    };
    let short = |v: [u8; 2]| {
        if little {
            u16::from_le_bytes(v)
        } else {
            u16::from_be_bytes(v)
        }
    };
    let ifd = u64::from(long(header[4..].try_into().expect("four bytes")));
    if ifd < 8 || ifd.checked_add(2).is_none_or(|end| end > file_len) {
        return Err(Error::Decode);
    }
    input.seek(SeekFrom::Start(ifd)).map_err(io_err)?;
    let mut entries = [0; 2];
    input.read_exact(&mut entries).map_err(io_err)?;
    let entries = u64::from(short(entries));
    if entries == 0 || entries > 512 {
        return Err(Error::Budget);
    }
    let next = ifd
        .checked_add(2 + entries * 12)
        .filter(|n| n + 4 <= file_len)
        .ok_or(Error::Decode)?;
    input.seek(SeekFrom::Start(next)).map_err(io_err)?;
    let mut following = [0; 4];
    input.read_exact(&mut following).map_err(io_err)?;
    if long(following) != 0 {
        return Err(Error::Unsupported);
    }
    input.seek(SeekFrom::Start(0)).map_err(io_err)?;
    check()?;
    let mut limits = Limits::default();
    limits.decoding_buffer_size = MAX_BLOCK_BYTES as usize;
    limits.intermediate_buffer_size = MAX_BLOCK_BYTES as usize;
    // Decoder::new parses the first IFD before with_limits. Input's metadata
    // read budget already applies; default library IFD limits and the worker
    // address-space limit remain independently necessary.
    let mut decoder = Decoder::new(input).map_err(err)?.with_limits(limits);
    let (width, height) = decoder.dimensions().map_err(err)?;
    if width == 0
        || height == 0
        || width > 65_536
        || height > 65_536
        || decoder.colortype().map_err(err)? != ColorType::RGB(8)
        || decoder.more_images()
    {
        return Err(Error::Unsupported);
    }
    for (tag, expected) in [
        (Tag::Orientation, 1),
        (Tag::PlanarConfiguration, 1),
        (Tag::PhotometricInterpretation, 2),
        (Tag::FillOrder, 1),
    ] {
        if decoder
            .find_tag_unsigned::<u32>(tag)
            .map_err(err)?
            .unwrap_or(expected)
            != expected
        {
            return Err(Error::Unsupported);
        }
    }
    for tag in [Tag::IccProfile, Tag::ExtraSamples, Tag::SubIfd] {
        if decoder.find_tag(tag).map_err(err)?.is_some() {
            return Err(Error::Unsupported);
        }
    }
    if let Some(formats) = decoder
        .find_tag_unsigned_vec::<u16>(Tag::SampleFormat)
        .map_err(err)?
        && formats.iter().any(|n| *n != 1)
    {
        return Err(Error::Unsupported);
    }
    let compression = decoder
        .find_tag_unsigned::<u32>(Tag::Compression)
        .map_err(err)?
        .unwrap_or(1);
    if !matches!(compression, 1 | 5 | 8 | 32946) {
        return Err(Error::Unsupported);
    }
    let (bw, bh) = match decoder.get_chunk_type() {
        ChunkType::Tile => (
            decoder.get_tag_u32(Tag::TileWidth).map_err(err)?,
            decoder.get_tag_u32(Tag::TileLength).map_err(err)?,
        ),
        ChunkType::Strip => (
            width,
            decoder
                .find_tag_unsigned::<u32>(Tag::RowsPerStrip)
                .map_err(err)?
                .unwrap_or(height),
        ),
    };
    if bw == 0
        || bh == 0
        || bw > 65_536
        || bh > 65_536
        || u64::from(bw) * u64::from(bh) * 3 > MAX_BLOCK_BYTES
    {
        return Err(Error::Budget);
    }
    if decoder.chunk_dimensions() != (bw, bh) {
        return Err(Error::Decode);
    }
    let across = width.div_ceil(bw);
    let down = height.div_ceil(bh);
    let count = across
        .checked_mul(down)
        .filter(|x| *x <= MAX_DIRECTORY_BLOCKS)
        .ok_or(Error::Budget)?;
    let (offset_tag, count_tag, actual_count) = match decoder.get_chunk_type() {
        ChunkType::Tile => (
            Tag::TileOffsets,
            Tag::TileByteCounts,
            decoder.tile_count().map_err(err)?,
        ),
        ChunkType::Strip => (
            Tag::StripOffsets,
            Tag::StripByteCounts,
            decoder.strip_count().map_err(err)?,
        ),
    };
    let (offsets, sizes) = if count >= 4096 {
        let mut table_buffer = ValueBuffer::empty(Type::LONG);
        let offsets = chunk_table(
            &mut decoder,
            offset_tag,
            count,
            limit.get().saturating_sub(read.get()),
            &mut table_buffer,
        )
        .map_err(err)?;
        let sizes = chunk_table(
            &mut decoder,
            count_tag,
            count,
            limit.get().saturating_sub(read.get()),
            &mut table_buffer,
        )
        .map_err(err)?;
        (offsets, sizes)
    } else {
        (
            decoder.get_tag_u64_vec(offset_tag).map_err(err)?,
            decoder.get_tag_u64_vec(count_tag).map_err(err)?,
        )
    };
    if actual_count != count
        || offsets.len() != count as usize
        || sizes.len() != count as usize
        || offsets
            .iter()
            .zip(&sizes)
            .any(|(&o, &n)| n == 0 || o.checked_add(n).is_none_or(|end| end > file_len))
    {
        return Err(Error::Decode);
    }
    check()?;
    let source = SourceInfo {
        width,
        height,
        block_width: bw,
        block_height: bh,
    };
    let region = match request {
        Request::Probe => return Ok(Reply::Source(source)),
        Request::Assess(region) | Request::Decode(region) => region,
    };
    let Region {
        x,
        y,
        width: rw,
        height: rh,
        step,
    } = region;
    if !step.is_power_of_two()
        || step > 1024
        || rw == 0
        || rh == 0
        || x.checked_add(rw).is_none_or(|end| end > width)
        || y.checked_add(rh).is_none_or(|end| end > height)
    {
        return Err(Error::Bounds);
    }
    let (w, h) = (rw.div_ceil(step), rh.div_ceil(step));
    if w > 1024 || h > 1024 {
        return Err(Error::Bounds);
    }
    let xs = runs(x, w, step, bw);
    let ys = runs(y, h, step, bh);
    let blocks = (xs.len() * ys.len()) as u32;
    let native_bytes = u64::from(blocks) * u64::from(bw) * u64::from(bh) * 3;
    if blocks > MAX_BLOCKS || native_bytes > MAX_NATIVE_BYTES {
        return Err(Error::Budget);
    }
    let mut compressed = 0u64;
    for &(by, _, _) in &ys {
        for &(bx, _, _) in &xs {
            compressed = compressed
                .checked_add(sizes[(by * across + bx) as usize])
                .ok_or(Error::Budget)?;
        }
    }
    if compressed > MAX_READ.saturating_sub(read.get()) {
        return Err(Error::Budget);
    }
    check()?;
    if matches!(request, Request::Assess(_)) {
        return Ok(Reply::Work(RegionWork {
            source,
            width: w,
            height: h,
            blocks,
            native_bytes,
            compressed_bytes: compressed,
            metadata_bytes_read: read.get(),
        }));
    }
    limit.set(MAX_READ);
    let mut rgba = vec![0; (w * h * 4) as usize];
    let mut pixels = Vec::new();
    for &(by, iy, ey) in &ys {
        for &(bx, ix, ex) in &xs {
            check()?;
            let index = by * across + bx;
            let (cw, ch) = decoder.chunk_data_dimensions(index);
            let expected = ((width - bx * bw).min(bw), (height - by * bh).min(bh));
            if (cw, ch) != expected {
                return Err(Error::Decode);
            }
            // Reuse the tightly packed RGB8 block buffer only after the
            // decoder confirms its exact sample type, extent and row layout.
            // Both APIs use the same complete chunk expansion internally.
            let layout = decoder.image_chunk_buffer_layout(index).map_err(err)?;
            if layout.sample_type != Some(DecodingSampleType::U8) {
                return Err(Error::Unsupported);
            }
            let bytes = (cw * ch * 3) as usize;
            if layout.len != bytes
                || layout.row_stride.map(|stride| stride.get()) != Some((cw * 3) as usize)
                || layout.planes != 1
                || bytes as u64 > MAX_BLOCK_BYTES
            {
                return Err(Error::Decode);
            }
            // For a complete uncompressed padded right-edge tile, let the
            // same decoder read the original padded row stride. Its packed
            // output path otherwise reads each valid row and separately
            // consumes the padding, performing two reads per row. This
            // still uses the decoder's cached chunk range and predictor,
            // and consumes exactly the same prefix of the native block.
            let padded = compression == 1
                && decoder.get_chunk_type() == ChunkType::Tile
                && cw < bw
                && sizes[index as usize] == u64::from(bw) * u64::from(bh) * 3
                && use_padded_edge();
            let row_width = if padded {
                #[cfg(test)]
                PADDED_EDGE_HITS.set(PADDED_EDGE_HITS.get() + 1);
                // The library allocates a new result for this API. Drop
                // the prior buffer first, not after allocation.
                pixels = Vec::new();
                let mut result = DecodingResult::U8(pixels);
                decoder
                    .read_chunk_to_buffer(&mut result, index, (bw * 3) as usize)
                    .map_err(err)?;
                let DecodingResult::U8(data) = result else {
                    return Err(Error::Decode);
                };
                if data.len() != (bw * ch * 3) as usize || data.len() as u64 > MAX_BLOCK_BYTES {
                    return Err(Error::Decode);
                }
                pixels = data;
                bw
            } else {
                if pixels.capacity() < bytes {
                    // Avoid geometric growth beyond the admitted block size.
                    pixels = Vec::new();
                }
                pixels.resize(bytes, 0);
                decoder.read_chunk_bytes(index, &mut pixels).map_err(err)?;
                cw
            };
            for oy in iy..ey {
                check()?;
                let sy = y + oy * step - by * bh;
                let sx = x + ix * step - bx * bw;
                let a = ((sy * row_width + sx) * 3) as usize;
                let span = (((ex - ix - 1) * step + 1) * 3) as usize;
                let b = ((oy * w + ix) * 4) as usize;
                let count = (ex - ix) as usize;
                let source = pixels[a..a + span].as_chunks::<3>().0;
                let output = rgba[b..b + count * 4].as_chunks_mut::<4>().0;
                if step == 1 {
                    for (&[r, g, b], dest) in source.iter().zip(output) {
                        *dest = [r, g, b, 255];
                    }
                } else {
                    for (&[r, g, b], dest) in source.iter().step_by(step as usize).zip(output) {
                        *dest = [r, g, b, 255];
                    }
                }
            }
        }
    }
    check()?;
    Ok(Reply::Pixels(Pixels {
        width: w,
        height: h,
        rgba,
        bytes_read: read.get(),
        blocks_decoded: blocks,
    }))
}

#[cfg(test)]
thread_local! {
    static PACKED_EDGE_BASELINE: Cell<bool> = const { Cell::new(false) };
    static PADDED_EDGE_HITS: Cell<u32> = const { Cell::new(0) };
}
#[inline]
fn use_padded_edge() -> bool {
    #[cfg(test)]
    {
        !PACKED_EDGE_BASELINE.get()
    }
    #[cfg(not(test))]
    {
        true
    }
}

#[cfg(test)]
mod edge_stride_tests {
    use super::*;
    use std::{fs, path::PathBuf, sync::atomic::AtomicU64, time::Instant};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Owned(PathBuf);
    impl Owned {
        fn new(bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-tiff-edge-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::write(&path, bytes).unwrap();
            Self(path)
        }
    }
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn rgb(x: u32, y: u32) -> [u8; 3] {
        [
            (x.wrapping_mul(31) + y * 7) as u8,
            (x * 11 + y * 13) as u8,
            (x ^ y) as u8,
        ]
    }

    // Classic tiled RGB8 TIFF, deliberately nonzero horizontal and vertical
    // padding. Offsets and byte counts are independent LONG arrays.
    fn fixture(w: u32, h: u32, bw: u32, bh: u32) -> Vec<u8> {
        fixture_with_predictor(w, h, bw, bh, false)
    }
    fn fixture_with_predictor(w: u32, h: u32, bw: u32, bh: u32, predictor: bool) -> Vec<u8> {
        let across = w.div_ceil(bw);
        let down = h.div_ceil(bh);
        let n = across * down;
        assert!(n >= 2);
        let fields = 12 + u32::from(predictor);
        let bits = 8 + 2 + fields * 12 + 4;
        let offsets = bits + 6;
        let counts = offsets + 4 * n;
        let start = counts + 4 * n;
        let size = bw * bh * 3;
        let mut raw = Vec::with_capacity((start + size * n) as usize);
        raw.extend(b"II");
        raw.extend(42u16.to_le_bytes());
        raw.extend(8u32.to_le_bytes());
        raw.extend((fields as u16).to_le_bytes());
        let mut tag = |id: u16, kind: u16, count: u32, value: u32| {
            raw.extend(id.to_le_bytes());
            raw.extend(kind.to_le_bytes());
            raw.extend(count.to_le_bytes());
            raw.extend(value.to_le_bytes());
        };
        tag(256, 4, 1, w);
        tag(257, 4, 1, h);
        tag(258, 3, 3, bits);
        tag(259, 3, 1, 1);
        tag(262, 3, 1, 2);
        tag(274, 3, 1, 1);
        tag(277, 3, 1, 3);
        tag(284, 3, 1, 1);
        if predictor {
            tag(317, 3, 1, 2);
        }
        tag(322, 4, 1, bw);
        tag(323, 4, 1, bh);
        tag(324, 4, n, offsets);
        tag(325, 4, n, counts);
        raw.extend(0u32.to_le_bytes());
        raw.extend([8, 0, 8, 0, 8, 0]);
        for i in 0..n {
            raw.extend((start + size * i).to_le_bytes());
        }
        for _ in 0..n {
            raw.extend(size.to_le_bytes());
        }
        for y in 0..down {
            for x in 0..across {
                for dy in 0..bh {
                    let mut previous = [0u8; 3];
                    for dx in 0..bw {
                        let current = rgb(x * bw + dx, y * bh + dy);
                        if predictor {
                            raw.extend(std::array::from_fn::<_, 3, _>(|c| {
                                current[c].wrapping_sub(previous[c])
                            }));
                        } else {
                            raw.extend(current);
                        }
                        previous = current;
                    }
                }
            }
        }
        raw
    }

    fn decode(file: &File, len: u64, region: Region, baseline: bool) -> Result<Pixels, Error> {
        PACKED_EDGE_BASELINE.set(baseline);
        let result = read_region(file, len, region, &AtomicBool::new(false));
        PACKED_EDGE_BASELINE.set(false);
        result
    }

    fn verify(got: &Pixels, region: Region) {
        assert_eq!(
            (got.width, got.height),
            (
                region.width.div_ceil(region.step),
                region.height.div_ceil(region.step)
            )
        );
        for y in 0..got.height {
            for x in 0..got.width {
                let [r, g, b] = rgb(region.x + x * region.step, region.y + y * region.step);
                let off = ((y * got.width + x) * 4) as usize;
                assert_eq!(&got.rgba[off..off + 4], &[r, g, b, 255]);
            }
        }
    }

    #[test]
    fn padded_edge_stride_matches_exact_pixels_and_byte_accounting() {
        for (w, h, bw, bh) in [(33, 31, 16, 16), (63, 65, 32, 32), (513, 1031, 512, 1024)] {
            let bytes = fixture(w, h, bw, bh);
            let owned = Owned::new(&bytes);
            let mut file = File::open(&owned.0).unwrap();
            file.seek(SeekFrom::Start(9)).unwrap();
            PADDED_EDGE_HITS.set(0);
            for step in [1, 2, 8, 16, 64] {
                for (x, y, width, height) in [
                    (w - bw.min(w), 0, bw.min(w), h.min(1024)),
                    (w - 1, h - 1, 1, 1),
                    (w - 3, h - 7, 3, 7),
                ] {
                    let region = Region {
                        x,
                        y,
                        width,
                        height,
                        step,
                    };
                    let old = decode(&file, bytes.len() as u64, region, true).unwrap();
                    let new = decode(&file, bytes.len() as u64, region, false).unwrap();
                    assert_eq!(old, new);
                    verify(&new, region);
                }
            }
            assert!(PADDED_EDGE_HITS.get() > 0);
            println!("TIFF_PADDED_EDGE_HITS={}", PADDED_EDGE_HITS.get());
            assert_eq!(file.stream_position().unwrap(), 9);
            let bad = Owned::new(&bytes[..bytes.len() - 1]);
            let bad_file = File::open(&bad.0).unwrap();
            let region = Region {
                x: w - 1,
                y: h - 1,
                width: 1,
                height: 1,
                step: 1,
            };
            let truncated_len = bytes.len() as u64 - 1;
            assert_eq!(
                decode(&bad_file, truncated_len, region, true),
                Err(Error::Decode)
            );
            assert_eq!(
                decode(&bad_file, truncated_len, region, false),
                Err(Error::Decode)
            );
        }
    }

    #[test]
    fn padded_edge_predictor_and_short_declared_count_keep_decoder_semantics() {
        let (w, h, bw, bh) = (33, 31, 16, 16);
        let region = Region {
            x: 16,
            y: 1,
            width: 17,
            height: 30,
            step: 1,
        };
        let bytes = fixture_with_predictor(w, h, bw, bh, true);
        let owned = Owned::new(&bytes);
        let file = File::open(&owned.0).unwrap();
        PADDED_EDGE_HITS.set(0);
        let old = decode(&file, bytes.len() as u64, region, true).unwrap();
        let new = decode(&file, bytes.len() as u64, region, false).unwrap();
        assert_eq!(old, new);
        verify(&new, region);
        assert!(PADDED_EDGE_HITS.get() > 0);

        // A short declared byte count is not a complete padded block. Do
        // not use the alternate stride even if the old decoder can ignore
        // the missing final horizontal pad byte.
        let mut short = fixture(w, h, bw, bh);
        let n = w.div_ceil(bw) * h.div_ceil(bh);
        let count_offset = (8 + 2 + 12 * 12 + 4 + 6 + 4 * n) as usize;
        let last = count_offset + 4 * (n as usize - 1);
        short[last..last + 4].copy_from_slice(&(bw * bh * 3 - 1).to_le_bytes());
        let owned = Owned::new(&short);
        let file = File::open(&owned.0).unwrap();
        let region = Region {
            x: w - 1,
            y: h - 1,
            width: 1,
            height: 1,
            step: 1,
        };
        PADDED_EDGE_HITS.set(0);
        assert_eq!(
            decode(&file, short.len() as u64, region, true),
            decode(&file, short.len() as u64, region, false)
        );
        assert_eq!(PADDED_EDGE_HITS.get(), 0);
    }

    #[test]
    #[ignore = "matched actual TIFF decode and byte accounting; not GUI"]
    fn benchmark_padded_edge_stride() {
        for (label, w, h, bw, bh, region) in [
            (
                "narrow",
                513,
                2049,
                512,
                1024,
                Region {
                    x: 512,
                    y: 1023,
                    width: 1,
                    height: 1024,
                    step: 1,
                },
            ),
            (
                "almost_full",
                4095,
                1025,
                256,
                256,
                Region {
                    x: 3583,
                    y: 1,
                    width: 512,
                    height: 1024,
                    step: 1,
                },
            ),
            (
                "interior",
                4095,
                1025,
                256,
                256,
                Region {
                    x: 1024,
                    y: 1,
                    width: 512,
                    height: 1024,
                    step: 1,
                },
            ),
            (
                "fit",
                4095,
                1025,
                256,
                256,
                Region {
                    x: 0,
                    y: 0,
                    width: 4095,
                    height: 1025,
                    step: 8,
                },
            ),
        ] {
            let bytes = fixture(w, h, bw, bh);
            let owned = Owned::new(&bytes);
            let file = File::open(&owned.0).unwrap();
            let len = bytes.len() as u64;
            let expected = decode(&file, len, region, true).unwrap();
            verify(&expected, region);
            assert_eq!(decode(&file, len, region, false).unwrap(), expected);
            for aa in [true, false] {
                for trial in 0..if aa { 6 } else { 14 } {
                    let mut ms = [0.; 2];
                    for arm in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                        const REPEATS: u32 = 12;
                        let mut elapsed = std::time::Duration::ZERO;
                        for _ in 0..REPEATS {
                            let start = Instant::now();
                            let got = decode(&file, len, region, arm == 0 || aa).unwrap();
                            elapsed += start.elapsed();
                            assert_eq!(got, expected);
                        }
                        ms[arm] = elapsed.as_secs_f64() * 1000. / f64::from(REPEATS);
                    }
                    println!(
                        "TIFF_EDGE_PAIR {label},{aa},{trial},{:.6},{:.6},{}",
                        ms[0], ms[1], expected.bytes_read
                    );
                }
            }
        }
    }
}
