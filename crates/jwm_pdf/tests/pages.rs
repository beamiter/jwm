#![cfg(target_os = "linux")]

use jwm_pdf::{
    MAX_INPUT_BYTES, MAX_RENDER_DIMENSION, PageText, PdfDocument, PdfError, RenderedPage,
};
use std::{
    cell::Cell,
    fs::{self, File, OpenOptions},
    io::{Cursor, Seek, SeekFrom},
    path::{Path, PathBuf},
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn fixture(name: &str) -> PathBuf {
    Path::new(FIXTURES).join(name)
}

fn still_active() -> bool {
    false
}

#[test]
#[ignore = "requires qpdf and Poppler CLI tools"]
fn reads_embedded_page_labels_from_the_pinned_pdf() {
    let pdf =
        PdfDocument::open(File::open(fixture("labeled.pdf")).unwrap(), &still_active).unwrap();
    assert_eq!(pdf.page_count(), 3);
    for (page, label) in [(1, "i"), (2, "ii"), (3, "附录-［7")] {
        assert_eq!(
            pdf.page_label(page, &still_active).unwrap().as_deref(),
            Some(label)
        );
    }
    let text = pdf.extract_page(2, &still_active).unwrap();
    assert_eq!((text.page, text.text.as_str()), (2, "Rotated evidence"));
    assert_eq!(pdf.render_page(2, 360, &still_active).unwrap().page, 2);
    assert!(matches!(
        pdf.page_label(4, &still_active),
        Err(PdfError::InvalidPage { .. })
    ));
    assert!(matches!(
        pdf.page_label(2, &|| true),
        Err(PdfError::Cancelled)
    ));

    let plain =
        PdfDocument::open(File::open(fixture("layout.pdf")).unwrap(), &still_active).unwrap();
    assert_eq!(plain.page_label(2, &still_active).unwrap(), None);
}

#[test]
fn extracts_visible_utf8_words_and_renders_the_same_cropped_page_space() {
    let pdf = PdfDocument::open(File::open(fixture("layout.pdf")).unwrap(), &still_active).unwrap();
    assert_eq!(pdf.page_count(), 3);

    let first = pdf.extract_page(1, &still_active).unwrap();
    assert_eq!((first.width_points, first.height_points), (360.0, 270.0));
    assert!(
        first
            .text
            .contains("First page text\nNotes & exact evidence\nCafé evidence")
    );
    assert!(!first.text.contains("Outside the crop"));
    assert!(
        first
            .words
            .iter()
            .any(|word| &first.text[word.range.clone()] == "Café")
    );
    assert!(first.words.iter().any(|word| word.bounds.x_min == 0.0));
    let first_png = pdf.render_page(1, 360, &still_active).unwrap();
    assert_eq!((first_png.width, first_png.height), (360, 270));
    verify_word_pixels(&first, &first_png);

    let rotated = pdf.extract_page(2, &still_active).unwrap();
    assert_eq!(rotated.text, "Rotated evidence");
    assert_eq!(
        (rotated.width_points, rotated.height_points),
        (180.0, 260.0)
    );
    let rotated_png = pdf.render_page(2, 360, &still_active).unwrap();
    assert_eq!((rotated_png.width, rotated_png.height), (250, 360));
    verify_word_pixels(&rotated, &rotated_png);

    let scan = pdf.extract_page(3, &still_active).unwrap();
    assert!(scan.text.is_empty());
    assert!(scan.words.is_empty());
    let scan_png = pdf.render_page(3, 360, &still_active).unwrap();
    assert!(decode(&scan_png).iter().any(|channel| *channel < 100));

    let batch = pdf.extract_pages(1, 3, &still_active).unwrap();
    assert_eq!(batch, [first, rotated, scan]);
    assert!(matches!(
        pdf.extract_pages(2, 1, &still_active),
        Err(PdfError::InvalidPageRange)
    ));

    assert!(matches!(
        pdf.extract_page(0, &still_active),
        Err(PdfError::InvalidPage { .. })
    ));
    assert!(matches!(
        pdf.extract_page(4, &still_active),
        Err(PdfError::InvalidPage { .. })
    ));
    assert!(matches!(
        pdf.render_page(1, MAX_RENDER_DIMENSION + 1, &still_active),
        Err(PdfError::InvalidRenderSize)
    ));
}

fn decode(rendered: &RenderedPage) -> Vec<u8> {
    let mut reader = png::Decoder::new(Cursor::new(&rendered.png))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut pixels).unwrap();
    assert_eq!((info.width, info.height), (rendered.width, rendered.height));
    assert_eq!(info.color_type, png::ColorType::Rgb);
    pixels.truncate(info.buffer_size());
    pixels
}

fn verify_word_pixels(text: &PageText, rendered: &RenderedPage) {
    let pixels = decode(rendered);
    let x_scale = f64::from(rendered.width) / text.width_points;
    let y_scale = f64::from(rendered.height) / text.height_points;
    for word in &text.words {
        assert!(word.bounds.x_min >= 0.0 && word.bounds.y_min >= 0.0);
        assert!(word.bounds.x_max <= text.width_points && word.bounds.y_max <= text.height_points);
        let x_min = (word.bounds.x_min * x_scale).floor() as usize;
        let x_max = (word.bounds.x_max * x_scale).ceil() as usize;
        let y_min = (word.bounds.y_min * y_scale).floor() as usize;
        let y_max = (word.bounds.y_max * y_scale).ceil() as usize;
        let width = rendered.width as usize;
        let height = rendered.height as usize;
        assert!(
            (y_min..y_max.min(height))
                .any(|y| { (x_min..x_max.min(width)).any(|x| pixels[(y * width + x) * 3] < 128) }),
            "No visible ink for {} inside {:?}",
            &text.text[word.range.clone()],
            word.bounds
        );
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("jwm-pdf-pages-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn handles_invalid_encrypted_changed_and_cancelled_sources() {
    assert!(matches!(
        PdfDocument::open(File::open(fixture("protected.pdf")).unwrap(), &still_active),
        Err(PdfError::Encrypted)
    ));

    let scratch = Scratch::new();
    let original = scratch.0.join("source.pdf");
    let archived = scratch.0.join("archived.pdf");
    fs::copy(fixture("layout.pdf"), &original).unwrap();
    let mut selected = File::open(&original).unwrap();
    selected.seek(SeekFrom::End(0)).unwrap();
    fs::rename(&original, &archived).unwrap();
    fs::copy(fixture("protected.pdf"), &original).unwrap();
    let pdf = PdfDocument::open(selected, &still_active).unwrap();
    assert_eq!(pdf.page_count(), 3);
    assert_eq!(
        pdf.extract_page(2, &still_active).unwrap().text,
        "Rotated evidence"
    );
    let changed = OpenOptions::new().write(true).open(&archived).unwrap();
    changed.set_len(32).unwrap();
    assert!(matches!(
        pdf.extract_page(1, &still_active),
        Err(PdfError::SourceChanged)
    ));

    let invalid = scratch.0.join("invalid.pdf");
    fs::write(&invalid, b"%PDF-1.7\nunreadable PDF contents").unwrap();
    assert!(matches!(
        PdfDocument::open(File::open(&invalid).unwrap(), &still_active),
        Err(PdfError::InvalidPdf)
    ));
    let huge = scratch.0.join("large.pdf");
    File::create(&huge)
        .unwrap()
        .set_len(MAX_INPUT_BYTES + 1)
        .unwrap();
    assert!(matches!(
        PdfDocument::open(File::open(&huge).unwrap(), &still_active),
        Err(PdfError::InputLimit)
    ));
    assert!(matches!(
        PdfDocument::open(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&invalid)
                .unwrap(),
            &still_active
        ),
        Err(PdfError::InvalidSource)
    ));
    let checks = Cell::new(0);
    let cancel_in_worker = || {
        checks.set(checks.get() + 1);
        checks.get() >= 4
    };
    assert!(matches!(
        PdfDocument::open(
            File::open(fixture("layout.pdf")).unwrap(),
            &cancel_in_worker
        ),
        Err(PdfError::Cancelled)
    ));
}
