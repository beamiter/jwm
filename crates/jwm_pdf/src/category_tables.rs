//! Page-local evidence for labeled categories in typed descriptive tables.

use crate::{PageText, TextWord, tables::caption_number};
use std::ops::Range;

const MAX_ROWS: usize = 40;
const MAX_LABEL_BYTES: usize = 180;
const MAX_DESCRIPTION_BYTES: usize = 420;
const SAME_LINE: f64 = 1.7;
const ALIGNED: f64 = 7.0;

#[derive(Debug)]
pub struct CategoryTable {
    pub number: u32,
    pub category: String,
    pub column: String,
    pub rows: Vec<CategoryRow>,
    /// Original UTF-8 word ranges in the parent physical page.
    pub evidence: Vec<Range<usize>>,
}

/// Every typed group physically accounted for in one declared table part.
#[derive(Debug)]
pub struct CategoryTablePart {
    pub headers: Vec<String>,
    pub report: Option<String>,
    pub groups: Vec<CategoryTable>,
    pub boundary_evidence: Vec<Range<usize>>,
}

#[derive(Debug)]
pub struct CategoryRow {
    pub name: String,
    pub kind: String,
    pub description: String,
}

struct Line<'a> {
    words: Vec<&'a TextWord>,
    top: f64,
    bottom: f64,
}

struct Columns {
    name: f64,
    kind: f64,
    description: f64,
    left_labels: bool,
    title: String,
}

fn label_key(text: &str) -> String {
    let key = text
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ");
    for (one, many) in [
        ("feature", "features"),
        ("variable", "variables"),
        ("attribute", "attributes"),
    ] {
        if let Some(prefix) = key.strip_suffix(one)
            && prefix.ends_with(' ')
        {
            return format!("{prefix}{many}");
        }
    }
    key
}

fn category_label(text: &str) -> Option<&str> {
    let text = text.trim();
    if let Some((prefix, suffix)) = text.split_once([':', '：'])
        && (prefix.eq_ignore_ascii_case("category") || matches!(prefix, "类别" | "分类"))
    {
        let title = suffix.split(['.', '。', ',']).next()?.trim();
        return (!title.is_empty() && title.len() <= 125).then_some(title);
    }
    let folded = text.to_ascii_lowercase();
    (text.len() <= 90
        && ([" features", " variables", " attributes"]
            .iter()
            .any(|suffix| folded.ends_with(suffix))
            || text.ends_with("特征")
            || text.ends_with("属性")))
    .then_some(text)
}

pub(crate) fn has_label(text: &str, category: &str) -> bool {
    let expected = label_key(category);
    !expected.is_empty()
        && text
            .lines()
            .filter_map(category_label)
            .any(|label| label_key(label) == expected)
}

fn line_text(page: &PageText, words: &[&TextWord]) -> String {
    words
        .iter()
        .map(|w| &page.text[w.range.clone()])
        .collect::<Vec<_>>()
        .join(" ")
}

fn physical_lines(page: &PageText) -> Option<Vec<Line<'_>>> {
    let mut ordered = page.words.iter().collect::<Vec<_>>();
    if ordered.iter().any(|word| {
        let b = word.bounds;
        page.text.get(word.range.clone()).is_none()
            || !(0.0 <= b.x_min
                && b.x_min < b.x_max
                && b.x_max <= page.width_points
                && 0.0 <= b.y_min
                && b.y_min < b.y_max
                && b.y_max <= page.height_points)
    }) {
        return None;
    }
    ordered.sort_by(|a, b| {
        a.bounds
            .y_min
            .total_cmp(&b.bounds.y_min)
            .then_with(|| a.bounds.x_min.total_cmp(&b.bounds.x_min))
    });
    let mut output: Vec<Line<'_>> = Vec::new();
    for word in ordered {
        if let Some(line) = output
            .last_mut()
            .filter(|line| word.bounds.y_min - line.top <= SAME_LINE)
        {
            line.bottom = line.bottom.max(word.bounds.y_max);
            line.words.push(word);
        } else {
            output.push(Line {
                words: vec![word],
                top: word.bounds.y_min,
                bottom: word.bounds.y_max,
            });
        }
    }
    for line in &mut output {
        line.words
            .sort_by(|a, b| a.bounds.x_min.total_cmp(&b.bounds.x_min));
    }
    Some(output)
}

fn header(page: &PageText, line: &Line<'_>) -> Option<Columns> {
    let words = line
        .words
        .iter()
        .map(|word| &page.text[word.range.clone()])
        .collect::<Vec<_>>();
    let lowered = words
        .iter()
        .map(|word| word.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let labels = lowered.iter().map(String::as_str).collect::<Vec<_>>();
    let left_labels = labels.first() == Some(&"subcategory");
    let shift = usize::from(left_labels);
    let (name_len, kind_len) = match &labels[shift..] {
        [
            "name" | "feature" | "variable" | "attribute",
            "type",
            "description" | "intent" | "definition" | "meaning",
        ]
        | [
            "名称" | "特征名称" | "特征",
            "类型",
            "描述" | "说明" | "定义",
        ] => (1, 1),
        [
            "feature" | "variable" | "attribute",
            "name",
            "type",
            "description" | "intent" | "definition" | "meaning",
        ] => (2, 1),
        [
            "name" | "feature" | "variable" | "attribute",
            "data",
            "type",
            "description" | "intent" | "definition" | "meaning",
        ] => (1, 2),
        [
            "feature" | "variable" | "attribute",
            "name",
            "data",
            "type",
            "description" | "intent" | "definition" | "meaning",
        ] => (2, 2),
        _ => return None,
    };
    let kind_at = shift + name_len;
    let desc_at = kind_at + kind_len;
    let name = line.words[shift].bounds.x_min;
    let kind = line.words[kind_at].bounds.x_min;
    let description = line.words[desc_at].bounds.x_min;
    if line.words[kind_at - 1].bounds.x_max + ALIGNED >= kind
        || line.words[desc_at - 1].bounds.x_max + ALIGNED >= description
    {
        return None;
    }
    Some(Columns {
        name,
        kind,
        description,
        left_labels,
        title: words[shift..kind_at].join(" "),
    })
}

fn row_kind(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "real"
            | "integer"
            | "int"
            | "binary"
            | "boolean"
            | "bool"
            | "numeric"
            | "number"
            | "nominal"
            | "categorical"
            | "ordinal"
            | "text"
            | "string"
            | "float"
            | "double"
            | "实数"
            | "整数"
            | "布尔"
            | "类别"
            | "文本"
            | "数值"
            | "字符串"
    )
}

fn span(words: &[&TextWord]) -> Option<Range<usize>> {
    Some(
        words.iter().map(|word| word.range.start).min()?
            ..words.iter().map(|word| word.range.end).max()?,
    )
}

struct Row {
    name: String,
    kind: String,
    description: String,
}

fn pushes_continuation(prior: &str, next: &str) -> bool {
    if prior.ends_with(')') {
        return false;
    }
    prior.ends_with('-')
        || next.starts_with('(')
        || next.chars().next().is_some_and(char::is_lowercase)
        || prior
            .split_whitespace()
            .next_back()
            .is_some_and(|word| matches!(word, "of" | "and" | "the" | "to"))
}

fn collect_rows(
    page: &PageText,
    lines: &[Line<'_>],
    columns: &Columns,
) -> Option<(Vec<CategoryRow>, Vec<Range<usize>>)> {
    let mut active: Option<Row> = None;
    let mut previous: Option<&Line<'_>> = None;
    let mut rows = Vec::new();
    let mut evidence = Vec::new();
    for line in lines {
        let mut label = Vec::new();
        let mut kinds = Vec::new();
        let mut detail = Vec::new();
        for word in &line.words {
            let x = word.bounds.x_min;
            if x < columns.name - ALIGNED {
                if !columns.left_labels || word.bounds.x_max >= columns.name + 1.0 {
                    return None;
                }
            } else if x < columns.kind - ALIGNED / 2.0 {
                if word.bounds.x_max > columns.kind + 1.0 {
                    return None;
                }
                label.push(*word);
            } else if x < columns.description - ALIGNED / 2.0 {
                if word.bounds.x_max > columns.description + 1.0 {
                    return None;
                }
                kinds.push(*word);
            } else {
                detail.push(*word);
            }
        }
        if label.is_empty() && kinds.is_empty() && detail.is_empty() {
            continue;
        }
        let name = line_text(page, &label);
        let details = line_text(page, &detail);
        if let [kind] = kinds.as_slice() {
            let kind_text = &page.text[kind.range.clone()];
            if !row_kind(kind_text)
                || name.is_empty()
                || details.is_empty()
                || (kind.bounds.x_min - columns.kind).abs() > ALIGNED
                || label.first()?.bounds.x_min > columns.name + ALIGNED
            {
                return None;
            }
            if let Some(prior) = active.replace(Row {
                name,
                kind: kind_text.to_owned(),
                description: details,
            }) {
                rows.push(prior);
            }
            if rows.len() >= MAX_ROWS {
                return None;
            }
        } else if kinds.is_empty() {
            let prior = active.as_mut()?;
            let last = previous?;
            if line.top - last.top > (last.bottom - last.top).max(line.bottom - line.top) * 1.70 {
                return None;
            }
            if !name.is_empty() {
                if !pushes_continuation(&prior.name, &name) || details.is_empty() {
                    return None;
                }
                prior.name.push(' ');
                prior.name.push_str(&name);
            }
            if !details.is_empty() {
                prior.description.push(' ');
                prior.description.push_str(&details);
            }
        } else {
            return None;
        }
        // Canonical extraction can place the optional subcategory column
        // earlier in the page text. Cite only words in the proved cells.
        evidence.extend(
            label
                .iter()
                .chain(&kinds)
                .chain(&detail)
                .map(|word| word.range.clone()),
        );
        previous = Some(line);
    }
    rows.push(active?);
    if rows.iter().any(|row| {
        row.name.len() > MAX_LABEL_BYTES
            || row.description.len() > MAX_DESCRIPTION_BYTES
            || matches!(row.description.trim(), "-" | "—" | "N/A")
            || row
                .description
                .to_ascii_lowercase()
                .contains("not recorded")
    }) {
        return None;
    }
    Some((
        rows.into_iter()
            .map(|row| CategoryRow {
                name: row.name,
                kind: row.kind,
                description: row.description,
            })
            .collect(),
        evidence,
    ))
}

pub(crate) fn extract(
    page: &PageText,
    category: &str,
    expected: Option<u32>,
) -> Option<CategoryTable> {
    let mut part = extract_groups(page, expected, Some(category), None)?;
    (part.groups.len() == 1).then(|| part.groups.pop().unwrap())
}

pub(crate) fn extract_part(
    page: &PageText,
    number: u32,
    caption: &str,
    footer: Option<&str>,
) -> Option<CategoryTablePart> {
    extract_groups(page, Some(number), None, Some((caption, footer)))
}

fn extract_groups(
    page: &PageText,
    expected: Option<u32>,
    category: Option<&str>,
    declaration: Option<(&str, Option<&str>)>,
) -> Option<CategoryTablePart> {
    let lines = physical_lines(page)?;
    let rendered = lines
        .iter()
        .map(|line| line_text(page, &line.words))
        .collect::<Vec<_>>();
    let mut headers = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| header(page, line).map(|h| (i, h)));
    let (head, columns) = headers.next()?;
    if headers.next().is_some() {
        return None;
    }
    let mut captions = rendered
        .iter()
        .enumerate()
        .filter_map(|(i, line)| caption_number(line).map(|n| (i, n)));
    let (caption, number) = captions.next()?;
    if captions.next().is_some() || expected.is_some_and(|n| number != n) {
        return None;
    }
    let mut footer_at = None;
    if let Some((expected_caption, footer)) = declaration {
        let normalized = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized(&rendered[caption]) != expected_caption {
            return None;
        }
        if let Some(footer) = footer {
            let mut matches = rendered
                .iter()
                .enumerate()
                .filter(|(_, line)| normalized(line) == footer);
            let (index, _) = matches.next()?;
            if matches.next().is_some()
                || index <= head.max(caption)
                || (caption > head && index != caption + 1)
                || (lines[index].words[0].bounds.x_min - lines[caption].words[0].bounds.x_min).abs()
                    > 12.0
            {
                return None;
            }
            footer_at = Some(index);
        }
    } else if rendered[caption].to_ascii_lowercase().contains("continued")
        || rendered[caption].contains("续表")
    {
        return None;
    }
    let end = if caption > head {
        caption
    } else {
        footer_at.unwrap_or(lines.len())
    };
    let mut categories = Vec::new();
    for i in head + 1..end {
        let Some(label) = category_label(&rendered[i]) else {
            continue;
        };
        let explicit = rendered[i]
            .split_once([':', '：'])
            .is_some_and(|(prefix, _)| {
                prefix.eq_ignore_ascii_case("category") || matches!(prefix, "类别" | "分类")
            });
        let line = &lines[i];
        let last = &lines[i - 1];
        if explicit
            || (line
                .words
                .iter()
                .all(|word| word.bounds.x_min < columns.kind)
                && line.top - last.bottom >= (last.bottom - last.top) * 1.45)
        {
            categories.push((i, label));
        }
    }
    // A type cell outside every category is an unmatched heading/body.
    if categories.first()?.0 != head + 1 {
        return None;
    }
    let mut reports = rendered[..head].iter().enumerate().filter(|(index, line)| {
        let lower = line.to_ascii_lowercase();
        *index != caption && (lower.ends_with(" report") || lower.ends_with("报告"))
    });
    let report = reports.next();
    if declaration.is_some()
        && reports.any(|(_, other)| report.is_some_and(|(_, title)| other != title))
    {
        return None;
    }
    let requested = category.map(label_key);
    let mut groups = Vec::new();
    for (index, (start, name)) in categories.iter().enumerate() {
        if requested
            .as_ref()
            .is_some_and(|wanted| label_key(name) != *wanted)
        {
            continue;
        }
        let stop = categories.get(index + 1).map_or(end, |(i, _)| *i);
        if caption < head && stop == lines.len() && page.height_points - lines.last()?.bottom < 45.0
        {
            return None;
        }
        let (rows, mut evidence) = collect_rows(page, &lines[start + 1..stop], &columns)?;
        evidence.extend([
            span(&lines[caption].words)?,
            span(&lines[head].words)?,
            span(&lines[*start].words)?,
        ]);
        if let Some(index) = footer_at {
            evidence.push(span(&lines[index].words)?);
        }
        if declaration.is_some()
            && let Some((i, _)) = report
        {
            evidence.push(span(&lines[i].words)?);
        }
        groups.push(CategoryTable {
            number,
            category: (*name).to_owned(),
            column: columns.title.clone(),
            rows,
            evidence,
        });
    }
    let mut boundary_evidence = vec![span(&lines[caption].words)?, span(&lines[head].words)?];
    if let Some(index) = footer_at {
        boundary_evidence.push(span(&lines[index].words)?);
    }
    if let Some((i, _)) = report {
        boundary_evidence.push(span(&lines[i].words)?);
    }
    Some(CategoryTablePart {
        headers: lines[head]
            .words
            .iter()
            .map(|word| page.text[word.range.clone()].to_owned())
            .collect(),
        report: report.map(|(_, title)| title.clone()),
        groups,
        boundary_evidence,
    })
}

#[cfg(test)]
mod tests {
    use crate::PdfDocument;
    use std::{fs::File, path::Path, process::Command};

    #[test]
    fn verifies_only_selected_typed_rows_on_the_native_page() {
        if ["pdfinfo", "pdftotext"]
            .iter()
            .any(|tool| Command::new(tool).arg("-v").output().is_err())
        {
            return;
        }
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/category-inventory.pdf");
        let file = File::open(path).unwrap();
        let document = PdfDocument::open(file, &|| false).unwrap();
        let mut page = document.extract_page(1, &|| false).unwrap();
        let inventory = page.table_category("lexical features", Some(1)).unwrap();
        assert_eq!(
            inventory
                .rows
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["Token frequency", "Lemma flag", "Prefix class"]
        );
        assert!(
            inventory
                .evidence
                .iter()
                .all(|range| page.text.get(range.clone()).is_some())
        );
        assert!(page.table_category("lexical features", Some(2)).is_none());
        page.words
            .retain(|word| &page.text[word.range.clone()] != "Binary");
        assert!(page.table_category("lexical features", Some(1)).is_none());
    }
}
