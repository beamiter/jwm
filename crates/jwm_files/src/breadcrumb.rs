use gtk::prelude::*;
use gtk4 as gtk;
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
};

const TAIL_COUNT: usize = 2;
const COMPACT_WIDTH: f64 = 270.0;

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

pub(super) struct Breadcrumb {
    pub(super) container: gtk::Box,
    children: gtk::Box,
    shown: RefCell<Option<PathBuf>>,
    compact: Cell<bool>,
    navigate: Navigate,
}

impl Breadcrumb {
    pub(super) fn new(navigate: impl Fn(PathBuf) + 'static) -> Rc<Self> {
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
            .min_content_width(80)
            .propagate_natural_height(true)
            .child(&children)
            .build();
        container.append(&viewport);
        let edit = gtk::Button::from_icon_name("document-edit-symbolic");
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
                self.children.append(&gtk::Label::new(Some("›")));
                self.children.append(&self.button(ancestor, 18));
            }
            self.children.append(&gtk::Label::new(Some("›")));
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
        let button = gtk::Button::builder()
            .child(&name)
            .tooltip_text(jwm_file_core::display_native_name(path.as_os_str()))
            .build();
        button.add_css_class("flat");
        let (navigate, path) = (self.navigate.clone(), path.to_path_buf());
        button.connect_clicked(move |_| navigate(path.clone()));
        button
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
        let breadcrumb = Breadcrumb::new({
            let open = open.clone();
            move |path| open.borrow_mut().push(path)
        });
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
