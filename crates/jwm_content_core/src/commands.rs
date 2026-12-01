//! Shared search ordering for the native applications' typed command catalogs.

#[derive(Clone, Copy, Debug)]
pub struct Command<Id> {
    pub id: Id,
    pub title: &'static str,
    pub keywords: &'static [&'static str],
    pub shortcut: Option<&'static str>,
}

/// Return catalog indices, ordered by exact title, exact alternate name or
/// shortcut, title prefix, then word matches. Catalog order breaks ties.
pub fn matching<Id>(commands: &[Command<Id>], query: &str) -> Vec<usize> {
    const MAX_QUERY_CHARS: usize = 256;
    let query: String = query
        .trim()
        .chars()
        .take(MAX_QUERY_CHARS)
        .flat_map(char::to_lowercase)
        .collect();
    if query.is_empty() {
        return (0..commands.len()).collect();
    }
    let words: Vec<_> = query.split_whitespace().collect();
    let mut ranked = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        let title = command.title.to_lowercase();
        let alternatives: Vec<_> = command
            .keywords
            .iter()
            .copied()
            .chain(command.shortcut)
            .map(str::to_lowercase)
            .collect();
        let rank = if title == query {
            (0, 0)
        } else if alternatives.contains(&query) {
            (1, 0)
        } else if title.starts_with(&query) {
            (2, 0)
        } else {
            let cost = words.iter().try_fold(0, |total, word| {
                let position = std::iter::once(&title)
                    .chain(&alternatives)
                    .enumerate()
                    .filter_map(|(field, value)| {
                        word_cost(value, word).map(|cost| cost + usize::from(field != 0))
                    })
                    .min()?;
                Some(total + position)
            });
            let Some(cost) = cost else { continue };
            (3, cost)
        };
        ranked.push((rank, index));
    }
    ranked.sort_unstable();
    ranked.into_iter().map(|(_, index)| index).collect()
}

fn word_cost(label: &str, word: &str) -> Option<usize> {
    if label
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| token.starts_with(word))
    {
        Some(0)
    } else if label.contains(word) {
        Some(2)
    } else {
        None
    }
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
}
