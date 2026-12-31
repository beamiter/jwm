//! Portable Markdown tag metadata used by Notes and the Knowledge catalog.

use std::collections::HashMap;

pub const TAG_PREFIX: &str = "<!-- jwm-tags: ";

/// Return original byte spans outside fenced or inline code.
pub fn outside_code_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    outside_code_spans_impl::<false>(text)
}

// Tag extraction treats a line boundary as whitespace, so adjacent
// ordinary-line spans can be joined without changing token admission.
// Keep the public per-line representation for editor/render callers.
fn push_span<const JOIN: bool>(
    spans: &mut Vec<std::ops::Range<usize>>,
    text: &str,
    span: std::ops::Range<usize>,
) {
    if JOIN
        && let Some(last) = spans.last_mut()
        && last.end == span.start
        && text.as_bytes().get(span.start.wrapping_sub(1)) == Some(&b'\n')
    {
        last.end = span.end;
    } else {
        spans.push(span);
    }
}

fn outside_code_spans_impl<const JOIN: bool>(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut fence = None;
    let mut offset = 0;
    let mut inline = 0;
    // Only the final position of each run length is queried in the
    // forward parse. Keep one witness per distinct length rather than
    // retaining all positions in a code-heavy notebook.
    let mut short_runs = [None; 8];
    let mut long_runs: HashMap<usize, usize> = HashMap::new();
    let mut position = 0;
    // Jump between ASCII delimiters rather than visiting every ordinary byte.
    // Each new cursor is a UTF-8 boundary immediately after a backtick run.
    while let Some(next) = text[position..].find('`') {
        position += next;
        let count = text.as_bytes()[position..]
            .iter()
            .take_while(|byte| **byte == b'`')
            .count();
        if let Some(last) = short_runs.get_mut(count) {
            *last = Some(position);
        } else {
            long_runs.insert(count, position);
        }
        position += count;
    }
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let marker = trimmed.as_bytes().first().copied();
        let count = marker
            .filter(|marker| matches!(marker, b'`' | b'~'))
            .map(|marker| trimmed.bytes().take_while(|b| *b == marker).count())
            .unwrap_or(0);
        if indent <= 3
            && matches!(marker, Some(b'`' | b'~'))
            && count >= 3
            && (inline == 0 || fence.is_some())
        {
            if let Some((character, length)) = fence {
                if marker == Some(character)
                    && count >= length
                    && trimmed[count..].trim().is_empty()
                {
                    fence = None;
                }
            } else if inline == 0 {
                fence = Some((marker.unwrap(), count));
            }
            offset += line.len();
            continue;
        }
        if fence.is_none() {
            let mut start = 0;
            let mut index = 0;
            while let Some(next) = line[index..].find('`') {
                index += next;
                let count = line.as_bytes()[index..]
                    .iter()
                    .take_while(|b| **b == b'`')
                    .count();
                if inline == 0 {
                    let last = match short_runs.get(count) {
                        Some(last) => *last,
                        None => long_runs.get(&count).copied(),
                    };
                    let has_close = last.is_some_and(|last| last > offset + index);
                    if !has_close {
                        index += count;
                        continue;
                    }
                    if start < index {
                        push_span::<JOIN>(&mut spans, text, offset + start..offset + index);
                    }
                    inline = count;
                } else if count == inline {
                    inline = 0;
                }
                index += count;
                start = index;
            }
            if inline == 0 && start < line.len() {
                push_span::<JOIN>(&mut spans, text, offset + start..offset + line.len());
            }
        }
        offset += line.len();
    }
    spans
}

/// Portable tag metadata: standalone `<!-- jwm-tags: ... -->` comments,
/// YAML frontmatter `tags:` fields, and Obsidian-style inline `#tag` tokens
/// outside fenced/inline code spans.
pub fn tags(text: &str) -> std::collections::BTreeSet<String> {
    tags_with_span_policy::<true>(text)
}

fn can_join_tag_spans(text: &str) -> bool {
    // Early code markers are common in code-heavy notes. Do not search
    // the full body twice to decide a fallback we already know is safe.
    // Any tilde in this bounded prefix is conservative (including one
    // that is not a fence); the full parser handles that case unchanged.
    let prefix = &text.as_bytes()[..text.len().min(256)];
    if prefix.contains(&b'`') || prefix.contains(&b'~') {
        return false;
    }
    text.len() <= prefix.len() || (!text.contains('`') && !text.contains("~~~"))
}

fn tags_with_span_policy<const FAST: bool>(text: &str) -> std::collections::BTreeSet<String> {
    let has_comment = text.contains(TAG_PREFIX);
    let has_frontmatter = text.starts_with("---\n") || text.starts_with("---\r\n");
    let has_inline = text.contains('#');
    if !has_comment && !has_frontmatter && !has_inline {
        return std::collections::BTreeSet::new();
    }
    // Without a backtick or a possible tilde fence, all source lines are
    // outside code. Adjacent ordinary lines can be treated as one span for
    // tags only: newline is already an inline-tag boundary, and a standalone
    // comment still has to occupy its entire original line. Preserve the
    // public outside_code_spans() per-line representation for other callers.
    let whole = 0..text.len();
    let split_spans;
    let spans = if FAST && !has_comment && !has_inline {
        // YAML-only metadata does not consult code spans at all.
        &[][..]
    } else if FAST && can_join_tag_spans(text) {
        std::slice::from_ref(&whole)
    } else {
        split_spans = if FAST && text.len() >= 1024 {
            outside_code_spans_impl::<true>(text)
        } else {
            outside_code_spans(text)
        };
        &split_spans
    };
    let mut result = std::collections::BTreeSet::new();
    if has_comment {
        let mut accept_line = |offset: usize, line: &str| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if let Some(value) = line
                .strip_prefix(TAG_PREFIX)
                .and_then(|line| line.strip_suffix(" -->"))
            {
                let index = spans.partition_point(|span| span.end <= offset);
                if spans
                    .get(index)
                    .is_some_and(|span| span.start <= offset && span.end >= offset + line.len())
                {
                    let values: Vec<_> = value.split(',').map(str::trim).take(65).collect();
                    if values.len() <= 64
                        && values
                            .iter()
                            .all(|tag| tag.chars().count() <= 64 && valid_tag(tag))
                    {
                        result.extend(values.into_iter().map(str::to_lowercase));
                        return result.len() <= 64;
                    }
                }
            }
            true
        };
        if FAST {
            // Jump to comment prefixes rather than visiting every line in a
            // long notebook body. An embedded prefix cannot become metadata.
            for (offset, _) in text.match_indices(TAG_PREFIX) {
                if offset != 0 && text.as_bytes()[offset - 1] != b'\n' {
                    continue;
                }
                let tail = &text[offset..];
                let line = &tail[..tail.find('\n').unwrap_or(tail.len())];
                if !accept_line(offset, line) {
                    return std::collections::BTreeSet::new();
                }
            }
        } else {
            let mut offset = 0;
            for raw in text.split_inclusive('\n') {
                let line = raw.strip_suffix('\n').unwrap_or(raw);
                if !accept_line(offset, line) {
                    return std::collections::BTreeSet::new();
                }
                offset += raw.len();
            }
        }
    }
    let frontmatter_end = if has_frontmatter {
        extract_yaml_frontmatter_tags(text, &mut result)
    } else {
        0
    };
    if has_inline && result.len() < 64 {
        // Long notes can contain thousands of repetitions. Keep short
        // notes on the direct insertion path, avoiding an extra lookup for
        // their typically small number of distinct tags.
        if text.len() >= 1024 {
            if has_repeated_cased_tag_prefix(text) {
                extract_inline_tags::<true, true>(text, frontmatter_end, spans, &mut result);
            } else {
                extract_inline_tags::<true, false>(text, frontmatter_end, spans, &mut result);
            }
        } else {
            extract_inline_tags::<false, false>(text, frontmatter_end, spans, &mut result);
        }
    }
    if result.len() > 64 {
        return std::collections::BTreeSet::new();
    }
    result
}

/// Extract YAML frontmatter `tags:` (inline `[a, b]`, comma-separated, or list `- a`),
/// returning the byte offset immediately after the closing `---` fence.
fn extract_yaml_frontmatter_tags(
    text: &str,
    out: &mut std::collections::BTreeSet<String>,
) -> usize {
    let first_nl = match text.find('\n') {
        Some(pos) => pos + 1,
        None => return 0,
    };
    let mut pos = first_nl;
    let mut block_end = None;
    for line in text[first_nl..].split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            block_end = Some(pos + line.len());
            break;
        }
        pos += line.len();
        if pos > 16 * 1024 {
            return 0;
        }
    }
    let Some(end) = block_end else {
        return 0;
    };
    let body = &text[first_nl..pos];
    let mut in_tags_list = false;
    for raw in body.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let is_indented = line.len() > trimmed.len();
        if in_tags_list {
            if let Some(item) = trimmed.strip_prefix("- ") {
                push_yaml_tag(item, out);
                continue;
            }
            if !is_indented {
                in_tags_list = false;
            }
        }
        if !is_indented
            && let Some((key, rest)) = trimmed.split_once(':')
            && key.trim().eq_ignore_ascii_case("tags")
        {
            let value = rest.trim();
            if value.is_empty() {
                in_tags_list = true;
            } else {
                let inner = value
                    .strip_prefix('[')
                    .and_then(|v| v.strip_suffix(']'))
                    .unwrap_or(value);
                for item in inner.split(',') {
                    push_yaml_tag(item, out);
                }
            }
        }
    }
    end
}

fn push_yaml_tag(raw: &str, out: &mut std::collections::BTreeSet<String>) {
    let trimmed = raw
        .trim()
        .trim_matches(|ch| matches!(ch, '"' | '\''))
        .trim_start_matches('#');
    if !trimmed.is_empty() && trimmed.chars().count() <= 64 && valid_tag(trimmed) && out.len() < 64
    {
        out.insert(trimmed.to_lowercase());
    }
}

// This is an admission hint only: it neither adds nor removes tags.
// Sample no more than the first 256 bytes and eight possible tokens.
// The ordinary parser stays unchanged unless an identical cased token
// repeats in the sample. The actual parser still checks all code bounds,
// source token limits, and the distinct-tag quota.
fn has_repeated_cased_tag_prefix(text: &str) -> bool {
    let prefix = &text[..text.floor_char_boundary(text.len().min(256))];
    let mut seen = [""; 8];
    let mut count = 0;
    for (pos, _) in prefix.match_indices('#').take(8) {
        let rest = &prefix[pos + 1..];
        let Some(end) = rest.find(|ch: char| {
            !(ch.is_alphanumeric() || matches!(ch, '\u{0300}'..='\u{036f}' | '-' | '_' | '/'))
        }) else {
            continue;
        };
        let token = &rest[..end];
        if token.chars().any(char::is_uppercase) {
            if seen[..count].contains(&token) {
                return true;
            }
            seen[count] = token;
            count += 1;
        }
    }
    false
}

fn extract_inline_tags<const REUSE: bool, const CACHE: bool>(
    text: &str,
    min_offset: usize,
    spans: &[std::ops::Range<usize>],
    out: &mut std::collections::BTreeSet<String>,
) {
    debug_assert!(out.len() < 64);
    // Directly insert the first 64 valid candidates. If the set still
    // has room after that, repetitions are proven to have occurred.
    let mut direct = 64;
    let mut recently_folded: [&str; 4] = [""; 4];
    let mut next_folded = 0;
    for span in spans {
        if span.end <= min_offset {
            continue;
        }
        let start = span.start.max(min_offset);
        let slice = &text[start..span.end];
        let mut i = 0;
        while let Some(next) = slice[i..].find('#') {
            i += next;
            let prev_ok = i == 0 || {
                slice[..i].chars().next_back().is_some_and(|ch| {
                    ch.is_whitespace() || matches!(ch, '(' | '[' | ',' | '，' | '；' | ';')
                })
            };
            if prev_ok {
                let rest = &slice[i + 1..];
                let len = rest
                    .find(|ch: char| {
                        !(ch.is_alphanumeric()
                            || matches!(ch, '\u{0300}'..='\u{036f}' | '-' | '_' | '/'))
                    })
                    .unwrap_or(rest.len());
                let candidate = &rest[..len];
                // An exact already-normalized name cannot change the set.
                // Check it before allocating another lowercase String. The
                // token scan above already admits only a subset of valid_tag's
                // characters; the remaining letter and length checks imply
                // nonempty and the stricter 64-character source bound.
                if (!REUSE
                    || direct != 0
                    || (!out.contains(candidate)
                        && (!CACHE || !recently_folded.contains(&candidate))))
                    && candidate.chars().any(char::is_alphabetic)
                    && !candidate.starts_with('-')
                    && !candidate.starts_with('/')
                    && candidate.chars().count() <= 64
                {
                    if REUSE && direct != 0 {
                        direct -= 1;
                    }
                    // Inline tags are the last metadata source, and the
                    // existing 64-distinct-tag limit ignores all remaining
                    // inline tokens once full. No later token can replace
                    // an entry or invalidate the set (unlike comments).
                    let normalized = candidate.to_lowercase();
                    let remember = CACHE && direct == 0 && normalized != candidate;
                    if out.insert(normalized) && out.len() == 64 {
                        return;
                    }
                    if remember {
                        recently_folded[next_folded] = candidate;
                        next_folded = (next_folded + 1) % recently_folded.len();
                    }
                }
                i += 1 + len;
                continue;
            }
            i += 1;
        }
    }
}

/// Validates a tag name, allowing the additional characters from Unicode lowercasing.
pub fn valid_tag(tag: &str) -> bool {
    // Search queries are already lowercase. Unicode casing can expand a
    // 64-character source name, so validate the normalized form separately.
    !tag.is_empty()
        && tag.chars().count() <= 128
        && tag.chars().all(|character| {
            character.is_alphanumeric()
                || matches!(character, '\u{0300}'..='\u{036f}' | '-' | '_' | '/' | '.')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_cased_hint_preserves_ordinary_and_cased_tags() {
        assert!(has_repeated_cased_tag_prefix("#Rust #NOTES #Rust #NOTES "));
        assert!(has_repeated_cased_tag_prefix("#İ #ΣΟΣ #İ #ΣΟΣ "));
        assert!(!has_repeated_cased_tag_prefix("#rust #notes #rust #notes "));
        assert!(!has_repeated_cased_tag_prefix(
            "#One #Two #Three #Four #Five "
        ));
        assert!(!has_repeated_cased_tag_prefix(""));
        for fixture in [
            "#Rust #NOTES #开发 #İ #K #rust ".repeat(4000),
            "#Rust #NOTES #Rust #NOTES ".repeat(4000),
            "#İ #ΣΟΣ #Kelvin #TÄG ".repeat(4000),
            format!("#Rust #Rust {}", " #other #lower ".repeat(4096)),
            format!("#Rust #Rust {}", " #x".repeat(64) + &"q".repeat(130)),
            format!("#Rust #Rust {}", "中文".repeat(1024)),
            format!(
                "#Rust #Rust {}
<!-- jwm-tags: comment -->
`#hidden` #Visible",
                " #Rust #NOTES".repeat(2000)
            ),
        ] {
            assert_eq!(tags(&fixture), tags_with_span_policy::<false>(&fixture));
        }
        // Cut the sample across a multibyte scalar and leave the remainder
        // untouched; only the hint may change, never the parser's output.
        let fixture = format!(
            "{}中 #Rust #Rust {}",
            "a".repeat(255),
            " #Rust".repeat(1000)
        );
        assert_eq!(tags(&fixture), tags_with_span_policy::<false>(&fixture));
        let saturated = format!(
            "#Rust #Rust {}",
            (0..100).map(|i| format!("#Tag{i} ")).collect::<String>()
        );
        assert_eq!(tags(&saturated), tags_with_span_policy::<false>(&saturated));
    }

    #[test]
    fn joined_code_fallback_keeps_public_spans_and_tag_boundaries() {
        let ordinary = "ordinary line 中文, no metadata.\r\n".repeat(4096);
        let text = format!(
            "---\r\ntags: [seed]\r\n---\r\n`#hidden` #first\r\n{ordinary}\n<!-- jwm-tags: comment -->\r\n~~~\n#hidden\n~~~\n{ordinary}\n#last\n# Heading\nabc#not-a-tag"
        );
        let original = outside_code_spans(&text);
        let joined = outside_code_spans_impl::<true>(&text);
        assert!(original.len() > 8192);
        assert!(joined.len() < 16);
        let mut expanded = Vec::new();
        for span in &joined {
            let mut offset = span.start;
            for line in text[span.clone()].split_inclusive('\n') {
                expanded.push(offset..offset + line.len());
                offset += line.len();
            }
        }
        assert_eq!(original, expanded);
        assert_eq!(tags(&text), tags_with_span_policy::<false>(&text));
        assert_eq!(
            tags(&text).into_iter().collect::<Vec<_>>(),
            ["comment", "first", "last", "seed"]
        );
        // A backtick span crossing a line is not an ordinary boundary.
        let mixed = format!("{ordinary}``#hidden\n#hidden`` #visible\n#start\n");
        assert_eq!(tags(&mixed), tags_with_span_policy::<false>(&mixed));
        assert_eq!(
            tags(&mixed).into_iter().collect::<Vec<_>>(),
            ["start", "visible"]
        );
    }

    #[test]
    fn repeated_inline_tags_keep_case_unicode_and_source_limits() {
        let body =
            "#rust #notes #开发 #Rust #İ #i\u{307} #K #k #a.b #123 #-bad #/bad ".repeat(4096);
        let text = format!("---\ntags: [extra, rust]\n---\n{body}\n<!-- jwm-tags: comment -->\n");
        let expected = [
            "a", "comment", "extra", "i\u{307}", "k", "notes", "rust", "开发",
        ]
        .into_iter()
        .map(String::from)
        .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(tags(&text), expected);
        let exact = "a".repeat(64);
        let over = "b".repeat(65);
        let text = format!(
            "#{} #{} #{} #a #a `#hidden`\n~~~\n#secret\n~~~\n",
            exact, over, exact
        );
        assert_eq!(tags(&text), ["a".into(), exact].into_iter().collect());
    }

    #[test]
    fn saturated_inline_tags_preserve_first_distinct_names_and_metadata_precedence() {
        let first = (0..64).map(|n| format!("#t{n} ")).collect::<String>();
        let tail = "#t0 #late #中文 #İ #K #ignored ".repeat(8192);
        let expected = (0..64)
            .map(|n| format!("t{n}"))
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(tags(&format!("{first}{tail}")), expected);
        // Repetitions do not occupy slots, and comment metadata is
        // processed before inline tags even if written later in the file.
        let mixed = format!(
            "{}{}\n<!-- jwm-tags: comment -->\n{tail}",
            "#t0 ".repeat(100),
            first
        );
        let mut with_comment = expected.clone();
        with_comment.remove("t63");
        with_comment.insert("comment".into());
        assert_eq!(tags(&mixed), with_comment);
        let overflow = (0..65)
            .map(|n| format!("<!-- jwm-tags: m{n} -->\n"))
            .collect::<String>();
        assert!(tags(&format!("{first}\n{overflow}{tail}")).is_empty());
        // A hidden fence cannot fill the set; late real names still count.
        let hidden = format!("~~~\n{first}\n~~~\n#visible #visible");
        assert_eq!(tags(&hidden), ["visible".into()].into_iter().collect());
    }

    #[test]
    fn joined_tag_spans_and_comment_jumps_match_original() {
        let items = [
            "",
            "\n",
            "\r\n",
            "plain text 中文",
            " #Rust",
            "# Heading",
            "#first\n#second",
            "~~literal~~ #tag",
            "~~~markdown\n#hidden\n~~~\n",
            "`#code` #visible",
            "``a\n#code`` #visible",
            "`unmatched #literal",
            "<!-- jwm-tags: Work, 中文, İ -->",
            "x<!-- jwm-tags: hidden -->",
            "\n<!-- jwm-tags: last -->\r\n",
            "<!-- jwm-tags: invalid, two words -->",
            "---\ntags: [Work, 中文]\n---\n",
            "---\r\ntags:\r\n  - x\r\n...\r\n",
            "正文，#复盘；#É #a/b #123 #-/x",
            "<!-- jwm-tags: \u{212a}, İ, Σ -->\n",
            "  <!-- jwm-tags: indented -->",
            "<!-- jwm-tags: one --> trailing\n",
            "\n<!-- jwm-tags: two -->\n",
        ];
        for x in items {
            for y in items {
                for z in items {
                    let text = format!("{x}{y}{z}");
                    assert_eq!(
                        tags(&text),
                        tags_with_span_policy::<false>(&text),
                        "{text:?}"
                    );
                }
            }
        }
        for n in 250..260 {
            for tail in [
                "
~~~
#hide
~~~
#show",
                "`#hide` #show",
                "~~literal~~ #show",
                " #show",
            ] {
                let text = format!("{}中{tail}", "x".repeat(n));
                assert_eq!(tags(&text), tags_with_span_policy::<false>(&text));
            }
        }
        let tags64 = (0..64)
            .map(|n| format!("tag-{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        let excess = format!("<!-- jwm-tags: {tags64} -->\n<!-- jwm-tags: extra -->");
        assert_eq!(tags(&excess), tags_with_span_policy::<false>(&excess));
        assert!(tags(&excess).is_empty());
        let body = "ordinary line 中文, no code.\n".repeat(4096);
        for tail in [
            "#Rust #中文",
            "<!-- jwm-tags: Work -->",
            "`#code` #actual",
            "~~~\n#hide\n~~~",
        ] {
            let text = format!("---\ntags: [first]\n---\n{body}{tail}");
            assert_eq!(tags(&text), tags_with_span_policy::<false>(&text));
        }
    }

    #[test]
    #[ignore = "paired portable Notes tag parsing, not display latency"]
    fn benchmark_joined_tag_spans() {
        let plain = "ordinary notebook line 中文, no code.\n".repeat(4096);
        let many_short = "x\n".repeat(30_000);
        let code = "ordinary line `#hidden` #actual\n".repeat(2048);
        for (name, body) in [
            ("heading", format!("# Heading\n{plain}")),
            ("comment", format!("<!-- jwm-tags: work -->\n{plain}")),
            (
                "sparse-inline",
                format!("# Heading\n{plain}末尾 #Rust，#复盘"),
            ),
            (
                "yaml-only",
                format!("---\ntags: [Work, 中文]\n---\n{plain}"),
            ),
            ("short-lines", format!("# Heading\n{many_short}末尾 #Rust")),
            ("code", format!("<!-- jwm-tags: work -->\n{code}")),
            ("tilde-fence", format!("~~~\n#hidden\n~~~\n{plain}#visible")),
            (
                "short",
                "<!-- jwm-tags: work -->\n# Heading\nhello #Rust".into(),
            ),
            ("no-tags", plain.clone()),
        ] {
            for trial in 0..24 {
                for aa in [trial % 2 != 0, trial % 2 == 0] {
                    let measure = |baseline| {
                        let start = std::time::Instant::now();
                        let out = if baseline {
                            tags_with_span_policy::<false>(std::hint::black_box(&body))
                        } else {
                            tags(std::hint::black_box(&body))
                        };
                        (out, start.elapsed().as_secs_f64() * 1e6)
                    };
                    let (a, b) = if trial % 2 == 0 {
                        (measure(true), measure(aa))
                    } else {
                        let b = measure(aa);
                        (measure(true), b)
                    };
                    assert_eq!(a.0, b.0);
                    println!("TAG_PAIR,{name},{aa},{trial},{:.6},{:.6}", a.1, b.1);
                }
            }
        }
    }

    #[test]
    fn authored_tags_keep_notes_case_and_code_rules() {
        let text = concat!(
            "<!-- jwm-tags: Work, 中文, work, Project/API, İ -->\r\n",
            "```markdown\n<!-- jwm-tags: fenced -->\n```\n",
            "~~~markdown\n<!-- jwm-tags: tilde -->\n~~~\n",
            "`quoted\n<!-- jwm-tags: inline -->\nquoted`\n",
            "<!-- jwm-tags: report, unresolved spaces -->\n",
            "<!-- jwm-tags: extra --> trailing\n",
            "    <!-- jwm-tags: indented -->\n",
            "<!-- jwm-tags: Final -->",
        );
        assert_eq!(
            tags(text).into_iter().collect::<Vec<_>>(),
            ["final", "i\u{0307}", "project/api", "work", "中文"],
        );
        assert!(valid_tag("i\u{0307}"));
        assert!(!valid_tag("unresolved spaces"));
    }

    #[test]
    fn delimiter_jumps_preserve_exact_spans_and_unicode_tags() {
        let cases = [
            (
                "中文 `#hidden` #Rust\r\n~~~text\n#fenced\n~~~\n<!-- jwm-tags: Work -->\n终点，#复盘",
                &[
                    "中文 ",
                    " #Rust\r\n",
                    "<!-- jwm-tags: Work -->\n",
                    "终点，#复盘",
                ][..],
                &["rust", "work", "复盘"][..],
            ),
            (
                "开头 ``#hidden\n仍隐藏`` #visible\n末尾 `unmatched #literal",
                &["开头 ", " #visible\n", "末尾 `unmatched #literal"][..],
                &["literal", "visible"][..],
            ),
            (
                "---\r\ntags: [Work, 中文]\r\n---\r\n# Heading\n```\n#hidden\n```\n正文 #Rust，#İ\n",
                &[
                    "---\r\n",
                    "tags: [Work, 中文]\r\n",
                    "---\r\n",
                    "# Heading\n",
                    "正文 #Rust，#İ\n",
                ][..],
                &["i\u{307}", "rust", "work", "中文"][..],
            ),
        ];
        for (text, expected_spans, expected_tags) in cases {
            let spans = outside_code_spans(text);
            let actual: Vec<_> = spans.iter().map(|span| &text[span.clone()]).collect();
            assert_eq!(actual, expected_spans);
            assert_eq!(tags(text).into_iter().collect::<Vec<_>>(), expected_tags);
        }
        let prefix = "Long notebook line 中文 without delimiters.\n".repeat(2048);
        let text = format!("{prefix}末尾 `#hidden` #Rust\n<!-- jwm-tags: Work -->");
        let spans = outside_code_spans(&text);
        assert_eq!(spans[2048], prefix.len()..prefix.len() + "末尾 ".len());
        assert_eq!(
            tags(&text).into_iter().collect::<Vec<_>>(),
            ["rust", "work"]
        );
    }

    #[test]
    fn final_backtick_witness_preserves_repeated_and_unmatched_runs() {
        let row = "前缀 `#hidden` ``#also-hidden`` #visible\r\n";
        let mut text = row.repeat(8192);
        let tail = text.len();
        text.push_str("末尾 `unmatched #literal");
        let spans = outside_code_spans(&text);
        let first = "前缀 ".len();
        let second = "`#hidden`".len();
        let third = " ``#also-hidden``".len();
        assert_eq!(spans.len(), 8192 * 3 + 1);
        for (index, group) in spans[..spans.len() - 1]
            .as_chunks::<3>()
            .0
            .iter()
            .enumerate()
        {
            let start = index * row.len();
            assert_eq!(
                group,
                &[
                    start..start + first,
                    start + first + second..start + first + second + 1,
                    start + first + second + third..start + row.len()
                ]
            );
        }
        assert_eq!(spans.last().unwrap(), &(tail..text.len()));
        assert_eq!(
            tags(&text).into_iter().collect::<Vec<_>>(),
            ["literal", "visible"]
        );
        // Both sides of the short-run table boundary and a long
        // unmatched delimiter must retain their original semantics.
        for count in [7, 8, 9, 127, 1024] {
            let run = "`".repeat(count);
            let closed = format!("prefix {run}#hidden{run} #shown");
            let open = format!("prefix {run}unmatched #literal");
            assert_eq!(tags(&closed).into_iter().collect::<Vec<_>>(), ["shown"]);
            assert_eq!(tags(&open).into_iter().collect::<Vec<_>>(), ["literal"]);
        }
    }

    #[test]
    fn parses_yaml_frontmatter_and_inline_tags_without_matching_headings_or_code() {
        let text = concat!(
            "---\n",
            "title: Demo\n",
            "tags:\n",
            "  - Research/LLM\n",
            "  - \"知识库\"\n",
            "---\n",
            "# HeadingNotATag\n\n",
            "Body with #Rust and #笔记/复盘 plus #123 and https://example.com#anchor.\n",
            "```rust\n// #not_a_tag\n```\n",
        );
        assert_eq!(
            tags(text).into_iter().collect::<Vec<_>>(),
            ["research/llm", "rust", "知识库", "笔记/复盘"]
        );
    }

    #[test]
    fn preserves_notes_policy_for_excess_and_overlong_tags() {
        let list = (0..64)
            .map(|id| format!("tag-{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!("<!-- jwm-tags: {list} -->\n<!-- jwm-tags: excess -->\n");
        assert!(tags(&text).is_empty());
        let text = format!(
            "<!-- jwm-tags: {}, discard -->\n<!-- jwm-tags: ok -->",
            "x".repeat(65)
        );
        assert_eq!(tags(&text).into_iter().collect::<Vec<_>>(), ["ok"]);
    }
}
