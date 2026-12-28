//! Run with --release. Compare the same executable source on both revisions.
use jwm_content_core::commands::{Command, matching, matching_fuzzy};
use std::{hint::black_box, time::Instant};

fn main() {
    let repetitions = std::env::args()
        .nth(1)
        .map(|value| value.parse::<u32>().expect("positive repetition count"))
        .unwrap_or(100);
    assert!(repetitions > 0);
    let shortcuts = [
        Some("Shift+Control+Return"),
        Some("Control+Enter"),
        Some("Ctrl+Alt+S"),
        Some("Ctrl+O"),
        Some("Ctrl+Shift+Enter"),
        None,
        Some("Ctrl+P"),
        Some("Space"),
    ];
    let catalog: Vec<_> = (0..3072)
        .map(|index| Command {
            id: (),
            title: "Queue track",
            keywords: &["music video 播放"][..],
            shortcut: shortcuts[index % shortcuts.len()],
        })
        .collect();
    for (query, selected) in [
        ("track", false),
        ("key:any", false),
        ("key:Ctrl track Ctrl+Shift+Enter -Ctrl+Alt+S -Ctrl+O", true),
        (r#"key:any "Ctrl" "Shift" track -"Alt""#, true),
        ("“播放” Ｃｔｒｌ＋Ｓｈｉｆｔ＋回车 -Ctrl+Alt+S", true),
    ] {
        let expected: Vec<_> = (0..catalog.len())
            .filter(|index| {
                if selected {
                    matches!(index % shortcuts.len(), 0 | 4)
                } else {
                    query != "key:any" || shortcuts[index % shortcuts.len()].is_some()
                }
            })
            .collect();
        for fuzzy in [false, true] {
            let search = || {
                if fuzzy {
                    matching_fuzzy(black_box(&catalog), black_box(query), |item| {
                        (item.title, item.keywords[0], item.shortcut)
                    })
                } else {
                    matching(black_box(&catalog), black_box(query))
                }
            };
            assert_eq!(search(), expected, "query={query:?}, fuzzy={fuzzy}");
            let start = Instant::now();
            for _ in 0..repetitions {
                black_box(search());
            }
            let elapsed = start.elapsed();
            println!(
                "fuzzy={fuzzy} rows={} hits={} repetitions={repetitions} ns_per_search={} query={query:?}",
                catalog.len(),
                expected.len(),
                elapsed.as_nanos() / u128::from(repetitions),
            );
        }
    }
}
