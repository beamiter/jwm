//! Versioned PDF text anchors independent of extraction and rendering. Physical
//! pages are zero-based, text offsets are UTF-8 bytes within one page, and boxes
//! use the displayed crop's top-left origin after rotation.

use crate::anchors::{AnchorResolution, SourceText, SourceUnavailable, TextAnchor, TextRange};
use serde::{Deserialize, Serialize};
use std::ops::Range;

const FORMAT_VERSION: u8 = 1;
const UNITS_PER_POINT: f64 = 1000.0;
const MAX_LABEL_BYTES: usize = 256;
const MAX_RECTANGLES: usize = 4096;
const MAX_CANDIDATES: usize = 16;

/// The width and height of a displayed page, serialized in thousandths of a point.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PdfPageSize {
    width: u32,
    height: u32,
}

impl PdfPageSize {
    pub fn from_points(width: f64, height: f64) -> Option<Self> {
        let size = Self {
            width: page_units(width)?,
            height: page_units(height)?,
        };
        size.is_valid().then_some(size)
    }

    pub fn points(self) -> (f64, f64) {
        (points(self.width), points(self.height))
    }

    fn is_valid(self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// An axis-aligned rectangle in thousandths of a point, relative to the page's
/// displayed top-left corner. Poppler word boxes may cover more than the selected
/// characters when only part of a word is quoted.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PdfRect {
    x_min: u32,
    y_min: u32,
    x_max: u32,
    y_max: u32,
}

impl PdfRect {
    pub fn from_points(x_min: f64, y_min: f64, x_max: f64, y_max: f64) -> Option<Self> {
        let rect = Self {
            x_min: page_units(x_min)?,
            y_min: page_units(y_min)?,
            x_max: page_units(x_max)?,
            y_max: page_units(y_max)?,
        };
        (rect.x_min < rect.x_max && rect.y_min < rect.y_max).then_some(rect)
    }

    pub fn points(self) -> (f64, f64, f64, f64) {
        (
            points(self.x_min),
            points(self.y_min),
            points(self.x_max),
            points(self.y_max),
        )
    }

    fn in_page(self, size: PdfPageSize) -> bool {
        self.x_min < self.x_max
            && self.y_min < self.y_max
            && self.x_max <= size.width
            && self.y_max <= size.height
    }
}

fn page_units(value: f64) -> Option<u32> {
    let scaled = (value * UNITS_PER_POINT).round();
    (value.is_finite() && value >= 0.0 && scaled <= f64::from(u32::MAX)).then_some(scaled as u32)
}

fn points(value: u32) -> f64 {
    f64::from(value) / UNITS_PER_POINT
}

/// A layout witness for a word in the exact text supplied by the extractor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PdfWordBox {
    pub range: Range<usize>,
    pub bounds: PdfRect,
}

/// One extracted page. Its text and geometry must be from the same extraction.
/// A fully extracted page with no text is represented by empty text and boxes.
#[derive(Clone, Copy, Debug)]
pub struct PdfPageText<'a> {
    page_index: u32,
    display_label: Option<&'a str>,
    size: PdfPageSize,
    text: &'a str,
    words: &'a [PdfWordBox],
}

impl<'a> PdfPageText<'a> {
    pub fn new(
        page_index: u32,
        display_label: Option<&'a str>,
        size: PdfPageSize,
        text: &'a str,
        words: &'a [PdfWordBox],
    ) -> Option<Self> {
        if !size.is_valid() || text.contains('\0') {
            return None;
        }
        let mut previous_end = 0;
        for word in words {
            if word.range.start < previous_end
                || text
                    .get(word.range.clone())
                    .is_none_or(|word| word.trim().is_empty())
                || !word.bounds.in_page(size)
            {
                return None;
            }
            previous_end = word.range.end;
        }
        Some(Self {
            page_index,
            display_label: display_label.filter(|label| valid_label(label)),
            size,
            text,
            words,
        })
    }

    pub fn page_index(&self) -> u32 {
        self.page_index
    }

    fn location(&self, range: TextRange) -> PdfLocation {
        PdfLocation {
            page_index: self.page_index,
            display_label: self.display_label.map(str::to_owned),
            size: self.size,
            range,
            rectangles: range
                .as_range()
                .and_then(|range| self.rectangles(range))
                .unwrap_or_default(),
        }
    }

    fn rectangles(&self, range: Range<usize>) -> Option<Vec<PdfRect>> {
        let start = self
            .words
            .partition_point(|word| word.range.end <= range.start);
        let rectangles: Vec<_> = self.words[start..]
            .iter()
            .take_while(|word| word.range.start < range.end)
            .take(MAX_RECTANGLES + 1)
            .map(|word| word.bounds)
            .collect();
        (!rectangles.is_empty() && rectangles.len() <= MAX_RECTANGLES).then_some(rectangles)
    }
}

fn valid_label(label: &str) -> bool {
    !label.trim().is_empty()
        && label.len() <= MAX_LABEL_BYTES
        && !label.chars().any(char::is_control)
}

/// An immutable page selector associated by its caller with a verified document
/// ID and source version. Resolved locations never overwrite this evidence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PdfAnchor {
    version: u8,
    page_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_label: Option<String>,
    size: PdfPageSize,
    rectangles: Vec<PdfRect>,
    selector: TextAnchor,
}

/// A candidate's current page and byte range. Rectangles can be absent if the
/// current extractor found the text without enough geometry to draw highlights.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PdfLocation {
    pub page_index: u32,
    pub display_label: Option<String>,
    pub size: PdfPageSize,
    pub range: TextRange,
    pub rectangles: Vec<PdfRect>,
}

/// The caller checks PDF identity and version before supplying page text.
#[derive(Clone, Copy, Debug)]
pub enum PdfSource<'a> {
    /// A page reread from the exact PDF version recorded with the anchor.
    Unchanged(&'a PdfPageText<'a>),
    /// Pages of a different version of the same PDF, ordered by physical index.
    /// Partial extraction can establish ambiguity, but cannot prove uniqueness.
    Updated {
        pages: &'a [PdfPageText<'a>],
        page_count: u32,
    },
    Unavailable(SourceUnavailable),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PdfAnchorUnavailable {
    Source(SourceUnavailable),
    InvalidAnchor,
    PageMismatch,
    PageGeometryMismatch,
    CapturedRangeMismatch,
    InvalidPageSet,
    PartialPageCoverage,
    QuoteNotFound,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PdfResolution {
    Exact(PdfLocation),
    Updated(PdfLocation),
    Ambiguous {
        candidates: Vec<PdfLocation>,
        has_more: bool,
    },
    Unavailable(PdfAnchorUnavailable),
}

impl PdfAnchor {
    pub fn capture(page: &PdfPageText<'_>, range: Range<usize>) -> Option<Self> {
        let selector = TextAnchor::capture(page.text, range.clone())?;
        if selector.quote().trim().is_empty() {
            return None;
        }
        Some(Self {
            version: FORMAT_VERSION,
            page_index: page.page_index,
            display_label: page.display_label.map(str::to_owned),
            size: page.size,
            rectangles: page.rectangles(range)?,
            selector,
        })
    }

    pub fn page_index(&self) -> u32 {
        self.page_index
    }

    pub fn display_label(&self) -> Option<&str> {
        self.display_label.as_deref()
    }

    pub fn size(&self) -> PdfPageSize {
        self.size
    }

    pub fn range(&self) -> TextRange {
        self.selector.range()
    }

    pub fn quote(&self) -> &str {
        self.selector.quote()
    }

    pub fn rectangles(&self) -> &[PdfRect] {
        &self.rectangles
    }

    /// Check persisted data before resolving it or using its stored geometry.
    pub fn is_valid(&self) -> bool {
        self.version == FORMAT_VERSION
            && self.display_label.as_deref().is_none_or(valid_label)
            && self.size.is_valid()
            && (1..=MAX_RECTANGLES).contains(&self.rectangles.len())
            && self.rectangles.iter().all(|rect| rect.in_page(self.size))
            && self.selector.is_valid()
            && self.selector.markdown_hint().is_none()
            && !self.selector.quote().trim().is_empty()
    }

    pub fn resolve(&self, source: PdfSource<'_>) -> PdfResolution {
        if !self.is_valid() {
            return PdfResolution::Unavailable(PdfAnchorUnavailable::InvalidAnchor);
        }
        match source {
            PdfSource::Unchanged(page) => self.resolve_exact(page),
            PdfSource::Updated { pages, page_count } => self.resolve_updated(pages, page_count),
            PdfSource::Unavailable(reason) => {
                PdfResolution::Unavailable(PdfAnchorUnavailable::Source(reason))
            }
        }
    }

    fn resolve_exact(&self, page: &PdfPageText<'_>) -> PdfResolution {
        if page.page_index != self.page_index {
            return PdfResolution::Unavailable(PdfAnchorUnavailable::PageMismatch);
        }
        if page.size != self.size {
            return PdfResolution::Unavailable(PdfAnchorUnavailable::PageGeometryMismatch);
        }
        match self.selector.resolve(SourceText::Unchanged(page.text)) {
            AnchorResolution::Exact(range) => {
                let mut location = page.location(range);
                if location.rectangles.is_empty() {
                    location.rectangles.clone_from(&self.rectangles);
                }
                if location.display_label.is_none() {
                    location.display_label.clone_from(&self.display_label);
                }
                PdfResolution::Exact(location)
            }
            _ => PdfResolution::Unavailable(PdfAnchorUnavailable::CapturedRangeMismatch),
        }
    }

    fn resolve_updated(&self, pages: &[PdfPageText<'_>], page_count: u32) -> PdfResolution {
        if page_count == 0
            || pages
                .last()
                .is_some_and(|page| page.page_index >= page_count)
            || pages
                .windows(2)
                .any(|pair| pair[0].page_index >= pair[1].page_index)
        {
            return PdfResolution::Unavailable(PdfAnchorUnavailable::InvalidPageSet);
        }
        let complete = pages.len() == page_count as usize;
        let mut candidates = Vec::new();
        let mut has_more = !complete;
        for page in pages {
            match self.selector.resolve(SourceText::Updated(page.text)) {
                AnchorResolution::Exact(range) | AnchorResolution::Updated(range) => {
                    if candidates.len() == MAX_CANDIDATES {
                        has_more = true;
                        break;
                    }
                    candidates.push(page.location(range));
                }
                AnchorResolution::Ambiguous {
                    candidates: ranges,
                    has_more: extra,
                } => {
                    let remaining = MAX_CANDIDATES - candidates.len();
                    has_more |= extra || ranges.len() > remaining;
                    candidates.extend(
                        ranges
                            .into_iter()
                            .take(remaining)
                            .map(|range| page.location(range)),
                    );
                    if has_more && candidates.len() == MAX_CANDIDATES {
                        break;
                    }
                }
                AnchorResolution::Unavailable(_) => {}
            }
        }
        if candidates.len() > 1 || (has_more && complete && !candidates.is_empty()) {
            PdfResolution::Ambiguous {
                candidates,
                has_more,
            }
        } else if !complete {
            PdfResolution::Unavailable(PdfAnchorUnavailable::PartialPageCoverage)
        } else if let Some(location) = candidates.pop() {
            PdfResolution::Updated(location)
        } else {
            PdfResolution::Unavailable(PdfAnchorUnavailable::QuoteNotFound)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size() -> PdfPageSize {
        PdfPageSize::from_points(612.0, 792.0).unwrap()
    }

    fn word(text: &str, token: &str, x: f64, y: f64) -> PdfWordBox {
        let start = text.find(token).unwrap();
        PdfWordBox {
            range: start..start + token.len(),
            bounds: PdfRect::from_points(x, y, x + 24.0, y + 10.0).unwrap(),
        }
    }

    #[test]
    fn captures_page_label_utf8_offsets_and_display_geometry() {
        let text = "研究资料\n证据 passage";
        let words = [
            word(text, "证据", 15.125, 45.0),
            word(text, "passage", 46.0, 45.0),
        ];
        let page = PdfPageText::new(4, Some("iv"), size(), text, &words).unwrap();
        let start = text.find('据').unwrap();
        let fragment = "据 pass";
        let range = start..start + fragment.len();
        let anchor = PdfAnchor::capture(&page, range.clone()).unwrap();
        assert_eq!(anchor.page_index(), 4);
        assert_eq!(anchor.display_label(), Some("iv"));
        assert_eq!(anchor.size().points(), (612.0, 792.0));
        assert_eq!(anchor.quote(), fragment);
        assert_eq!(anchor.range().as_range(), Some(range.clone()));
        assert_eq!(
            anchor.rectangles()[0].points(),
            (15.125, 45.0, 39.125, 55.0)
        );
        assert_eq!(anchor.rectangles(), [words[0].bounds, words[1].bounds]);
        assert!(anchor.is_valid());
        assert_eq!(
            anchor.resolve(PdfSource::Unchanged(&page)),
            PdfResolution::Exact(PdfLocation {
                page_index: 4,
                display_label: Some("iv".to_owned()),
                size: size(),
                range: range.into(),
                rectangles: anchor.rectangles().to_vec(),
            }),
        );
        assert!(PdfAnchor::capture(&page, start + 1..start + fragment.len()).is_none());
        let text_only = PdfPageText::new(4, None, size(), text, &[]).unwrap();
        assert_eq!(
            anchor.resolve(PdfSource::Unchanged(&text_only)),
            anchor.resolve(PdfSource::Unchanged(&page))
        );
    }

    #[test]
    fn exact_resolution_requires_the_original_page_crop_and_text_witness() {
        let words = [word("facts", "facts", 15.0, 45.0)];
        let page = PdfPageText::new(4, None, size(), "facts", &words).unwrap();
        let anchor = PdfAnchor::capture(&page, 0..5).unwrap();
        let wrong_page = PdfPageText::new(3, None, size(), "facts", &words).unwrap();
        assert_eq!(
            anchor.resolve(PdfSource::Unchanged(&wrong_page)),
            PdfResolution::Unavailable(PdfAnchorUnavailable::PageMismatch)
        );
        let wrong_size = PdfPageText::new(
            4,
            None,
            PdfPageSize::from_points(792.0, 612.0).unwrap(),
            "facts",
            &words,
        )
        .unwrap();
        assert_eq!(
            anchor.resolve(PdfSource::Unchanged(&wrong_size)),
            PdfResolution::Unavailable(PdfAnchorUnavailable::PageGeometryMismatch)
        );
        let changed_text = PdfPageText::new(4, None, size(), "words", &words).unwrap();
        assert_eq!(
            anchor.resolve(PdfSource::Unchanged(&changed_text)),
            PdfResolution::Unavailable(PdfAnchorUnavailable::CapturedRangeMismatch)
        );
        assert_eq!(
            anchor.resolve(PdfSource::Unavailable(SourceUnavailable::Replaced)),
            PdfResolution::Unavailable(PdfAnchorUnavailable::Source(SourceUnavailable::Replaced))
        );
    }

    #[test]
    fn moved_quote_uses_current_page_and_rectangles_without_changing_capture() {
        let original_words = [word("facts", "facts", 15.0, 45.0)];
        let page = PdfPageText::new(4, Some("A"), size(), "facts", &original_words).unwrap();
        let anchor = PdfAnchor::capture(&page, 0..5).unwrap();
        let frozen = anchor.clone();
        let current_words = [word("new facts", "facts", 85.0, 40.0)];
        let empty = PdfPageText::new(0, None, size(), "", &[]).unwrap();
        let current = PdfPageText::new(1, Some("B"), size(), "new facts", &current_words).unwrap();
        assert_eq!(
            anchor.resolve(PdfSource::Updated {
                pages: &[empty, current],
                page_count: 2
            }),
            PdfResolution::Updated(PdfLocation {
                page_index: 1,
                display_label: Some("B".to_owned()),
                size: size(),
                range: (4..9).into(),
                rectangles: vec![current_words[0].bounds],
            }),
        );
        assert_eq!(anchor, frozen);
        assert_eq!(anchor.page_index(), 4);
        assert_eq!(anchor.rectangles(), [original_words[0].bounds]);
    }

    #[test]
    fn repeated_quotes_never_choose_a_page_from_stale_offsets_or_incomplete_coverage() {
        let words = [word("facts", "facts", 15.0, 45.0)];
        let first = PdfPageText::new(0, None, size(), "facts", &words).unwrap();
        let second = PdfPageText::new(1, None, size(), "facts", &words).unwrap();
        let anchor = PdfAnchor::capture(&first, 0..5).unwrap();
        let PdfResolution::Ambiguous {
            candidates,
            has_more,
        } = anchor.resolve(PdfSource::Updated {
            pages: &[first, second],
            page_count: 2,
        })
        else {
            panic!("a duplicate on the original page stays ambiguous");
        };
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.page_index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert!(!has_more);
        assert!(matches!(
            anchor.resolve(PdfSource::Updated {
                pages: &[first, second],
                page_count: 3
            }),
            PdfResolution::Ambiguous { has_more: true, .. }
        ));
        assert_eq!(
            anchor.resolve(PdfSource::Updated {
                pages: &[first],
                page_count: 2
            }),
            PdfResolution::Unavailable(PdfAnchorUnavailable::PartialPageCoverage)
        );
        assert_eq!(
            anchor.resolve(PdfSource::Updated {
                pages: &[second, first],
                page_count: 2
            }),
            PdfResolution::Unavailable(PdfAnchorUnavailable::InvalidPageSet)
        );
        let blank = PdfPageText::new(0, None, size(), "", &[]).unwrap();
        assert_eq!(
            anchor.resolve(PdfSource::Updated {
                pages: &[blank],
                page_count: 1
            }),
            PdfResolution::Unavailable(PdfAnchorUnavailable::QuoteNotFound)
        );
    }

    #[test]
    fn rejects_invalid_coordinate_records_and_word_ranges() {
        for bad in [f64::NAN, f64::INFINITY, f64::MAX, -1.0, 0.0001] {
            assert!(PdfPageSize::from_points(bad, 792.0).is_none());
        }
        assert!(PdfRect::from_points(-0.1, 0.0, 10.0, 10.0).is_none());
        assert!(PdfRect::from_points(0.0, 10.0, 10.0, 5.0).is_none());
        let out_of_crop = [word("facts", "facts", 620.0, 45.0)];
        assert!(PdfPageText::new(0, None, size(), "facts", &out_of_crop).is_none());
        let valid = word("证据", "证据", 15.0, 45.0);
        let bad_utf8 = [PdfWordBox {
            range: 1..6,
            bounds: valid.bounds,
        }];
        assert!(PdfPageText::new(0, None, size(), "证据", &bad_utf8).is_none());
        let repeated = [valid.clone(), valid];
        assert!(PdfPageText::new(0, None, size(), "证据", &repeated).is_none());
    }

    #[test]
    fn limits_repeat_candidates_across_physical_pages() {
        let words = [word("facts", "facts", 15.0, 45.0)];
        let pages: Vec<_> = (0..18)
            .map(|index| PdfPageText::new(index, None, size(), "facts", &words).unwrap())
            .collect();
        let anchor = PdfAnchor::capture(&pages[0], 0..5).unwrap();
        let PdfResolution::Ambiguous {
            candidates,
            has_more,
        } = anchor.resolve(PdfSource::Updated {
            pages: &pages,
            page_count: 18,
        })
        else {
            panic!("many repeated quotes remain ambiguous");
        };
        assert_eq!(candidates.len(), MAX_CANDIDATES);
        assert!(has_more);
    }

    #[cfg(all(target_os = "linux", feature = "local"))]
    #[test]
    fn portable_json_roundtrip_validates_version_and_serialized_geometry() {
        let words = [word("facts", "facts", 15.0, 45.0)];
        let page = PdfPageText::new(0, None, size(), "facts", &words).unwrap();
        let anchor = PdfAnchor::capture(&page, 0..5).unwrap();
        let mut wire = serde_json::to_value(&anchor).unwrap();
        assert_eq!(wire["version"], FORMAT_VERSION);
        assert_eq!(wire["rectangles"][0]["x_min"], 15_000);
        assert_eq!(
            serde_json::from_value::<PdfAnchor>(wire.clone()).unwrap(),
            anchor
        );
        wire["version"] = serde_json::json!(42);
        assert!(
            !serde_json::from_value::<PdfAnchor>(wire.clone())
                .unwrap()
                .is_valid()
        );
        wire["version"] = serde_json::json!(FORMAT_VERSION);
        wire["rectangles"][0]["x_max"] = serde_json::json!(700_000);
        assert!(
            !serde_json::from_value::<PdfAnchor>(wire)
                .unwrap()
                .is_valid()
        );
    }
}
