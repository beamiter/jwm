//! Result list controls and row identity checks for GTK hosts.
use gtk::{gio, glib, prelude::*};
use std::{cell::RefCell, collections::HashMap};

/// Resolve a row from a selection or activation signal against its owner.
/// GTK can still deliver signals for a row removed by filtering. GTK 4.6
/// cannot safely read that row's sequence position after detachment.
pub fn current_row_index(list: &gtk::ListBox, row: &gtk::ListBoxRow) -> Option<i32> {
    if row.parent().as_ref() != Some(list.upcast_ref()) {
        return None;
    }
    let index = row.index();
    (index >= 0 && list.row_at_index(index).as_ref() == Some(row)).then_some(index)
}

/// Observe a single-selection or browse list, including a real deselection.
/// A delayed row-selected signal must not clear a newer selection or revive
/// a result that is still attached to the list but no longer selected.
pub fn connect_single_selection(
    list: &gtk::ListBox,
    changed: impl Fn(Option<i32>) + 'static,
) -> glib::SignalHandlerId {
    list.connect_row_selected(move |list, row| {
        if !matches!(
            list.selection_mode(),
            gtk::SelectionMode::Single | gtk::SelectionMode::Browse
        ) || list.selected_row().as_ref() != row
        {
            return;
        }
        if let Some(row) = row {
            if let Some(index) = current_row_index(list, row) {
                changed(Some(index));
            }
        } else {
            changed(None);
        }
    })
}

mod model {
    use super::*;
    use gio::subclass::prelude::*;

    #[derive(Default)]
    struct Items {
        keys: Vec<u32>,
        live: HashMap<u32, glib::WeakRef<glib::BoxedAnyObject>>,
        sweep: usize,
    }

    #[derive(Default)]
    pub struct Rows(RefCell<Items>);

    #[glib::object_subclass]
    impl ObjectSubclass for Rows {
        const NAME: &'static str = "JwmContentResultRows";
        type Type = Model;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for Rows {}

    impl ListModelImpl for Rows {
        fn item_type(&self) -> glib::Type {
            glib::BoxedAnyObject::static_type()
        }

        fn n_items(&self) -> u32 {
            self.0.borrow().keys.len() as u32
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let mut rows = self.0.borrow_mut();
            let key = *rows.keys.get(position as usize)?;
            // GListModel guarantees object identity while the caller owns
            // a reference. Weak entries let GTK discard scrolled-out rows.
            if let Some(item) = rows.live.get(&position).and_then(glib::WeakRef::upgrade) {
                return Some(item.upcast());
            }
            if rows.live.len() >= rows.sweep {
                rows.live.retain(|_, weak| weak.upgrade().is_some());
                rows.sweep = rows.live.len().saturating_mul(2).max(256);
            }
            let item = glib::BoxedAnyObject::new(key);
            rows.live.insert(position, item.downgrade());
            Some(item.upcast())
        }
    }

    glib::wrapper! {
        pub struct Model(ObjectSubclass<Rows>) @implements gio::ListModel;
    }

    impl Model {
        pub(super) fn replace(&self, keys: Vec<u32>) {
            let old = self.n_items();
            let new = u32::try_from(keys.len()).expect("too many rows for GListModel");
            self.imp().0.replace(Items {
                keys,
                ..Items::default()
            });
            if old != 0 || new != 0 {
                self.items_changed(0, old, new);
            }
        }

        pub(super) fn key(&self, position: u32) -> Option<u32> {
            self.imp().0.borrow().keys.get(position as usize).copied()
        }
    }
}

/// A scrolling list of host-defined result keys with GTK keyboard navigation.
/// Row widgets and their renderer are created together and reused on scroll.
#[derive(Clone)]
pub struct ResultList {
    pub scroll: gtk::ScrolledWindow,
    pub view: gtk::ListView,
    selection: gtk::SingleSelection,
    model: model::Model,
}

impl ResultList {
    /// `setup` returns the row and a function that updates *all* its fields
    /// for a key. The function can hold the row's children directly.
    pub fn new<W, F>(label: &str, setup: impl Fn() -> (W, F) + 'static) -> Self
    where
        W: IsA<gtk::Widget>,
        F: Fn(u32) + 'static,
    {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(move |_, object| {
            let item = object.downcast_ref::<gtk::ListItem>().unwrap();
            let (widget, bind) = setup();
            item.set_child(Some(&widget));
            item.connect_item_notify(move |item| {
                if let Some(value) = item.item().and_downcast::<glib::BoxedAnyObject>() {
                    bind(*value.borrow::<u32>());
                }
            });
        });
        let model: model::Model = glib::Object::new();
        let selection = gtk::SingleSelection::new(Some(model.clone()));
        let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
        crate::accessibility::set_text(&view, label, None);
        let scroll = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&view)
            .build();
        Self {
            scroll,
            view,
            selection,
            model,
        }
    }

    /// Publish distinct keys in display order. Pass the previously selected
    /// key to preserve it across a sort or filter, or None for a new report.
    /// No intermediate selection is delivered to the host.
    pub fn replace(&self, keys: Vec<u32>, preferred: Option<u32>) {
        let position = preferred
            .and_then(|key| keys.iter().position(|k| *k == key))
            .unwrap_or(0) as u32;
        let _notify = self.selection.freeze_notify();
        self.model.replace(keys);
        if self.model.n_items() != 0 {
            self.selection.set_selected(position);
            if self.view.is_mapped() {
                let _ = self
                    .view
                    .activate_action("list.scroll-to-item", Some(&position.to_variant()));
            }
        }
    }

    pub fn selected(&self) -> Option<u32> {
        self.model.key(self.selection.selected())
    }

    pub fn connect_selected(&self, f: impl Fn(Option<u32>) + 'static) {
        let model = self.model.clone();
        self.selection
            .connect_selected_item_notify(move |selection| {
                f(model.key(selection.selected()));
            });
    }

    pub fn connect_activate(&self, f: impl Fn(u32) + 'static) {
        let model = self.model.clone();
        self.view.connect_activate(move |_, position| {
            if let Some(key) = model.key(position) {
                f(key);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    #[gtk::test]
    #[ignore = "requires a private GTK display"]
    fn virtual_rows_reuse_gtk_objects_and_dispatch_the_filtered_key() {
        let created = Rc::new(Cell::new(0));
        let bound = Rc::new(RefCell::new(Vec::new()));
        let list = ResultList::new("Results", {
            let created = created.clone();
            let bound = bound.clone();
            move || {
                created.set(created.get() + 1);
                let label = gtk::Label::new(None);
                let bound = bound.clone();
                (label.clone(), move |key: u32| {
                    bound.borrow_mut().push(key);
                    label.set_text(&key.to_string())
                })
            }
        });
        let window = gtk::Window::builder()
            .child(&list.scroll)
            .default_height(220)
            .build();
        list.replace((0..100_000).collect(), None);
        window.present();
        assert!(created.get() > 0 && created.get() < 1_000);
        assert!(bound.borrow().contains(&0));
        let first = list.model.item(0).unwrap();
        assert_eq!(list.model.item(0), Some(first.clone()));
        let far = list.model.item(99_999).unwrap();
        assert_ne!(far, first);
        assert!(list.model.item(100_000).is_none());
        list.selection.set_selected(99_999);
        let chosen = Rc::new(RefCell::new(Vec::new()));
        list.connect_selected({
            let chosen = chosen.clone();
            move |key| chosen.borrow_mut().push(key)
        });
        list.replace(vec![4, 99_999, 13], list.selected());
        assert_eq!(list.selected(), Some(99_999));
        assert_eq!(list.selection.selected(), 1);
        assert!(chosen.borrow().iter().all(|key| *key == Some(99_999)));
        let activated = Rc::new(Cell::new(None));
        list.connect_activate({
            let activated = activated.clone();
            move |key| activated.set(Some(key))
        });
        list.view.emit_by_name::<()>("activate", &[&2u32]);
        assert_eq!(activated.get(), Some(13));
        list.replace(Vec::new(), list.selected());
        assert_eq!(list.selected(), None);
        list.view.emit_by_name::<()>("activate", &[&0u32]);
        assert_eq!(activated.get(), Some(13));
        list.replace(vec![7], None);
        assert_eq!(list.selected(), Some(7));
        assert_eq!(bound.borrow().last(), Some(&7));
        window.destroy();
    }
}
