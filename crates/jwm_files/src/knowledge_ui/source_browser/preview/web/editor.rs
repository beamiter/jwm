//! Native editor with per-source drafts and optimistic local saves.

use super::{Source, Target, limit};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_content_core::FileVersion;
use jwm_file_core::Cancellation;
use jwm_knowledge::{local_source, store::Store};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    os::unix::ffi::OsStrExt,
    rc::Rc,
    time::Duration,
};

type Change = Box<dyn Fn(String)>;
type Saved = Box<dyn Fn(Source)>;

#[derive(Clone)]
struct Draft {
    source: Source,
    original: String,
    text: String,
    version: Option<FileVersion>,
}

pub(super) struct Pane {
    page: gtk::Box,
    toggle: gtk::ToggleButton,
    text: gtk::TextView,
    save: gtk::Button,
    revert: gtk::Button,
    reload: gtk::Button,
    refresh: gtk::Button,
    status: gtk::Label,
    drafts: RefCell<HashMap<String, Draft>>,
    active: RefCell<Option<String>>,
    rebuilding: Cell<bool>,
    busy: Cell<bool>,
    epoch: Cell<u64>,
    changed: RefCell<Vec<Change>>,
    saved: RefCell<Vec<Saved>>,
}

impl Pane {
    pub(super) fn new() -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        page.set_widget_name("jwm-knowledge-live-editor");
        page.set_vexpand(true);
        let toggle = gtk::ToggleButton::with_label("分屏编辑");
        toggle.set_widget_name("jwm-knowledge-live-editor-toggle");
        let text = gtk::TextView::builder()
            .editable(true)
            .monospace(true)
            .left_margin(10)
            .right_margin(10)
            .top_margin(8)
            .bottom_margin(8)
            .build();
        text.set_widget_name("jwm-knowledge-live-editor-text");
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let save = gtk::Button::with_label("保存");
        save.set_widget_name("jwm-knowledge-live-editor-save");
        let revert = gtk::Button::with_label("还原草稿");
        revert.set_widget_name("jwm-knowledge-live-editor-revert");
        let reload = gtk::Button::with_label("重新读取文件");
        reload.set_widget_name("jwm-knowledge-live-editor-reload");
        let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
        refresh.set_widget_name("jwm-knowledge-live-editor-refresh");
        refresh.set_tooltip_text(Some("刷新当前草稿的预览（Ctrl+Enter）"));
        crate::browser_chrome::accessible_text(&refresh, "刷新草稿预览", None);
        refresh.set_sensitive(false);
        let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
        status.set_widget_name("jwm-knowledge-live-editor-status");
        actions.append(&save);
        actions.append(&revert);
        actions.append(&reload);
        actions.append(&refresh);
        page.append(&actions);
        page.append(&status);
        page.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .child(&text)
                .build(),
        );
        page.set_visible(false);
        let pane = Rc::new(Self {
            page,
            toggle,
            text,
            save,
            revert,
            reload,
            refresh,
            status,
            drafts: RefCell::default(),
            active: RefCell::default(),
            rebuilding: Cell::default(),
            busy: Cell::default(),
            epoch: Cell::default(),
            changed: RefCell::default(),
            saved: RefCell::default(),
        });
        let weak = Rc::downgrade(&pane);
        pane.toggle.connect_toggled(move |toggle| {
            if let Some(pane) = weak.upgrade() {
                pane.page.set_visible(toggle.is_active());
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.text.buffer().connect_changed(move |buffer| {
            let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) else {
                return;
            };
            let Some(key) = pane.active.borrow().clone() else {
                return;
            };
            let text = buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .to_string();
            if let Some(draft) = pane.drafts.borrow_mut().get_mut(&key) {
                draft.text = text;
            }
            pane.sync();
            let epoch = pane.epoch.get().wrapping_add(1);
            pane.epoch.set(epoch);
            let weak = Rc::downgrade(&pane);
            glib::timeout_add_local_once(Duration::from_millis(350), move || {
                if let Some(pane) = weak.upgrade().filter(|pane| pane.epoch.get() == epoch) {
                    pane.emit();
                }
            });
        });
        let weak = Rc::downgrade(&pane);
        pane.save.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.save();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.revert.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.revert();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.reload.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.reload();
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.refresh.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.refresh_preview();
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_name(Some("jwm-knowledge-live-editor-keys"));
        let weak = Rc::downgrade(&pane);
        keys.connect_key_pressed(move |_, key, _, mods| {
            if key == gdk::Key::s
                && mods.contains(gdk::ModifierType::CONTROL_MASK)
                && let Some(pane) = weak.upgrade()
            {
                pane.save();
                return glib::Propagation::Stop;
            }
            if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
                && mods & gtk::accelerator_get_default_mod_mask() == gdk::ModifierType::CONTROL_MASK
                && let Some(pane) = weak.upgrade()
            {
                pane.refresh_preview();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        pane.text.add_controller(keys);
        pane
    }
    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }
    pub(super) fn toggle(&self) -> &gtk::ToggleButton {
        &self.toggle
    }
    pub(super) fn connect_changed(&self, changed: impl Fn(String) + 'static) {
        self.changed.borrow_mut().push(Box::new(changed));
    }
    pub(super) fn connect_saved(&self, saved: impl Fn(Source) + 'static) {
        self.saved.borrow_mut().push(Box::new(saved));
    }
    pub(super) fn source(&self) -> Option<Source> {
        self.active.borrow().as_ref().and_then(|key| {
            self.drafts
                .borrow()
                .get(key)
                .map(|draft| draft.source.clone())
        })
    }
    pub(super) fn status_message(&self, message: &str) {
        self.status.set_text(message);
    }
    pub(super) fn known_source(&self, source: &Source) -> Option<Source> {
        self.drafts
            .borrow()
            .get(&source_key(source))
            .map(|draft| draft.source.clone())
    }
    pub(super) fn has_draft(&self, source: &Source) -> bool {
        self.drafts
            .borrow()
            .get(&source_key(source))
            .is_some_and(|draft| draft.original != draft.text)
    }
    pub(super) fn activate_existing(&self, source: &Source) -> bool {
        let key = source_key(source);
        if !self.drafts.borrow().contains_key(&key) {
            return false;
        }
        self.active.replace(Some(key));
        self.render();
        true
    }
    pub(super) fn text(&self) -> Option<String> {
        self.active.borrow().as_ref().and_then(|key| {
            self.drafts
                .borrow()
                .get(key)
                .map(|draft| draft.text.clone())
        })
    }
    pub(super) fn set_document(
        &self,
        source: Source,
        original: String,
        version: Option<FileVersion>,
    ) {
        let key = source_key(&source);
        {
            let mut drafts = self.drafts.borrow_mut();
            match drafts.get_mut(&key) {
                Some(draft) if draft.text != draft.original => {
                    draft.source = source;
                }
                _ => {
                    drafts.insert(
                        key.clone(),
                        Draft {
                            source,
                            original: original.clone(),
                            text: original,
                            version,
                        },
                    );
                }
            }
        }
        self.active.replace(Some(key));
        self.render();
    }
    pub(super) fn clear(&self) {
        self.active.take();
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.toggle.set_active(false);
    }
    fn render(&self) {
        let text = self.text().unwrap_or_default();
        self.rebuilding.set(true);
        self.text.buffer().set_text(&text);
        self.rebuilding.set(false);
        self.sync();
    }
    fn sync(&self) {
        let active = self.active.borrow();
        let drafts = self.drafts.borrow();
        let draft = active.as_ref().and_then(|key| drafts.get(key));
        let dirty = draft.is_some_and(|draft| draft.text != draft.original);
        let local = draft.is_some_and(|draft| matches!(draft.source.target, Target::Local { .. }));
        self.save.set_sensitive(dirty && local && !self.busy.get());
        self.revert.set_sensitive(dirty && !self.busy.get());
        self.reload.set_sensitive(local && !self.busy.get());
        self.refresh
            .set_sensitive(draft.is_some() && !self.busy.get());
        self.text.set_editable(!self.busy.get());
        self.status.set_text(if dirty {
            if local {
                "草稿已修改，预览会自动更新。"
            } else {
                "远程草稿可实时预览，可导出保存到本机。"
            }
        } else {
            "草稿已保存。"
        });
    }
    fn emit(&self) {
        if let Some(text) = self.text() {
            for callback in self.changed.borrow().iter() {
                callback(text.clone());
            }
        }
    }
    fn refresh_preview(&self) {
        if self.busy.get() || self.active.borrow().is_none() {
            return;
        }
        // An explicit refresh supersedes the update queued by the last edit.
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.emit();
    }
    fn revert(&self) {
        let Some(key) = self.active.borrow().clone() else {
            return;
        };
        if let Some(draft) = self.drafts.borrow_mut().get_mut(&key) {
            draft.text = draft.original.clone();
        }
        self.render();
        self.emit();
    }
    fn reload(self: &Rc<Self>) {
        let Some(key) = self.active.borrow().clone() else {
            return;
        };
        let draft = self.drafts.borrow().get(&key).cloned();
        let Some(draft) = draft else { return };
        if draft.text != draft.original {
            let Some(parent) = self.page.root().and_downcast::<gtk::Window>() else {
                return;
            };
            let dialog = gtk::Dialog::builder()
                .title("重新读取文件")
                .transient_for(&parent)
                .modal(true)
                .destroy_with_parent(true)
                .build();
            dialog.content_area().append(&gtk::Label::new(Some(
                "重新读取会放弃此文件当前的未保存草稿。",
            )));
            dialog.add_button("取消", gtk::ResponseType::Cancel);
            dialog.add_button("重新读取", gtk::ResponseType::Accept);
            let weak = Rc::downgrade(self);
            dialog.connect_response(move |dialog, response| {
                dialog.destroy();
                if response == gtk::ResponseType::Accept
                    && let Some(pane) = weak.upgrade()
                {
                    pane.read_latest(key.clone(), draft.clone());
                }
            });
            dialog.present();
        } else {
            self.read_latest(key, draft);
        }
    }
    fn read_latest(self: &Rc<Self>, key: String, draft: Draft) {
        if self.busy.replace(true) {
            return;
        }
        self.sync();
        let hold = match &draft.source.target {
            Target::Local { file, .. } => match crate::device_release::hold_transfer(&[&file.full])
            {
                Ok(hold) => Some(hold),
                Err(error) => {
                    self.busy.set(false);
                    self.sync();
                    self.status.set_text(error);
                    return;
                }
            },
            Target::Remote { .. } => None,
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result = gio::spawn_blocking(move || reload(&draft)).await;
            let Some(pane) = weak.upgrade() else { return };
            pane.busy.set(false);
            match result {
                Ok(Ok(draft)) => {
                    let source = draft.source.clone();
                    pane.drafts.borrow_mut().insert(key.clone(), draft);
                    if pane.active.borrow().as_ref() == Some(&key) {
                        pane.render();
                        for callback in pane.saved.borrow().iter() {
                            callback(source.clone());
                        }
                        pane.emit();
                    }
                }
                Ok(Err(error)) => {
                    pane.sync();
                    pane.status
                        .set_text(&format!("无法重新读取，草稿已保留。{error}"));
                }
                Err(_) => {
                    pane.sync();
                    pane.status.set_text("无法重新读取，草稿已保留。");
                }
            }
        });
    }

    fn save(self: &Rc<Self>) {
        if self.busy.replace(true) {
            return;
        }
        let key = self.active.borrow().clone();
        let draft = key
            .as_ref()
            .and_then(|key| self.drafts.borrow().get(key).cloned());
        let Some((key, draft)) = key.zip(draft) else {
            self.busy.set(false);
            return;
        };
        if !matches!(draft.source.target, Target::Local { .. }) {
            self.busy.set(false);
            return;
        }
        self.sync();
        self.status.set_text("正在核对原文件并保存…");
        let Target::Local { file, .. } = &draft.source.target else {
            self.busy.set(false);
            return;
        };
        let hold = match crate::device_release::hold_transfer(&[&file.full]) {
            Ok(hold) => hold,
            Err(error) => {
                self.busy.set(false);
                self.sync();
                self.status.set_text(error);
                return;
            }
        };
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result = gio::spawn_blocking(move || save(&draft)).await;
            let Some(pane) = weak.upgrade() else { return };
            pane.busy.set(false);
            match result {
                Ok(Ok(saved)) => {
                    let source = saved.source.clone();
                    pane.drafts.borrow_mut().insert(key.clone(), saved);
                    for callback in pane.saved.borrow().iter() {
                        callback(source.clone());
                    }
                    if pane.active.borrow().as_ref() == Some(&key) {
                        pane.render();
                    }
                }
                Ok(Err(error)) => {
                    pane.sync();
                    pane.status
                        .set_text(&format!("保存失败，草稿已保留。{error}"));
                }
                Err(_) => {
                    pane.sync();
                    pane.status.set_text("保存失败，草稿已保留。");
                }
            }
        });
    }
}

pub(super) fn source_key(source: &Source) -> String {
    match &source.target {
        Target::Local { space, file } => format!(
            "local:{space:?}:{}",
            file.full
                .as_os_str()
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ),
        Target::Remote { file, .. } => file.uri(),
    }
}
fn save(draft: &Draft) -> Result<Draft, String> {
    let Target::Local { space, file } = &draft.source.target else {
        return Err("远程草稿请导出至本机。".into());
    };
    let mut store = Store::from_environment().map_err(|error| error.to_string())?;
    let cancel = Cancellation::default();
    let root = super::authorized_root(&store, *space, file, &cancel)?;
    let expected = draft.version.ok_or("原文件版本不可用，请重新读取。")?;
    let saved = jwm_knowledge::text_workspace::save_edited_text(
        &mut store,
        *space,
        &root,
        &file.relative,
        jwm_knowledge::local_source::editor::TextEdit {
            expected,
            original: &draft.original,
            edited: &draft.text,
        },
        limit(draft.source.format),
        &cancel,
    )
    .map_err(|error| error.to_string())?;
    let mut next = draft.clone();
    next.original = saved.text;
    next.version = Some(saved.version);
    if let Target::Local { file, .. } = &mut next.source.target {
        file.identity = jwm_file_core::FileIdentity {
            device: saved.identity.device,
            inode: saved.identity.inode,
        };
    }
    Ok(next)
}

fn reload(draft: &Draft) -> Result<Draft, String> {
    let Target::Local { space, file } = &draft.source.target else {
        return Err("远程文件请重新连接读取。".into());
    };
    let store = Store::from_environment().map_err(|error| error.to_string())?;
    let cancel = Cancellation::default();
    let root = super::authorized_root(&store, *space, file, &cancel)?;
    let identity = local_source::root_identity(&root.path).map_err(|error| error.to_string())?;
    let text = local_source::read_text(
        &root.path,
        identity,
        &file.relative,
        limit(draft.source.format),
        &cancel,
    )
    .map_err(|error| error.to_string())?;
    let mut next = draft.clone();
    next.original = text.text.clone();
    next.text = text.text;
    next.version = Some(text.version);
    if let Target::Local { file, .. } = &mut next.source.target {
        file.identity = jwm_file_core::FileIdentity {
            device: text.identity.device,
            inode: text.identity.inode,
        };
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ui::source_browser::catalog::scan_roots;
    use std::{fs, path::PathBuf};

    #[test]
    #[ignore = "requires isolated GTK and XDG profile"]
    fn native_editor_retains_drafts_and_saves_only_unchanged_sources() {
        gtk::init().unwrap();
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let folder = data.join("editor-test");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("app.tsx"),
            "export default () => <p>baseline</p>;",
        )
        .unwrap();
        fs::write(
            folder.join("other.tsx"),
            "export default () => <p>other</p>;",
        )
        .unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Editor").unwrap();
        let root = local_source::root_identity(&folder).unwrap();
        store.allow_root(space, &folder, &root.key_bytes()).unwrap();
        let files = scan_roots(&store.roots(space).unwrap(), &[], &Cancellation::default())
            .unwrap()
            .files;
        let file = files
            .iter()
            .find(|file| file.relative == std::path::Path::new("app.tsx"))
            .unwrap();
        let source = Source::from_file(space, file).unwrap();
        let baseline = local_source::read_text(
            &folder,
            root,
            &file.relative,
            4096,
            &Cancellation::default(),
        )
        .unwrap();
        let editor = Pane::new();
        let window = gtk::Window::builder()
            .child(editor.widget())
            .default_width(640)
            .default_height(480)
            .build();
        window.present();
        editor.toggle.set_active(true);
        editor.set_document(
            source.clone(),
            baseline.text.clone(),
            Some(baseline.version),
        );
        let changed = Rc::new(RefCell::new(String::new()));
        let observed = changed.clone();
        editor.connect_changed(move |text| {
            observed.replace(text);
        });
        editor
            .text
            .buffer()
            .set_text("export default () => <p>draft</p>;");
        glib::MainContext::default().block_on(async {
            glib::future_with_timeout(Duration::from_secs(5), async {
                while changed.borrow().is_empty() {
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        });
        assert!(changed.borrow().contains("draft"));
        editor.clear();
        editor.set_document(
            source.clone(),
            baseline.text.clone(),
            Some(baseline.version),
        );
        assert!(editor.text().unwrap().contains("draft"));
        editor.save.emit_clicked();
        glib::MainContext::default().block_on(async {
            glib::future_with_timeout(Duration::from_secs(5), async {
                while editor.busy.get() {
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        });
        assert!(
            fs::read_to_string(folder.join("app.tsx"))
                .unwrap()
                .contains("draft")
        );
        editor
            .text
            .buffer()
            .set_text("export default () => <p>later draft</p>;");
        fs::write(folder.join("app.tsx"), "external change").unwrap();
        editor.save.emit_clicked();
        glib::MainContext::default().block_on(async {
            glib::future_with_timeout(Duration::from_secs(5), async {
                while editor.busy.get() {
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        });
        assert_eq!(
            fs::read_to_string(folder.join("app.tsx")).unwrap(),
            "external change"
        );
        assert!(editor.text().unwrap().contains("later draft"));
        assert!(editor.status.text().contains("草稿已保留"));
        window.close();
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::knowledge_ui::source_browser::catalog::scan_roots;
    use std::{fs, path::PathBuf};

    #[test]
    #[ignore = "requires isolated GTK and XDG profile"]
    fn native_split_edit_updates_markdown_and_saves_verified_file() {
        gtk::init().unwrap();
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let folder = data.join("live-markdown-test");
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("note.md");
        let before = "# First heading\n\n**first body**\n";
        let next = "# Next heading\n\n**later body**\n";
        fs::write(&path, before).unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Markdown edit").unwrap();
        let root = local_source::root_identity(&folder).unwrap();
        store.allow_root(space, &folder, &root.key_bytes()).unwrap();
        let files = scan_roots(&store.roots(space).unwrap(), &[], &Cancellation::default())
            .unwrap()
            .files;
        let source = Source::from_file(space, &files[0]).unwrap();
        let stack = gtk::Stack::new();
        stack.add_named(&gtk::Label::new(Some("source")), Some("text"));
        let pane = super::super::Pane::new(&stack);
        stack.add_named(pane.widget(), Some("interactive"));
        let window = gtk::Window::builder()
            .child(&stack)
            .default_width(1100)
            .default_height(700)
            .build();
        window.present();
        pane.set_source(Some(source));
        assert_eq!(pane.button.label().as_deref(), Some("编辑 Markdown"));
        pane.button.set_active(true);
        glib::MainContext::default().block_on(async {
            glib::future_with_timeout(Duration::from_secs(10), async {
                while !pane.editor.toggle.is_active() || !pane.markdown.widget().is_visible() {
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
                pane.editor.text.buffer().set_text(next);
                while !matches!(pane.markdown.widget().last_child()
                    .and_downcast::<gtk::ScrolledWindow>()
                    .and_then(|scroll| scroll.child().and_downcast::<gtk::TextView>()), Some(view)
                        if view.buffer().text(&view.buffer().start_iter(), &view.buffer().end_iter(), false).contains("later body"))
                {
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
                assert_eq!(fs::read_to_string(&path).unwrap(), before);
                assert!(pane.presentation.borrow().is_none(), "Markdown uses the native renderer");
                pane.editor.save.emit_clicked();
                while pane.editor.busy.get() {
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
                assert_eq!(fs::read_to_string(&path).unwrap(), next);
            }).await.expect("native Markdown preview and editor did not update");
        });
        window.close();
    }

    #[test]
    #[ignore = "requires isolated GTK, WebKitGTK 6, and XDG profile"]
    fn native_split_edit_recompiles_canvas_without_saving() {
        gtk::init().unwrap();
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let folder = data.join("live-canvas-test");
        fs::create_dir_all(&folder).unwrap();
        let source_text = r#"import {useEffect} from 'react';export default function App(){useEffect(()=>{const probe=e=>{if(e.source===parent&&e.data==='probe')parent.postMessage('value:ONE','*')};window.addEventListener('message',probe);return()=>window.removeEventListener('message',probe)},[]);return <button>ONE</button>}"#;
        fs::write(folder.join("app.tsx"), source_text).unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Live edit").unwrap();
        let root = local_source::root_identity(&folder).unwrap();
        store.allow_root(space, &folder, &root.key_bytes()).unwrap();
        let files = scan_roots(&store.roots(space).unwrap(), &[], &Cancellation::default())
            .unwrap()
            .files;
        let source = Source::from_file(space, &files[0]).unwrap();
        let stack = gtk::Stack::new();
        stack.add_named(&gtk::Label::new(Some("source")), Some("text"));
        let pane = super::super::Pane::new(&stack);
        stack.add_named(pane.widget(), Some("interactive"));
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(pane.button());
        body.append(&stack);
        let window = gtk::Window::builder()
            .child(&body)
            .default_width(1100)
            .default_height(700)
            .build();
        window.present();
        pane.set_source(Some(source));
        pane.button.set_active(true);
        glib::MainContext::default().block_on(async {
            glib::future_with_timeout(Duration::from_secs(20), async {
                while pane.presentation.borrow().is_none() {
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
                assert_eq!(value(&pane).await, "value:ONE");
                pane.editor.toggle.set_active(true);
                pane.editor
                    .text
                    .buffer()
                    .set_text(&source_text.replace("ONE", "TWO"));
                let before = pane
                    .presentation
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .0
                    .widget()
                    .clone();
                let controllers = pane.editor.text.observe_controllers();
                let keys = (0..controllers.n_items())
                    .filter_map(|index| controllers.item(index))
                    .filter_map(|controller| controller.downcast::<gtk::EventControllerKey>().ok())
                    .find(|controller| {
                        controller.name().as_deref() == Some("jwm-knowledge-live-editor-keys")
                    })
                    .unwrap();
                assert!(keys.emit_by_name::<bool>(
                    "key-pressed",
                    &[&gdk::Key::Return, &0_u32, &gdk::ModifierType::CONTROL_MASK],
                ));
                let refreshed = pane
                    .presentation
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .0
                    .widget()
                    .clone();
                assert_ne!(
                    before, refreshed,
                    "explicit refresh does not wait for debounce"
                );
                glib::timeout_future(Duration::from_millis(500)).await;
                assert_eq!(
                    pane.presentation.borrow().as_ref().unwrap().0.widget(),
                    &refreshed
                );
                assert_eq!(value(&pane).await, "value:TWO");
            })
            .await
            .expect("live Canvas did not update");
        });
        assert_eq!(
            fs::read_to_string(folder.join("app.tsx")).unwrap(),
            source_text
        );
        window.close();
    }

    async fn value(pane: &Rc<super::super::Pane>) -> String {
        loop {
            let engine = pane
                .presentation
                .borrow()
                .as_ref()
                .map(|(engine, _)| engine.evaluation_handle());
            let Some(engine) = engine else {
                return String::new();
            };
            let ready = engine
                .evaluate(concat!(
                    "if(!window.installed){window.installed=true;",
                    "window.addEventListener('message',e=>window.observed=e.data)};",
                    "document.querySelector('iframe') && ",
                    "document.querySelector('iframe').contentWindow.postMessage('probe','*');",
                    "window.observed||''",
                ))
                .await
                .unwrap();
            if ready.starts_with("value:") {
                return ready;
            }
            glib::timeout_future(Duration::from_millis(25)).await;
        }
    }
}
