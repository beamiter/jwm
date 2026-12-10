//! Native find for HTML reports. Canvas keeps its existing in-frame find UI.
use super::{DocumentFormat, Pane, engine};
use gtk4::{self as gtk, gdk, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};
pub(super) struct Bar {
    bar: gtk::SearchBar,
    entry: gtk::SearchEntry,
    case: gtk::CheckButton,
    previous: gtk::Button,
    next: gtk::Button,
    status: gtk::Label,
    button: gtk::Button,
    finder: RefCell<Option<engine::Finder>>,
    handlers: RefCell<Vec<glib::SignalHandlerId>>,
}
impl Bar {
    pub(super) fn new() -> Rc<Self> {
        let bar = gtk::SearchBar::new();
        bar.set_widget_name("jwm-report-find-bar");
        bar.set_show_close_button(true);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let entry = gtk::SearchEntry::new();
        entry.set_widget_name("jwm-report-find-query");
        entry.set_placeholder_text(Some("在 HTML 报告中查找"));
        entry.set_hexpand(true);
        crate::browser_chrome::accessible_text(&entry, "报告内查找", None);
        let case = gtk::CheckButton::with_label("区分大小写");
        case.set_widget_name("jwm-report-find-case");
        let previous = gtk::Button::with_label("上一处");
        previous.set_widget_name("jwm-report-find-previous");
        let next = gtk::Button::with_label("下一处");
        next.set_widget_name("jwm-report-find-next");
        let status = gtk::Label::new(None);
        status.set_widget_name("jwm-report-find-status");
        row.append(&entry);
        row.append(&case);
        row.append(&previous);
        row.append(&next);
        row.append(&status);
        bar.set_child(Some(&row));
        bar.connect_entry(&entry);
        let button = gtk::Button::with_label("页内查找");
        button.set_widget_name("jwm-report-find-open");
        button.set_tooltip_text(Some("在 HTML 报告内查找（Ctrl+F）"));
        button.set_sensitive(false);
        button.set_visible(false);
        let pane = Rc::new(Self {
            bar,
            entry,
            case,
            previous,
            next,
            status,
            button,
            finder: RefCell::default(),
            handlers: RefCell::default(),
        });
        let weak = Rc::downgrade(&pane);
        pane.entry.connect_search_changed(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.search();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.case.connect_toggled(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.search();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.entry.connect_activate(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.step(false);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.previous.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.step(true);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.next.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.step(false);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.button.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.open();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.bar.connect_search_mode_enabled_notify(move |bar| {
            if !bar.is_search_mode() {
                if let Some(pane) = weak.upgrade() {
                    pane.finish();
                }
            }
        });
        pane.reset();
        pane
    }
    pub(super) fn widget(&self) -> &gtk::SearchBar {
        &self.bar
    }
    pub(super) fn button(&self) -> &gtk::Button {
        &self.button
    }
    pub(super) fn scope(&self, html: bool) {
        self.button.set_visible(html);
    }
    fn finish(&self) {
        if let Some(finder) = self.finder.borrow().as_ref() {
            finder.finish();
        }
        self.previous.set_sensitive(false);
        self.next.set_sensitive(false);
    }
    pub(super) fn reset(&self) {
        self.finish();
        if let Some(finder) = self.finder.take() {
            for handler in self.handlers.take() {
                finder.object().disconnect(handler);
            }
        }
        self.entry.set_text("");
        self.case.set_active(false);
        self.status.set_text("");
        self.bar.set_search_mode(false);
        self.button.set_sensitive(false);
    }
    pub(super) fn bind(self: &Rc<Self>, engine: &engine::Engine) {
        self.reset();
        let Some(finder) = engine.finder() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let found = finder
            .object()
            .connect_local("found-text", false, move |values| {
                if let Some(pane) = weak
                    .upgrade()
                    .filter(|pane| pane.bar.is_search_mode() && !pane.entry.text().is_empty())
                {
                    let count = values
                        .get(1)
                        .and_then(|value| value.get::<u32>().ok())
                        .unwrap_or(0);
                    pane.status.set_text(&if count > 10000 {
                        "超过 10000 处匹配".into()
                    } else {
                        format!("{count} 处匹配")
                    });
                    pane.previous.set_sensitive(count > 0);
                    pane.next.set_sensitive(count > 0);
                }
                None
            });
        let weak = Rc::downgrade(self);
        let failed = finder
            .object()
            .connect_local("failed-to-find-text", false, move |_| {
                if let Some(pane) = weak
                    .upgrade()
                    .filter(|pane| pane.bar.is_search_mode() && !pane.entry.text().is_empty())
                {
                    pane.status.set_text("未找到");
                    pane.previous.set_sensitive(false);
                    pane.next.set_sensitive(false);
                }
                None
            });
        self.handlers.replace(vec![found, failed]);
        self.finder.replace(Some(finder));
        self.button.set_sensitive(true);
    }
    pub(super) fn open(&self) -> bool {
        if self.finder.borrow().is_none() {
            return false;
        }
        self.bar.set_search_mode(true);
        self.entry.grab_focus();
        self.entry.select_region(0, -1);
        self.search();
        true
    }
    fn close(&self) {
        self.bar.set_search_mode(false);
        self.finish();
    }
    fn search(&self) {
        if !self.bar.is_search_mode() {
            return;
        }
        let query = self.entry.text();
        if query.is_empty() {
            self.finish();
            self.status.set_text("");
            return;
        }
        self.previous.set_sensitive(false);
        self.next.set_sensitive(false);
        self.status.set_text("正在查找…");
        if !self
            .finder
            .borrow()
            .as_ref()
            .is_some_and(|finder| finder.search(&query, self.case.is_active()))
        {
            self.status.set_text("查找内容过长或当前预览不支持查找。");
        }
    }
    fn step(&self, backwards: bool) {
        if !self.bar.is_search_mode() || self.entry.text().is_empty() {
            return;
        }
        if let Some(finder) = self.finder.borrow().as_ref() {
            if backwards {
                finder.previous();
            } else {
                finder.next();
            }
        }
    }
}
impl Drop for Bar {
    fn drop(&mut self) {
        if let Some(finder) = self.finder.get_mut().take() {
            finder.finish();
            for handler in self.handlers.get_mut().drain(..) {
                finder.object().disconnect(handler);
            }
        }
    }
}

pub(super) fn bind_shortcuts(pane: &Rc<Pane>) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(pane);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let Some(pane) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if !pane
            .source
            .borrow()
            .as_ref()
            .is_some_and(|source| source.format == DocumentFormat::Html)
        {
            return glib::Propagation::Proceed;
        }
        let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
        if (key == gdk::Key::f || key == gdk::Key::F)
            && modifiers == gdk::ModifierType::CONTROL_MASK
            && pane.find.open()
        {
            return glib::Propagation::Stop;
        }
        if key == gdk::Key::Escape && pane.find.bar.is_search_mode() {
            pane.find.close();
            if let Some((engine, _)) = pane.presentation.borrow().as_ref() {
                engine.widget().grab_focus();
            }
            return glib::Propagation::Stop;
        }
        if key == gdk::Key::Return
            && modifiers == gdk::ModifierType::SHIFT_MASK
            && pane.find.bar.is_search_mode()
        {
            pane.find.step(true);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    pane.page.add_controller(keys);
}

#[cfg(test)]
mod tests {
    use super::super::{Cancellation, Source, Store, local_source};
    use super::*;
    use glib::translate::IntoGlib;
    use std::{
        cell::Cell,
        fs,
        path::PathBuf,
        time::{Duration, Instant},
    };
    fn wait(check: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            while glib::MainContext::default().pending() {
                glib::MainContext::default().iteration(false);
            }
            if check() {
                return;
            }
            assert!(Instant::now() < end, "HTML find state did not settle");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[test]
    #[ignore = "requires isolated GTK/XDG and WebKitGTK6"]
    fn native_html_find_shortcuts_search_opaque_frame_and_reset_without_stealing_canvas() {
        gtk::init().unwrap();
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        assert!(data.starts_with("/tmp"));
        let root = data.join("html-find");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("report.html"),
            "<h1>Report</h1><p>Needle one</p><p>Needle two</p><p>needle three</p>",
        )
        .unwrap();
        fs::write(
            root.join("canvas.tsx"),
            "export default function Report(){return <div>Canvas own search</div>}",
        )
        .unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("HTML native find").unwrap();
        let identity = local_source::root_identity(&root).unwrap();
        store
            .allow_root(space, &root, &identity.key_bytes())
            .unwrap();
        let catalog = crate::knowledge_ui::source_browser::catalog::scan_roots(
            &store.roots(space).unwrap(),
            &[],
            &Cancellation::default(),
        )
        .unwrap();
        let source = Source::from_file(
            space,
            catalog
                .files
                .iter()
                .find(|file| file.relative == std::path::Path::new("report.html"))
                .unwrap(),
        )
        .unwrap();
        let canvas = Source::from_file(
            space,
            catalog
                .files
                .iter()
                .find(|file| file.relative == std::path::Path::new("canvas.tsx"))
                .unwrap(),
        )
        .unwrap();
        let stack = gtk::Stack::new();
        stack.add_named(&gtk::Label::new(Some("native text")), Some("text"));
        let pane = Pane::new(&stack);
        stack.add_named(pane.widget(), Some("interactive"));
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(pane.button());
        body.append(&stack);
        let window = gtk::Window::builder()
            .default_width(1100)
            .default_height(700)
            .child(&body)
            .build();
        window.present();
        pane.set_source(Some(source.clone()));
        pane.button().set_active(true);
        wait(|| pane.presentation.borrow().is_some() && pane.find.button.is_sensitive());
        assert!(
            !pane.editor.toggle().is_active(),
            "initial read-only preview supports find without opening editor"
        );
        let engine = pane
            .presentation
            .borrow()
            .as_ref()
            .unwrap()
            .0
            .evaluation_handle();
        glib::MainContext::default().block_on(async{
            glib::future_with_timeout(Duration::from_secs(15),async{
                loop{if engine.evaluate("document.querySelector('iframe') && document.querySelector('iframe').contentDocument===null ? 'opaque' : 'loading'").await.unwrap()=="opaque"{break;}glib::timeout_future(Duration::from_millis(20)).await;}
            }).await.unwrap();
        });
        engine.widget().grab_focus();
        let controllers = pane.page.observe_controllers();
        let keys = (0..controllers.n_items())
            .find_map(|i| {
                controllers
                    .item(i)?
                    .downcast::<gtk::EventControllerKey>()
                    .ok()
            })
            .unwrap();
        assert!(keys.emit_by_name::<bool>(
            "key-pressed",
            &[
                &gdk::Key::f.into_glib(),
                &0u32,
                &gdk::ModifierType::CONTROL_MASK
            ]
        ));
        assert!(pane.find.bar.is_search_mode());
        wait(|| {
            gtk::prelude::RootExt::focus(&window).is_some_and(|focus| {
                focus == pane.find.entry.clone().upcast::<gtk::Widget>()
                    || focus.is_ancestor(&pane.find.entry)
            })
        });
        pane.find.entry.set_text("Needle");
        wait(|| pane.find.status.text() == "3 处匹配");
        assert!(pane.find.next.is_sensitive());
        let found = Rc::new(Cell::new(0));
        let observed = found.clone();
        let object = pane.find.finder.borrow().as_ref().unwrap().object().clone();
        let signal = object.connect_local("found-text", false, move |_| {
            observed.set(observed.get() + 1);
            None
        });
        pane.find.next.emit_clicked();
        wait(|| found.get() >= 1);
        pane.find.previous.emit_clicked();
        wait(|| found.get() >= 2);
        pane.find.case.set_active(true);
        wait(|| pane.find.status.text() == "2 处匹配");
        pane.find.entry.set_text("not-in-report");
        wait(|| pane.find.status.text() == "未找到");
        assert!(!pane.find.next.is_sensitive());
        assert!(keys.emit_by_name::<bool>(
            "key-pressed",
            &[
                &gdk::Key::Escape.into_glib(),
                &0u32,
                &gdk::ModifierType::empty()
            ]
        ));
        assert!(!pane.find.bar.is_search_mode());
        assert!(pane.button().is_active());
        assert_eq!(stack.visible_child_name().as_deref(), Some("interactive"));
        object.disconnect(signal);
        pane.set_source(Some(source));
        assert!(pane.find.entry.text().is_empty());
        assert!(!pane.find.bar.is_search_mode());
        assert!(pane.find.finder.borrow().is_none());
        pane.set_source(Some(canvas));
        assert!(!pane.find.button.is_visible());
        assert!(
            !keys.emit_by_name::<bool>(
                "key-pressed",
                &[
                    &gdk::Key::f.into_glib(),
                    &0u32,
                    &gdk::ModifierType::CONTROL_MASK
                ]
            ),
            "Canvas Ctrl+F remains owned by its existing iframe runtime"
        );
        pane.set_source(None);
        window.close();
    }
}
