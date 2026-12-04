//! The committed tab and filesystem view that a context menu may act on.
use crate::{Browser, TabId, device_release, row_model::FileRowModel};
use jwm_file_core::{DirectoryHandle, FileEntry};
use std::sync::{Arc, Weak};

pub(super) struct Scope {
    tab: TabId,
    scan_epoch: u64,
    entries: Weak<Vec<FileEntry>>,
    parent: Weak<DirectoryHandle>,
}

impl Scope {
    pub(super) fn observe(browser: &Browser, model: &FileRowModel) -> Option<Self> {
        let parent = browser.parent.as_ref()?;
        if browser.pending.is_some()
            || browser.dialog_open
            || browser.in_knowledge()
            || device_release::is_preparing(browser.path())
            || !model.represents(&browser.entries)
        {
            return None;
        }
        Some(Self {
            tab: browser.tabs.active_id(),
            scan_epoch: browser.comparison_scan_epoch,
            entries: Arc::downgrade(&browser.entries),
            parent: Arc::downgrade(parent),
        })
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        self.tab == other.tab
            && self.scan_epoch == other.scan_epoch
            && self.entries.ptr_eq(&other.entries)
            && self.parent.ptr_eq(&other.parent)
    }
}
