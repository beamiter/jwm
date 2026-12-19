//! Immutable, exact-ID presentation for the current window's tab switcher.
use crate::{
    path_query::PathQuery,
    tabs::{TabId, Tabs},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Presentation {
    pub(super) active: TabId,
    pub(super) entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) id: TabId,
    pub(super) label: String,
    pub(super) path: String,
    pub(super) pinned: bool,
    remote: bool,
}

enum TabFilter {
    Pinned(bool),
    Remote(bool),
    Current,
}

impl TabFilter {
    fn parse(term: &str) -> Option<Self> {
        let (key, value) = term.split_once([':', '：'])?;
        if !key.eq_ignore_ascii_case("is") && key != "状态" {
            return None;
        }
        match value.to_ascii_lowercase().as_str() {
            "pinned" | "固定" => Some(Self::Pinned(true)),
            "unpinned" | "未固定" => Some(Self::Pinned(false)),
            "remote" | "远程" => Some(Self::Remote(true)),
            "local" | "本地" => Some(Self::Remote(false)),
            "current" | "当前" => Some(Self::Current),
            _ => None,
        }
    }
}

impl Presentation {
    pub(super) fn from_tabs(tabs: &Tabs) -> Self {
        let labels = crate::tab_strip::describe_tabs(tabs.iter().map(|(id, path)| {
            (
                id,
                path,
                tabs.tab(id)
                    .and_then(|tab| tab.remote.as_ref())
                    .map(|remote| remote.location()),
            )
        }));
        let entries = labels
            .into_iter()
            .filter_map(
                |crate::tab_strip::TabLabel {
                     id,
                     title,
                     location,
                 }| {
                    let tab = tabs.tab(id)?;
                    Some(Entry {
                        id,
                        label: title,
                        path: location,
                        pinned: tab.pinned,
                        remote: tab.remote.is_some(),
                    })
                },
            )
            .collect();
        Self {
            active: tabs.active_id(),
            entries,
        }
    }

    /// Apply state filters to the same snapshot as the path and label.
    /// A leading "-- " keeps names such as "is:pinned" searchable.
    pub(super) fn filtered(&self, query: &str) -> Vec<&Entry> {
        let mut filters = Vec::new();
        let query = if let Some(literal) = query.trim_start().strip_prefix("-- ") {
            PathQuery::new(literal)
        } else {
            PathQuery::from_terms(query.split_whitespace().filter(|term| {
                if let Some(filter) = TabFilter::parse(term) {
                    filters.push(filter);
                    false
                } else {
                    true
                }
            }))
        };
        self.entries
            .iter()
            .filter(|entry| {
                filters.iter().all(|filter| match filter {
                    TabFilter::Pinned(pinned) => entry.pinned == *pinned,
                    TabFilter::Remote(remote) => entry.remote == *remote,
                    TabFilter::Current => entry.id == self.active,
                })
            })
            .filter(|entry| query.matches(&[&entry.label, &entry.path]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saved_session::SavedTabs;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf};

    fn presentation(paths: Vec<PathBuf>, pinned: usize, active: usize) -> Presentation {
        Presentation::from_tabs(
            &Tabs::from_saved(SavedTabs {
                paths,
                pinned,
                active,
            })
            .unwrap(),
        )
    }

    #[test]
    fn presentation_keeps_order_ids_pins_and_disambiguates_identical_names() {
        let data = presentation(
            ["/first/shared", "/second/shared", "/first/shared"]
                .map(PathBuf::from)
                .into(),
            1,
            2,
        );
        assert_eq!(data.entries.len(), 3);
        assert_eq!(data.active, data.entries[2].id);
        assert!(data.entries[0].pinned);
        assert!(!data.entries[1].pinned);
        let labels: std::collections::HashSet<_> =
            data.entries.iter().map(|entry| &entry.label).collect();
        assert_eq!(labels.len(), 3);
        let ids: Vec<_> = data
            .filtered("shared")
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(
            ids,
            data.entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
        );
        let matched = data.filtered("second shared");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].id, data.entries[1].id);
        assert_eq!(
            Presentation::from_tabs(
                &Tabs::from_saved(SavedTabs {
                    paths: ["/first/shared", "/second/shared", "/first/shared"]
                        .map(PathBuf::from)
                        .into(),
                    pinned: 1,
                    active: 2
                })
                .unwrap()
            ),
            data
        );
    }

    #[test]
    fn search_distinguishes_raw_bytes_literal_escapes_and_native_uri() {
        let raw = PathBuf::from(OsString::from_vec(b"/fixture/raw-\x80".to_vec()));
        let literal = PathBuf::from(r"/fixture/raw-\x80");
        let replacement = PathBuf::from("/fixture/raw-�");
        let data = presentation(vec![raw.clone(), literal, replacement], 0, 0);
        assert_eq!(data.entries[0].path, r"/fixture/raw-\x80");
        assert_eq!(data.entries[1].path, r"/fixture/raw-\\x80");
        assert_eq!(
            data.filtered(r"\x80")
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [data.entries[0].id]
        );
        assert_eq!(
            data.filtered(r"\\x80")
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            [data.entries[1].id]
        );
        let uri = crate::native_path::path_text(&raw).0;
        assert!(uri.starts_with("file://"));
        assert_eq!(data.filtered(&uri)[0].id, data.entries[0].id);
        assert_eq!(data.filtered("�")[0].id, data.entries[2].id);
        assert_eq!(data.filtered("file:///fixture").len(), 3);
        assert!(data.filtered("file://remote/fixture").is_empty());
    }

    #[test]
    fn search_casefolds_unicode_and_requires_all_terms_without_reordering() {
        let data = presentation(
            [
                "/资料/Straße/Σίσυφος",
                "/资料/STRASSE/other",
                "/elsewhere/ÉCOLE",
            ]
            .map(PathBuf::from)
            .into(),
            0,
            1,
        );
        assert_eq!(data.filtered("  strasse   资料 ").len(), 2);
        assert_eq!(data.filtered("STRASSE σίσυφοσ")[0].id, data.entries[0].id);
        assert_eq!(data.filtered("école")[0].id, data.entries[2].id);
        assert!(data.filtered("strasse école").is_empty());
        assert_eq!(data.filtered("\t  ").len(), 3);
    }

    #[test]
    fn tab_filters_use_live_metadata_and_distinguish_tabs_with_identical_paths() {
        let data = presentation(
            [
                "/work/is:remote",
                "/work/shared",
                "sftp://example.org/work/shared",
                "docker://test/work/shared",
                "/work/shared",
            ]
            .map(PathBuf::from)
            .into(),
            3,
            4,
        );
        let indices = |text: &str| {
            data.filtered(text)
                .iter()
                .map(|entry| data.entries.iter().position(|e| e.id == entry.id).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(indices("IS:PINNED work is:remote"), [2]);
        assert_eq!(indices("状态：远程 状态:未固定 shared"), [3]);
        assert_eq!(indices("状态：本地 shared"), [1, 4]);
        assert_eq!(indices("is:current is:unpinned"), [4]);
        assert_eq!(indices("file:///work/shared 状态：当前"), [4]);
        assert_eq!(indices("状态：固定 is：local"), [0, 1]);
        assert!(indices("is:local is:remote").is_empty());
        assert!(indices("is:unpinned is:pinned").is_empty());
        assert!(indices("is:local file://example.org/work").is_empty());
        assert_eq!(indices("-- is:remote"), [0]);
    }
}
