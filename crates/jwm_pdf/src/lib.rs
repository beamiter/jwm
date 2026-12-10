#![cfg(target_os = "linux")]
//! Version-checked PDF page extraction and rendering through Poppler utilities.
//! Call these functions on a worker with an already authorized file descriptor.

mod labels;
mod layout;
mod worker;

use jwm_content_core::FileVersion;
use std::{fmt, fs::File, io, ops::Range, os::fd::AsRawFd, sync::OnceLock};
use worker::{INPUT, Tool};

pub const MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_RENDER_DIMENSION: u32 = 2048;
pub const MAX_EXTRACT_PAGE_BATCH: u32 = 16;
const MAX_INFO_BYTES: usize = 256 * 1024;
const MAX_LABEL_DATA_BYTES: usize = 512 * 1024;
const MAX_LAYOUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PNG_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug)]
pub enum PdfError {
    Io(io::Error),
    Cancelled,
    Busy,
    Timeout,
    InputLimit,
    OutputLimit,
    SourceChanged,
    InvalidSource,
    InvalidPdf,
    Encrypted,
    InvalidPage { page: u32, page_count: u32 },
    InvalidPageRange,
    InvalidRenderSize,
    ToolUnavailable(&'static str),
    WorkerFailed(&'static str),
    InvalidWorkerOutput(&'static str),
}

impl fmt::Display for PdfError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(out),
            Self::Cancelled => out.write_str("PDF operation cancelled"),
            Self::Busy => out.write_str("PDF workers are busy"),
            Self::Timeout => out.write_str("PDF operation timed out"),
            Self::InputLimit => out.write_str("PDF exceeds the input size limit"),
            Self::OutputLimit => out.write_str("PDF page exceeds the extraction or render limit"),
            Self::SourceChanged => out.write_str("The PDF source changed"),
            Self::InvalidSource => {
                out.write_str("PDF input must be an open, read-only regular file")
            }
            Self::InvalidPdf => out.write_str("The source is not a readable PDF"),
            Self::Encrypted => out.write_str("Encrypted PDFs are not supported"),
            Self::InvalidPage { page, page_count } => {
                write!(out, "PDF page {page} is outside 1–{page_count}")
            }
            Self::InvalidPageRange => write!(
                out,
                "Select up to {MAX_EXTRACT_PAGE_BATCH} consecutive PDF pages"
            ),
            Self::InvalidRenderSize => {
                out.write_str("PDF render size is outside the supported range")
            }
            Self::ToolUnavailable(tool) => write!(out, "Poppler tool {tool} is unavailable"),
            Self::WorkerFailed(tool) => write!(out, "Poppler tool {tool} failed"),
            Self::InvalidWorkerOutput(tool) => {
                write!(out, "Poppler tool {tool} returned invalid data")
            }
        }
    }
}

impl std::error::Error for PdfError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for PdfError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PdfRect {
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextWord {
    /// UTF-8 byte range in the enclosing [`PageText::text`].
    pub range: Range<usize>,
    /// Points from the top left of the visible, rotated crop box.
    pub bounds: PdfRect,
}

#[derive(Debug, PartialEq)]
pub struct PageText {
    /// Physical page number, starting at one.
    pub page: u32,
    pub width_points: f64,
    pub height_points: f64,
    /// Extracted words joined by spaces within lines and newlines between lines.
    /// An empty string means the page has no extractable visible text.
    pub text: String,
    pub words: Vec<TextWord>,
}

#[derive(Debug)]
pub struct RenderedPage {
    /// Physical page number, starting at one.
    pub page: u32,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

#[derive(Debug)]
pub struct PdfDocument {
    file: File,
    version: FileVersion,
    page_count: u32,
    page_labels: OnceLock<labels::PageLabels>,
}

impl PdfDocument {
    /// Take ownership of the exact, read-only source selected by the caller.
    pub fn open(file: File, cancel: &impl Fn() -> bool) -> Result<Self, PdfError> {
        active(cancel)?;
        let metadata = file.metadata()?;
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error().into());
        }
        if !metadata.is_file()
            || flags & libc::O_ACCMODE != libc::O_RDONLY
            || flags & libc::O_PATH != 0
        {
            return Err(PdfError::InvalidSource);
        }
        let version = FileVersion::from(&metadata);
        if version.byte_len() > MAX_INPUT_BYTES {
            return Err(PdfError::InputLimit);
        }
        let mut document = Self {
            file,
            version,
            page_count: 0,
            page_labels: OnceLock::new(),
        };
        let info = document.info(None, cancel)?;
        document.page_count = parse_count(&info)?;
        Ok(document)
    }

    pub fn page_count(&self) -> u32 {
        self.page_count
    }

    pub fn version(&self) -> FileVersion {
        self.version
    }

    /// Return the embedded display label of a one-based physical page, when
    /// it can be read with the optional qpdf worker.
    pub fn page_label(
        &self,
        page: u32,
        cancel: &impl Fn() -> bool,
    ) -> Result<Option<String>, PdfError> {
        let index = page
            .checked_sub(1)
            .filter(|index| *index < self.page_count)
            .ok_or(PdfError::InvalidPage {
                page,
                page_count: self.page_count,
            })?;
        active(cancel)?;
        self.verify()?;
        let labels = if let Some(labels) = self.page_labels.get() {
            labels
        } else {
            let labels = match self.command(
                Tool::Labels,
                &["--json=latest", "--json-key=pagelabels", INPUT],
                MAX_LABEL_DATA_BYTES,
                cancel,
            ) {
                Ok(output) => {
                    labels::PageLabels::parse(&output.body, self.page_count).unwrap_or_default()
                }
                Err(error @ (PdfError::Cancelled | PdfError::SourceChanged)) => return Err(error),
                Err(_) => labels::PageLabels::default(),
            };
            self.page_labels.get_or_init(|| labels)
        };
        Ok(labels.label(index))
    }

    /// Confirm that this descriptor still represents the revision opened above.
    pub fn verify(&self) -> Result<(), PdfError> {
        if FileVersion::from(&self.file.metadata()?) != self.version {
            return Err(PdfError::SourceChanged);
        }
        Ok(())
    }

    pub fn extract_page(
        &self,
        page: u32,
        cancel: &impl Fn() -> bool,
    ) -> Result<PageText, PdfError> {
        self.extract_pages(page, page, cancel)?
            .pop()
            .ok_or(PdfError::InvalidWorkerOutput("pdftotext"))
    }

    /// Extract consecutive one-based physical pages with one text worker.
    /// Uses the same crop, reading order, and offsets as [`Self::extract_page`].
    /// A large batch can exceed the shared worker's output limit and may be split.
    pub fn extract_pages(
        &self,
        first: u32,
        last: u32,
        cancel: &impl Fn() -> bool,
    ) -> Result<Vec<PageText>, PdfError> {
        let start = self.page_argument(first)?;
        let end = self.page_argument(last)?;
        if last < first || last - first >= MAX_EXTRACT_PAGE_BATCH {
            return Err(PdfError::InvalidPageRange);
        }
        let info = self.info(Some((&start, &end)), cancel)?;
        let orientations = (first..=last)
            .map(|page| layout::orientation(&info, page))
            .collect::<Result<Vec<_>, _>>()?;
        let output = self.command(
            Tool::Text,
            &[
                "-f",
                &start,
                "-l",
                &end,
                "-bbox-layout",
                "-cropbox",
                "-enc",
                "UTF-8",
                INPUT,
                "-",
            ],
            MAX_LAYOUT_BYTES,
            cancel,
        )?;
        let text = layout::extract(&output.body, first, orientations)?;
        active(cancel)?;
        Ok(text)
    }

    pub fn render_page(
        &self,
        page: u32,
        max_dimension: u32,
        cancel: &impl Fn() -> bool,
    ) -> Result<RenderedPage, PdfError> {
        if !(1..=MAX_RENDER_DIMENSION).contains(&max_dimension) {
            return Err(PdfError::InvalidRenderSize);
        }
        let number = self.page_argument(page)?;
        let size = max_dimension.to_string();
        let output = self.command(
            Tool::Render,
            &[
                "-f",
                &number,
                "-l",
                &number,
                "-singlefile",
                "-scale-to",
                &size,
                "-cropbox",
                "-png",
                INPUT,
            ],
            MAX_PNG_BYTES,
            cancel,
        )?;
        let (width, height) = png_dimensions(&output.body, max_dimension)?;
        Ok(RenderedPage {
            page,
            width,
            height,
            png: output.body,
        })
    }

    fn page_argument(&self, page: u32) -> Result<String, PdfError> {
        if page == 0 || page > self.page_count {
            return Err(PdfError::InvalidPage {
                page,
                page_count: self.page_count,
            });
        }
        Ok(page.to_string())
    }

    fn info(
        &self,
        range: Option<(&str, &str)>,
        cancel: &impl Fn() -> bool,
    ) -> Result<String, PdfError> {
        let mut args = vec!["-enc", "UTF-8"];
        if let Some((first, last)) = range {
            args.extend(["-f", first, "-l", last]);
        }
        args.push(INPUT);
        let output = self.command(Tool::Info, &args, MAX_INFO_BYTES, cancel)?;
        let info = String::from_utf8_lossy(&output.body).into_owned();
        if info
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("Encrypted:"))
            .is_some_and(|field| field.split_ascii_whitespace().next() == Some("yes"))
        {
            return Err(PdfError::Encrypted);
        }
        Ok(info)
    }

    fn command(
        &self,
        tool: Tool,
        args: &[&str],
        max_output: usize,
        cancel: &impl Fn() -> bool,
    ) -> Result<worker::Output, PdfError> {
        active(cancel)?;
        self.verify()?;
        let result = worker::run(tool, self.file.try_clone()?, args, max_output, cancel);
        active(cancel)?;
        self.verify()?;
        let output = result?;
        if output.status.success() {
            return Ok(output);
        }
        if String::from_utf8_lossy(&output.diagnostics).contains("Incorrect password") {
            return Err(PdfError::Encrypted);
        }
        if matches!(tool, Tool::Info) && output.status.code() == Some(1) {
            return Err(PdfError::InvalidPdf);
        }
        Err(PdfError::WorkerFailed(tool.name()))
    }
}

pub(crate) fn active(cancel: &impl Fn() -> bool) -> Result<(), PdfError> {
    if cancel() {
        Err(PdfError::Cancelled)
    } else {
        Ok(())
    }
}

fn parse_count(info: &str) -> Result<u32, PdfError> {
    info.lines()
        .rev()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|value| value.trim().parse::<i32>().ok())
        .filter(|count| *count > 0)
        .map(|count| count as u32)
        .ok_or(PdfError::InvalidWorkerOutput("pdfinfo"))
}

fn png_dimensions(bytes: &[u8], limit: u32) -> Result<(u32, u32), PdfError> {
    let bad_output = PdfError::InvalidWorkerOutput("pdftoppm");
    let header = bytes
        .get(..24)
        .ok_or(PdfError::InvalidWorkerOutput("pdftoppm"))?;
    if !header.starts_with(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR")
        || !bytes.ends_with(b"\x00\x00\x00\x00IEND\xaeB`\x82")
    {
        return Err(bad_output);
    }
    let width = u32::from_be_bytes(header[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(header[20..24].try_into().unwrap());
    if !(1..=limit).contains(&width) || !(1..=limit).contains(&height) {
        return Err(bad_output);
    }
    Ok((width, height))
}
