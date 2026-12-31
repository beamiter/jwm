//! Opt-in GTK client and scan measurements. As in all viewer unit tests,
//! cfg(test) runs the real metadata parser in-process, without a child per file.
use super::*;
use image::{ExtendedColorType, ImageEncoder, codecs::jpeg::JpegEncoder};
use serde_json::json;
use std::io::{BufRead, Write};

pub(super) fn jpeg(orchid: bool) -> Vec<u8> {
    // Little-endian TIFF: IFD0 Model and ExifIFDPointer, Exif IFD LensModel.
    // Both camera names occupy the same eight bytes including padding.
    let mut exif = b"II\x2a\0\x08\0\0\0\x02\0".to_vec();
    exif.extend(b"\x10\x01\x02\0\x08\0\0\0\x38\0\0\0");
    exif.extend(b"\x69\x87\x04\0\x01\0\0\0\x26\0\0\0\0\0\0\0");
    exif.extend(b"\x01\0\x34\xa4\x02\0\x06\0\0\0\x40\0\0\0\0\0\0\0");
    exif.extend(if orchid {
        b"Orchid\0\0"
    } else {
        b"Cedar\0\0\0"
    });
    exif.extend(b"35 mm\0");
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new(&mut bytes);
    encoder.set_exif_metadata(exif).unwrap();
    encoder
        .encode(&[0, 80, 160], 1, 1, ExtendedColorType::Rgb8)
        .unwrap();
    bytes
}

#[test]
fn jpeg_fixture_has_searchable_exif() {
    for orchid in [false, true] {
        let bytes = jpeg(orchid);
        let photo = jwm_content_metadata::inspect_image(&bytes[..], bytes.len() as u64).unwrap();
        assert_eq!(photo.dimensions, Some((1, 1)));
        assert_eq!(
            photo.camera.as_deref(),
            Some(if orchid { "Orchid" } else { "Cedar" })
        );
        assert_eq!(photo.lens.as_deref(), Some("35 mm"));
    }
}

fn fixtures() -> Arc<[PathBuf]> {
    let dir = PathBuf::from(std::env::var_os("JWM_PHOTO_BENCH_DIR").unwrap());
    let count: usize = std::env::var("JWM_PHOTO_BENCH_COUNT")
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=1_000_000).contains(&count));
    assert!(dir.read_dir().unwrap().next().is_none());
    let images = [jpeg(false), jpeg(true)];
    (0..count)
        .map(|i| {
            let kind = if i.is_multiple_of(10) {
                "take"
            } else {
                "other"
            };
            let path = dir.join(format!("{kind}-{i:07}.jpg"));
            std::fs::File::create_new(&path)
                .unwrap()
                .write_all(&images[usize::from(i.is_multiple_of(100))])
                .unwrap();
            path
        })
        .collect()
}

#[test]
#[ignore = "driven by scripts/benchmark-picture-search-gtk.py"]
fn gtk_bridge() {
    let paths = fixtures();
    let count = paths.len();
    let mut view = PhotoSearch::new(paths, Cache::new(), 1, Default::default()).unwrap();
    println!("JWM_BRIDGE {}", json!({"ready": true, "count": count}));
    for line in std::io::stdin().lock().lines() {
        let query = line.unwrap();
        assert!(!query.trim().is_empty() && query.chars().count() <= MAX_QUERY_CHARS);
        view.query.text.clone_from(&query);
        view.query.revision += 1;
        view.refresh();
        let start = Instant::now();
        while view.loading() {
            assert!(start.elapsed() < Duration::from_secs(590));
            if !view.poll() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let rows: Vec<_> = view
            .rows
            .iter()
            .map(|row| (row.index, &row.title, &row.summary))
            .collect();
        let reply = json!({
            "query": query, "revision": view.query.revision, "matches": view.matches,
            "scanned": view.scanned, "unavailable": view.unavailable,
            "rows": rows, "status": view.status()
        });
        println!("JWM_BRIDGE {reply}");
    }
}

#[test]
#[ignore = "release scan control, no display or file IO"]
fn ordinary_miss() {
    for count in [100_000usize, 1_000_000] {
        let paths: Vec<_> = (0..count)
            .map(|i| {
                let base = ["lowercase.png", "UPPERCASE.PNG", "檔案-İ-ΟΣ-K-ß.png"][i % 3];
                PathBuf::from(format!("/nonexistent-fixture/{i:08}-{base}"))
            })
            .collect();
        let request = Request {
            revision: 1,
            query: terms("name:nonmatch"),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let cache = Cache::new();
        for pair in 0..24 {
            let mut result = SearchResult::default();
            let start = Instant::now();
            scan(&paths, &cache, &request, |current| result = current.clone());
            let ns = start.elapsed().as_nanos();
            assert_eq!(
                (result.scanned, result.matches, result.unavailable),
                (count, 0, 0)
            );
            assert!(result.rows.is_empty());
            println!("JWM_SCAN {count},{pair},{ns}");
        }
    }
}
