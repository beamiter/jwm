//! Shared search ordering for the native applications' typed command catalogs.

mod shortcut;
use shortcut::Shortcut;
pub use shortcut::shortcut_label;
use std::{borrow::Cow, cmp::Reverse};

#[derive(Clone, Copy, Debug)]
pub struct Command<Id> {
    pub id: Id,
    pub title: &'static str,
    pub keywords: &'static [&'static str],
    pub shortcut: Option<&'static str>,
}

/// Normalize and parse a bounded query once. The host still owns command
/// availability, and the original catalog index breaks ties for both rankers.
fn ranked<T, Rank: Ord>(
    catalog: &[T],
    query: &str,
    shortcut: impl Fn(&T) -> Option<&str>,
    score: impl Fn(&T, &str, &[&str], bool) -> Option<Rank>,
) -> Vec<usize> {
    let query: String = query
        .trim()
        .chars()
        .take(256)
        .flat_map(char::to_lowercase)
        .collect();
    if query.is_empty() {
        return (0..catalog.len()).collect();
    }
    let Some((selector, text)) = Shortcut::parse(&query) else {
        return Vec::new();
    };
    let words: Vec<_> = text.split_whitespace().collect();
    let mut ranked: Vec<_> = catalog
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let exact = selector.rank(shortcut(item))?;
            Some((score(item, text, &words, exact)?, index))
        })
        .collect();
    ranked.sort_unstable();
    ranked.into_iter().map(|(_, index)| index).collect()
}

// Most aliases are already lowercase, including Chinese keywords.
fn folded(text: &str) -> Cow<'_, str> {
    // Unicode titlecase (e.g. ǅ) can fold even when is_uppercase is false.
    if text.chars().any(|c| {
        match c {
            c if c.is_ascii() => c.is_ascii_uppercase(),
            '\u{4e00}'..='\u{9fff}' => false, // CJK unified ideographs
            _ => !c.to_lowercase().eq([c]),
        }
    }) {
        Cow::Owned(text.to_lowercase())
    } else {
        Cow::Borrowed(text)
    }
}

/// Return catalog indices, ordered by exact title, exact alternate name or
/// shortcut, title prefix, then word matches. Catalog order breaks ties.
/// A leading `key:Ctrl` or `快捷键：Ctrl+Enter` restricts eligible commands.
pub fn matching<Id>(commands: &[Command<Id>], query: &str) -> Vec<usize> {
    ranked(
        commands,
        query,
        |command| command.shortcut,
        |command, text, words, exact| {
            if words.is_empty() {
                return Some((0, 0));
            }
            let title = folded(command.title);
            if title == text {
                return Some((0, 0));
            }
            let alternatives = command.keywords.iter().copied().chain(command.shortcut);
            if exact || alternatives.clone().any(|field| folded(field) == text) {
                return Some((1, 0));
            }
            if title.starts_with(text) {
                return Some((2, 0));
            }
            let cost = words.iter().try_fold(0, |total, word| {
                let title_cost = word_cost(&title, word);
                if title_cost == Some(0) {
                    return Some(total);
                }
                let cost = alternatives
                    .clone()
                    .filter_map(|field| word_cost(&folded(field), word).map(|cost| cost + 1))
                    .chain(title_cost)
                    .min()?;
                Some(total + cost)
            })?;
            Some((3, cost))
        },
    )
}

fn word_cost(label: &str, word: &str) -> Option<usize> {
    // Most fields have no hit. Skip Unicode tokenization in that case.
    if !label.contains(word) {
        return None;
    }
    if label
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| token.starts_with(word))
    {
        Some(0)
    } else {
        Some(2)
    }
}

/// Files and Knowledge include places, paths and tabs. Preserve their fuzzy
/// scoring and prioritize an exact shortcut over a matching document name.
/// Fields are the displayed title, searchable aliases and current shortcut.
pub fn matching_fuzzy<T>(
    catalog: &[T],
    query: &str,
    fields: impl Fn(&T) -> (&str, &str, Option<&str>),
) -> Vec<usize> {
    ranked(
        catalog,
        query,
        |item| fields(item).2,
        |item, _, words, exact| {
            if exact {
                return Some(Reverse(u32::MAX));
            }
            let (title, keywords, _) = fields(item);
            score_terms(words, title, keywords).map(Reverse)
        },
    )
}

fn score_terms(terms: &[&str], title: &str, keywords: &str) -> Option<u32> {
    if terms.is_empty() {
        return Some(100);
    }
    let title_lower = folded(title);
    let aliases = std::cell::LazyCell::new(|| folded(keywords));
    let mut total = 0u32;
    for &token in terms {
        let token_score = if title_lower.starts_with(token) {
            400
        } else if title_lower.contains(token) {
            280
        } else if aliases.contains(token) {
            180
        } else if let Some(gap_penalty) = subsequence_penalty(token, title_lower.chars()) {
            120u32.saturating_sub(gap_penalty)
        } else {
            // Preserve subsequences that span the title and alias list,
            // without concatenating every path on each keystroke.
            let combined = title_lower.chars().chain([' ']).chain(aliases.chars());
            let gap_penalty = subsequence_penalty(token, combined)?;
            70u32.saturating_sub(gap_penalty)
        };
        total = total.saturating_add(token_score);
    }
    Some(total)
}

fn subsequence_penalty(needle: &str, haystack: impl Iterator<Item = char>) -> Option<u32> {
    let mut chars = needle.chars();
    let mut wanted = chars.next()?;
    let mut matched_span = 0u32;
    let mut started = false;
    for ch in haystack {
        if started {
            matched_span = matched_span.saturating_add(1);
        }
        if ch == wanted {
            started = true;
            if let Some(next) = chars.next() {
                wanted = next;
            } else {
                return Some(matched_span.min(60));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMANDS: &[Command<u8>] = &[
        Command {
            id: 1,
            title: "Open video",
            keywords: &["播放", "ouvrir"],
            shortcut: Some("Ctrl+O"),
        },
        Command {
            id: 2,
            title: "Open",
            keywords: &["打开"],
            shortcut: None,
        },
        Command {
            id: 3,
            title: "播放",
            keywords: &["play video"],
            shortcut: Some("Space"),
        },
        Command {
            id: 4,
            title: "Édition",
            keywords: &["edit"],
            shortcut: None,
        },
    ];

    #[test]
    fn ranks_exact_text_and_aliases_before_prefixes() {
        assert_eq!(matching(COMMANDS, " OPEN "), [1, 0]);
        assert_eq!(matching(COMMANDS, "播放"), [2, 0]);
        assert_eq!(matching(COMMANDS, "ctrl+o"), [0]);
        assert_eq!(matching(COMMANDS, "ÉDI"), [3]);
    }

    #[test]
    fn requires_all_words_and_preserves_an_empty_catalog_order() {
        assert_eq!(matching(COMMANDS, "video op"), [0]);
        assert_eq!(matching(COMMANDS, "ouvrir video"), [0]);
        assert!(matching(COMMANDS, "open edit").is_empty());
        assert_eq!(matching(COMMANDS, "　 "), [0, 1, 2, 3]);
    }

    #[test]
    fn shortcut_labels_keep_the_key_and_canonicalize_gtk_modifier_order() {
        assert_eq!(shortcut_label("Shift+Ctrl+I"), "Ctrl+Shift+I");
        assert_eq!(
            shortcut_label(" Control + Shift + Return "),
            "Ctrl+Shift+Enter"
        );
        assert_eq!(shortcut_label("Ctrl++"), "Ctrl++");
        assert_eq!(shortcut_label("C++"), "C++");
    }

    #[test]
    fn both_catalogs_filter_shortcuts_before_matching_text() {
        let commands = [
            (
                "Add selected track to queue",
                &["加入队列"][..],
                Some("Ctrl+Enter"),
            ),
            ("Play queue", &["播放队列"], Some("Shift+Ctrl+Enter")),
            ("Play queue", &["播放队列"], None),
            ("Add another track", &["添加"], Some("Ctrl++")),
            ("Add another track", &["添加"], Some("Alt+Enter")),
        ]
        .map(|(title, keywords, shortcut)| Command {
            id: (),
            title,
            keywords,
            shortcut,
        });
        for (query, expected) in [
            ("key:ctrl", &[0, 1, 3][..]),
            ("key:ctrl 队列", &[0, 1]),
            ("KEY:control+shift 队列", &[1]),
            ("快捷键：Ｃｔｒｌ＋回车", &[0]),
            ("key:Ctrl+Shift+Return", &[1]),
            ("key:Alt+Enter track", &[4]),
            ("key:Ctrl+Enter play", &[]),
            ("key:Ctrl++", &[3]),
            ("key:", &[]),
            ("key: ctrl", &[]),
            ("快捷键：Ctrl＋", &[]),
            ("key:Ctrl+Ctrl", &[]),
            ("key:Ctrl+Shift+Alt", &[]),
            ("key:Enter", &[]),
        ] {
            assert_eq!(matching(&commands, query), expected, "{query}");
            assert_eq!(
                matching_fuzzy(&commands, query, |item| (
                    item.title,
                    item.keywords[0],
                    item.shortcut
                )),
                expected,
                "{query}"
            );
        }
    }

    #[test]
    fn fuzzy_search_preserves_literals_and_current_accelerator_priority() {
        let entries = [
            ("Ctrl+P notes", "文档", None),
            ("Open preview", "预览", Some("Ctrl+P")),
            ("Remove tag", "删除标签", None),
            ("Move to trash", "回收站", Some("Delete")),
            ("ǅuro file", "ssh://home", None),
        ];
        let find = |q: &str| matching_fuzzy(&entries, q, |item| *item);
        assert_eq!(find("Ctrl+P"), [1, 0]);
        assert_eq!(find("key:Ctrl+P"), [1]);
        assert_eq!(find("删除"), [2]);
        assert_eq!(find("快捷键：删除"), [3]);
        assert_eq!(find("ssh://home"), [4]);
        assert_eq!(find("ǆuro"), [4]);
        assert_eq!(find("filehome"), [4]);
    }

    /// Fuzzy multi-token matcher: every whitespace-separated token must match.
    /// Prefers exact prefix > contiguous substring > ordered subsequence.
    fn score_match(query: &str, title: &str, keywords: &str) -> Option<u32> {
        let lower = query.to_lowercase();
        let terms = lower.split_whitespace().collect::<Vec<_>>();
        score_terms(&terms, title, keywords)
    }

    #[test]
    fn fuzzy_matcher_ranks_prefix_above_substring_and_subsequence() {
        let prefix = score_match("批量", "批量重命名", "batch rename").unwrap();
        let substring = score_match("重命名", "批量重命名", "batch rename").unwrap();
        let keyword = score_match("regex", "批量重命名", "batch rename regex").unwrap();
        let subseq = score_match("批名", "批量重命名", "batch rename").unwrap();
        assert!(prefix > substring);
        assert!(substring > keyword);
        assert!(keyword > subseq);
        assert!(score_match("不存在命令", "批量重命名", "batch rename").is_none());
    }

    #[test]
    fn multi_token_query_requires_all_terms() {
        assert!(score_match("batch regex", "批量重命名", "batch rename regex").is_some());
        assert!(score_match("batch missing", "批量重命名", "batch rename regex").is_none());
        assert_eq!(score_match("   ", "任何标题", ""), Some(100));
    }
}
