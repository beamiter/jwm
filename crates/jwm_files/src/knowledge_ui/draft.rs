//! Create an authorized Markdown note or editable Canvas component.

use super::{Job, View, error_text, name_field, source_browser::catalog};
use gtk4::{self as gtk, prelude::*};
use jwm_file_core::FileIdentity;
use jwm_knowledge::{local_source, text_workspace};
use std::{path::Path, rc::Rc};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Markdown,
    Literature,
    Meeting,
    Canvas,
}

impl Kind {
    fn from_id(id: Option<&str>) -> Self {
        match id {
            Some("literature") => Self::Literature,
            Some("meeting") => Self::Meeting,
            Some("canvas") => Self::Canvas,
            _ => Self::Markdown,
        }
    }

    fn filename(self, input: &str) -> String {
        let extension = Path::new(input).extension();
        if extension.is_some_and(|extension| {
            extension.eq_ignore_ascii_case(if self == Self::Canvas { "tsx" } else { "md" })
        }) {
            input.to_owned()
        } else {
            format!(
                "{input}{}",
                if self == Self::Canvas {
                    ".canvas.tsx"
                } else {
                    ".md"
                }
            )
        }
    }

    fn template_suffix(self, title: &str, date: &str) -> Option<String> {
        match self {
            Self::Literature => Some(format!(
                "---\ntitle: \"{title}\"\ndate: {date}\ntags: [literature, research]\n---\n\n# {title}\n\n> [!NOTE] 核心问题与背景\n> \n\n## 方法与关键发现\n\n- \n\n## 关键数据与引文\n\n- \n\n## 启发与待验证问题\n\n- [ ] \n"
            )),
            Self::Meeting => Some(format!(
                "---\ntitle: \"{title}\"\ndate: {date}\ntags: [meeting]\n---\n\n# {title}\n\n- 日期：{date}\n- 议题：\n\n## 讨论要点\n\n- \n\n## 决策结论\n\n- \n\n## 行动项（Action Items）\n\n- [ ] \n"
            )),
            Self::Markdown | Self::Canvas => None,
        }
    }
}

pub(super) struct Action {
    kind: gtk::ComboBoxText,
    filename: gtk::Entry,
    create: gtk::Button,
    daily: gtk::Button,
}

impl Action {
    pub(super) fn new(column: &gtk::Box) -> Self {
        let kind = gtk::ComboBoxText::new();
        kind.set_widget_name("jwm-knowledge-draft-kind");
        kind.append(Some("markdown"), "Markdown 复盘笔记");
        kind.append(Some("literature"), "文献精读模板");
        kind.append(Some("meeting"), "会议纪要模板");
        kind.append(Some("canvas"), "Canvas 交互报告");
        kind.set_active_id(Some("markdown"));
        crate::browser_chrome::accessible_text(&kind, "新资料模板类型", None);
        column.append(&kind);
        let (filename, create) = name_field(column, "笔记文件名", "新建笔记");
        filename.set_widget_name("jwm-knowledge-draft-name");
        create.set_widget_name("jwm-knowledge-create-draft");
        let daily = gtk::Button::with_label("打开今日笔记（Daily Note）");
        daily.set_widget_name("jwm-knowledge-daily-note");
        daily.set_tooltip_text(Some("一键创建或打开今日 YYYY-MM-DD.md 日志笔记（Alt+D）"));
        column.append(&daily);
        Self {
            kind,
            filename,
            create,
            daily,
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        self.create.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.create_draft();
            }
        });
        let weak = Rc::downgrade(view);
        self.daily.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_or_create_daily_note();
            }
        });
        let create = self.create.downgrade();
        self.filename.connect_activate(move |_| {
            if let Some(create) = create.upgrade().filter(|button| button.is_sensitive()) {
                create.emit_clicked();
            }
        });
        let (filename, create) = (self.filename.downgrade(), self.create.downgrade());
        self.kind.connect_changed(move |kind| {
            let canvas = Kind::from_id(kind.active_id().as_deref()) == Kind::Canvas;
            if let Some(filename) = filename.upgrade() {
                filename.set_placeholder_text(Some(if canvas {
                    "Canvas 文件名"
                } else {
                    "笔记文件名"
                }));
            }
            if let Some(create) = create.upgrade() {
                create.set_label(if canvas {
                    "新建 Canvas"
                } else {
                    "新建笔记"
                });
            }
        });
    }

    pub(super) fn sync_controls(&self, enabled: bool) {
        self.kind.set_sensitive(enabled);
        self.filename.set_sensitive(enabled);
        self.create.set_sensitive(enabled);
        self.daily.set_sensitive(enabled);
    }
}

fn today_iso_date() -> String {
    gtk::glib::DateTime::now_local()
        .ok()
        .and_then(|dt| dt.format("%Y-%m-%d").ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "daily-note".to_owned())
}

impl View {
    pub(super) fn open_or_create_daily_note(self: &Rc<Self>) {
        let Some(state) = self.current().filter(|_| self.pending.borrow().is_none()) else {
            return;
        };
        let Some(space) = state.space else { return };
        let root = {
            let catalog = self.catalog.borrow();
            match (state.root.as_ref(), catalog.roots.as_slice()) {
                (Some(path), roots) => roots.iter().find(|root| &root.path == path).cloned(),
                (None, [root, ..]) => Some(root.clone()),
                _ => None,
            }
        };
        let Some(root) = root else {
            self.status
                .set_text("请先为当前空间添加一个本地来源目录，再打开今日笔记。");
            return;
        };
        let date = today_iso_date();
        let filename = format!("{date}.md");
        let full_path = root.path.join(&filename);
        if full_path.is_file() {
            self.open_local_path_at(Some(root.path), full_path, None, None);
            self.status
                .set_text(&format!("已打开今日笔记 {filename}。"));
            return;
        }
        let Some(hold) = self.hold(&root.path) else {
            return;
        };
        let body = format!(
            "---\ntitle: \"每日笔记 {date}\"\ndate: {date}\ntags: [daily]\n---\n\n# {date}\n\n## 今日重点\n\n- [ ] \n\n## 阅读摘录与思考\n\n- \n\n## 待跟进\n\n- \n"
        );
        let root_path = root.path.clone();
        let filename_copy = filename.clone();
        self.run(
            Job::CancellableWrite,
            Some(hold),
            move |mut store, cancel| {
                let document = store
                    .create_markdown_note(space, &root, &filename, state.collection, &cancel)
                    .map_err(error_text)?;
                if let Ok(root_id) = local_source::root_identity(&root.path)
                    && let Ok(live) = local_source::read_text(
                        &root.path,
                        root_id,
                        Path::new(&filename),
                        256 * 1024,
                        &cancel,
                    )
                {
                    let combined = format!("{}\n{body}", live.text.trim_end());
                    let _ = text_workspace::save_edited_text(
                        &mut store,
                        space,
                        &root,
                        Path::new(&filename),
                        live.version,
                        &live.text,
                        &combined,
                        256 * 1024,
                        &cancel,
                    );
                }
                Ok(document)
            },
            move |view, document| {
                view.status
                    .set_text(&format!("已创建并打开今日笔记 {filename_copy}。"));
                let _ = document;
                view.refresh_after_note_created(root_path, full_path);
            },
        );
    }

    fn create_draft(self: &Rc<Self>) {
        let Some(state) = self.current().filter(|_| self.pending.borrow().is_none()) else {
            return;
        };
        let Some(space) = state.space else { return };
        let root = {
            let catalog = self.catalog.borrow();
            match (state.root.as_ref(), catalog.roots.as_slice()) {
                (Some(path), roots) => roots.iter().find(|root| &root.path == path).cloned(),
                (None, [root]) => Some(root.clone()),
                _ => None,
            }
        };
        let Some(root) = root else {
            self.status.set_text("请先选择新资料的本地来源目录。");
            return;
        };
        let input = self.draft.filename.text().trim().to_owned();
        let kind = Kind::from_id(self.draft.kind.active_id().as_deref());
        if input.is_empty() {
            self.status.set_text(if kind == Kind::Canvas {
                "请输入 Canvas 文件名。"
            } else {
                "请输入笔记文件名。"
            });
            return;
        }
        let filename = kind.filename(&input);
        let Some(hold) = self.hold(&root.path) else {
            return;
        };
        let date = today_iso_date();
        let template_body = kind.template_suffix(&input, &date);
        self.run(
            Job::CancellableWrite,
            Some(hold),
            move |mut store, cancel| {
                let document = match kind {
                    Kind::Markdown | Kind::Literature | Kind::Meeting => store
                        .create_markdown_note(space, &root, &filename, state.collection, &cancel),
                    Kind::Canvas => {
                        store.create_canvas_note(space, &root, &filename, state.collection, &cancel)
                    }
                }
                .map_err(error_text)?;
                if let Some(body) = template_body
                    && let Ok(root_id) = local_source::root_identity(&root.path)
                    && let Ok(live) = local_source::read_text(
                        &root.path,
                        root_id,
                        Path::new(&filename),
                        256 * 1024,
                        &cancel,
                    )
                {
                    let combined = format!("{}\n{body}", live.text.trim_end());
                    let _ = text_workspace::save_edited_text(
                        &mut store,
                        space,
                        &root,
                        Path::new(&filename),
                        live.version,
                        &live.text,
                        &combined,
                        256 * 1024,
                        &cancel,
                    );
                }
                let canvas = if kind == Kind::Canvas {
                    let identity = local_source::root_identity(&root.path).map_err(error_text)?;
                    if identity.key_bytes().as_slice() != root.identity {
                        return Err("来源目录已改变。".into());
                    }
                    let source = local_source::read_text(
                        &root.path,
                        identity,
                        Path::new(&filename),
                        2 * 1024 * 1024,
                        &jwm_file_core::Cancellation::default(),
                    )
                    .map_err(error_text)?;
                    let binding = store
                        .document_binding(space, &document)
                        .map_err(error_text)?;
                    if binding.as_ref().is_none_or(|(path, key)| {
                        path != &root.path.join(&filename)
                            || key.as_slice() != source.identity.key_bytes()
                    }) {
                        return Err("新建报告已被替换，请刷新来源后检查。".into());
                    }
                    let file_identity = FileIdentity {
                        device: source.identity.device,
                        inode: source.identity.inode,
                    };
                    catalog::observe_path(
                        &root,
                        &root.path.join(&filename),
                        file_identity,
                        Some(document.clone()),
                        &jwm_file_core::Cancellation::default(),
                    )
                } else {
                    None
                };
                Ok((document, canvas))
            },
            move |view, (document, canvas)| {
                view.draft.filename.set_text("");
                view.status.set_text(if kind == Kind::Canvas {
                    "已创建 Canvas 报告。"
                } else {
                    "已创建 Markdown 笔记。"
                });
                if let Some(state) = view.update(|state| {
                    state.document = Some(document);
                    state.pdf_page = None;
                }) {
                    view.refresh(state);
                }
                if let Some(canvas) = canvas {
                    view.open_created_canvas(space, canvas);
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_knowledge::store::Store;
    use std::{
        fs,
        path::PathBuf,
        time::{Duration, Instant},
    };

    fn find<T: IsA<gtk::Widget> + Clone + 'static>(widget: &gtk::Widget, name: &str) -> Option<T> {
        if widget.widget_name() == name
            && let Ok(value) = widget.clone().downcast::<T>()
        {
            return Some(value);
        }
        let mut child = widget.first_child();
        while let Some(item) = child {
            if let Some(found) = find(&item, name) {
                return Some(found);
            }
            child = item.next_sibling();
        }
        None
    }
    fn until(check: impl Fn() -> bool, message: &str) {
        let context = gtk::glib::MainContext::default();
        let end = Instant::now() + Duration::from_secs(15);
        while Instant::now() < end {
            while context.pending() {
                context.iteration(false);
            }
            if check() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("{message}");
    }

    #[test]
    #[ignore = "requires isolated GTK, WebKitGTK 6, and XDG profile"]
    fn native_create_canvas_opens_split_editor_and_preserves_markdown_creation() {
        gtk::init().unwrap();
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let folder = data.join("canvas-create");
        fs::create_dir_all(&folder).unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("New review").unwrap();
        let identity = local_source::root_identity(&folder).unwrap();
        store
            .allow_root(space, &folder, &identity.key_bytes())
            .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.CreateCanvasAcceptance")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gtk::gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &folder,
            &folder,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        window.set_default_size(1280, 850);
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        let widget = window.upcast_ref::<gtk::Widget>();
        let kind = find::<gtk::ComboBoxText>(widget, "jwm-knowledge-draft-kind").unwrap();
        let name = find::<gtk::Entry>(widget, "jwm-knowledge-draft-name").unwrap();
        let create = find::<gtk::Button>(widget, "jwm-knowledge-create-draft").unwrap();
        until(|| create.is_sensitive(), "draft action not ready");
        kind.set_active_id(Some("canvas"));
        name.set_text("review");
        create.emit_clicked();
        let preview = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|window| window.downcast::<gtk::Window>().ok())
                .find(|window| window.title().as_deref() == Some("资料预览") && window.is_mapped())
        };
        until(|| preview().is_some(), "Canvas draft preview missing");
        let preview = preview().unwrap();
        let editor =
            find::<gtk::TextView>(preview.upcast_ref(), "jwm-knowledge-live-editor-text").unwrap();
        until(
            || {
                editor.is_mapped()
                    && editor
                        .buffer()
                        .text(
                            &editor.buffer().start_iter(),
                            &editor.buffer().end_iter(),
                            false,
                        )
                        .contains("ExperimentReview")
            },
            "new Canvas did not open native split editor",
        );
        until(
            || {
                find::<gtk::Widget>(preview.upcast_ref(), "jwm-knowledge-interactive-view")
                    .is_some_and(|view| view.is_mapped())
            },
            "Canvas interactive preview did not render",
        );
        let path = folder.join("review.canvas.tsx");
        let original = fs::read_to_string(&path).unwrap();
        assert!(original.contains("cursor/canvas"));
        let document = store
            .documents(space, None)
            .unwrap()
            .into_iter()
            .find(|document| document.path == path)
            .unwrap()
            .id;
        editor
            .buffer()
            .set_text(&original.replace("实验复盘看板", "已编辑的实验看板"));
        let save =
            find::<gtk::Button>(preview.upcast_ref(), "jwm-knowledge-live-editor-save").unwrap();
        until(|| save.is_sensitive(), "new Canvas save disabled");
        save.emit_clicked();
        until(
            || {
                fs::read_to_string(&path)
                    .unwrap()
                    .contains("已编辑的实验看板")
                    && !save.is_sensitive()
            },
            "new Canvas changes not saved",
        );
        let reopened = jwm_knowledge::code_workspace::open_code(
            &mut store,
            space,
            &document,
            &jwm_file_core::Cancellation::default(),
        )
        .unwrap();
        assert!(reopened.text().contains("已编辑的实验看板"));
        preview.close();
        until(|| create.is_sensitive(), "main draft action remained busy");
        kind.set_active_id(Some("markdown"));
        name.set_text("note");
        create.emit_clicked();
        until(
            || folder.join("note.md").is_file(),
            "original Markdown creation no longer works",
        );
        assert!(
            fs::read_to_string(folder.join("note.md"))
                .unwrap()
                .contains("jwm")
        );
        window.close();
    }
}
