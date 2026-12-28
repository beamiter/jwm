use gtk::prelude::*;
use gtk4 as gtk;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
};

const TAIL_COUNT: usize = 2;
const COMPACT_WIDTH: f64 = 210.0;
const CONTEXT_NAME: &str = "jwm-files-breadcrumb-context";

fn crumbs(path: &Path) -> Vec<PathBuf> {
    let mut result: Vec<_> = path
        .ancestors()
        .filter(|part| !part.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .collect();
    result.reverse();
    result
}

fn label(path: &Path) -> String {
    jwm_file_core::display_native_name(
        path.file_name()
            .or_else(|| path.components().next_back().map(|part| part.as_os_str()))
            .unwrap_or(path.as_os_str()),
    )
}

type Navigate = Rc<dyn Fn(PathBuf)>;
type DropAttach = Rc<dyn Fn(&gtk::Button, PathBuf)>;

pub(super) struct Breadcrumb {
    pub(super) container: gtk::Box,
    children: gtk::Box,
    shown: RefCell<Option<PathBuf>>,
    compact: Cell<bool>,
    navigate: Navigate,
    open_in_tab: Navigate,
    drop_attach: Option<DropAttach>,
}

impl Breadcrumb {
    #[cfg(test)]
    pub(super) fn with_new_tab(
        navigate: impl Fn(PathBuf) + 'static,
        open_in_tab: impl Fn(PathBuf) + 'static,
    ) -> Rc<Self> {
        Self::build(navigate, open_in_tab, None)
    }

    pub(super) fn with_new_tab_and_drop(
        navigate: impl Fn(PathBuf) + 'static,
        open_in_tab: impl Fn(PathBuf) + 'static,
        drop_attach: Option<DropAttach>,
    ) -> Rc<Self> {
        Self::build(navigate, open_in_tab, drop_attach)
    }

    fn build(
        navigate: impl Fn(PathBuf) + 'static,
        open_in_tab: impl Fn(PathBuf) + 'static,
        drop_attach: Option<DropAttach>,
    ) -> Rc<Self> {
        let container = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        container.set_hexpand(true);
        let children = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        children.set_hexpand(true);
        // The allocated viewport width stays independent of the ancestor buttons'
        // natural width, including when the window is resized or tiled.
        let viewport = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .min_content_width(40)
            .propagate_natural_height(true)
            .child(&children)
            .build();
        container.append(&viewport);
        let copy_path = gtk::Button::from_icon_name("edit-copy-symbolic");
        copy_path.set_widget_name("jwm-files-breadcrumb-copy");
        copy_path.add_css_class("flat");
        copy_path.set_tooltip_text(Some("复制当前目录路径"));
        crate::browser_chrome::accessible_text(&copy_path, "复制当前目录路径", None);
        container.append(&copy_path);
        let edit = gtk::Button::from_icon_name("document-edit-symbolic");
        edit.add_css_class("flat");
        edit.set_action_name(Some("win.location"));
        edit.set_tooltip_text(Some("输入位置（Ctrl+L）"));
        crate::browser_chrome::accessible_text(&edit, "输入位置", Some("Ctrl+L"));
        container.append(&edit);
        let bar = Rc::new(Self {
            container,
            children,
            shown: RefCell::new(None),
            compact: Cell::new(false),
            navigate: Rc::new(navigate),
            open_in_tab: Rc::new(open_in_tab),
            drop_attach,
        });
        let copy_epoch = Rc::new(Cell::new(0u64));
        copy_path.connect_clicked({
            let weak = Rc::downgrade(&bar);
            let copy_epoch = copy_epoch.clone();
            move |btn| {
                if let Some(bar) = weak.upgrade()
                    && let Some(path) = bar.shown.borrow().as_deref()
                {
                    let text = jwm_file_core::display_native_name(path.as_os_str());
                    gtk::prelude::WidgetExt::display(btn)
                        .clipboard()
                        .set_text(&text);
                    let ticket = copy_epoch.get().wrapping_add(1);
                    copy_epoch.set(ticket);
                    btn.set_icon_name("object-select-symbolic");
                    btn.add_css_class("jwm-copy-confirmed");
                    btn.set_tooltip_text(Some("已复制当前目录路径"));
                    let weak_btn = btn.downgrade();
                    let copy_epoch = copy_epoch.clone();
                    gtk::glib::timeout_add_local_once(
                        std::time::Duration::from_millis(1300),
                        move || {
                            if copy_epoch.get() == ticket
                                && let Some(btn) = weak_btn.upgrade()
                            {
                                btn.set_icon_name("edit-copy-symbolic");
                                btn.remove_css_class("jwm-copy-confirmed");
                                btn.set_tooltip_text(Some("复制当前目录路径"));
                            }
                        },
                    );
                }
            }
        });
        viewport.hadjustment().connect_page_size_notify({
            let weak = Rc::downgrade(&bar);
            move |adjustment| {
                let width = adjustment.page_size();
                let Some(bar) = weak.upgrade() else { return };
                let compact = width < COMPACT_WIDTH;
                if width > 0.0 && bar.compact.replace(compact) != compact {
                    // A size allocation can trigger the notification. Rebuild
                    // once GTK has finished laying out the current children.
                    let weak = weak.clone();
                    gtk::glib::idle_add_local_once(move || {
                        if let Some(bar) = weak.upgrade()
                            && let Some(path) = bar.shown.borrow().as_deref()
                        {
                            bar.render(path);
                        }
                    });
                }
            }
        });
        bar
    }

    pub(super) fn show(&self, path: &Path) {
        if self.shown.borrow().as_deref() == Some(path) {
            return;
        }
        self.shown.replace(Some(path.to_path_buf()));
        self.render(path);
    }

    fn render(&self, path: &Path) {
        while let Some(child) = self.children.first_child() {
            self.children.remove(&child);
        }
        let path = crumbs(path);
        let Some((current, parents)) = path.split_last() else {
            return;
        };
        if self.compact.get() {
            self.append_ancestors(parents);
            self.append_current(current);
            return;
        }
        if let Some((root, middle)) = parents.split_first() {
            self.children.append(&self.button(root, 8));
            let split = middle.len().saturating_sub(TAIL_COUNT - 1);
            let (overflow, visible) = middle.split_at(split);
            self.append_ancestors(overflow);
            for ancestor in visible {
                let sep = gtk::Label::new(Some("›"));
                sep.add_css_class("jwm-crumb-sep");
                self.children.append(&sep);
                self.children.append(&self.button(ancestor, 18));
            }
            let sep = gtk::Label::new(Some("›"));
            sep.add_css_class("jwm-crumb-sep");
            self.children.append(&sep);
        }
        self.append_current(current);
    }

    fn append_current(&self, path: &Path) {
        let button = self.button(path, 24);
        button.add_css_class("jwm-current-crumb");
        self.children.append(&button);
    }

    fn append_ancestors(&self, ancestors: &[PathBuf]) {
        if ancestors.is_empty() {
            return;
        }
        let menu = gtk::MenuButton::builder()
            .icon_name("view-more-horizontal-symbolic")
            .tooltip_text("浏览上级目录")
            .build();
        menu.add_css_class("flat");
        crate::browser_chrome::accessible_text(&menu, "浏览上级目录", None);
        let popover = gtk::Popover::new();
        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let viewport = gtk::Viewport::builder().child(&list).build();
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_width(true)
            .propagate_natural_height(true)
            .max_content_height(300)
            .child(&viewport)
            .build();
        for ancestor in ancestors.iter().rev() {
            let row = self.button(ancestor, 48);
            let weak = popover.downgrade();
            row.connect_clicked(move |_| {
                if let Some(popover) = weak.upgrade() {
                    popover.popdown();
                }
            });
            list.append(&row);
        }
        popover.set_child(Some(&scroll));
        menu.set_popover(Some(&popover));
        self.children.append(&menu);
    }

    fn button(&self, path: &Path, width: i32) -> gtk::Button {
        let name = gtk::Label::new(Some(&label(path)));
        name.set_max_width_chars(width);
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        let displayed = jwm_file_core::display_native_name(path.as_os_str());
        let button = gtk::Button::builder()
            .child(&name)
            .tooltip_text(format!(
                "{displayed}\n中键：在新标签页打开 · 右键或 Shift+F10：更多操作"
            ))
            .build();
        button.add_css_class("flat");
        let description = format!("{displayed}。Shift+F10：更多操作");
        crate::browser_chrome::accessible_text(&button, &label(path), Some(&description));
        let (navigate, open_in_tab, path_buf) = (
            self.navigate.clone(),
            self.open_in_tab.clone(),
            path.to_path_buf(),
        );
        button.connect_clicked({
            let path = path_buf.clone();
            move |_| navigate(path.clone())
        });
        let middle = gtk::GestureClick::new();
        middle.set_button(gtk::gdk::BUTTON_MIDDLE);
        middle.connect_pressed({
            let (open_in_tab, path) = (open_in_tab.clone(), path_buf.clone());
            move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                open_in_tab(path.clone());
            }
        });
        button.add_controller(middle);

        let secondary = gtk::GestureClick::new();
        secondary.set_button(gtk::gdk::BUTTON_SECONDARY);
        secondary.connect_pressed({
            let (button, path, open_in_tab) =
                (button.downgrade(), path_buf.clone(), open_in_tab.clone());
            move |gesture, _, _, _| {
                if let Some(button) = button.upgrade() {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    show_context(&button, &path, &open_in_tab, false);
                }
            }
        });
        button.add_controller(secondary);
        let keys = gtk::EventControllerKey::new();
        let weak_button = button.downgrade();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            use gtk::gdk::{Key, ModifierType};
            let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
            if !((key == Key::Menu && modifiers.is_empty())
                || (key == Key::F10 && modifiers == ModifierType::SHIFT_MASK))
            {
                return gtk::glib::Propagation::Proceed;
            }
            if let Some(button) = weak_button.upgrade().filter(|button| button.has_focus()) {
                show_context(&button, &path_buf, &open_in_tab, true);
                gtk::glib::Propagation::Stop
            } else {
                gtk::glib::Propagation::Proceed
            }
        });
        button.add_controller(keys);
        if let Some(attach) = &self.drop_attach {
            attach(&button, path.to_path_buf());
        }
        button
    }
}

fn show_context(button: &gtk::Button, path: &Path, open_in_tab: &Navigate, keyboard: bool) {
    let mut child = button.first_child();
    while let Some(widget) = child {
        if widget.widget_name() == CONTEXT_NAME {
            return;
        }
        child = widget.next_sibling();
    }
    let popover = gtk::Popover::new();
    popover.set_widget_name(CONTEXT_NAME);
    popover.set_parent(button);
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.add_css_class("jwm-crumb-popover");
    let open_tab_btn = gtk::Button::with_label("在新标签页打开");
    open_tab_btn.add_css_class("flat");
    open_tab_btn.connect_clicked({
        let (open_in_tab, path, popover) =
            (open_in_tab.clone(), path.to_path_buf(), popover.downgrade());
        move |_| {
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
            open_in_tab(path.clone());
        }
    });
    let copy_btn = gtk::Button::with_label("复制路径");
    copy_btn.add_css_class("flat");
    copy_btn.connect_clicked({
        let (path, popover) = (path.to_path_buf(), popover.downgrade());
        move |btn| {
            let text = crate::native_path::path_text(&path).0;
            gtk::prelude::WidgetExt::display(btn)
                .clipboard()
                .set_text(&text);
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
        }
    });
    menu_box.append(&open_tab_btn);
    menu_box.append(&copy_btn);
    jwm_content_ui::menu::style_existing(
        &popover,
        &[
            (&open_tab_btn, "tab-new-symbolic"),
            (&copy_btn, "edit-copy-symbolic"),
        ],
    );
    popover.set_child(Some(&menu_box));
    popover.connect_closed(|popover| popover.unparent());
    popover.popup();
    if keyboard {
        open_tab_btn.grab_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breadcrumb_uses_lexical_ancestors_and_preserves_path_bytes() {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = Path::new(std::ffi::OsStr::from_bytes(b"/root/link/../raw\x80/last"));
            let actual: Vec<_> = crumbs(path)
                .iter()
                .map(|part| part.as_os_str().as_bytes().to_vec())
                .collect();
            assert_eq!(
                actual,
                [
                    b"/".as_slice(),
                    b"/root",
                    b"/root/link",
                    b"/root/link/..",
                    b"/root/link/../raw\x80",
                    b"/root/link/../raw\x80/last",
                ],
            );
            assert_eq!(label(Path::new("/root/link/..")), "..");
            assert_eq!(
                label(Path::new(std::ffi::OsStr::from_bytes(b"/root/raw-\x80"))),
                r"raw-\x80"
            );
            assert_eq!(label(Path::new("/root/raw-�")), "raw-�");
            assert_eq!(label(Path::new(r"/root/raw-\x80")), r"raw-\\x80");
        }
        assert_eq!(crumbs(Path::new("/")), vec![PathBuf::from("/")]);
    }
    #[test]
    #[cfg(unix)]
    #[ignore = "requires a private graphical display"]
    fn native_breadcrumb_clicks_use_exact_visible_and_overflow_paths() {
        use std::cell::RefCell;
        use std::os::unix::ffi::OsStrExt;
        gtk::init().unwrap();
        let open = Rc::new(RefCell::new(Vec::new()));
        let opened_in_tab = Rc::new(RefCell::new(Vec::new()));
        let breadcrumb = Breadcrumb::with_new_tab(
            {
                let open = open.clone();
                move |path| open.borrow_mut().push(path)
            },
            {
                let opened_in_tab = opened_in_tab.clone();
                move |path| opened_in_tab.borrow_mut().push(path)
            },
        );
        let path = |raw: &[u8]| PathBuf::from(std::ffi::OsStr::from_bytes(raw));
        let full = path(b"/home/raw\x80/ordinary/raw\x81/target");
        breadcrumb.show(&full);
        let children = breadcrumb.children.observe_children();
        assert_eq!(children.n_items(), 6);
        let visible = children.item(3).and_downcast::<gtk::Button>().unwrap();
        visible.emit_clicked();
        let overflow = children.item(1).and_downcast::<gtk::MenuButton>().unwrap();
        let popover = overflow.popover().unwrap();
        let scroll = popover
            .child()
            .and_downcast::<gtk::ScrolledWindow>()
            .unwrap();
        let contents = scroll
            .child()
            .and_downcast::<gtk::Viewport>()
            .unwrap()
            .child()
            .and_downcast::<gtk::Box>()
            .unwrap();
        let raw = contents
            .first_child()
            .unwrap()
            .next_sibling()
            .and_downcast::<gtk::Button>()
            .unwrap();
        raw.emit_clicked();
        assert_eq!(
            *open.borrow(),
            [
                path(b"/home/raw\x80/ordinary/raw\x81"),
                path(b"/home/raw\x80")
            ]
        );
        let window = gtk::Window::builder()
            .title("JWM breadcrumb keyboard fixture")
            .default_width(190)
            .child(&breadcrumb.container)
            .build();
        window.present();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let context = gtk::glib::MainContext::default();
        while children.n_items() != 2 {
            while context.iteration(false) {}
            assert!(std::time::Instant::now() < deadline, "compact breadcrumb");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let current = children.item(1).and_downcast::<gtk::Button>().unwrap();
        assert!(current.has_css_class("jwm-current-crumb"));
        current.emit_clicked();
        assert_eq!(open.borrow().last(), Some(&full));

        let xdo = |args: &[&str]| {
            let result = std::process::Command::new("timeout")
                .args(["5s", "xdotool"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap()
        };
        let until = |check: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                while context.iteration(false) {}
                if check() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "breadcrumb keyboard state"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        let xid = xdo(&[
            "search",
            "--onlyvisible",
            "--name",
            "^JWM breadcrumb keyboard fixture$",
        ]);
        xdo(&["windowfocus", "--sync", xid.trim()]);
        let options = || {
            let mut child = current.first_child();
            while let Some(widget) = child {
                if widget.widget_name() == CONTEXT_NAME {
                    return widget.downcast::<gtk::Popover>().ok();
                }
                child = widget.next_sibling();
            }
            None
        };
        for (index, key) in ["Menu", "shift+F10"].into_iter().enumerate() {
            assert!(current.grab_focus());
            until(&|| current.has_focus());
            xdo(&["key", "--clearmodifiers", key]);
            until(&|| {
                options()
                    .and_then(|popup| popup.child())
                    .and_then(|menu| menu.first_child())
                    .is_some_and(|action| action.has_focus())
            });
            xdo(&["key", "--clearmodifiers", "Return"]);
            until(&|| opened_in_tab.borrow().len() == index + 1 && options().is_none());
            assert_eq!(opened_in_tab.borrow().last(), Some(&full));
            assert_eq!(open.borrow().len(), 3, "must not navigate the current tab");
        }
        println!("GTK4 X11 breadcrumb: Menu and Shift+F10 opened the exact path in a new tab");
        let ancestors = children.item(0).and_downcast::<gtk::MenuButton>().unwrap();
        let all_parents = ancestors
            .popover()
            .unwrap()
            .child()
            .unwrap()
            .downcast::<gtk::ScrolledWindow>()
            .unwrap()
            .child()
            .unwrap()
            .downcast::<gtk::Viewport>()
            .unwrap()
            .child()
            .unwrap();
        assert_eq!(
            all_parents.observe_children().n_items() as usize,
            crumbs(&full).len() - 1
        );
        let root = all_parents
            .last_child()
            .and_downcast::<gtk::Button>()
            .unwrap();
        root.emit_clicked();
        assert_eq!(open.borrow().last().unwrap(), Path::new("/"));
        breadcrumb.show(Path::new("/"));
        assert_eq!(children.n_items(), 1);
        window.close();
        println!("GTK4 X11 breadcrumb: visible and overflow buttons preserved exact path bytes");
    }
}
