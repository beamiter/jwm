//! Open the receiving window before removing the exact source tab.
use crate::{
    Browser, Shared, WINDOW_LIMIT, browser_window_count, copy_ui, device_release,
    listing_preview::ScrollOffsets,
    tabs::{TabId, Tabs},
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    DirectoryHandle, FileIdentity, FilesViewPreferences, ObservedListedDirectory, ScanId,
};
use std::{cell::Cell, path::PathBuf, rc::Rc, sync::Arc};

pub(super) const DIRECTORY_CHANGED: &str = "目录已变化或不可访问，未移到新窗口。";
pub(super) const SCAN_UNAVAILABLE: &str = "无法启动目录读取，未移到新窗口。";
const SOURCE_CHANGED: &str = "标签页状态已变化，未移到新窗口。";

type Completion = Box<dyn FnOnce(Result<(), &'static str>) -> bool>;

pub(super) struct Transfer {
    pub(super) view: FilesViewPreferences,
    pub(super) show_hidden: bool,
    pub(super) parent: Option<Arc<DirectoryHandle>>,
    expected_directory: Option<FileIdentity>,
    completion: Option<Completion>,
}

impl Transfer {
    pub(super) fn matches_directory(&self, parent: Option<&DirectoryHandle>) -> bool {
        parent.is_some_and(|parent| {
            self.expected_directory
                .is_none_or(|expected| parent.identity() == expected)
        })
    }

    pub(super) fn finish(mut self, result: Result<(), &'static str>) -> bool {
        self.completion
            .take()
            .is_some_and(|complete| complete(result))
    }

    pub(super) fn present_when_ready(
        self,
        window: &gtk::ApplicationWindow,
        state: &Shared,
        scan: ScanId,
    ) {
        let (window, state) = (window.downgrade(), Rc::downgrade(state));
        glib::idle_add_local_once(move || {
            let Some(window) = window
                .upgrade()
                .filter(|window| window.application().is_some())
            else {
                return;
            };
            let ready = state.upgrade().is_some_and(|state| {
                let browser = state.borrow();
                browser.active_scan == Some(scan)
                    && browser.pending.is_none()
                    && self.matches_directory(browser.parent.as_deref())
                    && !device_release::is_preparing(browser.path())
            });
            if self.finish(ready.then_some(()).ok_or(DIRECTORY_CHANGED)) {
                window.present();
            } else {
                window.destroy();
            }
        });
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if let Some(complete) = self.completion.take() {
            complete(Err(SOURCE_CHANGED));
        }
    }
}

struct Source {
    id: TabId,
    path: PathBuf,
    finder: crate::find_in_folder::TabState,
    navigation_revision: u64,
    first_open: Option<ObservedListedDirectory>,
    active: TabId,
    order: Vec<TabId>,
    pinned: usize,
    scan_epoch: u64,
    displayed_view: Option<DisplayedView>,
}

struct DisplayedView {
    selection_epoch: u64,
    offsets: ScrollOffsets,
    icons: bool,
    details: bool,
}

impl Source {
    fn is_current(&self, browser: &Browser, window: &gtk::ApplicationWindow, icons: bool) -> bool {
        browser.pending.is_none()
            && !browser.dialog_open
            && browser.tabs.active_id() == self.active
            && browser.tabs.pinned_count() == self.pinned
            && browser.comparison_scan_epoch == self.scan_epoch
            && browser
                .tabs
                .iter()
                .map(|(id, _)| id)
                .eq(self.order.iter().copied())
            && browser.tabs.tab(self.id).is_some_and(|tab| {
                tab.path == self.path
                    && tab.finder == self.finder
                    && tab.navigation.revision() == self.navigation_revision
                    && tab.first_open == self.first_open
            })
            && self.displayed_view.as_ref().is_none_or(|view| {
                browser.parent.is_some()
                    && browser.selection_epoch.get() == view.selection_epoch
                    && browser.listing_preview.offsets() == view.offsets
                    && icons == view.icons
                    && view.details == listing_details(window)
            })
            && !device_release::is_preparing(&self.path)
    }
}

fn listing_details(window: &gtk::ApplicationWindow) -> bool {
    window
        .lookup_action("listing-details")
        .and_then(|action| action.state())
        .and_then(|state| state.get::<bool>())
        .unwrap_or_default()
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
    view_toggle: &gtk::ToggleButton,
    detach: impl Fn(TabId) + 'static,
    open: impl Fn(&gtk::Application, Tabs, Transfer) + 'static,
) {
    let action = gio::SimpleAction::new("move-tab-to-window", Some(glib::VariantTy::UINT64));
    let (source_window, state, selection, status, view_toggle) = (
        window.downgrade(),
        Rc::downgrade(state),
        selection.downgrade(),
        status.downgrade(),
        view_toggle.downgrade(),
    );
    let in_flight = Rc::new(Cell::new(false));
    let detach = Rc::new(detach);
    action.connect_activate(move |_, parameter| {
        let (Some(window), Some(state), Some(selection), Some(status), Some(view_toggle), Some(id)) = (
            source_window.upgrade(),
            state.upgrade(),
            selection.upgrade(),
            status.upgrade(),
            view_toggle.upgrade(),
            parameter.and_then(glib::Variant::get::<u64>).map(TabId::from_action_parameter),
        ) else {
            return;
        };
        let Some(app) = window.application().filter(|_| window.is_visible()) else {
            return;
        };
        if in_flight.get() {
            return;
        }
        if browser_window_count(&app) >= WINDOW_LIMIT {
            copy_ui::notice(&status, &format!("最多可打开 {WINDOW_LIMIT} 个文件窗口。"));
            return;
        }
        let icons = view_toggle.is_active();
        let details = listing_details(&window);
        let (tabs, source, view, show_hidden, parent, expected_directory) = {
            let mut browser = state.borrow_mut();
            if browser.dialog_open || browser.pending.is_some() || browser.tabs.iter().len() <= 1 {
                copy_ui::notice(&status, SOURCE_CHANGED);
                return;
            }
            let active = browser.tabs.active_id();
            let parent = if id == active {
                let Some(parent) = &browser.parent else {
                    copy_ui::notice(&status, DIRECTORY_CHANGED);
                    return;
                };
                let parent = parent.clone();
                browser.remember_view(&selection.selection());
                Some(parent)
            } else {
                None
            };
            let Some(tab) = browser.tabs.tab(id).cloned() else {
                copy_ui::notice(&status, SOURCE_CHANGED);
                return;
            };
            if tab.remote.is_some() {
                return;
            }
            if device_release::is_preparing(&tab.path) {
                copy_ui::notice(&status, device_release::PREPARING);
                return;
            }
            let saved_view = tab.navigation.current_view();
            let expected_directory = parent
                .as_ref()
                .map(|parent| parent.identity())
                .or_else(|| tab.observed_directory.as_ref().map(|directory| directory.identity))
                .or_else(|| saved_view.map(|view| view.parent));
            let view = FilesViewPreferences {
                icons,
                details,
                order: saved_view.map_or(browser.committed_order, |view| view.order),
            };
            let displayed_view = parent.as_ref().map(|_| DisplayedView {
                selection_epoch: browser.selection_epoch.get(),
                offsets: browser.listing_preview.offsets(),
                icons,
                details,
            });
            let source = Source {
                id,
                path: tab.path.clone(),
                finder: tab.finder.clone(),
                navigation_revision: tab.navigation.revision(),
                first_open: tab.first_open.clone(),
                active,
                order: browser.tabs.iter().map(|(id, _)| id).collect(),
                pinned: browser.tabs.pinned_count(),
                scan_epoch: browser.comparison_scan_epoch,
                displayed_view,
            };
            (Tabs::from_tab(tab), source, view, browser.show_hidden, parent, expected_directory)
        };
        in_flight.set(true);
        let (source_window, state, status, view_toggle, in_flight) = (
            source_window.clone(),
            Rc::downgrade(&state),
            status.downgrade(),
            view_toggle.downgrade(),
            in_flight.clone(),
        );
        let detach = Rc::downgrade(&detach);
        let completion = Box::new(move |result| {
            in_flight.set(false);
            let (Some(window), Some(state), Some(status), Some(view_toggle)) = (
                source_window.upgrade().filter(|window| window.is_visible() && window.application().is_some()),
                state.upgrade(),
                status.upgrade(),
                view_toggle.upgrade(),
            ) else {
                return false;
            };
            if let Err(message) = result {
                copy_ui::notice(&status, message);
                return false;
            }
            let current = source.is_current(&state.borrow(), &window, view_toggle.is_active());
            if current && let Some(detach) = detach.upgrade() {
                detach(source.id);
                if state.borrow().tabs.tab(source.id).is_none() {
                    if matches!(status.text().as_str(), SOURCE_CHANGED | DIRECTORY_CHANGED | SCAN_UNAVAILABLE) {
                        copy_ui::notice(&status, "");
                    }
                    return true;
                }
            }
            copy_ui::notice(&status, SOURCE_CHANGED);
            false
        });
        open(&app, tabs, Transfer {
            view,
            show_hidden,
            parent,
            expected_directory,
            completion: Some(completion),
        });
    });
    window.add_action(&action);
}
