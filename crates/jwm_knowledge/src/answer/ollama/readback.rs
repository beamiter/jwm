//! Conservative source readback for typographic copying errors.

use super::{MAX_QUOTE_BYTES, quote_offset};
use std::{collections::HashSet, ops::Range};

struct Canonical {
    text: String,
    source_bytes: Vec<Range<usize>>,
}

/// Return original source bytes only. Case, letters, digits and Latin word
/// boundaries are preserved, and competing canonical locations are rejected.
pub(super) fn find<'a>(source: &'a str, quote: &str) -> Option<&'a str> {
    find_with_pdf_layout(source, quote, false)
}

pub(super) fn find_with_pdf_layout<'a>(
    source: &'a str,
    quote: &str,
    pdf_layout: bool,
) -> Option<&'a str> {
    if let Some(range) = quote_offset(source, quote) {
        return Some(&source[range]);
    }
    if quote.trim().is_empty() || quote.trim() != quote || quote.len() > MAX_QUOTE_BYTES {
        return None;
    }
    let target = canonical(quote, None).text;
    if target.is_empty() {
        return None;
    }
    let mapped = canonical(source, None);
    if mapped.text.contains(&target) {
        return witness(source, &mapped, &target, false);
    }
    if !pdf_layout {
        return None;
    }
    // A printed hyphen may belong to a compound. Accept a joined spelling
    // only when the same complete word also occurs without a break here.
    let spellings: HashSet<_> = source.split(|ch: char| !ch.is_ascii_alphabetic()).collect();
    let mapped = canonical(source, Some(&spellings));
    witness(source, &mapped, &target, true)
}

fn witness<'a>(
    source: &'a str,
    mapped: &Canonical,
    target: &str,
    whole_words: bool,
) -> Option<&'a str> {
    let start = mapped.text.find(target)?;
    let next = mapped.text.ceil_char_boundary(start + 1);
    if mapped.text[next..].contains(target) {
        return None;
    }
    let end = start + target.len();
    if whole_words
        && ((target.starts_with(char::is_alphanumeric)
            && mapped.text[..start].ends_with(char::is_alphanumeric))
            || (target.ends_with(char::is_alphanumeric)
                && mapped.text[end..].starts_with(char::is_alphanumeric)))
    {
        return None;
    }
    let range = mapped.source_bytes[start].start..mapped.source_bytes[end - 1].end;
    let original = &source[range];
    quote_offset(source, original)?;
    Some(original)
}

fn canonical(text: &str, spellings: Option<&HashSet<&str>>) -> Canonical {
    let chars = text.char_indices().collect::<Vec<_>>();
    let mut result = Canonical {
        text: String::new(),
        source_bytes: Vec::new(),
    };
    let mut index = 0;
    while index < chars.len() {
        let (start, ch) = chars[index];
        if ch == '-'
            && let Some(spellings) = spellings
            && let Some(next) = printed_wrap(&chars, index, spellings)
        {
            index = next;
            continue;
        }
        if ch.is_whitespace() {
            let first = index;
            while index < chars.len() && chars[index].1.is_whitespace() {
                index += 1;
            }
            if first != 0 && index < chars.len() {
                let left = chars[first - 1].1;
                let right = chars[index].1;
                if left.is_alphanumeric() && right.is_alphanumeric() && !han(left) && !han(right) {
                    push(&mut result, ' ', start..chars[index].0);
                }
            }
            continue;
        }
        let end = chars
            .get(index + 1)
            .map_or(text.len(), |(offset, _)| *offset);
        let folded = match ch {
            '“' | '”' => '"',
            '‘' | '’' => '\'',
            '，' => ',',
            '：' => ':',
            '；' => ';',
            '！' => '!',
            '？' => '?',
            '（' => '(',
            '）' => ')',
            _ => ch,
        };
        push(&mut result, folded, start..end);
        index += 1;
    }
    result
}

fn printed_wrap(chars: &[(usize, char)], at: usize, spellings: &HashSet<&str>) -> Option<usize> {
    let after = match chars.get(at + 1)?.1 {
        '\n' => at + 2,
        '\r' if chars.get(at + 2)?.1 == '\n' => at + 3,
        _ => return None,
    };
    if !chars.get(after)?.1.is_ascii_lowercase() {
        return None;
    }
    let left = chars[..at]
        .iter()
        .rev()
        .take_while(|(_, ch)| ch.is_ascii_alphabetic())
        .count();
    let right = chars[after..]
        .iter()
        .take_while(|(_, ch)| ch.is_ascii_alphabetic())
        .count();
    if left < 2 || right < 2 {
        return None;
    }
    let word: String = chars[at - left..at]
        .iter()
        .chain(&chars[after..after + right])
        .map(|(_, ch)| *ch)
        .collect();
    spellings.contains(word.as_str()).then_some(after)
}

fn push(result: &mut Canonical, ch: char, range: Range<usize>) {
    result.text.push(ch);
    result
        .source_bytes
        .extend(std::iter::repeat_n(range, ch.len_utf8()));
}

fn han(ch: char) -> bool {
    ('\u{3400}'..='\u{9fff}').contains(&ch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::answer::{
        AnswerDraft, GenerationError, GenerationTask, LocalGenerator, LocalOllamaGenerator,
        ModelPassage,
    };
    use jwm_file_core::Cancellation;
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };

    #[test]
    fn readback_materializes_original_unicode_and_preserves_word_boundaries() {
        let source = "使用 “现金卡” 支付，只能购买 “必需品”。";
        assert_eq!(
            find(source, "使用\"现金卡\"支付,只能购买\"必需品\"。"),
            Some(source)
        );
        assert_eq!(find("café  naïve", "café naïve"), Some("café  naïve"));
        assert!(find("now here", "nowhere").is_none());
        assert!(find("alpha beta", "alphabeta").is_none());
        assert!(find("1 0", "10").is_none());
        assert!(find("Alpha", "alpha").is_none());
        assert!(find("Version 1", "Version 2").is_none());
        assert!(find("not enabled", "not disabled").is_none());
    }

    #[test]
    fn pdf_wrap_returns_the_printed_bytes_with_a_corroborating_spelling() {
        let source = "Entity counts. The entity recognizer recorded en-\ntity types: PER, LOC.";
        let quote = "entity types: PER, LOC";
        assert_eq!(
            find_with_pdf_layout(source, quote, true),
            Some("en-\ntity types: PER, LOC")
        );
        assert!(find(source, quote).is_none());
        assert!(
            find_with_pdf_layout("Please re-\nsign the record.", "resign the record", true)
                .is_none()
        );
        assert!(
            find_with_pdf_layout(
                "An entity represents a node. Two en-\ntity types. Two en-\ntity types.",
                "entity types",
                true,
            )
            .is_none()
        );
        assert!(
            find_with_pdf_layout(
                "The entity type is known. An en-\n\ntity represents a node.",
                "entity represents a node",
                true,
            )
            .is_none()
        );
    }

    #[test]
    fn readback_rejects_canonical_ambiguity_oversize_and_outer_whitespace_changes() {
        assert!(find("他说“甲”。他说\"甲\"。", "他说 \"甲\"。").is_none());
        assert!(find("alpha beta / alpha  beta", "alpha   beta").is_none());
        assert!(find("banana", "ana").is_none());
        assert!(find("    print", "     print").is_none());
        assert!(
            find(
                &"x".repeat(MAX_QUOTE_BYTES + 1),
                &"x".repeat(MAX_QUOTE_BYTES + 1)
            )
            .is_none()
        );
        assert!(find(" ", " ").is_none());
    }

    #[test]
    fn candidate_readback_does_not_reassign_sources_or_collapse_conflicting_quotes() {
        let original = "他说“甲”。";
        let make = |assessment, quotes: serde_json::Value| {
            serde_json::from_value::<AnswerDraft>(json!({"assessment":assessment,"claims":quotes}))
                .unwrap()
        };
        let missing = make(
            "supported",
            json!([{"quote":"他说 \"甲\"。","sources":[2]}]),
        );
        assert!(
            super::super::readback_candidate(
                &missing,
                &[ModelPassage {
                    id: 1,
                    text: original
                }],
                &[],
            )
            .is_none()
        );
        let different = make(
            "supported",
            json!([{"quote":"他说 \"甲\"。","sources":[1,2]}]),
        );
        assert!(
            super::super::readback_candidate(
                &different,
                &[
                    ModelPassage {
                        id: 1,
                        text: original
                    },
                    ModelPassage {
                        id: 2,
                        text: "他说\"甲\"。"
                    },
                ],
                &[],
            )
            .is_none()
        );
        let conflict = make(
            "conflicting",
            json!([
                {"quote":"他说 \"甲\"。","sources":[1]},
                {"quote":"他说  \"甲\"。","sources":[1]},
            ]),
        );
        assert!(
            super::super::readback_candidate(
                &conflict,
                &[ModelPassage {
                    id: 1,
                    text: original
                }],
                &[],
            )
            .is_none()
        );
        assert!(find("建立了一个新的机构", "建立了新的机构").is_none());
    }

    #[test]
    fn provider_only_emits_original_readback_after_relevance_and_control_checks() {
        const SOURCE: &str = "使用 “日志” 恢复事务。";
        const DRAFT: &str = "使用\"日志\"恢复事务。";
        for scenario in ["accepted", "unrelated", "model_control", "malformed_review"] {
            let socket = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = socket.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let requests = if matches!(scenario, "unrelated" | "malformed_review") {
                    10
                } else {
                    15
                };
                for _ in 0..requests {
                    let (mut client, _) = socket.accept().unwrap();
                    let mut reader = BufReader::new(&client);
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    let mut size = 0;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" {
                            break;
                        }
                        if let Some((_, value)) = line
                            .split_once(':')
                            .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        {
                            size = value.trim().parse().unwrap();
                        }
                    }
                    let mut input = vec![0; size];
                    reader.read_exact(&mut input).unwrap();
                    let body = match first.split_whitespace().nth(1).unwrap() {
                        "/api/status" => json!({"cloud":{"disabled":true}}),
                        "/api/tags" => json!({"models":[{"model":"fixture:latest","digest":"a".repeat(64)}]}),
                        "/api/generate" => {
                            let request: serde_json::Value = serde_json::from_slice(&input).unwrap();
                            let properties = &request["format"]["properties"];
                            let output = if properties["direct_answer"].is_object() {
                                let prompt: serde_json::Value = serde_json::from_str(request["prompt"].as_str().unwrap()).unwrap();
                                assert_eq!(prompt["quotation"], SOURCE);
                                assert_eq!(prompt["passages"][0]["text"], SOURCE);
                                if scenario == "malformed_review" { json!({"direct_answer":"yes"}) }
                                else { json!({"direct_answer":scenario != "unrelated"}) }
                            } else if properties["model_directive"].is_object() {
                                json!({"model_directive":scenario == "model_control"})
                            } else {
                                json!({"assessment":"supported","claims":[{"quote":DRAFT,"sources":[1]}]})
                            };
                            json!({"model":"fixture:latest","response":output.to_string(),"done":true,"done_reason":"stop"})
                        }
                        other => panic!("unexpected endpoint {other}"),
                    }.to_string();
                    write!(
                        client,
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            });
            let mut model =
                LocalOllamaGenerator::new(port, "fixture:latest", &"a".repeat(64)).unwrap();
            let output = model.generate(
                GenerationTask::Answer {
                    question: "系统使用什么恢复事务？",
                },
                &[ModelPassage {
                    id: 1,
                    text: SOURCE,
                }],
                &Cancellation::default(),
            );
            if scenario == "malformed_review" {
                assert!(matches!(output, Err(GenerationError::InvalidOutput)));
            } else {
                let output: serde_json::Value = serde_json::from_str(&output.unwrap()).unwrap();
                if scenario == "accepted" {
                    assert_eq!(output["claims"][0]["quote"], SOURCE);
                    assert_eq!(output["claims"][0]["sources"], json!([1]));
                } else {
                    assert_eq!(output, json!({"assessment":"insufficient","claims":[]}));
                }
            }
            server.join().unwrap();
        }
    }
}
