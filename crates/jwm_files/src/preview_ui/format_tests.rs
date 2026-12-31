use super::*;

fn body(name: &str, text: &str, truncated: bool) -> PreviewBody {
    PreviewBody::from_text(
        TextPreview {
            text: text.into(),
            truncated,
        },
        Path::new(name),
    )
}

#[test]
fn json_preview_limits_indentation_without_losing_the_source() {
    let depth = 96;
    let nested = "[".repeat(depth)
        + &"0,".repeat((jwm_file_core::TEXT_PREVIEW_LIMIT - 2 * depth - 1) / 2)
        + "0"
        + &"]".repeat(depth);
    assert!(nested.len() <= jwm_file_core::TEXT_PREVIEW_LIMIT);
    assert!(serde_json::from_str::<serde_json::Value>(&nested).is_ok());
    let start = Instant::now();
    let large = body("deep.JSON", &nested, false);
    let rendered = large.pretty_json.as_deref().unwrap_or(&large.source.text);
    eprintln!(
        "preview-json source_bytes={} display_bytes={} elapsed_us={}",
        nested.len(),
        rendered.len(),
        start.elapsed().as_micros()
    );
    assert!(large.has_formatted());
    assert!(rendered.len() <= 8 * jwm_file_core::TEXT_PREVIEW_LIMIT);
    assert!(rendered.lines().all(|line| line.len() <= 8));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(rendered).unwrap(),
        serde_json::from_str::<serde_json::Value>(&nested).unwrap()
    );
    assert_eq!(large.source.text, nested);

    let json = r#"{"城市":["北京","杭州"],"value":42}"#;
    let formatted = body("ordinary.json", json, false);
    let pretty = formatted.pretty_json.unwrap();
    assert!(pretty.contains('\n'));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&pretty).unwrap(),
        serde_json::from_str::<serde_json::Value>(json).unwrap()
    );
    assert_eq!(formatted.source.text, json);
    assert!(!body("large.json", json, true).has_formatted());
    assert!(!body("broken.json", "{", false).has_formatted());
}

#[test]
fn table_preview_bounds_columns_and_marks_truncation() {
    let wide = "name,value\n".to_owned() + &"a,".repeat(65_000) + "last";
    let start = Instant::now();
    let result = body("wide.csv", &wide, false);
    let table = result.table_text.unwrap();
    eprintln!(
        "preview-table source_bytes={} display_bytes={} elapsed_us={}",
        wide.len(),
        table.len(),
        start.elapsed().as_micros()
    );
    assert!(table.contains("24 列"), "{table}");
    assert!(table.contains("查看源码"));
    assert!(!table.contains("last"));
    assert_eq!(result.source.text, wide);
    let tall = body("tall.tsv", &"x\ty\n".repeat(201), false)
        .table_text
        .unwrap();
    assert!(tall.contains("200 行"));
    assert!(!tall.contains("24 列"));
    let quoted = body(
        "quoted.csv",
        "name,value\n\"a,b\",\"say \"\"hi\"\"\"",
        false,
    )
    .table_text
    .unwrap();
    assert!(quoted.contains("a,b") && quoted.contains("say \"hi\""));
    assert!(!quoted.contains("查看源码"));
}

#[test]
fn multiline_csv_cell_does_not_turn_into_spurious_rows() {
    let raw = "name,note\nrow,\"first line\nsecond line\"";
    let result = body("multiline.csv", raw, false);
    assert!(!result.has_formatted());
    assert_eq!(result.source.text, raw);
    let wide = format!("name,note\n{}\"first line\nsecond line\"", "x,".repeat(24));
    assert!(!body("wide.csv", &wide, false).has_formatted());
}

#[test]
fn json_preview_changes_only_whitespace_outside_strings() {
    let raw = r#" {"z":90071992547409931234567890123,"a":"[]\\\"{,}: 中文  \u00E9","z":-0.00001e+123,"empty":{ },"nested":[ true, [ ], null ]} "#;
    let expected = r#"{
  "z": 90071992547409931234567890123,
  "a": "[]\\\"{,}: 中文  \u00E9",
  "z": -0.00001e+123,
  "empty": {},
  "nested": [
    true,
    [],
    null
  ]
}"#;
    let formatted = body("precision.json", raw, false);
    assert_eq!(formatted.pretty_json.as_deref(), Some(expected));
    assert_eq!(formatted.source.text, raw);
    assert!(!body("ready.json", expected, false).has_formatted());
    for broken in [r#"{"a": 1,}"#, r#"[1,  ]"#, r#"{"a": "\q"}"#, "[}", "2 3"] {
        assert!(!body("invalid.json", broken, false).has_formatted());
    }
}

#[test]
fn json_preview_keeps_escaped_punctuation_inside_strings() {
    for text in ["", "end\\", "\\\"", "\n,\t: []{}", "中\u{2003}文", "\\\\\""] {
        let value = serde_json::json!([text, {}, [], {"payload": text}]);
        assert_eq!(
            format_json(&value.to_string()),
            Some(serde_json::to_string_pretty(&value).unwrap())
        );
    }
}

#[test]
fn automatic_wrap_keeps_word_boundaries_for_normal_prose() {
    assert_eq!(
        automatic_wrap(&"a ".repeat(65_536)),
        gtk::WrapMode::WordChar
    );
    assert_eq!(automatic_wrap(&"x".repeat(131_072)), gtk::WrapMode::Char);
    for offset in [0, 1, 2047, 2048, 2049] {
        let text = format!("{}{}\t", " ".repeat(offset), "x".repeat(4096));
        assert_eq!(automatic_wrap(&text), gtk::WrapMode::WordChar);
        let text = format!("{}x", text.trim_end());
        assert_eq!(automatic_wrap(&text), gtk::WrapMode::Char);
    }
    let cjk = "保留标点（中文），避免句号出现在下一行。".repeat(2_000);
    assert_eq!(automatic_wrap(&cjk), gtk::WrapMode::WordChar);
    assert_eq!(
        automatic_wrap(&(cjk + &"x".repeat(8_192))),
        gtk::WrapMode::Char
    );

    let links = format!("[{}](url \"title\")", "x".repeat(2_000)).repeat(3);
    assert_eq!(automatic_wrap(&links), gtk::WrapMode::WordChar);
    let rendered = RenderedMarkdown::prepare(&links, jwm_file_core::TEXT_PREVIEW_LIMIT).unwrap();
    assert_eq!(rendered.wrap, gtk::WrapMode::Char);
}
