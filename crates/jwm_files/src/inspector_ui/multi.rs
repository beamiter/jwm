//! Inspect only committed row metadata. Large selections yield between GTK idle turns.
use super::{Inspector, add_meta_row, format_bytes};
use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::{FileEntry, FileKind};
use std::{rc::Rc, sync::Arc};

const ROWS_PER_IDLE: usize = 1024;
const WORKING: &str = "正在统计选区…";

#[derive(Default)]
struct Totals {
    files: u64,
    folders: u64,
    links: u64,
    other: u64,
    unknown: u64,
    // At most u32::MAX rows, each carrying at most u64::MAX bytes.
    bytes: u128,
}

impl Totals {
    fn add(&mut self, kind: FileKind, bytes: Option<u64>) {
        match kind {
            FileKind::Regular => {
                self.files += 1;
                if let Some(size) = bytes {
                    self.bytes += u128::from(size);
                } else {
                    self.unknown += 1;
                }
            }
            FileKind::Directory => self.folders += 1,
            FileKind::Symlink => self.links += 1,
            FileKind::Other => self.other += 1,
        }
    }

    fn kinds(&self) -> String {
        [
            (self.files, "文件"),
            (self.folders, "文件夹"),
            (self.links, "链接"),
            (self.other, "特殊文件"),
        ]
        .into_iter()
        .filter(|(count, _)| *count != 0)
        .map(|(count, label)| format!("{count} 个{label}"))
        .collect::<Vec<_>>()
        .join(" · ")
    }

    fn size(&self) -> Option<String> {
        if self.files == 0 {
            return None;
        }
        if self.unknown != 0 && self.bytes == 0 {
            return Some(format!("{} 个文件大小未知", self.unknown));
        }
        let known = match u64::try_from(self.bytes) {
            Ok(bytes) => format!("{}（{bytes} 字节）", format_bytes(bytes)),
            Err(_) => format!("{} 字节", self.bytes),
        };
        Some(if self.unknown == 0 {
            known
        } else {
            format!("至少 {known} · {} 个文件大小未知", self.unknown)
        })
    }

    fn show(&self, inspector: &Inspector) {
        inspector.subtitle.set_text(&self.kinds());
        if let Some(size) = self.size() {
            add_meta_row(&inspector.meta_rows, "文件总大小", &size, false);
        }
    }
}

impl Inspector {
    pub(super) fn summarize_selection(
        self: &Rc<Self>,
        entries: &Arc<Vec<FileEntry>>,
        selected: &gtk::Bitset,
        generation: u64,
    ) {
        if selected.maximum() as usize >= entries.len() {
            self.subtitle.set_text("选区已变化，请重新选择。");
            return;
        }
        let mut totals = Totals::default();
        if selected.size() <= ROWS_PER_IDLE as u64 {
            for row in crate::selection::positions(selected) {
                let entry = &entries[row as usize];
                totals.add(entry.kind, entry.bytes);
            }
            totals.show(self);
            return;
        }

        self.subtitle.set_text(WORKING);
        let weak = Rc::downgrade(self);
        let entries = Arc::downgrade(entries);
        // GTK may mutate the selection in place. Keep a private compressed
        // bitset and resume at the next row without walking earlier positions.
        let selected = selected.copy();
        let last = selected.maximum();
        let mut next = 0;
        glib::idle_add_local(move || {
            let Some(inspector) = weak.upgrade().filter(|inspector| {
                inspector.visible.get() && inspector.generation.get() == generation
            }) else {
                return glib::ControlFlow::Break;
            };
            let Some(entries) = entries.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let Some((rest, first)) = gtk::BitsetIter::init_at(&selected, next) else {
                return glib::ControlFlow::Break;
            };
            for row in std::iter::once(first).chain(rest).take(ROWS_PER_IDLE) {
                let entry = &entries[row as usize];
                totals.add(entry.kind, entry.bytes);
                next = row + 1;
            }
            if next <= last {
                return glib::ControlFlow::Continue;
            }
            if inspector.selection.selection().equals(&selected)
                && inspector
                    .selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()
                    .is_some_and(|model| model.represents(&entries))
            {
                totals.show(&inspector);
            }
            glib::ControlFlow::Break
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_exclude_non_files_and_distinguish_unknown_from_zero() {
        let mut totals = Totals::default();
        totals.add(FileKind::Directory, Some(4096));
        totals.add(FileKind::Symlink, Some(30));
        totals.add(FileKind::Other, None);
        assert!(totals.size().is_none());
        totals.add(FileKind::Regular, None);
        assert_eq!(totals.size().as_deref(), Some("1 个文件大小未知"));
        totals.add(FileKind::Regular, Some(7));
        let partial = totals.size().unwrap();
        assert!(partial.starts_with("至少 "));
        assert!(partial.contains("（7 字节）"));
        assert!(partial.contains("1 个文件大小未知"));
        assert_eq!(
            totals.kinds(),
            "2 个文件 · 1 个文件夹 · 1 个链接 · 1 个特殊文件"
        );

        let mut zero = Totals::default();
        zero.add(FileKind::Regular, Some(0));
        assert!(zero.size().unwrap().ends_with("（0 字节）"));
    }

    #[test]
    fn aggregate_above_u64_keeps_full_precision_and_unknown_count() {
        let mut totals = Totals::default();
        totals.add(FileKind::Regular, Some(u64::MAX));
        totals.add(FileKind::Regular, Some(1));
        assert_eq!(totals.size().as_deref(), Some("18446744073709551616 字节"));
        totals.add(FileKind::Regular, None);
        assert_eq!(
            totals.size().as_deref(),
            Some("至少 18446744073709551616 字节 · 1 个文件大小未知")
        );
    }
}
