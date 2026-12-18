//! One editor for creating and renaming entries in a pinned local directory.
//! The snapshot provides early feedback. The worker still verifies identities
//! and performs the actual no-replace operation against the directory handle.
use crate::{Mutation, rename_selection_end};
use gtk4::{self as gtk, prelude::*};
use jwm_content_ui::forms::{self, Form, Tone};
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    path::Path,
    rc::Rc,
};

struct Rules {
    existing: HashSet<OsString>,
    original: Option<OsString>,
    show_hidden: bool,
}

impl Rules {
    fn check(&self, name: &str, target: Option<&str>) -> (bool, Tone, &'static str) {
        let os = OsStr::new(name);
        if name.is_empty() {
            (false, Tone::Info, "")
        } else if !jwm_file_core::is_single_name(os) {
            (false, Tone::Error, "名称不能包含 /，也不能为 . 或 ..")
        } else if self.original.as_deref() == Some(os) {
            (false, Tone::Info, "")
        } else if self.existing.contains(os) {
            (false, Tone::Warning, "当前目录已有同名项目，请换一个名称。")
        } else if target == Some("") {
            (false, Tone::Info, "请输入链接指向的目标路径。")
        } else if name.starts_with('.') && !self.show_hidden {
            (
                true,
                Tone::Info,
                "以 . 开头的名称会隐藏。完成后将自动显示隐藏项。",
            )
        } else {
            (true, Tone::Info, "")
        }
    }
}

pub(super) struct NameForm {
    dialog: gtk::Dialog,
    name: gtk::Entry,
    target: Option<gtk::Entry>,
    selection_end: i32,
    rules: Rc<Rules>,
}

impl NameForm {
    pub fn new(
        parent: &gtk::ApplicationWindow,
        mutation: &Mutation,
        path: &Path,
        existing: HashSet<OsString>,
        show_hidden: bool,
    ) -> Self {
        let (icon, field_name) = match mutation {
            Mutation::NewFolder => ("folder-new-symbolic", "文件夹名称"),
            Mutation::NewFile => ("document-new-symbolic", "文件名称"),
            Mutation::Rename { .. } => ("document-edit-symbolic", "新名称"),
            Mutation::NewSymlink(_) => ("insert-link-symbolic", "链接名称"),
        };
        let dialog = forms::dialog(
            parent,
            mutation.title(),
            462,
            "取消",
            mutation.operation(),
            forms::Action::Submit,
        );
        crate::browser_chrome::style(&dialog);
        let form = Form::in_dialog(&dialog, icon, mutation.operation(), "");
        form.location(&format!(
            "位置：{}",
            jwm_file_core::display_native_name(path.as_os_str())
        ));
        let name = gtk::Entry::builder()
            .placeholder_text(mutation.placeholder())
            .activates_default(true)
            .build();
        name.set_widget_name("jwm-files-name");
        let mut selection_end = -1;
        let original = if let Mutation::Rename { source, kind, .. } = mutation {
            if let Some(initial) = source.to_str() {
                name.set_text(initial);
                selection_end = rename_selection_end(initial, *kind);
            } else {
                form.location(&format!(
                    "原名：{}",
                    jwm_file_core::display_native_name(source)
                ));
            }
            Some(source.clone())
        } else {
            None
        };
        form.field(field_name, &name);
        let target = if let Mutation::NewSymlink(prefill) = mutation {
            name.set_widget_name("jwm-files-symlink-name");
            let target = gtk::Entry::builder()
                .placeholder_text("例如：../config.toml 或 /usr/bin/env")
                .activates_default(true)
                .build();
            target.set_widget_name("jwm-files-symlink-target");
            if let Some(text) = prefill.to_str().filter(|s| !s.is_empty()) {
                target.set_text(text);
                name.set_text(&format!("{text} (link)"));
            }
            form.field("指向目标（相对路径或绝对路径）", &target);
            Some(target)
        } else {
            None
        };
        let hint = forms::feedback();
        hint.set_widget_name("jwm-files-name-hint");
        form.root.append(&hint);
        let rules = Rc::new(Rules {
            existing,
            original,
            show_hidden,
        });
        let update = {
            let rules = rules.clone();
            let name = name.downgrade();
            let target = target.as_ref().map(|entry| entry.downgrade());
            let dialog = dialog.downgrade();
            move || {
                let (Some(name), Some(dialog)) = (name.upgrade(), dialog.upgrade()) else {
                    return;
                };
                let target = target
                    .as_ref()
                    .and_then(|entry| entry.upgrade())
                    .map(|entry| entry.text());
                let (valid, tone, message) = rules.check(&name.text(), target.as_deref());
                dialog.set_response_sensitive(gtk::ResponseType::Accept, valid);
                name.remove_css_class("warning");
                name.remove_css_class("error");
                match tone {
                    Tone::Warning => name.add_css_class("warning"),
                    Tone::Error => name.add_css_class("error"),
                    Tone::Info => {}
                }
                forms::set_feedback(&hint, tone, message);
            }
        };
        update();
        if let Some(target) = &target {
            let update = update.clone();
            target.connect_changed(move |_| update());
        }
        name.connect_changed(move |_| update());
        Self {
            dialog,
            name,
            target,
            selection_end,
            rules,
        }
    }

    pub fn present(
        self,
        mutation: Mutation,
        respond: impl FnOnce(Option<(Mutation, OsString)>) + 'static,
    ) {
        let Self {
            dialog,
            name,
            target,
            selection_end,
            rules,
        } = self;
        let callback = std::cell::Cell::new(Some(respond));
        let entry = name.clone();
        dialog.connect_response(move |dialog, decision| {
            let result = if decision == gtk::ResponseType::Accept {
                let text = entry.text();
                let target = target.as_ref().map(|entry| entry.text());
                // Programmatic responses can bypass a disabled GTK button.
                if !rules.check(&text, target.as_deref()).0 {
                    return;
                }
                let mut action = mutation.clone();
                if let (Mutation::NewSymlink(path), Some(target)) = (&mut action, target) {
                    *path = OsString::from(target.as_str());
                }
                Some((action, OsString::from(text.as_str())))
            } else {
                None
            };
            if let Some(respond) = callback.take() {
                dialog.destroy();
                respond(result);
            }
        });
        dialog.present();
        name.grab_focus();
        name.select_region(0, selection_end);
    }
}
