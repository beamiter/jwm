//! Conservative supplementary reading views with original word witnesses.

use crate::{PageText, PdfRect, TextWord};
use std::ops::Range;

/// One output token and its unchanged original page token.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnWord {
    pub text_range: Range<usize>,
    pub page_range: Range<usize>,
    pub bounds: PdfRect,
}

/// A supplementary reading column. Its offsets are distinct from PageText.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnText {
    pub page: u32,
    pub column: u32,
    pub gutter: Range<f64>,
    pub text: String,
    pub words: Vec<ColumnWord>,
}

impl PageText {
    /// Find two dense prose lanes separated by a persistent central gutter.
    /// Header and footer bands are excluded. If any body word crosses the
    /// gutter, or either lane lacks sufficient prose geometry, decline.
    ///
    /// This is a separate text view with its own byte ranges. Its words retain
    /// original page ranges and geometry. A saved quotation must name the
    /// column view and be checked again against a verified source page.
    pub fn reading_columns(&self) -> Vec<ColumnText> {
        if self.page == 0
            || !self.width_points.is_finite()
            || !self.height_points.is_finite()
            || self.width_points <= 0.0
            || self.height_points <= 0.0
            || self.words.iter().any(|word| {
                let bounds = word.bounds;
                self.text.get(word.range.clone()).is_none_or(str::is_empty)
                    || ![bounds.x_min, bounds.x_max, bounds.y_min, bounds.y_max]
                        .into_iter()
                        .all(f64::is_finite)
                    || bounds.x_min < 0.0
                    || bounds.y_min < 0.0
                    || bounds.x_max > self.width_points
                    || bounds.y_max > self.height_points
                    || bounds.x_max <= bounds.x_min
                    || bounds.y_max <= bounds.y_min
            })
            || self
                .words
                .windows(2)
                .any(|pair| pair[0].range.end > pair[1].range.start)
            || !self.tables().is_empty()
        {
            return Vec::new();
        }
        let body: Vec<_> = self
            .words
            .iter()
            .filter(|word| {
                word.bounds.y_min >= self.height_points * 0.08
                    && word.bounds.y_max <= self.height_points * 0.94
            })
            .collect();
        if body.len() < 160 {
            return Vec::new();
        }
        let mut coverage: Vec<_> = body
            .iter()
            .map(|word| word.bounds.x_min..word.bounds.x_max)
            .collect();
        coverage.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut right = coverage[0].end;
        let mut gutters = Vec::new();
        for span in &coverage[1..] {
            if span.start > right {
                let gap = right..span.start;
                let mid = (gap.start + gap.end) / 2.0;
                if gap.end - gap.start >= 6.0
                    && gap.end - gap.start <= self.width_points * 0.12
                    && mid >= self.width_points * 0.3
                    && mid <= self.width_points * 0.7
                {
                    gutters.push(gap);
                }
            }
            right = right.max(span.end);
        }
        if gutters.len() != 1 {
            return Vec::new();
        }
        let gutter = gutters.pop().unwrap();
        let left: Vec<_> = body
            .iter()
            .copied()
            .filter(|word| word.bounds.x_max <= gutter.start)
            .collect();
        let right: Vec<_> = body
            .iter()
            .copied()
            .filter(|word| word.bounds.x_min >= gutter.end)
            .collect();
        if left.len() + right.len() != body.len()
            || !prose_lane(self, &left)
            || !prose_lane(self, &right)
        {
            return Vec::new();
        }
        let vertical = |lane: &[&TextWord]| {
            let top = lane
                .iter()
                .map(|w| w.bounds.y_min)
                .fold(f64::INFINITY, f64::min);
            let bottom = lane.iter().map(|w| w.bounds.y_max).fold(0.0, f64::max);
            top..bottom
        };
        let a = vertical(&left);
        let b = vertical(&right);
        let overlap = a.end.min(b.end) - a.start.max(b.start);
        if overlap < 0.6 * (a.end - a.start).min(b.end - b.start) {
            return Vec::new();
        }
        [left, right]
            .into_iter()
            .enumerate()
            .map(|(column, lane)| {
                let mut result = ColumnText {
                    page: self.page,
                    column: column as u32 + 1,
                    gutter: gutter.clone(),
                    text: String::new(),
                    words: Vec::new(),
                };
                let mut previous: Option<&TextWord> = None;
                for word in lane {
                    if let Some(prior) = previous {
                        let same_row = (prior.bounds.y_min - word.bounds.y_min).abs()
                            < (word.bounds.y_max - word.bounds.y_min) * 0.5;
                        result.text.push(if same_row { ' ' } else { '\n' });
                    }
                    let first = result.text.len();
                    result.text.push_str(&self.text[word.range.clone()]);
                    result.words.push(ColumnWord {
                        text_range: first..result.text.len(),
                        page_range: word.range.clone(),
                        bounds: word.bounds,
                    });
                    previous = Some(word);
                }
                result
            })
            .collect()
    }
}

fn prose_lane(page: &PageText, words: &[&TextWord]) -> bool {
    if words.len() < 80 {
        return false;
    }
    let alphabetic = words
        .iter()
        .filter(|word| {
            page.text[word.range.clone()]
                .chars()
                .any(char::is_alphabetic)
        })
        .count();
    if alphabetic * 5 < words.len() * 4 {
        return false;
    }
    let mut lines = 0;
    let mut prior = None;
    let mut same_row_words = 0;
    let mut prose_rows = 0;
    for word in words {
        let y = word.bounds.y_min;
        let height = word.bounds.y_max - word.bounds.y_min;
        if prior.is_some_and(|old: f64| y < old - height * 0.5) {
            return false;
        }
        if prior.is_none_or(|old: f64| (old - y).abs() >= height * 0.5) {
            lines += 1;
            prose_rows += usize::from(same_row_words >= 4);
            same_row_words = 0;
            prior = Some(y);
        }
        same_row_words += 1;
    }
    prose_rows += usize::from(same_row_words >= 4);
    lines >= 12 && prose_rows * 3 >= lines * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_page() -> PageText {
        let mut page = PageText {
            page: 3,
            width_points: 600.0,
            height_points: 800.0,
            text: String::new(),
            words: Vec::new(),
        };
        for row in 0..20 {
            for column in 0..2 {
                for token in 0..5 {
                    let raw = format!("word{row}_{column}_{token}");
                    if !page.text.is_empty() {
                        page.text.push(' ');
                    }
                    let start = page.text.len();
                    page.text.push_str(&raw);
                    let x = 50.0 + column as f64 * 250.0 + token as f64 * 42.0;
                    page.words.push(TextWord {
                        range: start..page.text.len(),
                        bounds: PdfRect {
                            x_min: x,
                            x_max: x + 40.0,
                            y_min: 90.0 + row as f64 * 22.0,
                            y_max: 101.0 + row as f64 * 22.0,
                        },
                    });
                }
            }
        }
        page
    }

    #[test]
    fn columns_keep_every_original_word_geometry_and_offsets() {
        let page = sample_page();
        let before = page.text.clone();
        let columns = page.reading_columns();
        assert_eq!(columns.len(), 2);
        assert_eq!(columns[0].column, 1);
        assert_eq!(columns[1].column, 2);
        assert_eq!(columns, page.reading_columns());
        assert_eq!(page.text, before);
        assert_eq!(
            columns.iter().map(|c| c.words.len()).sum::<usize>(),
            page.words.len()
        );
        for column in columns {
            for word in column.words {
                assert_eq!(
                    column.text[word.text_range],
                    page.text[word.page_range.clone()]
                );
                assert_eq!(
                    page.words
                        .iter()
                        .find(|p| p.range == word.page_range)
                        .unwrap()
                        .bounds,
                    word.bounds
                );
            }
        }
    }

    #[test]
    fn spanning_body_words_and_table_geometry_decline() {
        let mut page = sample_page();
        page.words[75].bounds = PdfRect {
            x_min: 50.0,
            x_max: 520.0,
            y_min: 220.0,
            y_max: 231.0,
        };
        assert!(page.reading_columns().is_empty());
        let mut table = sample_page();
        table.text = table.text.replace("word", "0000");
        assert!(table.reading_columns().is_empty());
    }

    #[test]
    fn invalid_word_witnesses_and_reversed_reading_order_decline() {
        let mut invalid_range = sample_page();
        invalid_range.words[40].range.end = invalid_range.text.len() + 1;
        assert!(invalid_range.reading_columns().is_empty());

        let mut empty_word = sample_page();
        empty_word.words[40].range.end = empty_word.words[40].range.start;
        assert!(empty_word.reading_columns().is_empty());

        let mut invalid_bounds = sample_page();
        invalid_bounds.words[40].bounds.x_max = f64::NAN;
        assert!(invalid_bounds.reading_columns().is_empty());

        let mut outside_page = sample_page();
        outside_page.words[40].bounds.y_max = outside_page.height_points + 1.0;
        assert!(outside_page.reading_columns().is_empty());

        let mut backwards = sample_page();
        backwards.words[100].bounds.y_min = 95.0;
        backwards.words[100].bounds.y_max = 106.0;
        assert!(backwards.reading_columns().is_empty());
    }

    #[test]
    fn filtering_column_words_recovers_their_sentence_without_changing_the_page() {
        let mut page = sample_page();
        let original = std::mem::take(&mut page.text);
        let sentence = "For our study we consider that a tweet went viral if it was retweeted more than 1000 times.";
        let sentence_words = sentence.split_whitespace().collect::<Vec<_>>();
        let mut position = 0;
        for (index, word) in page.words.iter_mut().enumerate() {
            let previous_range = word.range.clone();
            let text = if index % 10 >= 5 && position < sentence_words.len() {
                let text = sentence_words[position];
                position += 1;
                text
            } else {
                &original[previous_range]
            };
            if !page.text.is_empty() {
                page.text.push(' ');
            }
            let start = page.text.len();
            page.text.push_str(text);
            word.range = start..page.text.len();
        }
        assert!(!page.text.contains(sentence));
        let columns = page.reading_columns();
        let right = &columns[1];
        assert_eq!(
            right
                .text
                .split_whitespace()
                .take(sentence_words.len())
                .collect::<Vec<_>>(),
            sentence_words,
        );
        for word in &right.words {
            assert_eq!(
                right.text[word.text_range.clone()],
                page.text[word.page_range.clone()],
            );
        }
    }
}
