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
    documents: gtk::Box,
    reader: gtk::Box,
    switch: gtk::Button,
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
        let split = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&navigation)
            .end_child(&content)
            .resize_start_child(false)
            .shrink_start_child(true)
            .position(WIDE_NAV_WIDTH)
            .build();
        // As with the Files breadcrumb, observe the allocated viewport instead
        // of deriving a breakpoint from its children's natural widths.
        let viewport = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&split)
            .build();
        let switch = gtk::Button::with_label("阅读资料");
        switch.set_widget_name("jwm-knowledge-switch-pane");
        switch.set_visible(false);
        toolbar.append(&switch);

        let layout = Rc::new(Self {
            viewport,
            split,
            navigation,
            documents,
            reader,
            switch,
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
        layout
    }

    pub fn widget(&self) -> &gtk::ScrolledWindow {
        &self.viewport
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

    pub fn reset_reader_scroll(&self) {
        self.reader_scroll.borrow_mut().clear();
        self.reader_generation
            .set(self.reader_generation.get().wrapping_add(1));
    }

    fn render(self: &Rc<Self>) {
        let compact = self.compact.get();
        let reading = self.reading.get() && self.has_document.get();
        if compact && !reading && self.split.position() > COMPACT_NAV_WIDTH {
            self.split.set_position(COMPACT_NAV_WIDTH);
        }
        self.navigation.set_visible(!compact || !reading);
        self.documents.set_visible(!compact || !reading);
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
