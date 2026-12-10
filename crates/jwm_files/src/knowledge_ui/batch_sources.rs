//! One explicit, atomic intake of multiple local source directories.
use super::{Job, View, error_text, unified_sources};
use crate::device_release;
use gtk4::{self as gtk, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    local_source,
    store::{Root, SpaceId, Store},
};
use std::{
    collections::HashSet,
    path::{Component, PathBuf},
    rc::Rc,
};

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::with_label("批量添加本地目录…");
    button.set_widget_name("jwm-knowledge-batch-add");
    button.set_sensitive(false);
    button.set_tooltip_text(Some(
        "每行一个绝对目录路径，全部核对成功后一次加入空间并建立索引",
    ));
    button
}
pub(super) fn connect(view: &Rc<View>, button: &gtk::Button) {
    let weak = Rc::downgrade(view);
    button.connect_clicked(move |_| {
        if let Some(view) = weak.upgrade() {
            view.open_batch_sources()
        }
    });
}
impl View {
    pub(super) fn open_batch_sources(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(space) = self.current().and_then(|state| state.space) else {
            return;
        };
        self.run(
            Job::Read,
            None,
            move |store, _| store.root_revision(space).map_err(error_text),
            move |view, revision| {
                if view.current().and_then(|state| state.space) == Some(space) {
                    present(view, space, revision);
                }
            },
        );
    }
}
fn present(view: &Rc<View>, space: SpaceId, revision: i64) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title("批量添加本地来源")
        .transient_for(&parent)
        .modal(true)
        .default_width(620)
        .default_height(360)
        .build();
    dialog.set_widget_name("jwm-knowledge-batch-sources-dialog");
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    let save = dialog.add_button("核对并全部加入", gtk::ResponseType::Accept);
    save.set_widget_name("jwm-knowledge-batch-source-save");
    save.add_css_class("suggested-action");
    let content = dialog.content_area();
    content.set_spacing(8);
    {
        let margin = 6;
        content.set_margin_top(margin);
        content.set_margin_bottom(margin);
        content.set_margin_start(margin);
        content.set_margin_end(margin);
    }
    let hint = gtk::Label::new(Some(
        "每行一个本地绝对目录路径。现有目录会保留；全部核对成功后一起加入并建立索引。本地与 SSH 来源合计最多 20 个。",
    ));
    hint.set_wrap(true);
    hint.set_xalign(0.0);
    content.append(&hint);
    let paths = gtk::TextView::builder()
        .monospace(true)
        .wrap_mode(gtk::WrapMode::None)
        .vexpand(true)
        .build();
    paths.set_widget_name("jwm-knowledge-batch-source-paths");
    let scroll = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(&paths)
        .build();
    content.append(&scroll);
    let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
    status.set_widget_name("jwm-knowledge-batch-source-status");
    content.append(&status);
    let weak = Rc::downgrade(view);
    let entries = paths.clone();
    dialog.connect_response(move |dialog, response| {
        if response != gtk::ResponseType::Accept {
            dialog.close();
            return;
        }
        let buffer = entries.buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let paths = match parse_paths(&text) {
            Ok(paths) => paths,
            Err(error) => {
                status.set_text(&error);
                return;
            }
        };
        let Some(view) = weak.upgrade().filter(|view| {
            view.current().and_then(|state| state.space) == Some(space)
                && view.pending.borrow().is_none()
        }) else {
            status.set_text("当前空间已改变，请重新打开添加窗口。");
            return;
        };
        let borrowed = paths.iter().map(PathBuf::as_path).collect::<Vec<_>>();
        let guard = match device_release::hold_transfer(&borrowed) {
            Ok(guard) => guard,
            Err(error) => {
                status.set_text(error);
                return;
            }
        };
        dialog.close();
        view.status.set_text("正在核对所有来源目录…");
        view.run(
            Job::Write,
            Some(guard),
            move |mut store, cancel| {
                let roots = observe(&paths, &cancel)?;
                attach(&mut store, space, revision, &roots, &cancel)?;
                Ok(roots.len())
            },
            move |view, count| {
                view.status
                    .set_text(&format!("已一起加入 {count} 个来源目录，正在建立索引。"));
                if view.current().and_then(|state| state.space) != Some(space) {
                    return;
                }
                if let Some(state) = view.update(|state| {
                    state.intake = None;
                    state.root = None;
                    state.document = None;
                    state.pdf_page = None;
                    state.show_collected = false;
                    state.location = unified_sources::Location::All;
                    state.unified_preferences = unified_sources::Preferences::default();
                }) {
                    view.unified_sources.invalidate();
                    view.search.reset_index_attempt();
                    view.refresh(state);
                }
            },
        );
    });
    dialog.present();
    paths.grab_focus();
}
fn parse_paths(text: &str) -> Result<Vec<PathBuf>, String> {
    if text.len() > 128 * 1024 {
        return Err("目录列表过长。".into());
    }
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for (line, value) in text.lines().enumerate() {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if value.len() > 4096 || value.chars().any(char::is_control) {
            return Err(format!("第 {} 行路径无效。", line + 1));
        }
        let path = PathBuf::from(value);
        if !path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
        {
            return Err(format!(
                "第 {} 行必须是无上级跳转的本地绝对目录。",
                line + 1
            ));
        }
        let path = path
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .collect::<PathBuf>();
        if seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    if paths.is_empty() || paths.len() > 20 {
        return Err("请填写 1–20 个不同的本地目录。".into());
    }
    Ok(paths)
}
fn observe(paths: &[PathBuf], cancel: &Cancellation) -> Result<Vec<Root>, String> {
    paths
        .iter()
        .map(|path| {
            cancel.check().map_err(error_text)?;
            let identity = local_source::root_identity(path)
                .map_err(|error| format!("无法核对目录 {}：{error}", super::display_path(path)))?;
            Ok(Root {
                path: path.clone(),
                identity: identity.key_bytes().to_vec(),
            })
        })
        .collect()
}
fn attach(
    store: &mut Store,
    space: SpaceId,
    revision: i64,
    roots: &[Root],
    cancel: &Cancellation,
) -> Result<(), String> {
    // Recheck all observations immediately before the one atomic database write.
    // Store remains filesystem-agnostic, just like the single-root intake path.
    for root in roots {
        cancel.check().map_err(error_text)?;
        let identity = local_source::root_identity(&root.path).map_err(error_text)?;
        if identity.key_bytes().as_slice() != root.identity {
            return Err(format!(
                "目录 {} 已改变，整个批次未加入。",
                super::display_path(&root.path)
            ));
        }
    }
    cancel.check().map_err(error_text)?;
    store
        .allow_roots_and_refresh(space, roots, revision)
        .map_err(|error| format!("未加入任何目录：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_preserve_internal_spaces_and_normalize_deduplicate() {
        assert_eq!(
            parse_paths(" /tmp/a b/\n/tmp/a b\n\n/tmp/./c ").unwrap(),
            vec![PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/c")]
        );
        for invalid in [
            "relative",
            "/tmp/../other",
            "sftp://host/path",
            "/tmp/a\0b",
            "",
        ] {
            assert!(parse_paths(invalid).is_err());
        }
    }
    #[test]
    fn replaced_root_aborts_entire_intake_before_any_grant_or_index_job() {
        let dir = std::env::temp_dir().join(format!(
            "jwm-batch-intake-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let mut store = Store::at(&dir.join("knowledge")).unwrap();
        let space = store.create_space("Batch").unwrap();
        let rev = store.root_revision(space).unwrap();
        let roots = observe(&[a, b.clone()], &Cancellation::default()).unwrap();
        std::fs::rename(&b, dir.join("old-b")).unwrap();
        std::fs::create_dir(&b).unwrap();
        assert!(attach(&mut store, space, rev, &roots, &Cancellation::default()).is_err());
        assert!(store.roots(space).unwrap().is_empty());
        assert!(store.pending_index_refreshes(space).unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod native {
    use super::*;
    use gtk4::{gio, glib};
    fn find(root: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
        if root.widget_name() == name {
            return Some(root.clone());
        }
        let mut child = root.first_child();
        while let Some(widget) = child {
            if let Some(found) = find(&widget, name) {
                return Some(found);
            }
            child = widget.next_sibling();
        }
        None
    }
    fn wait(reason: &str, mut ready: impl FnMut() -> bool) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !ready() {
            while glib::MainContext::default().iteration(false) {}
            assert!(
                std::time::Instant::now() < until,
                "native batch intake timed out: {reason}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    #[test]
    #[ignore = "requires isolated native GTK display and XDG profile"]
    fn native_batch_dialog_attaches_two_directories_and_scans() {
        let data =
            PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
        assert!(data.starts_with(std::env::temp_dir()));
        let base = data.join("batch-native");
        let first = base.join("first");
        let second = base.join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("one.md"), "# One\n").unwrap();
        std::fs::write(second.join("two.md"), "# Two\n").unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Batch native").unwrap();
        let current = base.join("current");
        std::fs::create_dir_all(&current).unwrap();
        let witness = local_source::root_identity(&current).unwrap();
        store
            .allow_root(space, &current, &witness.key_bytes())
            .unwrap();
        drop(store);
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.BatchSourcesAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &current,
            &current,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        window.activate_action("win.knowledge", None).unwrap();
        let button: gtk::Button = find(window.upcast_ref(), "jwm-knowledge-batch-add")
            .expect("batch sidebar entry")
            .downcast()
            .unwrap();
        wait("sidebar action enabled", || button.is_sensitive());
        button.emit_clicked();
        wait("batch dialog opened", || {
            gtk::Window::list_toplevels()
                .iter()
                .any(|w| w.widget_name() == "jwm-knowledge-batch-sources-dialog")
        });
        let dialog: gtk::Dialog = gtk::Window::list_toplevels()
            .into_iter()
            .find(|w| w.widget_name() == "jwm-knowledge-batch-sources-dialog")
            .unwrap()
            .downcast()
            .unwrap();
        let input: gtk::TextView = find(dialog.upcast_ref(), "jwm-knowledge-batch-source-paths")
            .unwrap()
            .downcast()
            .unwrap();
        input
            .buffer()
            .set_text(&format!("{}\n{}\n", first.display(), second.display()));
        dialog.response(gtk::ResponseType::Accept);
        wait("batch roots committed", || {
            Store::from_environment()
                .unwrap()
                .roots(space)
                .unwrap()
                .len()
                == 3
        });
        wait("default combined inventory populated", || {
            find(window.upcast_ref(), "jwm-knowledge-unified-summary")
                .and_then(|w| w.downcast::<gtk::Label>().ok())
                .is_some_and(|label| label.text().contains("2 项资料"))
        });
        window.close();
    }
}
