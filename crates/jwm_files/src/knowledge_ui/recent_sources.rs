//! Explicitly opened Knowledge sources, retained per space.

use super::{Job, View, display_path, error_text};
use crate::remote_location::RemoteLocation;
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, IndexChildKey, IndexChildState, observe_index_child,
    open_indexed_preview,
};
use jwm_knowledge::{
    local_source,
    store::{RecentSource, Root, SpaceId, Store, recent_source_time},
};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
};

const CLEAR: gtk::ResponseType = gtk::ResponseType::Other(1);

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::with_label("最近打开…");
    button.set_widget_name("jwm-knowledge-recent-sources");
    button.set_tooltip_text(Some("当前空间最近主动打开的资料"));
    button
}

pub(super) fn connect(view: &Rc<View>, button: &gtk::Button) {
    let weak = Rc::downgrade(view);
    button.connect_clicked(move |_| {
        if let Some(view) = weak.upgrade() {
            view.open_recent_sources();
        }
    });
}

impl View {
    pub(super) fn remember_recent_local(
        self: &Rc<Self>,
        space: SpaceId,
        root: Root,
        path: PathBuf,
        identity: FileIdentity,
    ) {
        let opened = recent_source_time();
        glib::spawn_future_local(async move {
            let _ = gio::spawn_blocking(move || {
                let mut store = Store::from_environment()?;
                verify_local(&store, space, &root, &path, identity)
                    .map_err(|message| std::io::Error::other(message))?;
                store.remember_local_source_at(space, &root, &path, identity, opened)
            })
            .await;
        });
    }

    pub(super) fn remember_recent_remote(
        self: &Rc<Self>,
        space: SpaceId,
        root: String,
        uri: String,
    ) {
        let opened = recent_source_time();
        glib::spawn_future_local(async move {
            let Some(Ok(root_location)) = RemoteLocation::parse(&root) else {
                return;
            };
            let Some(Ok(target)) = RemoteLocation::parse(&uri) else {
                return;
            };
            if !super::remote_sources::within(&root_location, &target) {
                return;
            }
            let cancel = gio::Cancellable::new();
            let Some(parent) = target.parent() else {
                return;
            };
            let verified = glib::future_with_timeout(std::time::Duration::from_secs(30), async {
                super::remote_sources::verify_route(&parent, &cancel).await?;
                let file = gio::File::for_uri(&uri);
                let verification_cancel = cancel.clone();
                let ordinary = gio::spawn_blocking(move || {
                    file.query_info(
                        "standard::type,standard::is-symlink",
                        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                        Some(&verification_cancel),
                    )
                    .is_ok_and(|info| {
                        info.file_type() == gio::FileType::Regular && !info.is_symlink()
                    })
                })
                .await
                .map_err(|_| "无法核对远程资料。".to_owned())?;
                if !ordinary {
                    return Err("远程资料不是普通文件。".to_owned());
                }
                super::remote_sources::verify_route(&parent, &cancel).await
            })
            .await;
            if !matches!(verified, Ok(Ok(()))) {
                cancel.cancel();
                return;
            }
            let _ = gio::spawn_blocking(move || {
                Store::from_environment()?.remember_remote_source_at(space, &root, &uri, opened)
            })
            .await;
        });
    }

    fn open_recent_sources(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(space) = self.current().and_then(|state| state.space) else {
            return;
        };
        self.run(
            Job::Read,
            None,
            move |store, _| store.recent_sources(space).map_err(error_text),
            move |view, items| view.present_recent_sources(space, items),
        );
    }

    fn present_recent_sources(self: &Rc<Self>, space: SpaceId, items: Vec<RecentSource>) {
        let Some(parent) = self.reader.root().and_downcast::<gtk::Window>() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title("最近打开的资料")
            .transient_for(&parent)
            .destroy_with_parent(true)
            .modal(true)
            .default_width(580)
            .build();
        dialog.set_widget_name("jwm-knowledge-recent-dialog");
        let list = gtk::ListBox::new();
        list.set_widget_name("jwm-knowledge-recent-list");
        list.set_activate_on_single_click(false);
        for item in &items {
            let (name, path) = match item {
                RecentSource::Local { path, .. } => (
                    path.file_name()
                        .map(jwm_file_core::display_native_name)
                        .unwrap_or_else(|| display_path(path)),
                    display_path(path),
                ),
                RecentSource::Sftp { uri, .. } => (
                    uri.rsplit('/').next().unwrap_or(uri).to_owned(),
                    uri.clone(),
                ),
            };
            let body = gtk::Box::new(gtk::Orientation::Vertical, 3);
            body.set_margin_top(8);
            body.set_margin_bottom(8);
            body.set_margin_start(10);
            body.set_margin_end(10);
            let title = gtk::Label::builder()
                .label(name)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            title.add_css_class("heading");
            let detail = gtk::Label::builder()
                .label(&path)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build();
            detail.add_css_class("dim-label");
            body.append(&title);
            body.append(&detail);
            let row = gtk::ListBoxRow::builder()
                .child(&body)
                .tooltip_text(path)
                .build();
            list.append(&row);
        }
        if let Some(row) = list.row_at_index(0) {
            list.select_row(Some(&row));
        }
        let placeholder = gtk::Label::builder()
            .label("当前空间还没有主动打开的资料。")
            .margin_top(20)
            .margin_bottom(20)
            .build();
        list.set_placeholder(Some(&placeholder));
        dialog.content_area().append(
            &gtk::ScrolledWindow::builder()
                .min_content_height(140)
                .max_content_height(480)
                .propagate_natural_height(true)
                .child(&list)
                .build(),
        );
        dialog.add_button("关闭", gtk::ResponseType::Cancel);
        dialog
            .add_button("清空记录", CLEAR)
            .set_sensitive(!items.is_empty());
        let open = dialog.add_button("打开资料", gtk::ResponseType::Accept);
        open.set_widget_name("jwm-knowledge-recent-open");
        open.set_sensitive(!items.is_empty());
        dialog.set_default_response(gtk::ResponseType::Accept);
        let weak_dialog = dialog.downgrade();
        list.connect_row_activated(move |_, _| {
            if let Some(dialog) = weak_dialog.upgrade() {
                dialog.response(gtk::ResponseType::Accept);
            }
        });
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            let index = list.selected_row().map(|row| row.index() as usize);
            dialog.destroy();
            let Some(view) = weak
                .upgrade()
                .filter(|view| view.current().and_then(|state| state.space) == Some(space))
            else {
                return;
            };
            if response == CLEAR {
                view.run(
                    Job::Write,
                    None,
                    move |mut store, _| store.clear_recent_sources(space).map_err(error_text),
                    |view, ()| view.status.set_text("已清空当前空间的最近打开记录。"),
                );
            } else if response == gtk::ResponseType::Accept
                && let Some(item) = index.and_then(|index| items.get(index)).cloned()
            {
                view.reopen_recent_source(space, item);
            }
        });
        dialog.present();
    }

    fn reopen_recent_source(self: &Rc<Self>, space: SpaceId, item: RecentSource) {
        match item {
            RecentSource::Local {
                root,
                path,
                identity,
            } => {
                let previous = root.path.clone();
                let target = path.clone();
                self.run(
                    Job::Read,
                    None,
                    move |mut store, _| {
                        let recent = RecentSource::Local {
                            root: root.clone(),
                            path: path.clone(),
                            identity,
                        };
                        if !store
                            .recent_sources(space)
                            .map_err(error_text)?
                            .contains(&recent)
                        {
                            return Err("此记录或其来源已移除。".into());
                        }
                        verify_local(&store, space, &root, &path, identity)?;
                        store
                            .remember_local_source(space, &root, &path, identity)
                            .map_err(error_text)
                    },
                    move |view, ()| view.reveal_source_path(previous, target, identity),
                );
            }
            RecentSource::Sftp { root, uri } => {
                let Some(Ok(root_location)) = RemoteLocation::parse(&root) else {
                    return;
                };
                let Some(Ok(target)) = RemoteLocation::parse(&uri) else {
                    return;
                };
                self.run(
                    Job::Read,
                    None,
                    move |mut store, _| {
                        let recent = RecentSource::Sftp {
                            root: root.clone(),
                            uri: uri.clone(),
                        };
                        if !store
                            .recent_sources(space)
                            .map_err(error_text)?
                            .contains(&recent)
                        {
                            return Err("此记录或其远程来源已移除。".into());
                        }
                        store
                            .remember_remote_source(space, &root, &uri)
                            .map_err(error_text)
                    },
                    move |view, ()| {
                        super::remote_sources::reveal_recent(view, root_location, target)
                    },
                );
            }
        }
    }
}

fn verify_local(
    store: &Store,
    space: SpaceId,
    root: &Root,
    path: &Path,
    expected: FileIdentity,
) -> Result<(), String> {
    if !store.roots(space).map_err(error_text)?.contains(root) {
        return Err("来源已从当前空间移除。".into());
    }
    let root_identity = local_source::root_identity(&root.path).map_err(error_text)?;
    if root_identity.key_bytes().as_slice() != root.identity {
        return Err("来源目录已改变。".into());
    }
    let relative = path.strip_prefix(&root.path).map_err(error_text)?;
    let parent = relative.parent().ok_or("资料路径无效。")?;
    let parent_path = if parent.as_os_str().is_empty() {
        root.path.clone()
    } else {
        root.path.join(parent)
    };
    let parent_identity = local_source::root_identity(&parent_path).map_err(error_text)?;
    let root_identity = FileIdentity {
        device: root_identity.device,
        inode: root_identity.inode,
    };
    let key = IndexChildKey {
        directory: parent.to_owned(),
        directory_identity: FileIdentity {
            device: parent_identity.device,
            inode: parent_identity.inode,
        },
        name: relative.file_name().ok_or("资料路径无效。")?.to_owned(),
    };
    let cancel = Cancellation::default();
    if !matches!(observe_index_child(&root.path,root_identity,&key,&cancel).map_err(error_text)?,IndexChildState::Present{kind:FileKind::Regular,identity}if identity==expected)
    {
        return Err("最近打开的文件已被替换或移除。".into());
    }
    let source = open_indexed_preview(
        &root.path,
        root_identity,
        relative,
        key.directory_identity,
        expected,
        &cancel,
    )
    .map_err(error_text)?;
    source.verify(&cancel).map_err(error_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    fn find<T: IsA<gtk::Widget> + Clone + 'static>(widget: &gtk::Widget, name: &str) -> Option<T> {
        if widget.widget_name() == name
            && let Ok(child) = widget.clone().downcast::<T>()
        {
            return Some(child);
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(found) = find(&widget, name) {
                return Some(found);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn until(mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !check() {
            assert!(
                Instant::now() < deadline,
                "recent source UI did not reach the expected state"
            );
            for _ in 0..24 {
                if !glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires an isolated GTK display and XDG profile"]
    fn native_recent_sources_ignore_default_preview_reopen_and_clear() {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated profile"));
        assert!(data.starts_with(std::env::temp_dir()));
        let source = data.join("recent-native");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("one.md"), "# One\n").unwrap();
        fs::write(source.join("two.md"), "# Two\n").unwrap();
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Recent UI").unwrap();
        let root = Root {
            path: source.clone(),
            identity: local_source::root_identity(&source)
                .unwrap()
                .key_bytes()
                .to_vec(),
        };
        store.allow_root(space, &source, &root.identity).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.KnowledgeRecentAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &source,
            &source,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        window.set_default_size(1200, 800);
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        let rows = find::<gtk::ListBox>(window.upcast_ref(), "jwm-knowledge-source-files").unwrap();
        until(|| rows.row_at_index(1).is_some());
        assert!(store.recent_sources(space).unwrap().is_empty());
        rows.select_row(rows.row_at_index(1).as_ref());
        until(|| {
            store
                .recent_sources(space)
                .is_ok_and(|items| items.len() == 1)
        });
        let remembered = store.recent_sources(space).unwrap()[0].clone();
        let RecentSource::Local { path, .. } = remembered else {
            panic!("local entry expected")
        };
        let filter =
            find::<gtk::Entry>(window.upcast_ref(), "jwm-knowledge-source-filter").unwrap();
        filter.set_text("no-match");
        until(|| rows.row_at_index(0).is_none());
        let recent =
            find::<gtk::Button>(window.upcast_ref(), "jwm-knowledge-recent-sources").unwrap();
        recent.emit_clicked();
        let dialog = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
                .find(|dialog| {
                    dialog.widget_name() == "jwm-knowledge-recent-dialog" && dialog.is_mapped()
                })
        };
        until(|| dialog().is_some());
        dialog().unwrap().response(gtk::ResponseType::Accept);
        let preview = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|window| window.downcast::<gtk::Window>().ok())
                .find(|window| window.title().as_deref() == Some("资料预览") && window.is_mapped())
        };
        until(|| {
            preview().is_some_and(|preview| {
                find::<gtk::Label>(preview.upcast_ref(), "jwm-knowledge-source-preview-title")
                    .is_some_and(|title| {
                        title.text().as_str()
                            == path.file_name().unwrap().to_string_lossy().as_ref()
                    })
            })
        });
        assert_eq!(filter.text().as_str(), "no-match");
        preview().unwrap().close();
        until(|| recent.is_sensitive());
        recent.emit_clicked();
        until(|| dialog().is_some());
        dialog().unwrap().response(CLEAR);
        until(|| {
            store
                .recent_sources(space)
                .is_ok_and(|items| items.is_empty())
        });
        assert!(store.documents(space, None).unwrap().is_empty());
        window.close();
    }
}
