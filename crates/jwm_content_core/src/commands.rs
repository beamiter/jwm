//! Shared search ordering for the native applications' typed command catalogs.

mod shortcut;
mod terms;
pub use shortcut::shortcut_label;
use shortcut::{Shortcut, ShortcutLabel};
use std::{borrow::Cow, cmp::Reverse};
use terms::{Terms, Word};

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
    mut score: impl FnMut(&T, &str, &[Word], &[Word], bool, &ShortcutLabel<'_>) -> Option<Rank>,
) -> Vec<usize> {
    let query = query.trim();
    // Never turn an overlong query into a different, actionable prefix.
    if query.len() > 256 && query.chars().nth(256).is_some() {
        return Vec::new();
    }
    if query.is_empty() {
        return (0..catalog.len()).collect();
    }
    let query: String = query.chars().flat_map(char::to_lowercase).collect();
    let (selector, raw) = if let Some(value) = Shortcut::filter_value(&query) {
        let Some((filter, raw)) = Shortcut::filter(value) else {
            return Vec::new();
        };
        if raw.is_empty() {
            // A filter alone keeps catalog order and needs no scoring.
            return catalog
                .iter()
                .enumerate()
                .filter_map(|(index, item)| filter.filter_matches(shortcut(item)).then_some(index))
                .collect();
        }
        (Some(filter), raw)
    } else {
        (None, query.as_str())
    };
    let Some(terms) = Terms::parse(raw, selector.is_some()) else {
        return Vec::new();
    };
    let (words, excluded) = terms.parts();
    let text = terms.positive_text(raw);
    let selector = selector.unwrap_or_else(|| Shortcut::prefer(&text));
    let mut ranked: Vec<_> = catalog
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let shortcut = ShortcutLabel::new(shortcut(item));
            let exact = selector.rank(&shortcut)?;
            Some((
                score(
                    item,
                    &text,
                    words,
                    excluded,
                    exact && !words.is_empty(),
                    &shortcut,
                )?,
                index,
            ))
        })
        .collect();
    ranked.sort_unstable();
    ranked.into_iter().map(|(_, index)| index).collect()
}

// Reuse a small workspace for labels with only ASCII case changes. Paths
// may be longer and Unicode lowercase can expand or depend on context.
const LABEL_BYTES: usize = 192;
fn folded<'a>(text: &'a str, scratch: &'a mut [u8; LABEL_BYTES]) -> Cow<'a, str> {
    let mut change = false;
    for ch in text.chars() {
        match ch {
            'A'..='Z' if !change => {
                change = true;
                if text.is_ascii() {
                    break;
                }
            }
            '\0'..='\x7f' | '\u{4e00}'..='\u{9fff}' => {}
            _ if !ch.to_lowercase().eq([ch]) => return Cow::Owned(text.to_lowercase()),
            _ => {}
        }
    }
    if !change {
        return Cow::Borrowed(text);
    }
    let Some(buffer) = scratch.get_mut(..text.len()) else {
        return Cow::Owned(text.to_ascii_lowercase());
    };
    buffer.copy_from_slice(text.as_bytes());
    let label = std::str::from_utf8_mut(buffer).expect("copied a UTF-8 label");
    label.make_ascii_lowercase();
    Cow::Borrowed(label)
}

// Exclusions are literal even in Files' fuzzy catalog. Never look for a
// subsequence or combine the end of one field with the start of another.
fn excluded<'a>(
    terms: &[Word],
    title: &str,
    mut aliases: impl Iterator<Item = &'a str>,
    shortcut: &ShortcutLabel<'_>,
) -> bool {
    let matches = |label: &str| terms.iter().any(|term| label.contains(term.text));
    let mut scratch = [0; LABEL_BYTES];
    matches(title)
        || aliases.any(|field| matches(&folded(field, &mut scratch)))
        || terms.iter().any(|term| term.matches_shortcut(shortcut))
}

/// Return catalog indices, ordered by exact title, exact alternate name or
/// shortcut, title prefix, then word matches. Catalog order breaks ties.
/// A leading `key:Ctrl` or `快捷键：Ctrl+Enter` restricts eligible commands.
/// Use `key:any` for rows with shortcuts and `key:none` for rows without one.
/// Double quotes require a contiguous phrase. A leading minus excludes a
/// literal word or phrase. Unfinished filters leave no actionable result.
/// Complete modified shortcuts can accompany words without quotes, such as
/// `save Ctrl+S`, and match the displayed chord including all modifiers.
pub fn matching<Id>(commands: &[Command<Id>], query: &str) -> Vec<usize> {
    let mut title_buf = [0; LABEL_BYTES];
    let mut alias_buf = [0; LABEL_BYTES];
    ranked(
        commands,
        query,
        |command| command.shortcut,
        |command, text, words, omit, exact, shortcut| {
            let title = folded(command.title, &mut title_buf);
            if !omit.is_empty()
                && excluded(omit, &title, command.keywords.iter().copied(), shortcut)
            {
                return None;
            }
            if text.is_empty() || title == text {
                return Some((0, 0));
            }
            if exact {
                return Some((1, 0));
            }
            let prefix = title.starts_with(text);
            // Fold aliases once during the first word, where an exact full
            // alias still outranks a title prefix. On later words a token
            // prefix in either field beats every remaining alias.
            let mut total = 0;
            for (index, term) in words.iter().enumerate() {
                let word = term.text;
                let ascii = word.is_ascii();
                let mut best = if prefix {
                    Some(0)
                } else {
                    word_cost(&title, word)
                };
                if best.is_none_or(|cost| cost > 1) && term.matches_shortcut(shortcut) {
                    best = Some(1);
                }
                let shortcut_text = shortcut.raw.filter(|_| term.literal.is_none());
                for field in command.keywords.iter().copied().chain(shortcut_text) {
                    let can_improve = best.is_none_or(|cost| cost > 1);
                    if index != 0 && !can_improve {
                        break;
                    }
                    // An ASCII field cannot expand or produce a non-ASCII
                    // word when lowercased, even for an exact phrase.
                    if (!ascii || field.len() < word.len()) && field.is_ascii() {
                        continue;
                    }
                    let alias = folded(field, &mut alias_buf);
                    if index == 0 && alias == text {
                        return Some((1, 0));
                    }
                    if can_improve && let Some(cost) = word_cost(&alias, word) {
                        best = Some(best.map_or(cost + 1, |current| current.min(cost + 1)));
                    }
                }
                if prefix {
                    return Some((2, 0));
                }
                total += best?;
            }
            Some((3, total))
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
/// Quotes and exclusions use the same literal matching as [`matching`].
pub fn matching_fuzzy<T>(
    catalog: &[T],
    query: &str,
    fields: impl Fn(&T) -> (&str, &str, Option<&str>),
) -> Vec<usize> {
    ranked(
        catalog,
        query,
        |item| fields(item).2,
        |item, _, words, omit, exact, shortcut| {
            if exact && omit.is_empty() {
                return Some(Reverse(u32::MAX));
            }
            let (title, keywords, _) = fields(item);
            score_terms(words, title, keywords, shortcut, omit, exact).map(Reverse)
        },
    )
}

fn score_terms(
    terms: &[Word],
    title: &str,
    keywords: &str,
    shortcut: &ShortcutLabel<'_>,
    omit: &[Word],
    exact: bool,
) -> Option<u32> {
    let mut title_buf = [0; LABEL_BYTES];
    let mut keyword_buf = [0; LABEL_BYTES];
    let title_lower = folded(title, &mut title_buf);
    if !omit.is_empty() && excluded(omit, &title_lower, std::iter::once(keywords), shortcut) {
        return None;
    }
    if exact {
        return Some(u32::MAX);
    }
    if terms.is_empty() {
        return Some(100);
    }
    let aliases = std::cell::LazyCell::new(|| folded(keywords, &mut keyword_buf));
    let mut total = 0u32;
    for term in terms {
        let token = term.text;
        let token_score = if title_lower.starts_with(token) {
            400
        } else if title_lower.contains(token) {
            280
        } else if aliases.contains(token) || term.matches_shortcut(shortcut) {
            180
        } else if term.literal.is_some() {
            return None;
        } else {
            subsequence_score(token, &title_lower, &aliases)?
        };
        total = total.saturating_add(token_score);
    }
    Some(total)
}

// Preserve the original span across the title, separator and aliases,
// scanning each only once. A match completed in the title scores higher.
fn subsequence_score(needle: &str, title: &str, aliases: &str) -> Option<u32> {
    let mut chars = needle.chars();
    let mut wanted = chars.next()?;
    let mut matched_span = 0u32;
    let mut started = false;
    for (field, score) in [(title, 120), (" ", 70), (aliases, 70)] {
        for ch in field.chars() {
            if started {
                matched_span = matched_span.saturating_add(1);
            }
            if ch == wanted {
                started = true;
                if let Some(next) = chars.next() {
                    wanted = next;
                } else {
                    return Some(score - matched_span.min(60));
                }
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
            ("key:ANY", &[0, 1, 3, 4]),
            ("快捷键：有 队列", &[0, 1]),
            ("key:none", &[2]),
            ("快捷键：无 play", &[2]),
            ("key:none add", &[]),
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
            ("key:Ctrl +Enter", &[]),
            ("key:Ctrl++Enter", &[]),
            ("key:Ctrl+Control+Enter", &[]),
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
    fn availability_follows_visible_shortcuts_and_rejects_conflicting_filters() {
        let rows = [
            ("key:none", "bookmark", Some("Ctrl+N")),
            ("快捷键：有", "bookmark", None),
            ("Hidden shortcut", "bookmark", Some("  ")),
        ];
        let find = |q: &str| matching_fuzzy(&rows, q, |item| *item);
        assert_eq!(find("key:any"), [0]);
        assert_eq!(find("key:none"), [1, 2]);
        assert!(find("key:any key:none").is_empty());
        assert!(find("key:none 快捷键：有").is_empty());
    }

    fn check_both(
        rows: &'static [(&'static str, &'static str, Option<&'static str>)],
        cases: &[(&str, &[usize])],
    ) {
        let commands: Vec<_> = rows
            .iter()
            .map(|(title, alias, shortcut)| Command {
                id: (),
                title,
                keywords: std::slice::from_ref(alias),
                shortcut: *shortcut,
            })
            .collect();
        for &(query, expected) in cases {
            assert_eq!(matching(&commands, query), expected, "typed {query:?}");
            assert_eq!(
                matching_fuzzy(rows, query, |item| *item),
                expected,
                "fuzzy {query:?}"
            );
        }
    }

    #[test]
    fn quotes_and_exclusions_require_contiguous_text_inside_one_field() {
        check_both(
            &[
                ("Open documents", "打开文档", Some("Ctrl+O")),
                (
                    "Open recent documents",
                    "最近文档",
                    Some("Shift+Ctrl+Return"),
                ),
                ("Open documents archive", "归档", None),
                ("Open", "documents", None),
            ],
            &[
                (r#""OPEN documents""#, &[0, 2]),
                ("“Open documents” －归档", &[0]),
                ("＂open documents＂　-archive", &[0]),
                ("key:any “open documents”", &[0]),
                ("快捷键：无 “open documents”", &[2]),
                ("文档 -“open documents”", &[1]),
                ("-open", &[]),
                ("-recent -归档", &[0, 3]),
                ("－＂open documents＂", &[1, 3]),
                ("-od", &[0, 1, 2, 3]),
                (r#""od""#, &[]),
                ("-打开文档", &[1, 2, 3]),
                (r#"-"open documents" "open documents""#, &[]),
            ],
        );
        assert!(matching(COMMANDS, r#""播放 ouvrir""#).is_empty());
        assert_eq!(matching(COMMANDS, "open -视频 -播放"), [1]);
        assert_eq!(matching(COMMANDS, r#"播放 -"open video""#), [2]);
    }

    #[test]
    fn exclusions_keep_exact_shortcut_priority_and_respect_aliases() {
        check_both(
            &[
                ("Publish", "发布", Some("Shift+Ctrl+Return")),
                ("Review", "审核", Some("Control+Enter")),
                ("Decrease", "缩小", Some("Ctrl+-")),
                ("Untitled", "草稿", Some(" ")),
                ("Backup", "备份", None),
            ],
            &[
                ("Ctrl+Shift+Enter -review", &[0]),
                ("“Control+Shift+Enter”", &[0]),
                ("Ctrl+Shift+Enter -发布", &[]),
                ("快捷键：有 －Ｃｔｒｌ＋Ｓｈｉｆｔ＋回车", &[1, 2]),
                (r#"key:Ctrl -"Ctrl+Shift+Enter""#, &[1, 2]),
                ("key:Ctrl+Return -审核", &[]),
                ("Ctrl+-", &[2]),
                ("key:Ctrl+- -草稿", &[2]),
                ("-Ctrl+-", &[0, 1, 3, 4]),
                ("-missing", &[0, 1, 2, 3, 4]),
            ],
        );
    }

    #[test]
    fn quoted_shortcuts_can_share_a_query_with_words_and_filters() {
        check_both(
            &[
                ("Open video", "打开视频", Some("Control+O")),
                ("Add track", "加入队列", Some("Ctrl+Return")),
                ("Queue track", "排队播放", Some("Shift+Ctrl+Enter")),
                ("Save", "保存", Some("Ctrl+S")),
                ("Save as", "另存为", Some("Ctrl+Shift+S")),
            ],
            &[
                (r#"open "Ctrl+O""#, &[0]),
                (r#""Ctrl+Enter" track"#, &[1]),
                ("key:any “Ｃｔｒｌ＋回车” track", &[1]),
                ("快捷键：Ｃｔｒｌ “Ctrl+Shift+Return” track", &[2]),
                ("track -“Ctrl+Enter”", &[2]),
                ("track －＂Ｃｔｒｌ＋Ｓｈｉｆｔ＋回车＂", &[1]),
                ("key:none “Ctrl+O”", &[]),
                ("save “Ctrl+S”", &[3]),
                ("save -“Ctrl+S”", &[4]),
                ("save -“Ctrl+Shift+S”", &[3]),
                ("“Ctrl+S” -save", &[]),
            ],
        );
    }

    #[test]
    fn bare_chords_combine_with_words_and_match_every_modifier() {
        check_both(
            &[
                ("Save draft", "保存", Some("Control+S")),
                ("Save copy", "另存为", Some("Shift+Ctrl+S")),
                ("Save remote", "远程保存", Some("Alt+Ctrl+S")),
                ("Queue track", "加入队列", Some("Ctrl+Return")),
                ("Zoom in", "放大", Some("Ctrl++")),
                ("C++ guide", "reference", None),
            ],
            &[
                ("save Ctrl+S", &[0]),
                ("Ctrl+S save", &[0]),
                ("save Ctrl+Shift+S", &[1]),
                ("save Shift+Control+S", &[1]),
                ("save Ctrl+Alt+S", &[2]),
                ("保存 Ｃｔｒｌ＋Ｓ", &[0]),
                ("key:Ctrl save Ctrl+S", &[0]),
                ("save Ctrl+S -draft", &[]),
                ("save Ctrl+S Ctrl+Shift+S", &[]),
                ("track Control+Enter", &[3]),
                ("track Ctrl+回车", &[3]),
                ("快捷键：有 track Ｃｔｒｌ＋回车", &[3]),
                ("zoom Ctrl++", &[4]),
                ("C++ guide", &[5]),
            ],
        );
    }

    #[test]
    fn bare_chords_still_find_literal_document_names_and_aliases() {
        check_both(
            &[
                ("Ctrl+S reference", "shortcuts", None),
                ("Keyboard guide", "Ctrl+S reference", None),
            ],
            &[
                ("Ctrl+S reference", &[0, 1]),
                ("reference Ctrl+S", &[0, 1]),
                ("key:none reference Ctrl+S", &[0, 1]),
                ("Ctrl+Shift+S reference", &[]),
            ],
        );
    }

    #[test]
    fn adding_a_plus_to_modifier_exclusions_does_not_restore_hidden_actions() {
        check_both(
            &[
                ("Open", "打开", Some("Ctrl+O")),
                ("Open network", "网络", Some("Ctrl+L")),
                ("Play", "播放", Some("Ctrl+P")),
                ("Inspect", "详情", Some("Shift+Control+I")),
                ("Save as", "另存为", Some("Ctrl+Shift+S")),
                ("Zoom out", "缩小", Some("Ctrl+-")),
                ("Zoom in", "放大", Some("Ctrl++")),
                ("Close", "关闭", Some("Alt+F4")),
            ],
            &[
                ("key:Ctrl -Ctrl", &[]),
                ("key:Ctrl -Ctrl+", &[]),
                (r#"key:Ctrl -"Ctrl+""#, &[]),
                ("快捷键：有 －“Ｃｔｒｌ＋”", &[7]),
                (r#"key:Ctrl+Shift -"Ctrl+Shift""#, &[]),
                (r#"key:Ctrl+Shift -"Shift+Ctrl+""#, &[]),
                ("“Ctrl+Shift”", &[3, 4]),
                ("“Ctrl+Control”", &[]),
                ("“Ctrl+” open", &[0, 1]),
                ("zoom -Ctrl+-", &[6]),
                ("zoom -Ctrl++", &[5]),
                ("key:Ctrl+Shift -Ctrl+S", &[3, 4]),
            ],
        );
    }

    #[test]
    fn quoted_literal_names_survive_and_incomplete_terms_clear_the_selection() {
        static ROWS: &[(&str, &str, Option<&str>)] = &[
            ("Review key:none", "ssh://host/a-b", Some("Ctrl+P")),
            ("-draft", "Review", None),
            ("a-b", "home/－ＡＢ", None),
        ];
        check_both(
            ROWS,
            &[
                ("key:any \"review key:none\"", &[0]),
                ("key:any “key:none”", &[0]),
                (r#""-draft""#, &[1]),
                ("ssh://host/a-b", &[0]),
                ("home/－ＡＢ", &[2]),
                ("“home/-ab”", &[]),
                ("key:any review key:none", &[]),
            ],
        );
        for bad in [
            "-",
            "－",
            "“",
            "”",
            "\"\"",
            "“ ”",
            "＂open",
            "--",
            "-－",
            "-key:",
            "－快捷键：",
            "review -",
            "review - draft",
            "review -\"\"",
            "review -“draft",
            "review -＂draft“",
            "key:Ctrl+P －",
            "key:any -”",
            "key:none “review",
            "\"review\"draft",
            "key:any -\"draft\"extra",
            "key:ctrl+ \"review\"",
        ] {
            check_both(ROWS, &[(bad, &[])]);
        }
        let long = format!("review{}-draft", " ".repeat(250));
        check_both(ROWS, &[(&long, &[])]);
    }

    #[test]
    fn surviving_words_keep_normal_and_fuzzy_ranking() {
        assert_eq!(matching(COMMANDS, "open -recent"), [1, 0]);
        assert_eq!(matching(COMMANDS, "“open” -recent"), [1, 0]);
        assert_eq!(matching(COMMANDS, "“play video”"), [2]);
        let rows = [
            ("Ctrl+P notes", "文档", None),
            ("Open preview", "预览", Some("Ctrl+P")),
            ("Open project", "项目", None),
        ];
        let find = |q: &str| matching_fuzzy(&rows, q, |x| *x);
        assert_eq!(find("Ctrl+P -draft"), [1, 0]);
        assert_eq!(find("Ctrl+P -预览"), [0]);
        assert_eq!(find("opn -项目"), [1]);
        assert_eq!(find("opn “preview”"), [1]);
        assert!(find("“opn” preview").is_empty());
        assert_eq!(find("-opn"), [0, 1, 2]);
    }

    #[test]
    fn short_and_long_labels_keep_unicode_case_and_fuzzy_span() {
        let mut scratch = [0; LABEL_BYTES];
        for label in [
            "Mixed 中英文",
            "İstanbul",
            "ΟΣ",
            "ǅuro",
            &"AB".repeat(LABEL_BYTES),
        ] {
            assert_eq!(folded(label, &mut scratch), label.to_lowercase());
        }
        assert_eq!(subsequence_score("abc", "a-b-c", ""), Some(116));
        assert_eq!(subsequence_score("abc", "a-b", "c"), Some(66));
        assert_eq!(subsequence_score("abc", "ignored", "a-b-c"), Some(66));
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
        let terms = lower
            .split_whitespace()
            .map(|text| Word {
                text,
                literal: None,
            })
            .collect::<Vec<_>>();
        score_terms(
            &terms,
            title,
            keywords,
            &ShortcutLabel::new(None),
            &[],
            false,
        )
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
