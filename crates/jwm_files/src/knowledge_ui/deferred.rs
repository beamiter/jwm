//! Build the Knowledge panel only when a window first uses it.
use super::{Browser, FileWidgets, Shared, Tabs, View};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::{OnceCell, RefCell},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
};

// Each public action must be available before the panel exists. The native
// test compares the complete action surface before and after View::install.
const ACTIONS: &[&str] = &[
    "knowledge",
    "files-mode",
    "toggle-knowledge",
    "knowledge-add-root",
    "knowledge-add-folder",
    "knowledge-add-file",
    "knowledge-refresh",
    "knowledge-zen",
    "knowledge-sidebar",
    "knowledge-focus-search",
    "knowledge-toggle-browse",
    "knowledge-prev-doc",
    "knowledge-next-doc",
    "knowledge-capture-excerpt",
    "knowledge-ask-ai",
    "knowledge-rebuild-index",
    "knowledge-history",
    "knowledge-ai-panel",
    "knowledge-daily-note",
    "knowledge-tag-browser",
    "knowledge-unlinked-mentions",
    "knowledge-rename-space",
    "knowledge-delete-space",
    "knowledge-rename-collection",
    "knowledge-delete-collection",
    "knowledge-graph",
    "knowledge-ai-settings",
    "knowledge-open-doc",
];

pub(crate) struct DeferredView {
    inner: OnceCell<Rc<View>>,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    modes: glib::WeakRef<gtk::Stack>,
    browser: Weak<RefCell<Browser>>,
    header: glib::WeakRef<gtk::Box>,
    finder: glib::WeakRef<gtk::Revealer>,
    status: glib::WeakRef<gtk::Box>,
    views: glib::WeakRef<gtk::Stack>,
    selection: glib::WeakRef<gtk::MultiSelection>,
}

impl DeferredView {
    pub(crate) fn install(
        window: &gtk::ApplicationWindow,
        modes: &gtk::Stack,
        state: &Shared,
        widgets: FileWidgets<'_>,
    ) -> Rc<Self> {
        let handle = Rc::new(Self {
            inner: OnceCell::new(),
            window: window.downgrade(),
            modes: modes.downgrade(),
            browser: Rc::downgrade(state),
            header: widgets.header.downgrade(),
            finder: widgets.finder.downgrade(),
            status: widgets.status.downgrade(),
            views: widgets.views.downgrade(),
            selection: widgets.selection.downgrade(),
        });
        for &name in ACTIONS {
            let ty = (name == "knowledge-open-doc").then_some(glib::VariantTy::STRING);
            let action = gio::SimpleAction::new(name, ty);
            let weak = Rc::downgrade(&handle);
            action.connect_activate(move |proxy, parameter| {
                let Some(handle) = weak.upgrade() else {
                    return;
                };
                let Some(window) = handle.window.upgrade() else {
                    return;
                };
                // The panel replaces the placeholder actions; forward the
                // activation that caused it to be built to the real action.
                if handle.ensure().is_some()
                    && let Some(action) = window.lookup_action(name)
                    && action != *proxy.upcast_ref::<gio::Action>()
                {
                    action.activate(parameter);
                }
            });
            window.add_action(&action);
        }
        handle
    }

    fn ensure(&self) -> Option<&Rc<View>> {
        if let Some(view) = self.inner.get() {
            return Some(view);
        }
        let window = self.window.upgrade()?;
        let modes = self.modes.upgrade()?;
        let browser = self.browser.upgrade()?;
        let header = self.header.upgrade()?;
        let finder = self.finder.upgrade()?;
        let status = self.status.upgrade()?;
        let views = self.views.upgrade()?;
        let selection = self.selection.upgrade()?;
        Some(self.inner.get_or_init(|| {
            View::install(
                &window,
                &modes,
                &browser,
                FileWidgets {
                    header: &header,
                    finder: &finder,
                    status: &status,
                    views: &views,
                    selection: &selection,
                },
            )
        }))
    }

    pub(crate) fn sync(&self, tabs: &Tabs) {
        let view = if tabs.active().knowledge.active {
            self.ensure()
        } else {
            self.inner.get()
        };
        if let Some(view) = view {
            view.sync(tabs);
        }
    }

    pub(crate) fn quick_open_documents(&self, limit: usize) -> Vec<(String, PathBuf)> {
        self.inner
            .get()
            .map(|view| view.quick_open_documents(limit))
            .unwrap_or_default()
    }

    pub(crate) fn preview_media_paths(&self) -> Vec<PathBuf> {
        self.inner
            .get()
            .map(|view| view.preview_media_paths())
            .unwrap_or_default()
    }

    pub(crate) fn release_media_preview(&self, under: &dyn Fn(&Path) -> bool) {
        if let Some(view) = self.inner.get() {
            view.release_media_preview(under);
        }
    }
}

#[cfg(test)]
pub(super) fn is_knowledge_action(name: &str) -> bool {
    ACTIONS.contains(&name)
}
