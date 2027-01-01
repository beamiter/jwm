use std::{hint::black_box, time::Instant};
include!("candidate.rs");
fn run(input: &[u8], expected: &[u8], f: fn(&mut [u8])) -> u128 {
    let mut data = input.to_vec();
    let t = Instant::now();
    f(black_box(&mut data));
    let elapsed = t.elapsed().as_nanos();
    assert_eq!(data, expected);
    elapsed
}
fn main() {
    let mut x = 0x123456789abcedf0u64;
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
            // Independent per-channel floor oracle, not implementation under test.
            for (p, q) in input
                .as_chunks::<4>()
                .0
                .iter()
                .zip(expected.as_chunks_mut::<4>().0)
            {
                let a = u32::from(p[3]);
                let r = u32::from(p[0]) * a / 255;
                let g = u32::from(p[1]) * a / 255;
                let b = u32::from(p[2]) * a / 255;
                *q = ((a << 24) | (r << 16) | (g << 8) | b).to_ne_bytes();
            }
            for i in 0..12 {
                let old = || run(&input, &expected, premultiply_cairo_scalar);
                let new = || run(&input, &expected, premultiply_cairo);
                let (kind, a, b) = match i % 3 {
                    0 => ("AB", old(), new()),
                    1 => ("BA", new(), old()),
                    _ => ("AA", old(), old()),
                };
                println!("{w},{h},{mode},{i},{kind},{a},{b}");
            }
        }
    }
}
