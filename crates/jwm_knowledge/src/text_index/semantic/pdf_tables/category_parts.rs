//! Assemble explicit physical parts of one descriptive category inventory.

use super::multipart::{continuation_target, end_target, normalized, table_prefix, words};
use super::{TABLE_INSPECTION_TIME, TextIndexError, check_active, map_pdf_error, open};
use jwm_content_index::IndexedPdfPage;
use jwm_file_core::{Cancellation, PreviewSource};
use jwm_pdf::{CategoryTable, PdfError};
use std::{collections::HashSet, ops::Range, time::Instant};

const MAX_PARTS: usize = 8;
const MAX_TOTAL_ROWS: usize = 160;
const MAX_CATEGORY_ROWS: usize = 40;

struct Part {
    page: u32,
    caption: String,
    stem: String,
    ordinal: Option<(usize, usize)>,
    continued: bool,
    declared_rows: Option<usize>,
    footer: Option<String>,
}

pub(crate) struct Assembly {
    pub table: CategoryTable,
    pub evidence: Vec<(u32, Range<usize>)>,
    pub pages: Vec<u32>,
}

fn row_total(terms: &[(String, Range<usize>)]) -> Option<usize> {
    let mut totals = terms
        .iter()
        .filter_map(|(term, _)| term.parse::<usize>().ok());
    let total = totals.next()?;
    if !(1..=MAX_TOTAL_ROWS).contains(&total)
        || totals.next().is_some()
        || !terms
            .iter()
            .any(|(term, _)| matches!(term.as_str(), "row" | "rows"))
        || terms.iter().any(|(term, _)| {
            !term.bytes().all(|byte| byte.is_ascii_digit())
                && !matches!(
                    term.as_str(),
                    "row"
                        | "rows"
                        | "distinct"
                        | "feature"
                        | "features"
                        | "attribute"
                        | "attributes"
                        | "total"
                        | "in"
                        | "exactly"
                )
        })
    {
        return None;
    }
    Some(total)
}

fn part_caption(page: u32, line: &str, number: u32) -> Option<Part> {
    let caption = normalized(line);
    if !table_prefix(&caption, number) {
        return None;
    }
    let terms = words(&caption);
    let mut markers = terms
        .iter()
        .enumerate()
        .skip(2)
        .filter(|(_, (term, _))| term == "part");
    let (stem, ordinal, continued, declared_rows) = if let Some((at, marker)) = markers.next() {
        if markers.next().is_some() {
            return None;
        }
        let tail = &terms[at + 1..];
        let ordinal = tail.first()?.0.parse::<usize>().ok()?;
        let count_at = if tail.get(1)?.0 == "of" {
            2
        } else if caption[tail[0].1.end..tail[1].1.start].trim() == "/" {
            1
        } else {
            return None;
        };
        let count = tail.get(count_at)?.0.parse::<usize>().ok()?;
        if !(2..=MAX_PARTS).contains(&count) || !(1..=count).contains(&ordinal) {
            return None;
        }
        let rest = &tail[count_at + 1..];
        let declared_rows = if rest.is_empty() {
            None
        } else {
            Some(row_total(rest)?)
        };
        (
            &caption[terms[1].1.end..marker.1.start],
            Some((ordinal, count)),
            false,
            declared_rows,
        )
    } else {
        let title = caption[terms[1].1.end..].trim_end_matches('.').trim_end();
        let lower = title.to_ascii_lowercase();
        let marker = [
            " (continued)",
            " [continued]",
            ", continued",
            " — continued",
        ]
        .into_iter()
        .find(|suffix| lower.ends_with(suffix));
        (
            marker.map_or(title, |suffix| &title[..title.len() - suffix.len()]),
            None,
            marker.is_some(),
            None,
        )
    };
    let stem = stem
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, ':' | '.' | ',' | '(' | '['));
    if stem.is_empty() {
        return None;
    }
    Some(Part {
        page,
        stem: stem.to_owned(),
        caption,
        ordinal,
        continued,
        declared_rows,
        footer: None,
    })
}

pub(crate) fn has_part_marker(line: &str, number: u32) -> bool {
    jwm_pdf::table_caption_number(line) == Some(number)
        && (words(line)
            .windows(2)
            .any(|pair| pair[0].0 == "part" && pair[1].0.parse::<usize>().is_ok())
            || line.to_ascii_lowercase().contains("continued"))
}

fn next_page_notice(text: &str, number: u32) -> bool {
    let terms = words(text);
    if !table_prefix(text, number)
        || !terms
            .get(2)
            .is_some_and(|(term, _)| matches!(term.as_str(), "continues" | "continued"))
    {
        return false;
    }
    let tail = terms[3..]
        .iter()
        .map(|(term, _)| term.as_str())
        .collect::<Vec<_>>();
    let base = tail
        .strip_suffix(&["parts", "belong", "to", "the", "same", "named", "report"])
        .unwrap_or(&tail);
    matches!(
        base,
        ["on", "the", "next" | "following", "page"]
            | ["on", "the", "next" | "following", "physical", "page"]
    )
}

fn manifest(
    pages: &[IndexedPdfPage],
    number: u32,
    cancel: &Cancellation,
) -> Result<Option<(Vec<Part>, usize)>, TextIndexError> {
    let parse = || -> Option<(Vec<Part>, usize)> {
        if pages.len() > 256 || pages.iter().map(|p| p.text.len()).sum::<usize>() > 8 * 1024 * 1024
        {
            return None;
        }
        let mut parts = Vec::new();
        for page in pages {
            if cancel.check().is_err() {
                return None;
            }
            for line in page.text.lines() {
                if jwm_pdf::table_caption_number(line) == Some(number) {
                    parts.push(part_caption(page.page, line, number)?);
                }
            }
        }
        if !(2..=MAX_PARTS).contains(&parts.len()) {
            return None;
        }
        parts.sort_by_key(|part| part.page);
        let first = &parts[0];
        let count = parts.len();
        let numbered = first.ordinal.is_some();
        if parts.iter().enumerate().any(|(index, part)| {
            part.page != first.page.saturating_add(index as u32)
                || part.stem != first.stem
                || if numbered {
                    part.ordinal != Some((index + 1, count))
                } else {
                    part.ordinal.is_some() || part.continued != (index > 0)
                }
        }) {
            return None;
        }
        let final_page = parts.last()?.page;
        let mut end_rows = None;
        for page in pages {
            if cancel.check().is_err() {
                return None;
            }
            for line in page.text.lines().map(normalized) {
                if jwm_pdf::table_caption_number(&line) == Some(number) {
                    continue;
                }
                let relevant = if end_target(&line, number) {
                    if page.page != final_page || end_rows.is_some() {
                        return None;
                    }
                    end_rows = Some(row_total(&words(&line)[4..])?);
                    true
                } else if continuation_target(&line, number) {
                    if page.page >= final_page || !next_page_notice(&line, number) {
                        return None;
                    }
                    true
                } else {
                    false
                };
                if relevant {
                    let part = parts.iter_mut().find(|part| part.page == page.page)?;
                    if part.footer.replace(line).is_some() {
                        return None;
                    }
                }
            }
        }
        let total = end_rows?;
        if parts
            .iter()
            .any(|part| part.declared_rows.is_some_and(|rows| rows != total))
            || !numbered && parts[..count - 1].iter().any(|part| part.footer.is_none())
        {
            return None;
        }
        Some((parts, total))
    };
    let result = parse();
    check_active(cancel)?;
    Ok(result)
}

fn label(text: &str) -> String {
    let mut parts = words(text)
        .into_iter()
        .map(|(word, _)| word)
        .collect::<Vec<_>>();
    if let Some(last) = parts.last_mut()
        && matches!(last.as_str(), "feature" | "attribute" | "variable")
    {
        last.push('s');
    }
    parts.join(" ")
}

pub(crate) fn report_matches(title: &str, report: &str) -> bool {
    let title = label(title);
    title == report
        || title
            .strip_prefix(report)
            .is_some_and(|tail| tail.starts_with(' '))
}

pub(crate) fn read(
    source: &PreviewSource,
    indexed: &[IndexedPdfPage],
    number: u32,
    category: &str,
    report: Option<&str>,
    cancel: &Cancellation,
) -> Result<Option<Assembly>, TextIndexError> {
    let Some((parts, total)) = manifest(indexed, number, cancel)? else {
        return Ok(None);
    };
    let deadline = Instant::now() + TABLE_INSPECTION_TIME;
    let retired = || Instant::now() >= deadline || cancel.check().is_err();
    let document = match open(source, &retired) {
        Ok(value) => value,
        Err(PdfError::SourceChanged) => return Err(TextIndexError::HitExpired),
        Err(_) => {
            check_active(cancel)?;
            return Ok(None);
        }
    };
    if document.page_count() as usize != indexed.len() {
        return Ok(None);
    }
    let mut identity: Option<String> = None;
    let mut headers = None;
    let mut previous = None;
    let mut closed = HashSet::new();
    let mut names = HashSet::new();
    let mut actual_count = 0;
    let mut selected: Option<CategoryTable> = None;
    let mut evidence = Vec::new();
    let requested = label(category);
    let sole_category = parts[0].stem.strip_suffix(" only").map(label);
    for part in &parts {
        check_active(cancel)?;
        let page = match document.extract_page(part.page, &retired) {
            Ok(value) => value,
            Err(PdfError::SourceChanged) => return Err(TextIndexError::HitExpired),
            Err(_) => {
                check_active(cancel)?;
                return Ok(None);
            }
        };
        if indexed
            .iter()
            .find(|item| item.page == part.page)
            .is_none_or(|item| item.text != page.text)
        {
            return Err(TextIndexError::HitExpired);
        }
        let Some(native) =
            page.categorical_table_part(number, &part.caption, part.footer.as_deref())
        else {
            return Ok(None);
        };
        if let Some(title) = native.report.as_deref() {
            let actual = normalized(title).to_lowercase();
            if report.is_some_and(|report| !report_matches(&actual, report))
                || identity.as_ref().is_some_and(|prior| *prior != actual)
            {
                return Ok(None);
            }
            identity = Some(actual);
        }
        if headers
            .as_ref()
            .is_some_and(|prior| prior != &native.headers)
        {
            return Ok(None);
        }
        headers = Some(native.headers);
        evidence.extend(
            native
                .boundary_evidence
                .into_iter()
                .map(|range| (part.page, range)),
        );
        for mut group in native.groups {
            let owner = label(&group.category);
            if sole_category.as_ref().is_some_and(|only| *only != owner) {
                return Ok(None);
            }
            if previous.as_ref() != Some(&owner) {
                if closed.contains(&owner) {
                    return Ok(None);
                }
                if let Some(prior) = previous.replace(owner.clone()) {
                    closed.insert(prior);
                }
            }
            if group
                .rows
                .iter()
                .any(|row| !names.insert((owner.clone(), normalized(&row.name).to_lowercase())))
            {
                return Ok(None);
            }
            actual_count += group.rows.len();
            if actual_count > total {
                return Ok(None);
            }
            if owner == requested {
                evidence.extend(group.evidence.drain(..).map(|range| (part.page, range)));
                if let Some(prior) = &mut selected {
                    prior.rows.extend(group.rows);
                } else {
                    selected = Some(group);
                }
            }
        }
    }
    if actual_count != total || (report.is_some() && identity.is_none()) {
        return Ok(None);
    }
    let Some(table) = selected.filter(|table| table.rows.len() <= MAX_CATEGORY_ROWS) else {
        return Ok(None);
    };
    document.verify().map_err(map_pdf_error)?;
    check_active(cancel)?;
    Ok(Some(Assembly {
        table,
        evidence,
        pages: parts.into_iter().map(|part| part.page).collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_numbered_slash_parts_and_unambiguous_distinct_row_counts() {
        let part = part_caption(
            2,
            "Table 4: Lexical feature inventory [part 2/3; 9 distinct feature rows].",
            4,
        )
        .unwrap();
        assert_eq!(part.ordinal, Some((2, 3)));
        assert_eq!(part.stem, "Lexical feature inventory");
        assert_eq!(part.declared_rows, Some(9));
        let continuation = part_caption(7, "Table 2: Sensor attributes (continued).", 2).unwrap();
        assert!(continuation.continued);
        assert_eq!(continuation.stem, "Sensor attributes");
        assert!(row_total(&words("approximately 9 rows")).is_none());
        assert!(!next_page_notice(
            "Table 4 continues in a different report.",
            4
        ));
    }
}
