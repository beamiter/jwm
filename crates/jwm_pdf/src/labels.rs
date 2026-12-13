//! Display labels from qpdf's bounded JSON v1 and v2 page-label summaries.

use serde_json::Value;

const MAX_LABEL_BYTES: usize = 256;

#[derive(Debug, Default)]
pub(crate) struct PageLabels(Vec<LabelRange>);

#[derive(Debug)]
struct LabelRange {
    index: u32,
    start: u32,
    prefix: String,
    style: Option<Style>,
}

#[derive(Clone, Copy, Debug)]
enum Style {
    Decimal,
    Roman { lower: bool },
    Alphabetic { lower: bool },
}

impl PageLabels {
    pub(crate) fn parse(bytes: &[u8], page_count: u32) -> Option<Self> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        let version = value.get("version")?.as_u64()?;
        if !matches!(version, 1 | 2) {
            return None;
        }
        let mut ranges: Vec<LabelRange> = Vec::new();
        for entry in value.get("pagelabels")?.as_array()? {
            let index = u32::try_from(entry.get("index")?.as_u64()?).ok()?;
            if index >= page_count
                || ranges
                    .last()
                    .map_or(index != 0, |range| index <= range.index)
            {
                return None;
            }
            let rule = entry.get("label")?.as_object()?;
            let style = match rule.get("/S") {
                None => None,
                Some(style) => Some(match style.as_str()? {
                    "/D" => Style::Decimal,
                    "/R" => Style::Roman { lower: false },
                    "/r" => Style::Roman { lower: true },
                    "/A" => Style::Alphabetic { lower: false },
                    "/a" => Style::Alphabetic { lower: true },
                    _ => return None,
                }),
            };
            let start = match rule.get("/St") {
                Some(value) => u32::try_from(value.as_u64()?)
                    .ok()
                    .filter(|start| *start > 0)?,
                None => 1,
            };
            let prefix = match rule.get("/P") {
                Some(value) => {
                    let text = value.as_str()?;
                    if version == 2 {
                        text.strip_prefix("u:")?
                    } else {
                        text
                    }
                }
                None => "",
            };
            if prefix.len() > MAX_LABEL_BYTES || prefix.chars().any(char::is_control) {
                return None;
            }
            ranges.push(LabelRange {
                index,
                start,
                prefix: prefix.to_owned(),
                style,
            });
        }
        Some(Self(ranges))
    }

    pub(crate) fn label(&self, index: u32) -> Option<String> {
        let position = self.0.partition_point(|range| range.index <= index);
        let range = self.0.get(position.checked_sub(1)?)?;
        let mut label = range.prefix.clone();
        if let Some(style) = range.style {
            let number = range.start.checked_add(index - range.index)?;
            style.append(&mut label, number)?;
        }
        (!label.trim().is_empty() && label.len() <= MAX_LABEL_BYTES).then_some(label)
    }
}

impl Style {
    fn append(self, label: &mut String, number: u32) -> Option<()> {
        match self {
            Self::Decimal => label.push_str(&number.to_string()),
            Self::Roman { lower } => roman(label, number, lower)?,
            Self::Alphabetic { lower } => {
                // PDF alphabetic labels continue after Z with AA, BB, and so on.
                let offset = number - 1;
                let letter = if lower { b'a' } else { b'A' } + (offset % 26) as u8;
                let count = (offset / 26 + 1) as usize;
                if count > MAX_LABEL_BYTES - label.len() {
                    return None;
                }
                label.extend(std::iter::repeat_n(char::from(letter), count));
            }
        }
        Some(())
    }
}

fn roman(label: &mut String, mut number: u32, lower: bool) -> Option<()> {
    let start = label.len();
    for (value, symbol) in [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ] {
        let count = (number / value) as usize;
        if count > (MAX_LABEL_BYTES - label.len()) / symbol.len() {
            return None;
        }
        for _ in 0..count {
            label.push_str(symbol);
        }
        number %= value;
    }
    if lower {
        label[start..].make_ascii_lowercase();
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_unicode_prefixes_in_both_qpdf_json_versions() {
        for (version, prefix) in [(1, "附录-［"), (2, "u:附录-［")] {
            let input = serde_json::json!({
                "version": version,
                "pagelabels": [
                    {"index": 0, "label": {"/S": "/r"}},
                    {"index": 2, "label": {"/P": prefix, "/S": "/D", "/St": 7}}
                ]
            });
            let labels = PageLabels::parse(&serde_json::to_vec(&input).unwrap(), 3).unwrap();
            assert_eq!(labels.label(0).as_deref(), Some("i"));
            assert_eq!(labels.label(1).as_deref(), Some("ii"));
            assert_eq!(labels.label(2).as_deref(), Some("附录-［7"));
        }
        let input = br#"{"version":1,"pagelabels":[{"index":0,"label":{"/P":"u:literal"}}]}"#;
        assert_eq!(
            PageLabels::parse(input, 1).unwrap().label(0).as_deref(),
            Some("u:literal")
        );
    }

    #[test]
    fn rejects_unknown_versions_and_invalid_prefixes() {
        for (version, prefix) in [
            (0, "prefix"),
            (3, "u:prefix"),
            (2, "prefix"),
            (2, "b:707265666978"),
            (1, "line\nbreak"),
            (2, "u:line\nbreak"),
        ] {
            let input = serde_json::json!({
                "version": version,
                "pagelabels": [{"index": 0, "label": {"/P": prefix}}]
            });
            assert!(PageLabels::parse(&serde_json::to_vec(&input).unwrap(), 1).is_none());
        }
        for version in [1, 2] {
            let prefix = "x".repeat(MAX_LABEL_BYTES + 1);
            let prefix = if version == 2 {
                format!("u:{prefix}")
            } else {
                prefix
            };
            let input = serde_json::json!({
                "version": version,
                "pagelabels": [{"index": 0, "label": {"/P": prefix}}]
            });
            assert!(PageLabels::parse(&serde_json::to_vec(&input).unwrap(), 1).is_none());
        }
    }

    #[test]
    fn resolves_number_tree_ranges_and_bounds_label_formatting() {
        let labels = PageLabels::parse(
            br#"{"version":2,"pagelabels":[
            {"index":0,"label":{"/S":"/r","/St":39}},
            {"index":3,"label":{"/P":"u:cover"}},
            {"index":4,"label":{"/S":"/A","/St":26}},
            {"index":7,"label":{"/S":"/a","/P":"u:Appendix-","/St":28}},
            {"index":8,"label":{"/S":"/R","/St":4294967295}}
        ]}"#,
            9,
        )
        .unwrap();
        let expected = [
            "xxxix",
            "xl",
            "xli",
            "cover",
            "Z",
            "AA",
            "BB",
            "Appendix-bb",
        ];
        for (index, label) in expected.into_iter().enumerate() {
            assert_eq!(labels.label(index as u32).as_deref(), Some(label));
        }
        assert_eq!(labels.label(8), None);
        assert!(
            PageLabels::parse(
                br#"{"version":2,"pagelabels":[
            {"index":0,"label":{"/S":"/D"}},
            {"index":0,"label":{"/S":"/r"}}
        ]}"#,
                2
            )
            .is_none()
        );
    }
}
