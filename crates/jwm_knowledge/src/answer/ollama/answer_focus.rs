use std::ops::Range;

use super::quote_offset;

pub(super) fn range(question: &str, quote: &str) -> Option<Range<usize>> {
    let lower = question.to_ascii_lowercase();
    let words = lower
        .split(|ch: char| !ch.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let value = match words.as_slice() {
        ["how", "many", noun]
        | [
            "how",
            "many",
            noun,
            "are" | "were",
            "included" | "counted" | "used",
        ]
        | [
            "how",
            "many",
            noun,
            "are" | "were",
            "in",
            "the",
            "dataset" | "sample",
        ]
        | [
            "how",
            "many",
            noun,
            "do" | "did",
            "they",
            "use" | "count" | "include",
        ]
        | ["how", "many", noun, "do" | "did", "they", "look", "at"] => {
            count_from_enumeration(quote.trim(), noun)?
        }
        [
            "what" | "which",
            "dataset" | "datasets" | "corpus" | "model" | "models" | "algorithm" | "algorithms"
            | "metric" | "metrics",
            remainder @ ..,
        ] if remainder.iter().any(|word| matches!(*word, "use" | "used")) => {
            // Remove only the reporting phrase and keep every answer word,
            // including trailing version, provenance and dataset qualifiers.
            let quote = quote.trim();
            let prefix = ["we used ", "we use "]
                .into_iter()
                .find(|prefix| starts_ascii(quote, prefix))?;
            quote.get(prefix.len()..)?.trim_start()
        }
        _ => return None,
    };
    let range = quote_offset(quote, value)?;
    (range.len() < quote.len() && !value.is_empty()).then_some(range)
}

fn count_from_enumeration<'a>(quote: &'a str, noun: &str) -> Option<&'a str> {
    // Only parse unqualified enumerations of integer counts. A conditional
    // introduction, a modifier, a mismatch or a repeated count keeps context.
    let prefix = [
        "the resulting dataset consists of",
        "the dataset consists of",
        "the dataset contains",
        "the sample contains",
        "there are",
    ]
    .into_iter()
    .find(|prefix| starts_ascii(quote, prefix))?;
    let remainder = quote.get(prefix.len()..)?;
    if !remainder.starts_with(char::is_whitespace) {
        return None;
    }
    let mut rest = remainder.trim_start().strip_suffix('.')?.trim_end();
    let mut answer = None;
    let mut final_item = false;
    loop {
        let amount_end = rest.find(char::is_whitespace)?;
        if !is_integer(&rest[..amount_end]) {
            return None;
        }
        let label = rest[amount_end..].trim_start();
        let label_end = label
            .find(|ch: char| !ch.is_ascii_alphabetic())
            .unwrap_or(label.len());
        if label_end == 0 {
            return None;
        }
        let tail = label[label_end..].trim_start();
        if label[..label_end].eq_ignore_ascii_case(noun) {
            let item_end = rest.len() - label.len() + label_end;
            if answer.replace(&rest[..item_end]).is_some() {
                return None;
            }
        }
        if tail.is_empty() {
            return answer;
        }
        if final_item {
            return None;
        }
        let after_comma = tail.strip_prefix(',');
        let next = after_comma.unwrap_or(tail).trim_start();
        if starts_ascii(next, "and ") {
            final_item = true;
            rest = next["and ".len()..].trim_start();
        } else {
            after_comma?;
            rest = next;
        }
    }
}

fn starts_ascii(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn is_integer(s: &str) -> bool {
    let mut groups = s.split(',');
    let first = groups.next().unwrap_or("");
    !first.is_empty()
        && first.bytes().all(|b| b.is_ascii_digit())
        && (!s.contains(',') || first.len() <= 3)
        && groups.all(|group| group.len() == 3 && group.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focus<'a>(question: &str, quote: &'a str) -> Option<&'a str> {
        quote.get(range(question, quote)?)
    }

    #[test]
    fn extracts_one_scoped_count_without_rewording() {
        let quote =
            "The resulting dataset consists of\n22,880 users, 41,094 blogs, and 561,003 posts.";
        assert_eq!(
            focus("How many users are included?", quote),
            Some("22,880 users")
        );
        assert_eq!(focus("How many posts?", quote), Some("561,003 posts"));
        assert_eq!(focus("How many users and posts?", quote), None);
        assert_eq!(focus("How many users are in each split?", quote), None);
        assert_eq!(focus("How many users are in group A?", quote), None);
        assert_eq!(
            focus(
                "How many files?",
                "There are 18\u{a0}files and 2 directories."
            ),
            Some("18\u{a0}files"),
        );
    }

    #[test]
    fn refuses_counts_with_conditions_or_multiple_readings() {
        for quote in [
            "The dataset contains 18 users in the test split.",
            "The dataset contains 18 users and 10 users.",
            "The dataset contains about 18 users.",
            "The dataset contains 18–23 users.",
            "The dataset contains 18 signed-in users.",
            "At the start there are 18 users.",
            "The dataset contains 18 users, but 2 were excluded.",
            "The dataset contains 18,0 users.",
            "The dataset contains 18 users and 2 groups in each fold.",
            "The dataset contains 18 articles.",
        ] {
            assert_eq!(
                focus("How many users were included?", quote),
                None,
                "{quote}"
            );
        }
    }

    #[test]
    fn removes_only_reporting_words_from_an_entity_answer() {
        let quote = "We used the Étude-8 dataset without stop words\nfrom the 2019 release.";
        assert_eq!(
            focus("Which dataset has been used?", quote),
            Some("the Étude-8 dataset without stop words\nfrom the 2019 release.")
        );
        assert_eq!(
            focus(
                "Which algorithm performed best?",
                "nDCG@10 = 0.0972 for HY B Best"
            ),
            None
        );
        assert_eq!(focus("What did they write?", quote), None);
    }
}
