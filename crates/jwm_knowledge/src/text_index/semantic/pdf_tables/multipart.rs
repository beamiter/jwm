//! Deliberately narrow document-level proof for explicitly numbered parts.

use super::*;

const MAX_PARTS: usize = 8;
const MAX_ROWS: usize = 1024;
const MAX_BYTES: usize = 192 * 1024;

pub(crate) struct Multipart {
    pub parts: Vec<NamedTable>,
    pub declarations: Vec<(u32, Range<usize>, String)>,
}

#[derive(Debug, Eq, PartialEq)]
struct Caption {
    stem: String,
    part: usize,
    count: usize,
    rows: Option<usize>,
}

pub(super) fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn words(text: &str) -> Vec<(String, Range<usize>)> {
    let mut found = Vec::new();
    let mut start = None;
    for (at, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            start.get_or_insert(at);
        } else if let Some(start) = start.take() {
            found.push((text[start..at].to_ascii_lowercase(), start..at));
        }
    }
    if let Some(start) = start {
        found.push((text[start..].to_ascii_lowercase(), start..text.len()));
    }
    found
}

fn declared_rows(text: &str) -> Option<Option<usize>> {
    let words = words(text);
    let mut totals = Vec::new();
    for pair in words.windows(2) {
        let number = if matches!(pair[1].0.as_str(), "row" | "rows") {
            &pair[0].0
        } else if pair[0].0 == "rows" {
            &pair[1].0
        } else {
            continue;
        };
        if number.bytes().all(|byte| byte.is_ascii_digit()) {
            totals.push(number.parse::<usize>().ok()?);
        }
    }
    if totals
        .iter()
        .any(|rows| *rows == 0 || *rows > MAX_ROWS || *rows != totals[0])
    {
        return None;
    }
    if words
        .iter()
        .any(|(word, _)| matches!(word.as_str(), "complete" | "total"))
        && words
            .iter()
            .any(|(word, _)| matches!(word.as_str(), "row" | "rows"))
        && totals.is_empty()
    {
        return None;
    }
    Some(totals.first().copied())
}

pub(super) fn table_prefix(text: &str, number: u32) -> bool {
    let words = words(text);
    words.len() >= 2 && words[0].0 == "table" && words[1].0.parse::<u32>().ok() == Some(number)
}

fn caption_target(text: &str, number: u32) -> bool {
    let tokens = words(text);
    if !table_prefix(text, number) {
        return false;
    }
    let after = text[tokens[1].1.end..].trim_start();
    after.starts_with(['.', ':', '(']) || tokens.iter().skip(2).any(|(word, _)| word == "part")
}

fn caption(text: &str, number: u32) -> Option<Caption> {
    let text = normalized(text);
    let tokens = words(&text);
    if !table_prefix(&text, number) {
        return None;
    }
    let markers = tokens
        .iter()
        .enumerate()
        .skip(2)
        .filter(|(_, (word, _))| word == "part")
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    let [marker] = markers.as_slice() else {
        return None;
    };
    let suffix = &tokens[*marker..];
    if suffix.len() < 4 || suffix[2].0 != "of" {
        return None;
    }
    let part = suffix[1].0.parse::<usize>().ok()?;
    let count = suffix[3].0.parse::<usize>().ok()?;
    if !(2..=MAX_PARTS).contains(&count)
        || !(1..=count).contains(&part)
        || suffix.len() > 5
        || suffix[4..]
            .iter()
            .any(|(word, _)| !matches!(word.as_str(), "continued" | "continuation" | "cont"))
        || (part == 1 && suffix.len() > 4)
    {
        return None;
    }
    let stem = text[tokens[1].1.end..suffix[0].1.start]
        .trim()
        .trim_start_matches(['.', ':'])
        .trim()
        .trim_end_matches([',', ';', ':', '-', '.', '(', '['])
        .trim();
    if stem.is_empty() {
        return None;
    }
    let rows = declared_rows(stem)?;
    Some(Caption {
        stem: stem.to_owned(),
        part,
        count,
        rows,
    })
}

pub(super) fn end_target(text: &str, number: u32) -> bool {
    let tokens = words(text);
    tokens.len() >= 4
        && tokens[0].0 == "end"
        && tokens[1].0 == "of"
        && tokens[2].0 == "table"
        && tokens[3].0.parse::<u32>().ok() == Some(number)
}

fn ending(text: &str, number: u32, parts: usize, declared: Option<usize>) -> Option<usize> {
    if !end_target(text, number) {
        return None;
    }
    let tokens = words(text);
    let tail = &tokens[4..];
    if tail.is_empty() {
        return declared.filter(|count| (parts..=MAX_ROWS).contains(count));
    }
    let mut basic = tail;
    if let Some(at) = tail.iter().position(|(word, _)| word == "across") {
        let scope = tail[at + 1..]
            .iter()
            .map(|(word, _)| word.as_str())
            .collect::<Vec<_>>();
        if !(scope == ["both", "parts"] && parts == 2
            || scope == [parts.to_string().as_str(), "parts"])
        {
            return None;
        }
        basic = &tail[..at];
    }
    let words = basic
        .iter()
        .map(|(word, _)| word.as_str())
        .collect::<Vec<_>>();
    let count = match words.as_slice() {
        [number, "rows"]
        | ["exactly", number, "rows"]
        | [number, "rows", "total"]
        | [number, "rows", "in", "total"]
        | ["total", number, "rows"]
        | ["total", "rows", number] => number.parse::<usize>().ok()?,
        _ => return None,
    };
    if !(parts..=MAX_ROWS).contains(&count) || declared.is_some_and(|declared| declared != count) {
        return None;
    }
    Some(count)
}

pub(super) fn continuation_target(text: &str, number: u32) -> bool {
    has_continued_table(text, number) || {
        let tokens = words(text);
        table_prefix(text, number) && tokens.get(2).is_some_and(|(word, _)| word == "continues")
    }
}

fn continuation(text: &str, number: u32) -> bool {
    let tokens = words(text);
    if !table_prefix(text, number)
        || tokens
            .get(2)
            .is_none_or(|(word, _)| !matches!(word.as_str(), "continues" | "continued"))
    {
        return false;
    }
    let rest = &tokens[3..];
    rest.iter().any(|(word, _)| word == "next")
        && rest.iter().any(|(word, _)| word == "page")
        && rest
            .iter()
            .all(|(word, _)| matches!(word.as_str(), "on" | "the" | "next" | "physical" | "page"))
}

// An explicit footer may be far below a short final block, but it cannot
// cross a different table's caption in the same physical lane.
fn intervening_table(page: &PageText, table: &TableText, end_y: f64) -> bool {
    let mut offset = 0;
    for line in page.text.split_inclusive('\n') {
        let end = offset + line.len();
        if jwm_pdf::has_table_caption(line, None)
            && !jwm_pdf::has_table_caption(line, Some(table.number))
        {
            let words = page
                .words
                .iter()
                .filter(|word| word.range.start >= offset && word.range.end <= end)
                .collect::<Vec<_>>();
            if let Some(first) = words.first() {
                let bounds = words.iter().fold(first.bounds, |bounds, word| PdfRect {
                    x_min: bounds.x_min.min(word.bounds.x_min),
                    x_max: bounds.x_max.max(word.bounds.x_max),
                    y_min: bounds.y_min.min(word.bounds.y_min),
                    y_max: bounds.y_max.max(word.bounds.y_max),
                });
                if bounds.y_min >= table.bounds.y_max
                    && bounds.y_max <= end_y
                    && bounds.x_min < table.bounds.x_max
                    && bounds.x_max > table.bounds.x_min
                {
                    return true;
                }
            }
        }
        offset = end;
    }
    false
}

// Exact original text ranges, with a physical same-lane, after-table witness.
fn declaration(
    page: &PageText,
    table: &TableText,
    expected: &str,
) -> Option<(Range<usize>, String)> {
    let mut offset = 0;
    let mut found = None;
    for line in page.text.split_inclusive('\n') {
        let end = offset + line.len();
        if normalized(line) == expected {
            if found.is_some() {
                return None;
            }
            let words = page
                .words
                .iter()
                .filter(|word| word.range.start >= offset && word.range.end <= end)
                .collect::<Vec<_>>();
            let first = words.first()?;
            let bounds = words.iter().fold(first.bounds, |bounds, word| PdfRect {
                x_min: bounds.x_min.min(word.bounds.x_min),
                x_max: bounds.x_max.max(word.bounds.x_max),
                y_min: bounds.y_min.min(word.bounds.y_min),
                y_max: bounds.y_max.max(word.bounds.y_max),
            });
            if bounds.y_min < table.bounds.y_max
                || (bounds.x_min - table.bounds.x_min).abs() > 3.0
                || bounds.x_max > page.width_points - 18.0
                || intervening_table(page, table, bounds.y_min)
            {
                return None;
            }
            let leading = line.len() - line.trim_start().len();
            let range = offset + leading..offset + line.trim_end().len();
            found = Some((range.clone(), page.text[range].to_owned()));
        }
        offset = end;
    }
    found
}

/// The caller has proved complete indexed text coverage. Every relevant
/// indexed declaration must agree with freshly extracted physical geometry.
pub(crate) fn read(
    source: &PreviewSource,
    pages: &[(u32, String)],
    number: u32,
    cancel: &Cancellation,
) -> Result<Option<Multipart>, TextIndexError> {
    if pages.len() > 256
        || pages.iter().map(|(_, text)| text.len()).sum::<usize>() > 8 * 1024 * 1024
    {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    for (physical, text) in pages {
        check_active(cancel)?;
        for line in text.lines() {
            if caption_target(line, number) {
                let Some(parsed) = caption(line, number) else {
                    return Ok(None);
                };
                candidates.push((*physical, normalized(line), parsed));
            }
        }
    }
    if !(2..=MAX_PARTS).contains(&candidates.len()) {
        return Ok(None);
    }
    candidates.sort_by_key(|(page, _, _)| *page);
    let count = candidates.len();
    let stem = &candidates[0].2.stem;
    let declared = candidates[0].2.rows;
    if candidates
        .iter()
        .enumerate()
        .any(|(index, (page, _, cap))| {
            cap.part != index + 1
                || cap.count != count
                || &cap.stem != stem
                || cap.rows != declared
                || *page != candidates[0].0 + index as u32
        })
    {
        return Ok(None);
    }
    // Reject extra continuation/end declarations, including those on pages
    // outside the chosen run. Ordinary prose references are not declarations.
    let mut expected_end = None;
    let mut notices = Vec::new();
    for (page, text) in pages {
        for line in text.lines() {
            let line = normalized(line);
            if end_target(&line, number) {
                if *page != candidates[count - 1].0 || expected_end.is_some() {
                    return Ok(None);
                }
                let Some(rows) = ending(&line, number, count, declared) else {
                    return Ok(None);
                };
                expected_end = Some((line, rows));
            } else if continuation_target(&line, number) && caption(&line, number).is_none() {
                if !candidates[..count - 1]
                    .iter()
                    .any(|(candidate, _, _)| candidate == page)
                    || !continuation(&line, number)
                    || notices.iter().any(|(prior, _)| prior == page)
                {
                    return Ok(None);
                }
                notices.push((*page, line));
            }
        }
    }
    let Some((end_text, total)) = expected_end else {
        return Ok(None);
    };
    if declared.is_some_and(|rows| rows != total) {
        return Ok(None);
    }
    let deadline = Instant::now() + TABLE_INSPECTION_TIME;
    let retired = || Instant::now() >= deadline || cancel.check().is_err();
    let document = match open(source, &retired) {
        Ok(document) => document,
        Err(PdfError::SourceChanged) => return Err(TextIndexError::HitExpired),
        Err(_) => {
            check_active(cancel)?;
            return Ok(None);
        }
    };
    if document.page_count() as usize != pages.len() {
        return Ok(None);
    }
    let mut parts = Vec::new();
    let mut declarations = Vec::new();
    let mut rows = 0usize;
    let mut bytes = 0usize;
    let mut labels = std::collections::HashSet::new();
    for (index, (physical, title, _)) in candidates.iter().enumerate() {
        if retired() {
            check_active(cancel)?;
            return Ok(None);
        }
        let page = match document.extract_page(*physical, &retired) {
            Ok(page) => page,
            Err(PdfError::SourceChanged) => return Err(TextIndexError::HitExpired),
            Err(_) => {
                check_active(cancel)?;
                return Ok(None);
            }
        };
        let titles = page
            .text
            .lines()
            .filter(|line| caption_target(line, number))
            .collect::<Vec<_>>();
        if titles.len() != 1 || normalized(titles[0]) != *title {
            return Ok(None);
        }
        let mut matches = page
            .tables()
            .into_iter()
            .enumerate()
            .filter(|(_, view)| view.number == number);
        let Some((ordinal, view)) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some()
            || normalized(view.text.lines().next().unwrap_or_default()) != *title
            || !view.part_row_extent_complete
        {
            return Ok(None);
        }
        let Some(grid) = view
            .grid
            .as_ref()
            .filter(|grid| grid.numeric_headers_unambiguous)
        else {
            return Ok(None);
        };
        if let Some(prior) = parts.first() {
            let prior: &NamedTable = prior;
            if prior.view.grid.as_ref().map(|grid| &grid.headers) != Some(&grid.headers) {
                return Ok(None);
            }
        }
        for row in &grid.rows {
            let Some(label) = row
                .first()
                .and_then(Option::as_ref)
                .and_then(|range| view.text.get(range.clone()))
            else {
                return Ok(None);
            };
            if !labels.insert(normalized(label)) {
                return Ok(None);
            }
        }
        rows += grid.rows.len();
        bytes += view.text.len();
        if rows > MAX_ROWS || bytes > MAX_BYTES {
            return Ok(None);
        }
        // Compare all targeted scope markers between indexed text and layout;
        // geometry must not silently expose an extra unindexed end/notice.
        let indexed = pages.iter().find(|(p, _)| p == physical).unwrap();
        let markers = |text: &str| {
            text.lines()
                .filter(|line| {
                    end_target(line, number)
                        || continuation_target(line, number) && caption(line, number).is_none()
                })
                .map(normalized)
                .collect::<Vec<_>>()
        };
        if markers(&page.text) != markers(&indexed.1) {
            return Ok(None);
        }
        let expected = if index + 1 == count {
            Some(end_text.as_str())
        } else {
            notices
                .iter()
                .find(|(page, _)| page == physical)
                .map(|(_, text)| text.as_str())
        };
        if let Some(expected) = expected {
            let Some((range, text)) = declaration(&page, &view, expected) else {
                return Ok(None);
            };
            if indexed
                .1
                .lines()
                .filter(|line| normalized(line) == expected)
                .count()
                != 1
            {
                return Ok(None);
            }
            declarations.push((*physical, range, text));
        }
        let caption = caption_extension(&page, &view)
            .map(|range| (range.clone(), page.text[range].to_owned()));
        parts.push(NamedTable {
            page: *physical,
            ordinal: ordinal as u32,
            view,
            caption,
        });
    }
    if rows != total {
        return Ok(None);
    }
    document.verify().map_err(map_pdf_error)?;
    check_active(cancel)?;
    if retired() {
        return Ok(None);
    }
    Ok(Some(Multipart {
        parts,
        declarations,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_numbered_parts_assemble_once_and_reject_index_disagreement() {
        let directory = std::env::temp_dir().join(format!("jwm-multipart-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("parts.pdf");
        std::fs::write(
            &path,
            include_bytes!("../../../../../jwm_pdf/tests/fixtures/table-multipart.pdf"),
        )
        .unwrap();
        let input = std::fs::File::open(&path).unwrap();
        let document = PdfDocument::open(input, &|| false).unwrap();
        let pages = (1..=document.page_count())
            .map(|physical| {
                let page = document.extract_page(physical, &|| false).unwrap();
                (physical, page.text)
            })
            .collect::<Vec<_>>();
        drop(document);
        let cancel = Cancellation::default();
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(&path).unwrap();
        let parent = jwm_file_core::DirectoryHandle::open(&directory).unwrap();
        let source = parent
            .open_preview_source(
                &directory,
                std::ffi::OsStr::new("parts.pdf"),
                jwm_file_core::FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                },
                &cancel,
            )
            .unwrap();
        let assembled = read(&source, &pages, 8, &cancel)
            .unwrap()
            .expect("explicit complete two-part table");
        assert_eq!(assembled.parts.len(), 2);
        assert_eq!(
            assembled
                .parts
                .iter()
                .map(|part| part.view.grid.as_ref().unwrap().rows.len())
                .sum::<usize>(),
            80
        );
        assert_eq!(assembled.declarations.len(), 2);
        let mut changed = pages.clone();
        changed[0].1.push_str("\nEnd of Table 8\n");
        assert!(read(&source, &changed, 8, &cancel).unwrap().is_none());
        let mut changed = pages.clone();
        changed[1].1 = changed[1].1.replace("Exactly 80 rows", "Exactly 79 rows");
        assert!(read(&source, &changed, 8, &cancel).unwrap().is_none());
        let mut changed = pages.clone();
        changed[1].1 = changed[1].1.replace("part 2 of 2", "part 1 of 2");
        assert!(read(&source, &changed, 8, &cancel).unwrap().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn distant_end_footer_cannot_cross_another_table_in_its_lane() {
        fn line(page: &mut PageText, text: &str, x: f64, y: f64) {
            let start = page.text.len();
            page.text.push_str(text);
            let end = page.text.len();
            page.text.push('\n');
            page.words.push(jwm_pdf::TextWord {
                range: start..end,
                bounds: PdfRect {
                    x_min: x,
                    x_max: x + 200.0,
                    y_min: y,
                    y_max: y + 10.0,
                },
            });
        }
        let table = TableText {
            number: 8,
            text: String::new(),
            bounds: PdfRect {
                x_min: 72.0,
                x_max: 300.0,
                y_min: 100.0,
                y_max: 200.0,
            },
            grid: None,
            row_extent_complete: false,
            part_row_extent_complete: true,
        };
        for (intervening_x, expected) in [(None, true), (Some(72.0), false), (Some(350.0), true)] {
            let mut page = PageText {
                page: 2,
                width_points: 600.0,
                height_points: 800.0,
                text: String::new(),
                words: Vec::new(),
            };
            if let Some(x) = intervening_x {
                line(&mut page, "Table 9. Different measurements", x, 400.0);
            }
            let end = "End of Table 8 (80 rows total).";
            line(&mut page, end, 72.0, 700.0);
            let found = declaration(&page, &table, end);
            assert_eq!(found.is_some(), expected);
            if let Some((range, text)) = found {
                assert_eq!(&page.text[range], end);
                assert_eq!(text, end);
            }
        }
    }

    #[test]
    fn structural_spelling_accepts_punctuation_but_not_unknown_terminal_claims() {
        for title in [
            "TABLE 8: Complete 80-row score record (PART 1 OF 2)",
            "Table 8. Complete 80-row score record; Part 1 of 2.",
        ] {
            let parsed = caption(title, 8).unwrap();
            assert_eq!((parsed.part, parsed.count, parsed.rows), (1, 2, Some(80)));
            assert_eq!(parsed.stem, "Complete 80-row score record");
        }
        for marker in [
            "End of Table 8 (80 rows total).",
            "END OF TABLE 8: total rows 80",
            "End of Table 8. 80 rows in total.",
        ] {
            assert_eq!(ending(marker, 8, 2, None), Some(80));
        }
        assert_eq!(ending("End of Table 8", 8, 2, Some(80)), Some(80));
        assert_eq!(ending("End of Table 8", 8, 2, None), None);
        assert_eq!(
            ending("End of Table 8 (2 rows total).", 8, 2, None),
            Some(2)
        );
        assert_eq!(ending("End of Table 8 (1 rows total).", 8, 2, None), None);
        assert_eq!(ending("End of Table 8", 8, 2, Some(1)), None);
        for marker in [
            "End of Table 8 maybe 80 rows",
            "End of Table 8 79 rows",
            "End of Table 8. Exactly 80 rows across 3 parts.",
        ] {
            assert!(end_target(marker, 8));
            assert_eq!(ending(marker, 8, 2, Some(80)), None);
        }
        assert!(continuation("TABLE 8 continues on next page", 8));
        assert!(!continuation("Table 8 continues on previous page", 8));
    }

    #[test]
    fn strict_caption_and_completion_grammar_preserves_metric_identity() {
        let cap = caption(
            "Table 8. Complete 80-row score record, part 2 of 2 (continued).",
            8,
        )
        .unwrap();
        assert_eq!((cap.part, cap.count, cap.rows), (2, 2, Some(80)));
        assert_eq!(cap.stem, "Complete 80-row score record");
        assert_eq!(
            caption("Table 8. Record of 80 rows, part 1 of 2.", 8)
                .unwrap()
                .rows,
            Some(80)
        );
        assert!(caption("Table 8. Complete eighty-row score record, part 1 of 2.", 8).is_none());
        assert!(
            caption(
                "Table 8. Complete 80-row record of 79 rows, part 1 of 2.",
                8
            )
            .is_none()
        );
        for bad in [
            "Table 8. Results (continued).",
            "Table 8. Results, part 3 of 2.",
            "Table 8. Results, part 1 of 99.",
            "Table 80. Results, part 1 of 2.",
        ] {
            assert!(caption(bad, 8).is_none());
        }
        assert_eq!(
            ending(
                "End of Table 8. Exactly 80 rows across both parts.",
                8,
                2,
                None
            ),
            Some(80)
        );
        assert_eq!(
            ending(
                "End of Table 8. About 80 rows across both parts.",
                8,
                2,
                None
            ),
            None
        );
    }
}
