//! Explicit, read-only filename lookup below the currently loaded directory.
use crate::index_worker::IndexWorker;
use crate::{IndexedReveal, RevealRequest, Shared, native_path, trash_ui};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::{DirectoryHandle, WalkSummary};
use jwm_file_index::{IndexError, SearchCursor};
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

const TITLE: &str = "JWM Files · 查找子目录文件名";

type RevealInFolder = Rc<dyn Fn(PathBuf, RevealRequest)>;

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    status: &gtk::Label,
    reveal_in_folder: impl Fn(PathBuf, RevealRequest) + 'static,
) {
    let action = gio::SimpleAction::new("search-subdirectories", None);
    let window_ref = window.downgrade();
    let state_ref = Rc::downgrade(state);
    let status_ref = status.downgrade();
    let panel_ref = glib::WeakRef::<gtk::Window>::new();
    let reveal_in_folder: RevealInFolder = Rc::new(reveal_in_folder);
    action.connect_activate(move |_, _| {
        let (Some(window), Some(state), Some(status)) = (
            window_ref.upgrade(),
            state_ref.upgrade(),
            status_ref.upgrade(),
        ) else {
            return;
        };
        if let Some(panel) = panel_ref.upgrade()
            && panel.is_visible()
        {
            panel.present();
            return;
        }
        let selected = {
            let browser = state.borrow();
            if browser.pending.is_some() {
                None
            } else {
                browser
                    .parent
                    .as_ref()
                    .map(|parent| (browser.path().clone(), parent.clone()))
            }
        };
        let Some((root, held)) = selected else {
            status.set_text("请先打开一个已载入的本地目录。");
            return;
        };
        if let Some(panel) = show(&window, &state, &root, &held, &status, &reveal_in_folder) {
            panel_ref.set(Some(&panel));
        }
    });
    window.add_action(&action);
}

type BrowserScope = (
    Weak<RefCell<crate::Browser>>,
    std::path::PathBuf,
    Arc<DirectoryHandle>,
);

fn current(scope: &BrowserScope) -> bool {
    let Some(state) = scope.0.upgrade() else {
        return false;
    };
    let browser = state.borrow();
    browser.pending.is_none()
        && browser.path() == &scope.1
        && browser
            .parent
            .as_ref()
            .is_some_and(|parent| parent.identity() == scope.2.identity())
}

fn clear_results(list: &gtk::ListBox, keys: &RefCell<Vec<Vec<u8>>>) {
    keys.borrow_mut().clear();
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

fn ready_label(summary: WalkSummary) -> String {
    format!(
        "目录已读取，可输入文件名。已跳过 {} 个挂载点。",
        summary.excluded_mounts
    )
}

fn show(
    parent: &gtk::ApplicationWindow,
    state: &Shared,
    root: &Path,
    held: &Arc<DirectoryHandle>,
    status: &gtk::Label,
    reveal_in_folder: &RevealInFolder,
) -> Option<gtk::Window> {
    let (worker, ready) = match IndexWorker::start(root.to_path_buf(), held.identity()) {
        Ok(ready) => ready,
        Err(_) => {
            status.set_text("无法启动目录搜索。");
            return None;
        }
    };
    let panel = gtk::Window::builder()
        .application(&parent.application()?)
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .title(TITLE)
        .default_width(620)
        .default_height(360)
        .build();
    let scope = Rc::new((Rc::downgrade(state), root.to_path_buf(), held.clone()));
    let worker = Rc::new(RefCell::new(Some(worker)));
    let loaded = Rc::new(Cell::new(false));
    let pending = Rc::new(Cell::new(None::<u64>));
    let queued = Rc::new(Cell::new(None::<u64>));
    let generation = Rc::new(Cell::new(0u64));
    let closed = Rc::new(Cell::new(false));

    let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
    column.set_margin_start(16);
    column.set_margin_end(16);
    column.set_margin_top(12);
    column.set_margin_bottom(12);
    let root_label = gtk::Label::new(Some(&trash_ui::display_path(root.as_os_str())));
    root_label.set_xalign(0.0);
    root_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    root_label.set_selectable(true);
    column.append(&root_label);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let entry = gtk::Entry::builder()
        .hexpand(true)
        .max_length(128)
        .placeholder_text("输入文件名的一部分")
        .build();
    entry.set_widget_name("jwm-files-index-query");
    let search = gtk::Button::with_label("查找");
    search.set_sensitive(false);
    row.append(&entry);
    row.append(&search);
    column.append(&row);
    let info = gtk::Label::new(Some("正在读取此目录和子目录，索引不会写入磁盘…"));
    info.set_widget_name("jwm-files-index-status");
    info.set_xalign(0.0);
    info.set_wrap(true);
    column.append(&info);
    let keys = Rc::new(RefCell::new(Vec::<Vec<u8>>::new()));
    let results = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .activate_on_single_click(false)
        .build();
    results.set_widget_name("jwm-files-index-results");
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&results)
        .build();
    column.append(&scroll);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.set_halign(gtk::Align::End);
    let next = gtk::Button::with_label("下一页");
    next.set_widget_name("jwm-files-index-next-page");
    next.set_sensitive(false);
    footer.append(&next);
    let next_cursor = Rc::new(RefCell::new(None::<SearchCursor>));
    let requested_cursor = Rc::new(RefCell::new(None::<SearchCursor>));
    let copy = gtk::Button::with_label("复制完整路径");
    copy.set_widget_name("jwm-files-index-copy-path");
    copy.set_sensitive(false);
    footer.append(&copy);
    let reveal = gtk::Button::with_label("在所在目录中显示");
    reveal.set_widget_name("jwm-files-index-reveal");
    reveal.set_sensitive(false);
    footer.append(&reveal);
    let close = gtk::Button::with_label("关闭");
    let panel_ref = panel.downgrade();
    close.connect_clicked(move |_| {
        if let Some(panel) = panel_ref.upgrade() {
            panel.close();
        }
    });
    footer.append(&close);
    column.append(&footer);
    panel.set_child(Some(&column));
    let reveal_pending = Rc::new(Cell::new(false));
    {
        let copy = copy.downgrade();
        let reveal = reveal.downgrade();
        let reveal_pending = reveal_pending.clone();
        results.connect_row_selected(move |_, row| {
            if let Some(copy) = copy.upgrade() {
                copy.set_sensitive(row.is_some());
            }
            if let Some(reveal) = reveal.upgrade() {
                reveal.set_sensitive(row.is_some() && !reveal_pending.get());
            }
        });
    }
    {
        let (results, info) = (results.downgrade(), info.downgrade());
        let (keys, scope, closed) = (keys.clone(), scope.clone(), closed.clone());
        copy.connect_clicked(move |copy| {
            let (Some(results), Some(info)) = (results.upgrade(), info.upgrade()) else {
                return;
            };
            if closed.get() || !current(&scope) {
                clear_results(&results, &keys);
                copy.set_sensitive(false);
                info.set_text("当前目录已变化。请关闭后重新打开搜索。");
                return;
            }
            let Some(row) = results.selected_row() else {
                return;
            };
            let Ok(i) = usize::try_from(row.index()) else {
                return;
            };
            let keys = keys.borrow();
            let Some(raw) = keys.get(i) else {
                return;
            };
            let path = scope.1.join(OsStr::from_bytes(raw));
            let (text, uri) = native_path::path_text(&path);
            gtk::prelude::WidgetExt::display(copy)
                .clipboard()
                .set_text(&text);
            info.set_text(if uri {
                "已复制文件 URI，保留完整路径。"
            } else {
                "已复制完整路径。"
            });
        });
    }

    {
        let (panel, results, info) = (panel.downgrade(), results.downgrade(), info.downgrade());
        let (scope, closed, generation) = (scope.clone(), closed.clone(), generation.clone());
        let (keys, worker) = (keys.clone(), worker.clone());
        let reveal_in_folder = reveal_in_folder.clone();
        reveal.connect_clicked(move |button| {
            if reveal_pending.get() || closed.get() || !current(&scope) {
                return;
            }
            let (Some(list), Some(info_live)) = (results.upgrade(), info.upgrade()) else {
                return;
            };
            let Some(row) = list.selected_row() else {
                return;
            };
            let Ok(position) = usize::try_from(row.index()) else {
                return;
            };
            let Some(raw) = keys.borrow().get(position).cloned() else {
                return;
            };
            let relative = PathBuf::from(OsStr::from_bytes(&raw));
            let (Some(name), Some(parent)) = (relative.file_name(), relative.parent()) else {
                return;
            };
            let name = name.to_os_string();
            let parent = scope.1.join(parent);
            let answer = worker
                .borrow()
                .as_ref()
                .and_then(|worker| worker.reveal(raw).ok());
            let Some(answer) = answer else {
                info_live.set_text("定位暂不可用，请重试。");
                return;
            };
            let epoch = generation.get();
            let still_selected = {
                let (scope, closed, generation) =
                    (scope.clone(), closed.clone(), generation.clone());
                let (list, row) = (list.downgrade(), row.downgrade());
                move || {
                    !closed.get()
                        && generation.get() == epoch
                        && current(&scope)
                        && row.upgrade().is_some_and(|row| {
                            list.upgrade().and_then(|list| list.selected_row()) == Some(row)
                        })
                }
            };
            reveal_pending.set(true);
            button.set_sensitive(false);
            info_live.set_text("正在核对位置…");
            let (panel, results, info) = (panel.clone(), results.clone(), info.clone());
            let button = button.downgrade();
            let reveal_pending = reveal_pending.clone();
            let reveal_in_folder = reveal_in_folder.clone();
            glib::spawn_future_local(async move {
                let answer = answer.await;
                let finish = move || {
                    reveal_pending.set(false);
                    if let (Some(button), Some(list)) = (button.upgrade(), results.upgrade()) {
                        button.set_sensitive(list.selected_row().is_some());
                    }
                };
                if !still_selected() {
                    finish();
                    return;
                }
                let (Some(panel), Some(info)) = (panel.upgrade(), info.upgrade()) else {
                    finish();
                    return;
                };
                let Ok(Ok(Some(witness))) = answer else {
                    info.set_text("文件已变化或不能定位，请重新搜索。");
                    finish();
                    return;
                };
                finish();
                panel.close();
                reveal_in_folder(
                    parent,
                    RevealRequest {
                        name,
                        indexed: Some(IndexedReveal {
                            parent: witness.parent_identity,
                            item: witness.identity,
                        }),
                        complete: None,
                    },
                );
            });
        });
    }
    {
        let (worker, closed, queued) = (worker.clone(), closed.clone(), queued.clone());
        panel.connect_close_request(move |_| {
            closed.set(true);
            queued.set(None);
            worker.borrow_mut().take();
            glib::Propagation::Proceed
        });
    }
    {
        let search = search.downgrade();
        let (next_cursor, requested_cursor) = (next_cursor.clone(), requested_cursor.clone());
        next.connect_clicked(move |next| {
            if !next.is_sensitive() {
                return;
            }
            if let Some(search) = search.upgrade() {
                requested_cursor.replace(next_cursor.borrow().clone());
                search.emit_clicked();
            }
        });
    }
    {
        let (loaded, pending, generation, queued) = (
            loaded.clone(),
            pending.clone(),
            generation.clone(),
            queued.clone(),
        );
        let (search, info, results) = (search.downgrade(), info.downgrade(), results.downgrade());
        let keys = keys.clone();
        let next = next.downgrade();
        let next_cursor = next_cursor.clone();
        entry.connect_changed(move |entry| {
            next_cursor.replace(None);
            if let Some(next) = next.upgrade() {
                next.set_sensitive(false);
            }
            generation.set(generation.get().wrapping_add(1));
            queued.set(None);
            if let Some(results) = results.upgrade() {
                clear_results(&results, &keys);
            }
            if loaded.get() {
                if let Some(info) = info.upgrade() {
                    info.set_text("按 Enter 或点击「查找」。");
                }
                if let Some(search) = search.upgrade() {
                    search.set_sensitive(pending.get().is_none() && !entry.text().is_empty());
                }
            }
        });
    }
    {
        let search = search.downgrade();
        entry.connect_activate(move |_| {
            if let Some(search) = search.upgrade() {
                search.emit_clicked();
            }
        });
    }
    {
        let (entry, info, results) = (entry.downgrade(), info.downgrade(), results.downgrade());
        let (worker, loaded, pending, generation, scope, closed, queued) = (
            worker.clone(),
            loaded.clone(),
            pending.clone(),
            generation.clone(),
            scope.clone(),
            closed.clone(),
            queued.clone(),
        );
        let keys = keys.clone();
        let (next, scroll) = (next.downgrade(), scroll.downgrade());
        search.connect_clicked(move |search| {
            let cursor = requested_cursor.replace(None);
            let first_page = cursor.is_none();
            if closed.get() || worker.borrow().is_none() {
                return;
            }
            let Some(entry_live) = entry.upgrade() else {
                return;
            };
            let Some(info_live) = info.upgrade() else {
                return;
            };
            if !current(&scope) {
                queued.set(None);
                next_cursor.replace(None);
                if let Some(next) = next.upgrade() {
                    next.set_sensitive(false);
                }
                if let Some(results) = results.upgrade() {
                    clear_results(&results, &keys);
                }
                info_live.set_text("当前目录已变化。请关闭后重新打开搜索。");
                search.set_sensitive(false);
                return;
            }
            let literal = entry_live.text().to_string();
            if literal.is_empty() {
                return;
            }
            let epoch = generation.get();
            if !loaded.get() || pending.get().is_some() {
                if pending.get() != Some(epoch) {
                    queued.set(Some(epoch));
                    info_live.set_text("已记住本次查找，准备好后会执行。");
                }
                return;
            }
            let answer = worker
                .borrow()
                .as_ref()
                .map(|worker| worker.query(literal, cursor));
            let Some(Ok(answer)) = answer else {
                info_live.set_text("搜索暂不可用。");
                return;
            };
            pending.set(Some(epoch));
            next_cursor.replace(None);
            if let Some(next) = next.upgrade() {
                next.set_sensitive(false);
            }
            if let Some(results) = results.upgrade() {
                clear_results(&results, &keys);
            }
            search.set_sensitive(false);
            info_live.set_text("正在查找…");
            let (entry, info, results, search) = (
                entry.clone(),
                info.clone(),
                results.clone(),
                search.downgrade(),
            );
            let (pending, generation, scope, closed, queued) = (
                pending.clone(),
                generation.clone(),
                scope.clone(),
                closed.clone(),
                queued.clone(),
            );
            let keys = keys.clone();
            let (next, scroll, next_cursor) = (next.clone(), scroll.clone(), next_cursor.clone());
            glib::spawn_future_local(async move {
                let response = answer.await;
                pending.set(None);
                if closed.get() {
                    return;
                }
                let (Some(entry), Some(info), Some(results), Some(search)) = (
                    entry.upgrade(),
                    info.upgrade(),
                    results.upgrade(),
                    search.upgrade(),
                ) else {
                    return;
                };
                if !current(&scope) {
                    queued.set(None);
                    clear_results(&results, &keys);
                    info.set_text("当前目录已变化。请关闭后重新打开搜索。");
                    return;
                }
                search.set_sensitive(!entry.text().is_empty());
                if queued.take() == Some(generation.get()) {
                    search.emit_clicked();
                    return;
                }
                if generation.get() != epoch {
                    return;
                }
                match response {
                    Ok(Ok(page)) => {
                        let len = page.paths.len();
                        let more = page.next.is_some();
                        next_cursor.replace(page.next);
                        if let Some(next) = next.upgrade() {
                            next.set_sensitive(more);
                        }
                        keys.replace(page.paths);
                        for raw in keys.borrow().iter() {
                            let name = trash_ui::display_path(OsStr::from_bytes(raw));
                            let label = gtk::Label::new(Some(&name));
                            label.set_xalign(0.0);
                            label.set_wrap(true);
                            label.set_margin_top(4);
                            label.set_margin_bottom(4);
                            results.append(&label);
                        }
                        if let Some(scroll) = scroll.upgrade() {
                            let adjustment = scroll.vadjustment();
                            adjustment.set_value(adjustment.lower());
                        }
                        info.set_text(match (len, first_page, more) {
                            (0, _, _) => "没有匹配的文件名。",
                            (_, _, true) => "本页显示 50 个匹配项，可继续下一页。",
                            (_, false, false) => "已到最后一页。点击「查找」可返回第一页。",
                            _ => "匹配的相对路径（只读）：",
                        });
                    }
                    _ => info.set_text("查找未完成，请重试。"),
                }
            });
        });
    }
    {
        let (entry, info, search) = (entry.downgrade(), info.downgrade(), search.downgrade());
        glib::spawn_future_local(async move {
            let response = ready.await;
            if closed.get() {
                return;
            }
            let (Some(entry), Some(info), Some(search)) =
                (entry.upgrade(), info.upgrade(), search.upgrade())
            else {
                return;
            };
            if !current(&scope) {
                queued.set(None);
                worker.borrow_mut().take();
                info.set_text("当前目录已变化。请关闭后重新打开搜索。");
                return;
            }
            match response {
                Ok(Ok(summary)) => {
                    loaded.set(true);
                    info.set_text(&ready_label(summary));
                    search.set_sensitive(!entry.text().is_empty());
                    if queued.take() == Some(generation.get()) {
                        search.emit_clicked();
                    }
                }
                Ok(Err(IndexError::Incomplete | IndexError::ByteBudget)) => {
                    queued.set(None);
                    worker.borrow_mut().take();
                    info.set_text("无法完整读取搜索范围。请选择更小的目录，未显示部分结果。");
                }
                _ => {
                    queued.set(None);
                    worker.borrow_mut().take();
                    info.set_text("无法读取此目录用于搜索。");
                }
            }
        });
    }
    panel.present();
    entry.grab_focus();
    Some(panel)
}
