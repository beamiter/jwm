//! Keep two explicitly pinned sources available as browsing filters change.

use super::{SourceFile, View, compare_files, display_path};
use gtk4::{self as gtk, prelude::*};
use jwm_file_core::FileIdentity;
use jwm_knowledge::store::SpaceId;
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
};

pub(super) struct Basket {
    page: gtk::Box,
    chips: gtk::Box,
    names: [gtk::Label; 2],
    slots: [gtk::Box; 2],
    remove: [gtk::Button; 2],
    clear: gtk::Button,
    compare: gtk::Button,
    space: Cell<Option<SpaceId>>,
    files: RefCell<Vec<SourceFile>>,
}

impl Basket {
    pub(super) fn new() -> Self {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 4);
        page.set_widget_name("jwm-knowledge-compare-basket");
        let chips = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let names = std::array::from_fn(|_| {
            gtk::Label::builder()
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .max_width_chars(22)
                .build()
        });
        let remove = std::array::from_fn(|index| {
            let label = format!("移出对比篮第 {} 项", index + 1);
            let button = super::icon("window-close-symbolic", &label);
            button.set_has_frame(false);
            button.set_widget_name(if index == 0 {
                "jwm-knowledge-compare-basket-remove-first"
            } else {
                "jwm-knowledge-compare-basket-remove-second"
            });
            button
        });
        let slots = std::array::from_fn(|index| {
            let slot = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            slot.append(&names[index]);
            slot.append(&remove[index]);
            chips.append(&slot);
            slot
        });
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let label = gtk::Label::builder()
            .label("对比篮")
            .xalign(0.0)
            .hexpand(true)
            .build();
        let compare = gtk::Button::with_label("开始对比");
        compare.set_widget_name("jwm-knowledge-compare-basket-open");
        let clear = gtk::Button::with_label("清空");
        clear.set_widget_name("jwm-knowledge-compare-basket-clear");
        controls.append(&label);
        controls.append(&compare);
        controls.append(&clear);
        page.append(&controls);
        page.append(&chips);
        page.set_visible(false);
        Self {
            page,
            chips,
            names,
            slots,
            remove,
            clear,
            compare,
            space: Cell::new(None),
            files: RefCell::default(),
        }
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn set_space(&self, space: Option<SpaceId>) {
        if self.space.replace(space) != space {
            self.files.borrow_mut().clear();
            self.render();
        }
    }

    pub(super) fn update_identity(&self, path: &Path, identity: FileIdentity) {
        for file in self
            .files
            .borrow_mut()
            .iter_mut()
            .filter(|file| file.full == path)
        {
            file.identity = identity;
        }
    }

    pub(super) fn toggle(&self, space: SpaceId, file: SourceFile) {
        self.set_space(Some(space));
        let mut files = self.files.borrow_mut();
        if let Some(index) = files.iter().position(|item| item.full == file.full) {
            files.remove(index);
        } else if files.len() == 2 {
            files[1] = file;
        } else {
            files.push(file);
        }
        drop(files);
        self.render();
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        for (index, button) in self.remove.iter().enumerate() {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    let basket = &view.source_browser.tools.basket;
                    if index < basket.files.borrow().len() {
                        basket.files.borrow_mut().remove(index);
                        basket.render();
                    }
                }
            });
        }
        let weak = Rc::downgrade(view);
        self.clear.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                let basket = &view.source_browser.tools.basket;
                basket.files.borrow_mut().clear();
                basket.render();
            }
        });
        let weak = Rc::downgrade(view);
        self.compare.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                let basket = &view.source_browser.tools.basket;
                if view.current().and_then(|state| state.space) == basket.space.get() {
                    let files = basket.files.borrow().clone();
                    compare_files(&view, &files);
                }
            }
        });
    }

    fn render(&self) {
        let files = self.files.borrow();
        self.page.set_visible(!files.is_empty());
        self.chips.set_visible(!files.is_empty());
        self.compare.set_sensitive(files.len() == 2);
        for (index, slot) in self.slots.iter().enumerate() {
            let file = files.get(index);
            slot.set_visible(file.is_some());
            if let Some(file) = file {
                let name = file
                    .relative
                    .file_name()
                    .unwrap_or(file.relative.as_os_str());
                self.names[index].set_text(&jwm_file_core::display_native_name(name));
                slot.set_tooltip_text(Some(&display_path(&file.full)));
            }
        }
    }
}
