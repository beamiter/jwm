//! Adaptive presentation of the existing Knowledge navigation and reader.

use gtk4::{self as gtk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const COMPACT_WIDTH: f64 = 800.0;
const WIDE_NAV_WIDTH: i32 = 250;
const WIDE_DOC_WIDTH: i32 = 290;
const COMPACT_NAV_WIDTH: i32 = 225;

pub(super) struct Layout {
    viewport: gtk::ScrolledWindow,
    split: gtk::Paned,
    navigation: gtk::ScrolledWindow,
    pages: gtk::Stack,
    documents: gtk::Box,
    reader: gtk::Box,
    switch: gtk::Button,
    source_sidebar: gtk::ToggleButton,
    view_group: gtk::Box,
    nav_toggle: gtk::ToggleButton,
    zen_toggle: gtk::ToggleButton,
    source_sidebar_open: Cell<bool>,
    nav_hidden: Cell<bool>,
    zen_mode: Cell<bool>,
    syncing_toggles: Cell<bool>,
    compact: Cell<bool>,
    reading: Cell<bool>,
    has_document: Cell<bool>,
    reader_scroll: RefCell<Vec<(gtk::Adjustment, f64)>>,
    reader_generation: Cell<u64>,
}

impl Layout {
    pub fn new(
        toolbar: &gtk::Box,
        navigation: gtk::ScrolledWindow,
        documents: gtk::Box,
        reader: gtk::Box,
        pages: &gtk::Stack,
    ) -> Rc<Self> {
        navigation.set_widget_name("jwm-knowledge-navigation");
        navigation.set_hscrollbar_policy(gtk::PolicyType::Never);
        documents.set_widget_name("jwm-knowledge-document-pane");
        reader.set_widget_name("jwm-knowledge-reader-pane");
        let content = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&documents)
            .end_child(&reader)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(WIDE_DOC_WIDTH)
            .build();
        pages.add_named(&content, Some("local"));
        let split = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&navigation)
            .end_child(pages)
            .resize_start_child(false)
            .shrink_start_child(true)
            .position(WIDE_NAV_WIDTH)
            .build();
        // As with the Files breadcrumb, observe the allocated viewport instead
        // of deriving a breakpoint from its children's natural widths.
        let viewport = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hexpand(true)
            .vexpand(true)
            .child(&split)
            .build();
        let switch = gtk::Button::with_label("阅读资料");
        switch.set_widget_name("jwm-knowledge-switch-pane");
        switch.set_visible(false);
        toolbar.append(&switch);
        let source_sidebar = gtk::ToggleButton::with_label("来源侧栏");
        source_sidebar.set_widget_name("jwm-knowledge-source-sidebar-toggle");
        source_sidebar.set_tooltip_text(Some("显示知识空间与来源导航"));
        crate::browser_chrome::accessible_text(&source_sidebar, "切换来源侧栏", None);
        source_sidebar.set_visible(false);
        toolbar.append(&source_sidebar);

        let nav_toggle = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .active(true)
            .tooltip_text("显示 / 隐藏左侧导航栏（F9）")
            .build();
        nav_toggle.set_widget_name("jwm-knowledge-nav-toggle");
        crate::browser_chrome::accessible_text(&nav_toggle, "显示或隐藏知识库左侧导航栏", None);
        let zen_toggle = gtk::ToggleButton::builder()
            .label("专注")
            .tooltip_text("专注阅读模式：隐藏侧栏与列表，全宽阅读（Alt+Z）")
            .build();
        zen_toggle.set_widget_name("jwm-knowledge-zen-toggle");
        crate::browser_chrome::accessible_text(&zen_toggle, "切换知识库专注阅读模式", None);
        let view_group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        view_group.add_css_class("jwm-knowledge-toolbar-group");
        view_group.append(&nav_toggle);
        view_group.append(&zen_toggle);
        toolbar.append(&view_group);

        let layout = Rc::new(Self {
            viewport,
            split,
            navigation,
            pages: pages.clone(),
            documents,
            reader,
            switch,
            source_sidebar,
            view_group,
            nav_toggle,
            zen_toggle,
            source_sidebar_open: Cell::new(false),
            nav_hidden: Cell::new(false),
            zen_mode: Cell::new(false),
            syncing_toggles: Cell::new(false),
            compact: Cell::new(false),
            reading: Cell::new(false),
            has_document: Cell::new(false),
            reader_scroll: RefCell::default(),
            reader_generation: Cell::default(),
        });
        let weak = Rc::downgrade(&layout);
        layout
            .viewport
            .hadjustment()
            .connect_page_size_notify(move |adjustment| {
                let Some(layout) = weak.upgrade() else { return };
                let width = adjustment.page_size();
                if width <= 0.0 || layout.compact.get() == (width < COMPACT_WIDTH) {
                    return;
                }
                // This signal occurs during size allocation. Defer changing the
                // children and reread the width in case allocation changed again.
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    let Some(layout) = weak.upgrade() else { return };
                    let width = layout.viewport.hadjustment().page_size();
                    let compact = width < COMPACT_WIDTH;
                    if width > 0.0 && layout.compact.replace(compact) != compact {
                        layout.render();
                    }
                });
            });
        let weak = Rc::downgrade(&layout);
        layout.switch.connect_clicked(move |_| {
            if let Some(layout) = weak.upgrade().filter(|layout| layout.has_document.get()) {
                layout.show_reader(!layout.reading.get());
            }
        });
        let weak = Rc::downgrade(&layout);
        layout.source_sidebar.connect_toggled(move |button| {
            if let Some(layout) = weak.upgrade() {
                layout.source_sidebar_open.set(button.is_active());
                layout.render();
            }
        });
        let weak = Rc::downgrade(&layout);
        layout.nav_toggle.connect_toggled(move |button| {
            if let Some(layout) = weak
                .upgrade()
                .filter(|layout| !layout.syncing_toggles.get())
            {
                layout.nav_hidden.set(!button.is_active());
                if button.is_active() {
                    layout.zen_mode.set(false);
                }
                layout.render();
            }
        });
        let weak = Rc::downgrade(&layout);
        layout.zen_toggle.connect_toggled(move |button| {
            if let Some(layout) = weak
                .upgrade()
                .filter(|layout| !layout.syncing_toggles.get())
            {
                layout.zen_mode.set(button.is_active());
                layout.render();
            }
        });
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(&layout);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(layout) = weak.upgrade().filter(|layout| {
                    layout.compact.get()
                        && layout.sources_page().as_deref() != Some("local")
                        && layout.source_sidebar_open.get()
                })
            {
                layout.hide_source_sidebar();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        layout.navigation.add_controller(keys);
        layout
    }

    pub fn widget(&self) -> &gtk::ScrolledWindow {
        &self.viewport
    }

    pub fn show_sources_page(self: &Rc<Self>, name: &str) {
        if self.pages.visible_child_name().as_deref() != Some(name) {
            self.source_sidebar_open.set(false);
            self.source_sidebar.set_active(false);
            self.pages.set_visible_child_name(name);
            self.render();
        }
    }

    /// Give a selected source the content area after compact navigation.
    pub fn hide_source_sidebar(self: &Rc<Self>) {
        if self.source_sidebar_open.replace(false) {
            self.source_sidebar.set_active(false);
            self.render();
        }
    }

    pub fn sources_page(&self) -> Option<gtk::glib::GString> {
        self.pages.visible_child_name()
    }

    pub fn set_document(self: &Rc<Self>, present: bool) {
        self.has_document.set(present);
        if !present {
            self.reading.set(false);
        }
        self.render();
    }

    pub fn show_reader(self: &Rc<Self>, reading: bool) {
        self.reading.set(reading && self.has_document.get());
        self.render();
    }

    pub fn toggle_nav_sidebar(self: &Rc<Self>) {
        if self.compact.get() && self.sources_page().as_deref() != Some("local") {
            let next = !self.source_sidebar_open.get();
            self.source_sidebar_open.set(next);
            self.source_sidebar.set_active(next);
            self.render();
            return;
        }
        if self.zen_mode.get() {
            self.zen_mode.set(false);
            self.nav_hidden.set(false);
        } else {
            self.nav_hidden.set(!self.nav_hidden.get());
        }
        self.render();
    }

    pub fn toggle_zen_mode(self: &Rc<Self>) {
        self.zen_mode.set(!self.zen_mode.get());
        self.render();
    }

    pub fn exit_zen_mode(self: &Rc<Self>) -> bool {
        if self.zen_mode.replace(false) {
            self.render();
            true
        } else {
            false
        }
    }

    pub fn reset_reader_scroll(&self) {
        self.reader_scroll.borrow_mut().clear();
        self.reader_generation
            .set(self.reader_generation.get().wrapping_add(1));
    }

    fn sync_view_toggles(&self) {
        self.syncing_toggles.set(true);
        let compact = self.compact.get();
        let local = self.sources_page().as_deref() == Some("local");
        let zen = self.zen_mode.get() && local && !compact;
        self.view_group.set_visible(!compact);
        self.nav_toggle.set_visible(!compact);
        self.nav_toggle.set_active(!self.nav_hidden.get() && !zen);
        self.zen_toggle.set_visible(!compact && local);
        self.zen_toggle.set_active(zen);
        self.syncing_toggles.set(false);
    }

    fn render(self: &Rc<Self>) {
        self.sync_view_toggles();
        if self.sources_page().as_deref() != Some("local") {
            let compact = self.compact.get();
            let showing_sidebar = compact && self.source_sidebar_open.get();
            let nav_visible = if compact {
                showing_sidebar
            } else {
                !self.nav_hidden.get()
            };
            self.navigation.set_visible(nav_visible);
            self.pages.set_visible(!showing_sidebar);
            self.source_sidebar.set_visible(compact);
            self.source_sidebar.set_label(if showing_sidebar {
                "返回资料"
            } else {
                "来源侧栏"
            });
            self.switch.set_visible(false);
            return;
        }
        self.pages.set_visible(true);
        self.source_sidebar.set_visible(false);
        let compact = self.compact.get();
        let zen = !compact && self.zen_mode.get();
        let reading = self.reading.get() && self.has_document.get();
        if compact && !reading && self.split.position() > COMPACT_NAV_WIDTH {
            self.split.set_position(COMPACT_NAV_WIDTH);
        }
        self.navigation.set_visible(if compact {
            !reading
        } else {
            !zen && !self.nav_hidden.get()
        });
        self.documents
            .set_visible(if compact { !reading } else { !zen });
        let show_reader = !compact || reading;
        if self.reader.is_visible() != show_reader {
            let generation = self.reader_generation.get().wrapping_add(1);
            self.reader_generation.set(generation);
            if !show_reader && self.reader_scroll.borrow().is_empty() {
                reader_scroll_positions(
                    self.reader.upcast_ref(),
                    &mut self.reader_scroll.borrow_mut(),
                );
            }
            self.reader.set_visible(show_reader);
            if show_reader && !self.reader_scroll.borrow().is_empty() {
                self.restore_reader_scroll(generation);
            }
        }
        self.switch.set_visible(compact && self.has_document.get());
        self.switch.set_label(if reading {
            "返回资料列表"
        } else {
            "阅读资料"
        });
        if let Some(label) = self.switch.child().and_downcast::<gtk::Label>() {
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            label.set_max_width_chars(6);
        }
        self.switch.set_tooltip_text(self.switch.label().as_deref());
    }

    fn restore_reader_scroll(self: &Rc<Self>, generation: u64) {
        // GtkTextView may scroll to the caret when remapped. Like the file
        // search page's restore, wait for the first new allocation to finish.
        let weak = Rc::downgrade(self);
        let first = Cell::new(true);
        self.reader.add_tick_callback(move |_, _| {
            let Some(layout) = weak
                .upgrade()
                .filter(|layout| layout.reader_generation.get() == generation)
            else {
                return glib::ControlFlow::Break;
            };
            if first.replace(false) {
                return glib::ControlFlow::Continue;
            }
            for (adjustment, value) in layout.reader_scroll.take() {
                adjustment.set_value(value);
            }
            glib::ControlFlow::Break
        });
    }
}

fn reader_scroll_positions(widget: &gtk::Widget, positions: &mut Vec<(gtk::Adjustment, f64)>) {
    if !widget.is_mapped() {
        return;
    }
    if let Some(scroll) = widget.downcast_ref::<gtk::ScrolledWindow>() {
        // Its own viewport holds the rows or text. Do not visit those children.
        for adjustment in [scroll.hadjustment(), scroll.vadjustment()] {
            let value = adjustment.value();
            positions.push((adjustment, value));
        }
        return;
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        reader_scroll_positions(&widget, positions);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "requires an isolated native GTK display"]
    fn native_compact_remote_pages_switch_source_sidebar_without_losing_content() {
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        root.append(&toolbar);
        let navigation = gtk::ScrolledWindow::builder()
            .child(&gtk::Label::new(Some(
                "Knowledge space and source locations",
            )))
            .build();
        let documents = gtk::Box::new(gtk::Orientation::Vertical, 0);
        documents.append(&gtk::Label::new(Some("Local file list")));
        let reader = gtk::Box::new(gtk::Orientation::Vertical, 0);
        reader.append(&gtk::Label::new(Some("Local reader")));
        let pages = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        let unified = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let query = gtk::Entry::builder().text("retained unified query").build();
        unified.append(&query);
        let remote = gtk::Box::new(gtk::Orientation::Vertical, 0);
        remote.append(&gtk::Label::new(Some("SFTP content")));
        pages.add_named(&unified, Some("all"));
        pages.add_named(&remote, Some("sftp"));
        let layout = Layout::new(&toolbar, navigation, documents, reader, &pages);
        root.append(layout.widget());
        let window = gtk::Window::builder()
            .default_width(1100)
            .default_height(640)
            .child(&root)
            .build();
        layout.show_sources_page("all");
        window.present();
        wait(
            || window.width() >= 1000 && layout.navigation.is_mapped() && unified.is_mapped(),
            "wide unified page shows navigation and content",
        );
        assert!(!layout.source_sidebar.is_visible());
        window.set_default_size(700, 640);
        wait(
            || {
                window.width() < 800
                    && layout.source_sidebar.is_mapped()
                    && unified.is_mapped()
                    && !layout.navigation.is_mapped()
            },
            "compact unified page uses the content area",
        );
        assert!(!layout.switch.is_visible());
        layout.source_sidebar.set_active(true);
        wait(
            || layout.navigation.is_mapped() && !pages.is_mapped(),
            "compact sidebar toggle reveals source navigation",
        );
        assert_eq!(layout.source_sidebar.label().as_deref(), Some("返回资料"));
        layout.hide_source_sidebar();
        wait(
            || unified.is_mapped() && !layout.navigation.is_mapped(),
            "source selection returns to content",
        );
        assert_eq!(query.text(), "retained unified query");
        layout.source_sidebar.set_active(true);
        layout.show_sources_page("sftp");
        wait(
            || {
                remote.is_mapped()
                    && !layout.navigation.is_mapped()
                    && !layout.source_sidebar.is_active()
            },
            "new remote source closes compact navigation",
        );
        window.set_default_size(1100, 640);
        wait(
            || {
                window.width() >= 1000
                    && remote.is_mapped()
                    && layout.navigation.is_mapped()
                    && !layout.source_sidebar.is_visible()
            },
            "wide remote page keeps its sidebar",
        );
        layout.show_sources_page("local");
        window.set_default_size(700, 640);
        wait(
            || {
                window.width() < 800
                    && layout.navigation.is_mapped()
                    && layout.documents.is_mapped()
                    && !layout.reader.is_mapped()
            },
            "existing compact local list behavior is retained",
        );
        assert!(!layout.source_sidebar.is_visible());
        window.close();
    }

    fn wait(check: impl Fn() -> bool, message: &str) {
        let context = glib::MainContext::default();
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            while context.pending() {
                context.iteration(false);
            }
            if check() {
                return;
            }
            assert!(Instant::now() < until, "{message}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}
