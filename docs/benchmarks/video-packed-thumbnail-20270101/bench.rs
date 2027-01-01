include!("helper.rs");
use std::hint::black_box;
use std::time::Instant;
fn baseline(data: &[u8], stride: usize) -> Result<Vec<u8>, String> {
    if stride < WIDTH as usize * 4
        || data.len() < stride * (HEIGHT as usize - 1) + WIDTH as usize * 4
    {
        return Err("Invalid preview plane".into());
    }
    let mut rgba = Vec::with_capacity(BYTES);
    for y in 0..HEIGHT as usize {
        rgba.extend_from_slice(&data[y * stride..y * stride + WIDTH as usize * 4]);
    }
    Ok(rgba)
}
fn run(data: &[Vec<u8>], stride: usize, new: bool, n: usize) -> u128 {
    let mut packet = Vec::with_capacity(24 + BYTES);
    let start = Instant::now();
    for i in 0..n {
        let raw = black_box(&data[i % data.len()]);
        packet.clear();
        packet.extend_from_slice(b"JWMTILE1");
        packet.extend_from_slice(&WIDTH.to_le_bytes());
        packet.extend_from_slice(&HEIGHT.to_le_bytes());
        packet.extend_from_slice(&((i as u64) * 83_333_333).to_le_bytes());
        if new {
            let pixels = preview_pixels(raw, black_box(stride)).unwrap();
            packet.extend_from_slice(black_box(pixels.as_ref()));
        } else {
            let pixels = baseline(raw, black_box(stride)).unwrap();
            packet.extend_from_slice(black_box(&pixels));
        }
        black_box(&packet);
    }
    start.elapsed().as_nanos()
}
fn main() {
    let bytes = std::fs::read(std::env::args().nth(1).unwrap()).unwrap();
    assert_eq!(bytes.len() % BYTES, 0);
    let frames = bytes.chunks_exact(BYTES).collect::<Vec<_>>();
    assert_eq!(frames.len(), 12);
    for pad in [0, 16, 64, 1024] {
        let stride = 640 + pad;
        let data: Vec<_> = frames
            .iter()
            .map(|frame| {
                let mut buf = vec![123; stride * 89 + 640 + 7];
                for y in 0..90 {
                    buf[y * stride..y * stride + 640]
                        .copy_from_slice(&frame[y * 640..(y + 1) * 640]);
                }
                assert_eq!(baseline(&buf, stride).unwrap(), *frame);
                assert_eq!(preview_pixels(&buf, stride).unwrap().as_ref(), *frame);
                buf
            })
            .collect();
        for i in 0..24 {
            let n = 10000;
            let (first, second) = if i % 2 == 0 {
                (run(&data, stride, false, n), run(&data, stride, true, n))
            } else {
                (run(&data, stride, true, n), run(&data, stride, false, n))
            };
            let (a, b) = if i % 2 == 0 {
                (first, second)
            } else {
                (second, first)
            };
            println!("{pad},AB,{i},{n},{a},{b}");
            let a = run(&data, stride, false, n);
            let b = run(&data, stride, false, n);
            println!("{pad},AA,{i},{n},{a},{b}");
        }
    }
}
