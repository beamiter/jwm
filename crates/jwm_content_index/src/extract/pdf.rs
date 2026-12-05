//! Bounded inspection of searchable page text from an already pinned PDF.

use jwm_file_core::{Cancellation, PreviewError, PreviewSource};
use jwm_pdf::{MAX_EXTRACT_PAGE_BATCH, PdfDocument, PdfError};
use std::{
    fmt,
    time::{Duration, Instant},
};

const MAX_PAGES: u32 = 128;
const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
const EXTRACT_TIME: Duration = Duration::from_secs(8);

#[derive(Debug)]
pub(crate) struct PdfPage {
    /// A one-based physical page number, even when earlier pages had no text.
    pub page: u32,
    pub text: String,
}

#[derive(Debug)]
pub(crate) struct PdfExtraction {
    pub page_count: u32,
    /// The length of the fully accounted prefix, including pages without text.
    pub examined_pages: u32,
    pub pages: Vec<PdfPage>,
    pub truncated: bool,
}

#[derive(Debug)]
pub(crate) enum PdfExtractError {
    Source(PreviewError),
    Pdf(PdfError),
}

impl fmt::Display for PdfExtractError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => error.fmt(out),
            Self::Pdf(error) => error.fmt(out),
        }
    }
}

impl std::error::Error for PdfExtractError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::Pdf(error) => Some(error),
        }
    }
}

pub(crate) fn pdf_extract(
    source: PreviewSource,
    cancel: &Cancellation,
) -> Result<PdfExtraction, PdfExtractError> {
    inspect(source, cancel, MAX_PAGES, MAX_TEXT_BYTES)
}

fn inspect(
    source: PreviewSource,
    cancel: &Cancellation,
    page_limit: u32,
    byte_limit: usize,
) -> Result<PdfExtraction, PdfExtractError> {
    let deadline = Instant::now() + EXTRACT_TIME;
    let retired = || cancel.check().is_err() || Instant::now() >= deadline;
    source.verify(cancel).map_err(PdfExtractError::Source)?;
    let file = source
        .clone_input()
        .map_err(|error| PdfExtractError::Source(PreviewError::Io(error)))?;
    let pdf = PdfDocument::open(file, &retired).map_err(|error| {
        if matches!(error, PdfError::Cancelled) && cancel.check().is_ok() {
            PdfExtractError::Pdf(PdfError::Timeout)
        } else {
            PdfExtractError::Pdf(error)
        }
    })?;
    if pdf.version() != source.version() {
        return Err(PdfExtractError::Source(PreviewError::Changed));
    }
    let page_count = pdf.page_count();
    let scan_end = page_count.min(page_limit);
    let mut pages = Vec::new();
    let mut examined_pages = 0;
    let mut used = 0;
    let mut batch = MAX_EXTRACT_PAGE_BATCH;
    'scan: while examined_pages < scan_end && !retired() {
        let first = examined_pages + 1;
        let last = (first + batch - 1).min(scan_end);
        let extracted = match pdf.extract_pages(first, last, &retired) {
            Ok(extracted) => extracted,
            Err(PdfError::OutputLimit) if first < last => {
                // Dense ranges may exceed the worker's bounded XML window.
                // Retry a smaller range before dropping an entire page.
                batch = (last - first).div_ceil(2);
                continue;
            }
            Err(PdfError::OutputLimit) => break,
            Err(PdfError::Timeout) => break,
            Err(PdfError::Cancelled) if cancel.check().is_ok() => break,
            Err(error) => return Err(PdfExtractError::Pdf(error)),
        };
        for page in extracted {
            if page.text.len() > byte_limit - used {
                break 'scan;
            }
            examined_pages += 1;
            used += page.text.len();
            if !page.text.is_empty() {
                pages.push(PdfPage {
                    page: page.page,
                    text: page.text,
                });
            }
        }
    }
    // Reject partial output from a cancelled or changed descriptor. The caller
    // separately reopens the named path and checks root authorization at commit.
    source.verify(cancel).map_err(PdfExtractError::Source)?;
    Ok(PdfExtraction {
        page_count,
        examined_pages,
        pages,
        truncated: examined_pages < page_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::{DirectoryHandle, FileIdentity, open_indexed_preview};
    use std::{
        fs,
        os::unix::fs::MetadataExt as _,
        path::{Path, PathBuf},
    };

    const LAYOUT: &[u8] = include_bytes!("../../../jwm_pdf/tests/fixtures/layout.pdf");
    const PROTECTED: &[u8] = include_bytes!("../../../jwm_pdf/tests/fixtures/protected.pdf");

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("jwm-pdf-index-{}-{nonce}", std::process::id()));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }

        fn source(&self, bytes: &[u8]) -> PreviewSource {
            let path = self.0.join("evidence.pdf");
            fs::write(&path, bytes).unwrap();
            let meta = path.metadata().unwrap();
            let identity = FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            };
            let root = DirectoryHandle::open(&self.0).unwrap().identity();
            open_indexed_preview(
                &self.0,
                root,
                Path::new("evidence.pdf"),
                root,
                identity,
                &Cancellation::default(),
            )
            .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cancels_before_pdf_tool_startup() {
        let fixture = Fixture::new();
        let cancellation = Cancellation::default();
        cancellation.cancel();
        assert!(matches!(
            pdf_extract(fixture.source(LAYOUT), &cancellation),
            Err(PdfExtractError::Source(PreviewError::Cancelled))
        ));
    }

    #[test]
    #[ignore = "requires the Poppler command-line PDF tools"]
    fn retains_canonical_pages_and_accounts_for_textless_and_bounded_prefixes() {
        let fixture = Fixture::new();
        let cancel = Cancellation::default();
        let extracted = pdf_extract(fixture.source(LAYOUT), &cancel).unwrap();
        assert_eq!(extracted.page_count, 3);
        assert_eq!(extracted.examined_pages, 3);
        assert!(!extracted.truncated);
        assert_eq!(
            extracted
                .pages
                .iter()
                .map(|page| page.page)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(extracted.pages[0].text.contains("Café evidence"));
        assert!(!extracted.pages[0].text.contains("Outside the crop"));
        assert_eq!(extracted.pages[1].text, "Rotated evidence");

        let capped = inspect(fixture.source(LAYOUT), &cancel, 1, MAX_TEXT_BYTES).unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.examined_pages, 1);
        assert_eq!(capped.pages[0].text, extracted.pages[0].text);
        let capped = inspect(
            fixture.source(LAYOUT),
            &cancel,
            MAX_PAGES,
            extracted.pages[0].text.len(),
        )
        .unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.examined_pages, 1);
        assert_eq!(capped.pages[0].text, extracted.pages[0].text);
        assert!(matches!(
            pdf_extract(fixture.source(PROTECTED), &cancel),
            Err(PdfExtractError::Pdf(PdfError::Encrypted))
        ));
    }
}
