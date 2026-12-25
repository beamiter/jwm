//! Explicit editor handoff for a verified text reader snapshot.

use super::{Job, View, error_text};
use crate::folder_terminal_handoff;
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_knowledge::text_workspace::{self, NotesLaunch, TextWorkspaceError};
use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
};

#[derive(Clone, Copy)]
enum Editor {
    Notes,
    Vim,
}

pub(super) struct Editors {
    row: gtk::Box,
    notes: gtk::Button,
    vim: gtk::Button,
    reread: gtk::Button,
}

impl Editors {
    pub(super) fn new(column: &gtk::Box) -> Self {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.add_css_class("jwm-knowledge-editors-strip");
        let notes = gtk::Button::with_label("在 Notes 中编辑");
        notes.set_widget_name("jwm-knowledge-edit-notes");
        let vim = gtk::Button::with_label("在 Vim 中编辑");
        vim.set_widget_name("jwm-knowledge-edit-vim");
        let reread = gtk::Button::from_icon_name("view-refresh-symbolic");
        reread.set_widget_name("jwm-knowledge-reread-text");
        reread.set_tooltip_text(Some("重新读取原文"));
        row.append(&notes);
        row.append(&vim);
        row.append(&reread);
        row.set_visible(false);
        column.append(&row);
        Self {
            row,
            notes,
            vim,
            reread,
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        for (button, editor) in [(&self.notes, Editor::Notes), (&self.vim, Editor::Vim)] {
            let view = Rc::downgrade(view);
            button.connect_clicked(move |button| {
                if let Some(view) = view.upgrade() {
                    view.edit_document(editor, &gtk::prelude::WidgetExt::display(button));
                }
            });
        }
        let view = Rc::downgrade(view);
        self.reread.connect_clicked(move |_| {
            if let Some(view) = view.upgrade()
                && view.pending.borrow().is_none()
                && !view.is_pdf()
                && let Some(state) = view.current()
            {
                let comment = view.comment.text();
                view.open_document(state.document, state.query.submitted);
                view.comment.set_text(&comment);
            }
        });
    }

    pub(super) fn sync_controls(&self, readable: bool, editable: bool, idle: bool) {
        self.row.set_visible(readable);
        self.row.set_sensitive(idle && readable);
        self.notes.set_visible(editable);
        self.vim.set_visible(editable);
        self.reread.set_tooltip_text(Some(if editable {
            "重新读取原文"
        } else {
            "重新读取工作区代码"
        }));
    }
}

enum DisplayRoute {
    X11(OsString),
    Wayland(OsString, PathBuf),
}

impl DisplayRoute {
    fn current(display: &gdk::Display) -> Result<Self, &'static str> {
        let name = OsString::from(display.name().as_str());
        if name.is_empty() {
            return Err("无法确定当前窗口的显示会话。");
        }
        match display.type_().name() {
            "GdkX11Display" => Ok(Self::X11(name)),
            "GdkWaylandDisplay" => {
                let runtime = glib::user_runtime_dir();
                let socket = runtime.join(&name);
                if !socket.is_absolute()
                    || !fs::metadata(socket).is_ok_and(|metadata| metadata.file_type().is_socket())
                {
                    return Err("当前 Wayland 会话没有可重新连接的显示套接字。");
                }
                Ok(Self::Wayland(name, runtime))
            }
            _ => Err("无法确定当前窗口的显示会话。"),
        }
    }

    fn environment(&self, mut change: impl FnMut(&'static str, Option<&OsStr>)) {
        change("WAYLAND_SOCKET", None);
        match self {
            Self::X11(display) => {
                change("DISPLAY", Some(display));
                change("WAYLAND_DISPLAY", None);
            }
            Self::Wayland(display, runtime) => {
                change("DISPLAY", None);
                change("WAYLAND_DISPLAY", Some(display));
                change("XDG_RUNTIME_DIR", Some(runtime.as_os_str()));
            }
        }
    }

    fn for_terminal(&self, command: &mut Command) {
        self.environment(|key, value| {
            if let Some(value) = value {
                command.env(key, value);
            } else if key != "DISPLAY" || !matches!(self, Self::Wayland(..)) {
                // A desktop-selected terminal can require XWayland.
                command.env_remove(key);
            }
        });
    }
}

impl View {
    fn edit_document(self: &Rc<Self>, editor: Editor, display: &gdk::Display) {
        if self.pending.borrow().is_some() || self.is_pdf() {
            return;
        }
        let Some(state) = self.current() else { return };
        let Some(opened) = self.open.borrow().clone().filter(|opened| {
            state.document.as_deref() == Some(opened.document_id())
                && text_workspace::supports_text(opened.path())
        }) else {
            return;
        };
        let Some(hold) = self.hold(opened.path()) else {
            return;
        };
        let scope = match DisplayRoute::current(display) {
            Ok(scope) => scope,
            Err(failure) => {
                self.status.set_text(failure);
                return;
            }
        };
        let program = match editor {
            Editor::Notes => match notes_program() {
                Some(path) => Some(path),
                None => {
                    self.status.set_text("找不到 JWM Notes 程序。");
                    return;
                }
            },
            Editor::Vim => None,
        };
        self.status.set_text("正在核对待编辑的文件版本…");
        self.run(
            Job::Write,
            Some(hold),
            move |store, cancel| {
                let handoff = text_workspace::prepare_notes_launch(&store, &opened, &cancel)
                    .map_err(member_error)?;
                match program {
                    Some(program) => spawn_notes(&program, &scope, &handoff).map_err(error_text),
                    None => folder_terminal_handoff::launch_vim(handoff, move |cmd| {
                        scope.for_terminal(cmd)
                    })
                    .map_err(error_text),
                }
            },
            move |view, ()| {
                view.status.set_text(match editor {
                    Editor::Notes => "已请求 Notes 打开核对后的笔记。",
                    Editor::Vim => "已将核对后的文件交给 Vim。",
                });
            },
        );
    }
}

fn member_error(failure: TextWorkspaceError) -> String {
    use jwm_knowledge::anchors::SourceUnavailable;
    use jwm_knowledge::local_source::LocalSourceError;
    match failure {
        TextWorkspaceError::Unavailable(
            SourceUnavailable::Unverified | SourceUnavailable::Replaced,
        )
        | TextWorkspaceError::Source(LocalSourceError::Changed) => {
            "文件版本、位置或来源授权已变更，请重新打开资料后再编辑。".into()
        }
        failure => error_text(failure),
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_NOTES_PROGRAM: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn notes_program() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(program) = TEST_NOTES_PROGRAM.with(|program| program.borrow().clone()) {
        return Some(program);
    }
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|directory| directory.join("jwm-notes")));
    sibling
        .filter(|path| folder_terminal_handoff::executable(path))
        .or_else(|| {
            folder_terminal_handoff::find_executable(
                &std::env::var_os("PATH").unwrap_or_default(),
                "jwm-notes",
            )
        })
}

fn spawn_notes(
    program: &Path,
    display: &DisplayRoute,
    handoff: &NotesLaunch,
) -> Result<(), glib::Error> {
    let launcher = gio::SubprocessLauncher::new(gio::SubprocessFlags::STDOUT_SILENCE);
    display.environment(|key, value| {
        if let Some(value) = value {
            launcher.setenv(key, value, true);
        } else {
            launcher.unsetenv(key);
        }
    });
    let version = handoff.verification.encode();
    let route = handoff.registered_route.encode();
    launcher.spawn(&[
        program.as_os_str(),
        OsStr::new("--notebook"),
        handoff.root.as_os_str(),
        OsStr::new("--expect-member"),
        OsStr::new(&version),
        OsStr::new("--registered-note-route"),
        OsStr::new(&route),
        OsStr::new("--"),
        handoff.file.as_os_str(),
    ])?;
    Ok(())
}
