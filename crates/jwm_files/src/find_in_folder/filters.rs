//! Combine the current folder's listed metadata with a snapshot of local tags.
use super::{KindFilter, SparseNames};
use crate::file_tags::{self, TagColor, TagSnapshot};
use gtk4::{self as gtk, prelude::*};
use jwm_file_core::{Cancellation, FileEntry, FileKind, ListError, Location};
use jwm_file_index::{SearchFilter, SearchKind};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

const MIB: u64 = 1 << 20;
const DAY: Duration = Duration::from_secs(86_400);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Size {
    #[default]
    Any,
    Empty,
    BelowMiB,
    Small,
    Medium,
    Large,
    GiB,
}

const SIZES: &[(Size, &str)] = &[
    (Size::Any, "不限大小"),
    (Size::Empty, "空文件"),
    (Size::BelowMiB, "小于 1 MiB"),
    (Size::Small, "1 至不足 10 MiB"),
    (Size::Medium, "10 至不足 100 MiB"),
    (Size::Large, "至少 100 MiB"),
    (Size::GiB, "至少 1 GiB"),
];

impl Size {
    fn matches(self, bytes: Option<u64>) -> bool {
        if self == Self::Any {
            return true;
        }
        let Some(n) = bytes else {
            return false;
        };
        match self {
            Self::Any => true,
            Self::Empty => n == 0,
            Self::BelowMiB => n < MIB,
            Self::Small => (MIB..10 * MIB).contains(&n),
            Self::Medium => (10 * MIB..100 * MIB).contains(&n),
            Self::Large => n >= 100 * MIB,
            Self::GiB => n >= 1024 * MIB,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Age {
    #[default]
    Any,
    Within(u32),
    Older(u32),
}

const AGES: &[(Age, &str)] = &[
    (Age::Any, "不限时间"),
    (Age::Within(1), "最近 24 小时"),
    (Age::Within(7), "最近 7 天"),
    (Age::Within(30), "最近 30 天"),
    (Age::Older(30), "超过 30 天"),
    (Age::Older(365), "超过 365 天"),
];

impl Age {
    fn matches(self, modified: Option<SystemTime>, now: SystemTime) -> bool {
        let age = modified.and_then(|time| now.duration_since(time).ok());
        match self {
            Self::Any => true,
            Self::Within(days) => age.is_some_and(|age| age <= DAY * days),
            Self::Older(days) => age.is_some_and(|age| age > DAY * days),
        }
    }
}

pub(crate) struct Controls {
    pub toggle: gtk::ToggleButton,
    pub fields: [gtk::DropDown; 3],
}

impl Controls {
    pub fn new(wrapper: &gtk::Box) -> Self {
        Self::with_prefix(wrapper, "jwm-files-filter")
    }

    pub fn with_prefix(wrapper: &gtk::Box, prefix: &str) -> Self {
        let toggle = gtk::ToggleButton::with_label("更多条件");
        toggle.set_widget_name(&format!("{prefix}-more"));
        toggle.add_css_class("jwm-filter-chip");
        toggle.set_tooltip_text(Some("按文件大小、修改时间和颜色标签组合筛选"));
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        toggle
            .bind_property("active", &row, "visible")
            .sync_create()
            .build();
        let field = |key: &str, title: &str, values: &[&str]| {
            let label = gtk::Label::new(Some(title));
            label.add_css_class("dim-label");
            let field = gtk::DropDown::from_strings(values);
            field.set_widget_name(&format!("{prefix}-{key}"));
            crate::browser_chrome::accessible_text(&field, title, None);
            row.append(&label);
            row.append(&field);
            field
        };
        let mut colors = vec!["不限标签"];
        colors.extend(TagColor::ALL.map(TagColor::label));
        let fields = [
            field(
                "size",
                "大小",
                &SIZES.iter().map(|(_, label)| *label).collect::<Vec<_>>(),
            ),
            field(
                "modified",
                "修改时间",
                &AGES.iter().map(|(_, label)| *label).collect::<Vec<_>>(),
            ),
            field("tag", "标签", &colors),
        ];
        fields[0].set_tooltip_text(Some("大小条件仅匹配已知大小的普通文件"));
        wrapper.append(&row);
        Self { toggle, fields }
    }

    // Keep the actual dropdowns as the single source of truth. Removing one
    // condition follows exactly the same path as selecting its first item.
    pub(super) fn summary(&self, entry: &gtk::SearchEntry) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        let caption = gtk::Label::new(Some("条件："));
        caption.add_css_class("dim-label");
        row.append(&caption);
        let fields = [("size", "大小"), ("modified", "修改时间"), ("tag", "标签")];
        for (field, (key, title)) in self.fields.iter().zip(fields) {
            let button = gtk::Button::new();
            button.set_widget_name(&format!("jwm-files-filter-remove-{key}"));
            button.add_css_class("jwm-filter-remove");
            button.set_visible(false);
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 7);
            let text = gtk::Label::new(None);
            text.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let close = gtk::Image::from_icon_name("window-close-symbolic");
            close.set_pixel_size(12);
            content.append(&text);
            content.append(&close);
            button.set_child(Some(&content));
            row.append(&button);
            let input = entry.downgrade();
            let target = field.downgrade();
            button.connect_clicked(move |_| {
                if let Some(field) = target.upgrade() {
                    field.set_selected(0);
                }
                if let Some(entry) = input.upgrade() {
                    entry.grab_focus();
                    entry.set_position(-1);
                }
            });
            field.connect_selected_notify(move |field| {
                let selected = field.selected_item().and_downcast::<gtk::StringObject>();
                if let Some(value) = selected.filter(|_| field.selected() != 0) {
                    let value = value.string();
                    text.set_text(&format!("{title} · {value}"));
                    let action = format!("移除{title}条件“{value}”");
                    button.set_tooltip_text(Some(&action));
                    crate::browser_chrome::accessible_text(&button, &action, None);
                    button.set_visible(true);
                } else {
                    button.set_visible(false);
                }
            });
        }
        row.set_visible(false);
        row
    }

    pub fn sync(&self) {
        let active = self
            .fields
            .iter()
            .filter(|field| field.selected() != 0)
            .count();
        if active == 0 {
            self.toggle.set_label("更多条件");
        } else {
            self.toggle.set_label(&format!("更多条件 · {active}"));
        }
    }

    pub fn clear(&self) {
        for field in &self.fields {
            field.set_selected(0);
        }
        self.sync();
    }

    pub fn set(&self, filter: Filter) {
        let size = SIZES
            .iter()
            .position(|&(v, _)| v == filter.size)
            .unwrap_or_default();
        let age = AGES
            .iter()
            .position(|&(v, _)| v == filter.age)
            .unwrap_or_default();
        let tag = TagColor::ALL
            .iter()
            .position(|&v| Some(v) == filter.tag)
            .map_or(0, |i| i + 1);
        for (field, value) in self.fields.iter().zip([size, age, tag]) {
            field.set_selected(value as u32);
        }
        self.sync();
    }

    pub fn read(&self, kind: KindFilter) -> Filter {
        let [size, age, tag] = self
            .fields
            .each_ref()
            .map(|field| field.selected() as usize);
        Filter {
            kind,
            size: SIZES.get(size).map(|p| p.0).unwrap_or_default(),
            age: AGES.get(age).map(|p| p.0).unwrap_or_default(),
            tag: tag
                .checked_sub(1)
                .and_then(|i| TagColor::ALL.get(i).copied()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Filter {
    pub(crate) kind: KindFilter,
    size: Size,
    age: Age,
    tag: Option<TagColor>,
}

impl Filter {
    pub fn uses_tags(self) -> bool {
        self.kind == KindFilter::Tagged || self.tag.is_some()
    }

    pub fn has_extra(self) -> bool {
        self.size != Size::Any || self.age != Age::Any || self.tag.is_some()
    }

    // Restrict the native kind in SQL. The remaining conditions share the
    // folder predicates and never stat a path or follow a link at query time.
    pub fn for_index(self, root: &Path) -> SearchFilter {
        let kind = match self.kind {
            KindFilter::All | KindFilter::Tagged => SearchKind::Any,
            KindFilter::Folders => SearchKind::Directory,
            _ => SearchKind::Regular,
        };
        let extension = !matches!(
            self.kind,
            KindFilter::All | KindFilter::Tagged | KindFilter::Folders | KindFilter::Regular
        );
        if !self.has_extra() && !self.uses_tags() && !extension {
            return kind.into();
        }
        let criteria = self.snapshot();
        let root = root.to_owned();
        SearchFilter::matching(kind, move |relative, bytes, modified| {
            self.size.matches(bytes)
                && self.age.matches(modified, criteria.now)
                && (!extension || self.kind.matches_name(relative, FileKind::Regular))
                && criteria
                    .tags
                    .as_ref()
                    .is_none_or(|tags| tags.matches(&root.join(relative), self.tag))
        })
    }

    pub(super) fn snapshot(self) -> Criteria {
        Criteria {
            filter: self,
            tags: self.uses_tags().then(file_tags::tag_snapshot),
            now: SystemTime::now(),
        }
    }
}

pub(super) struct Criteria {
    filter: Filter,
    tags: Option<TagSnapshot>,
    now: SystemTime,
}

impl Criteria {
    fn matches(&self, entry: &FileEntry) -> bool {
        let filter = self.filter;
        filter
            .size
            .matches(entry.bytes.filter(|_| entry.kind == FileKind::Regular))
            && filter.age.matches(entry.modified, self.now)
            && filter.kind.matches(entry)
            && self.tags.as_ref().is_none_or(|tags| {
                let Location::Local(path) = &entry.location;
                tags.matches(path, filter.tag)
            })
    }

    // Row indices always refer to the full sorted snapshot, even after several
    // filter edits. A result containing every row can reuse the whole listing.
    pub fn project(
        &self,
        source: &Arc<Vec<FileEntry>>,
        candidates: Option<Vec<usize>>,
        cancel: &Cancellation,
    ) -> Result<Projection, ListError> {
        // Count the name query before intersecting with metadata. No query
        // means we cannot offer a narrower alternative to clearing everything.
        let name_matches = candidates.as_ref().map_or(0, Vec::len);
        let mut rows = Vec::new();
        let mut check = |i: usize, row: usize| -> Result<(), ListError> {
            if i.is_multiple_of(128) {
                cancel.check()?;
            }
            if self.matches(&source[row]) {
                rows.push(row);
            }
            Ok(())
        };
        let sparse_names = match candidates {
            // A dense, name-only result already is the finished projection.
            // Transfer its positions directly instead of allocating and
            // populating a second directory-sized vector.
            Some(candidates)
                if self.filter == Filter::default()
                    && !SparseNames::eligible(source.len(), candidates.len()) =>
            {
                rows = candidates;
                None
            }
            Some(candidates) => {
                for (i, &row) in candidates.iter().enumerate() {
                    check(i, row)?;
                }
                SparseNames::new(source, candidates)
            }
            None => {
                for i in 0..source.len() {
                    check(i, i)?;
                }
                None
            }
        };
        cancel.check()?;
        let entries = if rows.len() == source.len() {
            source.clone()
        } else {
            let mut entries = Vec::with_capacity(rows.len());
            for chunk in rows.chunks(128) {
                cancel.check()?;
                entries.extend(chunk.iter().map(|&row| source[row].clone()));
            }
            Arc::new(entries)
        };
        cancel.check()?;
        Ok(Projection {
            entries,
            rows,
            name_matches,
            sparse_names,
        })
    }
}

pub(super) struct Projection {
    pub name_matches: usize,
    pub sparse_names: Option<SparseNames>,
    pub entries: Arc<Vec<FileEntry>>,
    pub rows: Vec<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(bytes: Option<u64>) -> FileEntry {
        FileEntry {
            location: Location::Local("note.md".into()),
            name: "note.md".into(),
            kind: FileKind::Regular,
            bytes,
            modified: None,
            identity: None,
        }
    }

    #[test]
    fn size_and_age_respect_boundaries_and_missing_metadata() {
        assert!(Size::Empty.matches(Some(0)));
        for (limit, lower, upper) in [
            (MIB, Size::BelowMiB, Size::Small),
            (10 * MIB, Size::Small, Size::Medium),
            (100 * MIB, Size::Medium, Size::Large),
        ] {
            assert!(lower.matches(Some(limit - 1)));
            assert!(!lower.matches(Some(limit)));
            assert!(upper.matches(Some(limit)));
        }
        let mut large = file(Some(1024 * MIB));
        assert!(Size::GiB.matches(large.bytes));
        large.kind = FileKind::Directory;
        assert!(
            !Filter {
                size: Size::GiB,
                ..Default::default()
            }
            .snapshot()
            .matches(&large)
        );
        assert!(!Size::Empty.matches(None));
        let now = SystemTime::UNIX_EPOCH + 365 * DAY;
        let boundary = now - 30 * DAY;
        assert!(Age::Within(30).matches(Some(boundary), now));
        assert!(!Age::Older(30).matches(Some(boundary), now));
        assert!(Age::Older(30).matches(Some(boundary - Duration::from_secs(1)), now));
        assert!(!Age::Within(1).matches(Some(now + DAY), now));
        assert!(!Age::Within(1).matches(None, now));
        assert!(Age::Any.matches(None, now));
    }

    #[test]
    fn projection_keeps_source_order_and_cancels_without_partial_results() {
        let source = Arc::new(vec![file(Some(0)), file(Some(MIB)), file(Some(0))]);
        let all = Filter::default().snapshot();
        let cancel = Cancellation::default();
        let full = all.project(&source, None, &cancel).unwrap();
        assert!(Arc::ptr_eq(&full.entries, &source));
        let names = vec![0, 1, 2];
        let storage = names.as_ptr();
        let dense = all.project(&source, Some(names), &cancel).unwrap();
        assert!(Arc::ptr_eq(&dense.entries, &source));
        assert_eq!(dense.rows.as_ptr(), storage);
        assert!(dense.sparse_names.is_none());
        let empty = Filter {
            size: Size::Empty,
            ..Filter::default()
        }
        .snapshot();
        assert_eq!(empty.project(&source, None, &cancel).unwrap().rows, [0, 2]);
        assert_eq!(
            empty
                .project(&source, Some(vec![1, 2]), &cancel)
                .unwrap()
                .rows,
            [2]
        );
        cancel.cancel();
        assert!(matches!(
            all.project(&source, None, &cancel),
            Err(ListError::Cancelled)
        ));
    }
}
