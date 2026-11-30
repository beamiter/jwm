//! Selection feedback derived from the committed directory listing.
mod calculation;

use self::calculation::{Calculation, Totals};
use crate::{Browser, Shared, row_model::FileRowModel};
use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::FileEntry;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::{Arc, Weak as WeakSnapshot},
};

const ROWS_PER_IDLE: usize = 1024;
type Snapshot = WeakSnapshot<Vec<FileEntry>>;

struct Completed {
    entries: Snapshot,
    selected: gtk::Bitset,
    totals: Totals,
}

#[derive(Default)]
struct Cache {
    completed: Option<Completed>,
    working: Option<(Snapshot, Calculation)>,
}

enum View {
    Empty,
    Working(u64),
    Ready(u64, Totals),
}

impl Cache {
    fn update(&mut self, entries: &Arc<Vec<FileEntry>>, selected: gtk::Bitset) -> View {
        if selected.is_empty() || selected.maximum() as usize >= entries.len() {
            *self = Self::default();
            return View::Empty;
        }
        let count = selected.size();
        let snapshot = Arc::downgrade(entries);
        let previous = self
            .completed
            .as_ref()
            .filter(|previous| previous.entries.ptr_eq(&snapshot));
        if let Some(previous) = previous
            && previous.selected.equals(&selected)
        {
            self.working = None;
            return View::Ready(count, previous.totals);
        }
        if self.working.as_ref().is_none_or(|(observed, work)| {
            !observed.ptr_eq(&snapshot) || !work.target().equals(&selected)
        }) {
            let previous = previous.map(|previous| (&previous.selected, previous.totals));
            self.working = Some((
                snapshot.clone(),
                Calculation::new(selected.clone(), previous),
            ));
        }
        let (_, work) = self
            .working
            .as_mut()
            .expect("selection calculation started");
        match work.step(entries, ROWS_PER_IDLE) {
            Ok(Some(totals)) => {
                self.completed = Some(Completed {
                    entries: snapshot,
                    // GTK can update its selection bitset in place.
                    selected: selected.copy(),
                    totals,
                });
                self.working = None;
                View::Ready(count, totals)
            }
            Ok(None) => View::Working(count),
            Err(()) => {
                *self = Self::default();
                View::Empty
            }
        }
    }
}

pub(super) fn new_label() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.set_widget_name("jwm-files-selection-summary");
    label.set_xalign(1.0);
    label.set_max_width_chars(44);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_visible(false);
    label
}

pub(super) fn hide(label: &gtk::Label) {
    label.set_visible(false);
    if !label.text().is_empty() {
        label.set_text("");
        label.set_tooltip_text(None);
    }
}

fn show(label: &gtk::Label, text: &str, tooltip: Option<&str>) {
    if label.text() != text {
        label.set_text(text);
    }
    if label.tooltip_text().as_deref() != tooltip {
        label.set_tooltip_text(tooltip);
    }
    label.set_visible(true);
}

fn show_totals(label: &gtk::Label, count: u64, totals: Totals) {
    let count = format!("已选 {count} 项");
    if totals.measured_files == 0 {
        let text = if totals.unknown_files == 0 {
            count
        } else {
            format!("{count} · {} 个普通文件大小未知", totals.unknown_files)
        };
        show(label, &text, None);
        return;
    }
    let size = u64::try_from(totals.known_bytes).map_or_else(
        |_| format!("{} 字节", totals.known_bytes),
        |bytes| glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS).into(),
    );
    let mut tooltip = format!("已列出的普通文件：{} 字节", totals.known_bytes);
    let text = if totals.unknown_files == 0 {
        format!("{count} · 普通文件 {size}")
    } else {
        tooltip.push_str(&format!("\n{} 个普通文件大小未知", totals.unknown_files));
        format!("{count} · 普通文件至少 {size}")
    };
    show(label, &text, Some(&tooltip));
}

struct Summary {
    label: glib::WeakRef<gtk::Label>,
    state: Weak<RefCell<Browser>>,
    selection: glib::WeakRef<gtk::MultiSelection>,
    model: glib::WeakRef<FileRowModel>,
    cache: RefCell<Cache>,
    scheduled: Cell<bool>,
}

impl Summary {
    fn data(&self) -> Option<(Arc<Vec<FileEntry>>, gtk::Bitset)> {
        let (state, selection, model) = (
            self.state.upgrade()?,
            self.selection.upgrade()?,
            self.model.upgrade()?,
        );
        let browser = state.borrow();
        if browser.pending.is_some()
            || browser.parent.is_none()
            || selection.model().as_ref() != Some(model.upcast_ref())
            || !model.represents(&browser.entries)
        {
            return None;
        }
        Some((browser.entries.clone(), selection.selection()))
    }

    fn refresh(&self) -> glib::ControlFlow {
        let Some(label) = self.label.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let view = if let Some((entries, selected)) = self.data() {
            self.cache.borrow_mut().update(&entries, selected)
        } else {
            self.cache.replace(Cache::default());
            View::Empty
        };
        match view {
            View::Working(count) => {
                show(&label, &format!("已选 {count} 项 · 正在统计大小…"), None);
                return glib::ControlFlow::Continue;
            }
            View::Ready(count, totals) => show_totals(&label, count, totals),
            View::Empty => hide(&label),
        }
        glib::ControlFlow::Break
    }

    fn queue(self: &Rc<Self>) {
        if self.scheduled.replace(true) {
            return;
        }
        let summary = Rc::downgrade(self);
        glib::idle_add_local(move || {
            let Some(summary) = summary.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let flow = summary.refresh();
            if flow == glib::ControlFlow::Break {
                summary.scheduled.set(false);
            }
            flow
        });
    }
}

pub(super) fn install(
    label: &gtk::Label,
    state: &Shared,
    selection: &gtk::MultiSelection,
    model: &FileRowModel,
    directory_status: &gtk::Label,
) {
    let summary = Rc::new(Summary {
        label: label.downgrade(),
        state: Rc::downgrade(state),
        selection: selection.downgrade(),
        model: model.downgrade(),
        cache: RefCell::new(Cache::default()),
        scheduled: Cell::new(false),
    });
    selection.connect_selection_changed({
        let summary = summary.clone();
        move |_, _, _| summary.queue()
    });
    model.connect_items_changed({
        let summary = summary.clone();
        move |_, _, _, _| summary.queue()
    });
    // A failed explicit scan can recover a still-committed selection
    // without changing the model or emitting a selection signal.
    directory_status.connect_label_notify(move |_| summary.queue());
}
