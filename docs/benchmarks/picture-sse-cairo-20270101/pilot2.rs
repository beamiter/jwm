use std::{hint::black_box, time::Instant};
fn before(bytes: &mut [u8]) {
    for p in bytes.as_chunks_mut::<4>().0 {
        if p[3] == 255 {
            #[cfg(target_endian = "little")]
            p.swap(0, 2);
            #[cfg(target_endian = "big")]
            p.rotate_right(1);
            continue;
        }
        let a = u32::from(p[3]);
        let value = (a << 24)
            | ((u32::from(p[0]) * a / 255) << 16)
            | ((u32::from(p[1]) * a / 255) << 8)
            | (u32::from(p[2]) * a / 255);
        p.copy_from_slice(&value.to_ne_bytes());
    }
}
fn branchless(bytes: &mut [u8]) {
    for p in bytes.as_chunks_mut::<4>().0 {
        let a = u32::from(p[3]);
        let value = (a << 24)
            | ((u32::from(p[0]) * a / 255) << 16)
            | ((u32::from(p[1]) * a / 255) << 8)
            | (u32::from(p[2]) * a / 255);
        p.copy_from_slice(&value.to_ne_bytes());
    }
}
fn packed(bytes: &mut [u8]) {
    for p in bytes.as_chunks_mut::<4>().0 {
        let a = u32::from(p[3]);
        let rb = ((u32::from(p[0]) << 16) | u32::from(p[2])) * a;
        let rb = ((rb + 0x00010001 + ((rb >> 8) & 0x00ff00ff)) >> 8) & 0x00ff00ff;
        let g = u32::from(p[1]) * a / 255;
        p.copy_from_slice(&((a << 24) | rb | (g << 8)).to_ne_bytes());
    }
}
#[cfg(target_arch = "x86_64")]
fn sse(bytes: &mut [u8]) {
    use std::arch::x86_64::*;
    let (blocks, tail) = bytes.as_chunks_mut::<16>();
    // SAFETY: x86_64 guarantees SSE2. Each iteration uses a complete
    // 16-byte block and unaligned loads/stores; no references escape.
    unsafe {
        let zero = _mm_setzero_si128();
        let ones = _mm_set1_epi16(1);
        let amask = _mm_set_epi16(-1, 0, 0, 0, -1, 0, 0, 0);
        let rgbmask = _mm_xor_si128(amask, _mm_set1_epi16(-1));
        for block in blocks {
            let raw = _mm_loadu_si128(block.as_ptr().cast());
            let lo = _mm_unpacklo_epi8(raw, zero);
            let hi = _mm_unpackhi_epi8(raw, zero);
            let transform = |p: __m128i| {
                let a = _mm_shufflehi_epi16::<255>(_mm_shufflelo_epi16::<255>(p));
                let x = _mm_mullo_epi16(p, a);
                let q = _mm_srli_epi16::<8>(_mm_add_epi16(
                    _mm_add_epi16(x, ones),
                    _mm_srli_epi16::<8>(x),
                ));
                let q = _mm_or_si128(_mm_and_si128(q, rgbmask), _mm_and_si128(p, amask));
                // [R,G,B,A] -> [B,G,R,A]
                _mm_shufflehi_epi16::<198>(_mm_shufflelo_epi16::<198>(q))
            };
            let out = _mm_packus_epi16(transform(lo), transform(hi));
            _mm_storeu_si128(block.as_mut_ptr().cast(), out);
        }
    }
    branchless(tail);
}
#[cfg(target_arch = "x86_64")]
fn sse_opaque(bytes: &mut [u8]) {
    use std::arch::x86_64::*;
    let (blocks, tail) = bytes.as_chunks_mut::<16>();
    // SAFETY: x86_64 guarantees SSE2. Each iteration uses a complete
    // 16-byte block and unaligned loads/stores; no references escape.
    unsafe {
        let zero = _mm_setzero_si128();
        let ones = _mm_set1_epi16(1);
        let amask = _mm_set_epi16(-1, 0, 0, 0, -1, 0, 0, 0);
        let rgbmask = _mm_xor_si128(amask, _mm_set1_epi16(-1));
        for block in blocks {
            let raw = _mm_loadu_si128(block.as_ptr().cast());
            if _mm_movemask_epi8(_mm_cmpeq_epi8(raw, _mm_set1_epi8(-1))) & 0x8888 == 0x8888 {
                let ag = _mm_and_si128(raw, _mm_set1_epi32(0xff00ff00u32 as i32));
                let red = _mm_slli_epi32::<16>(_mm_and_si128(raw, _mm_set1_epi32(0x000000ff)));
                let blue = _mm_srli_epi32::<16>(_mm_and_si128(raw, _mm_set1_epi32(0x00ff0000)));
                _mm_storeu_si128(
                    block.as_mut_ptr().cast(),
                    _mm_or_si128(ag, _mm_or_si128(red, blue)),
                );
                continue;
            }
            let lo = _mm_unpacklo_epi8(raw, zero);
            let hi = _mm_unpackhi_epi8(raw, zero);
            let transform = |p: __m128i| {
                let a = _mm_shufflehi_epi16::<255>(_mm_shufflelo_epi16::<255>(p));
                let x = _mm_mullo_epi16(p, a);
                let q = _mm_srli_epi16::<8>(_mm_add_epi16(
                    _mm_add_epi16(x, ones),
                    _mm_srli_epi16::<8>(x),
                ));
                let q = _mm_or_si128(_mm_and_si128(q, rgbmask), _mm_and_si128(p, amask));
                // [R,G,B,A] -> [B,G,R,A]
                _mm_shufflehi_epi16::<198>(_mm_shufflelo_epi16::<198>(q))
            };
            let out = _mm_packus_epi16(transform(lo), transform(hi));
            _mm_storeu_si128(block.as_mut_ptr().cast(), out);
        }
    }
    branchless(tail);
}
fn main() {
    let mut x = 0x123456789abcedf0u64;
    let mut exhaustive = Vec::new();
    for a in 0..=255u8 {
        for v in 0..=255u8 {
            exhaustive.extend_from_slice(&[v, v.wrapping_add(37), v.wrapping_sub(97), a]);
        }
    }
    for f in [branchless, packed, sse, sse_opaque] {
        let mut a = exhaustive.clone();
        let mut b = a.clone();
        before(&mut a);
        f(&mut b);
        assert_eq!(a, b);
    }
    for (w, h) in [(1920, 1080), (3840, 2160), (8000, 4000)] {
        for mode in ["opaque", "sparse", "mixed", "transparent", "gradient"] {
            let mut input = vec![0; w * h * 4];
            for (i, p) in input.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                p.copy_from_slice(&(x as u32).to_le_bytes());
                p[3] = match mode {
                    "opaque" => 255,
                    "sparse" => {
                        if i % 100 == 0 {
                            p[3]
                        } else {
                            255
                        }
                    }
                    "mixed" => {
                        if i % 2 == 0 {
                            255
                        } else {
                            p[3]
                        }
                    }
                    "transparent" => p[3],
                    "gradient" => (i / w % 256) as u8,
                    _ => unreachable!(),
                };
            }
            let mut expected = input.clone();
            before(&mut expected);
            for (name, f) in [
                ("branchless", branchless as fn(&mut [u8])),
                ("packed", packed),
                ("sse", sse),
                ("sse_opaque", sse_opaque),
            ] {
                for i in 0..4 {
                    let mut a = input.clone();
                    let mut b = input.clone();
                    let run = |data: &mut [u8], f: fn(&mut [u8])| {
                        let t = Instant::now();
                        f(black_box(data));
                        t.elapsed().as_nanos()
                    };
                    let (old, new) = if i % 2 == 0 {
                        (run(&mut a, before), run(&mut b, f))
                    } else {
                        let n = run(&mut b, f);
                        (run(&mut a, before), n)
                    };
                    assert_eq!(a, expected);
                    assert_eq!(b, expected);
                    println!("{w},{h},{mode},{name},{i},{old},{new}");
                }
            }
        }
    }
}
