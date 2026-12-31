//! Find projects by title or review notes without changing the active file query.

use super::{Pane, View, clear_rows, display_path, scroll};
use gtk4::{self as gtk, glib, prelude::*};
use jwm_content_ui::results::current_row_index;
use jwm_file_core::{display_contains, fold_display_query};
use jwm_knowledge::store::{AssetLabel, SourceMark};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

const PAGE_SIZE: usize = 80;
const ALL_PROJECTS: gtk::ResponseType = gtk::ResponseType::Other(1);

struct Project {
    path: PathBuf,
    name: String,
    files: usize,
    marked_files: usize,
    mark: Arc<SourceMark>,
}

impl Project {
    fn matches(&self, terms: &[(String, String)], focused: bool, multiple_roots: bool) -> bool {
        if focused && !marked(&self.mark) && self.marked_files == 0 {
            return false;
        }
        if terms.is_empty() {
            return true;
        }
        // Native paths have display escapes. Notes and status labels are
        // ordinary text and must keep their literal backslashes and quotes.
        let path = if multiple_roots {
            display_path(&self.path).to_lowercase()
        } else {
            self.name.to_lowercase()
        };
        let mut note = None;
        terms.iter().all(|(text, display)| {
            display_contains(&path, display)
                || self.mark.label.id().contains(text)
                || self.mark.label.label().contains(text)
                || (!self.mark.note.is_empty()
                    && note
                        .get_or_insert_with(|| self.mark.note.to_lowercase())
                        .contains(text))
        })
    }
}

fn marked(mark: &SourceMark) -> bool {
    mark.starred || mark.label != AssetLabel::None || !mark.note.is_empty()
}

fn projects(pane: &Pane) -> Vec<Project> {
    let files = pane.files.borrow();
    pane.directories
        .borrow()
        .groups()
        .map(|(path, members)| {
            let mut visible = 0;
            let mut marked_files = 0;
            for &i in members {
                let file = &files[i];
                visible += usize::from(!file.git_tracked);
                marked_files += usize::from(marked(&file.mark));
            }
            Project {
                name: path
                    .file_name()
                    .map(jwm_file_core::display_native_name)
                    .unwrap_or_else(|| display_path(path)),
                path: path.to_owned(),
                files: visible,
                marked_files,
                mark: files[members[0]].project_mark.clone(),
            }
        })
        .collect()
}

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::from_icon_name("system-search-symbolic");
    button.set_widget_name("jwm-knowledge-find-project");
    button.set_sensitive(false);
    button.set_tooltip_text(Some("按项目名、来源、备注或状态查找项目"));
    crate::browser_chrome::accessible_text(&button, "查找项目", None);
    button
}

pub(super) fn connect(view: &Rc<View>, button: &gtk::Button) {
    let weak = Rc::downgrade(view);
    button.connect_clicked(move |button| {
        if button.is_sensitive()
            && let Some(view) = weak.upgrade()
        {
            present(&view);
        }
    });
}

struct Picker {
    projects: Vec<Project>,
    multiple_roots: bool,
    filter: gtk::SearchEntry,
    focused: gtk::CheckButton,
    rows: gtk::ListBox,
    count: gtk::Label,
    open: gtk::Widget,
    back: gtk::Button,
    next: gtk::Button,
    current: Option<PathBuf>,
    offset: Cell<usize>,
    matches: RefCell<Vec<usize>>,
    pending: RefCell<Option<glib::SourceId>>,
    accept_on_ready: Cell<bool>,
    dialog: glib::WeakRef<gtk::Dialog>,
}

fn present(view: &Rc<View>) {
    let Some(state) = view.current().filter(|state| state.shows_source_files()) else {
        return;
    };
    let Some(space) = state.space else { return };
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title("查找项目")
        .modal(true)
        .transient_for(&parent)
        .destroy_with_parent(true)
        .default_width(620)
        .default_height(560)
        .build();
    dialog.set_widget_name("jwm-knowledge-project-dialog");
    crate::browser_chrome::style(&dialog);
    let area = dialog.content_area();
    area.set_spacing(6);
    area.set_margin_start(10);
    area.set_margin_end(10);
    area.set_margin_top(10);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let filter = gtk::SearchEntry::builder()
        .hexpand(true)
        .placeholder_text("搜索项目名、来源、备注或状态…")
        .build();
    filter.set_widget_name("jwm-knowledge-project-search");
    let focused = gtk::CheckButton::with_label("仅重点项目");
    focused.set_widget_name("jwm-knowledge-project-focused");
    top.append(&filter);
    top.append(&focused);
    area.append(&top);
    let count = gtk::Label::builder().xalign(0.0).hexpand(true).build();
    count.add_css_class("dim-label");
    let rows = gtk::ListBox::new();
    rows.set_widget_name("jwm-knowledge-project-results");
    rows.add_css_class("jwm-knowledge-list");
    rows.set_activate_on_single_click(false);
    area.append(&scroll(&rows));
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let back = gtk::Button::with_label("上一页");
    let next = gtk::Button::with_label("下一页");
    footer.append(&count);
    footer.append(&back);
    footer.append(&next);
    area.append(&footer);
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    dialog.add_button("查看全部项目", ALL_PROJECTS);
    let open = dialog.add_button("打开项目", gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Accept);
    let picker = Rc::new(Picker {
        projects: projects(&view.source_browser),
        multiple_roots: view
            .source_browser
            .scope
            .borrow()
            .as_ref()
            .is_some_and(|scope| scope.roots.len() > 1),
        filter,
        focused,
        rows,
        count,
        open,
        back,
        next,
        current: state.source_preferences.scope.project,
        offset: Cell::default(),
        matches: RefCell::default(),
        pending: RefCell::default(),
        accept_on_ready: Cell::default(),
        dialog: dialog.downgrade(),
    });
    picker.connect();
    picker.refilter();
    let tab = view.displayed.get();
    let weak = Rc::downgrade(view);
    let keep = picker.clone();
    dialog.connect_response(move |dialog, response| {
        let next = match response {
            ALL_PROJECTS => Some(None),
            gtk::ResponseType::Accept => {
                let Some(path) = keep.selected() else { return };
                Some(Some(path))
            }
            _ => None,
        };
        keep.cancel();
        dialog.destroy();
        if let Some(view) = weak.upgrade()
            && view.displayed.get() == tab
            && view
                .current()
                .is_some_and(|state| state.shows_source_files() && state.space == Some(space))
            && let Some(next) = next
        {
            if let Some(path) = &next
                && view
                    .source_browser
                    .directories
                    .borrow()
                    .projects
                    .position(path)
                    .is_none()
            {
                view.status.set_text("来源项目已更新，请重新选择。");
                return;
            }
            view.change_source_folder(next.clone(), next);
        }
    });
    let weak = Rc::downgrade(&picker);
    dialog.connect_destroy(move |_| {
        if let Some(picker) = weak.upgrade() {
            picker.cancel();
        }
    });
    dialog.present();
    picker.filter.grab_focus();
}

impl Picker {
    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.filter.connect_text_notify(move |_| {
            if let Some(picker) = weak.upgrade() {
                picker.refilter();
            }
        });
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_leave(move |_| {
            if let Some(picker) = weak.upgrade() {
                picker.accept_on_ready.set(false);
            }
        });
        self.filter.add_controller(focus);
        let weak = Rc::downgrade(self);
        self.focused.connect_toggled(move |_| {
            if let Some(picker) = weak.upgrade() {
                picker.refilter();
            }
        });
        for (button, back) in [(&self.back, true), (&self.next, false)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |button| {
                if button.is_sensitive()
                    && let Some(picker) = weak.upgrade()
                {
                    let offset = picker.offset.get();
                    picker.offset.set(if back {
                        offset.saturating_sub(PAGE_SIZE)
                    } else {
                        offset + PAGE_SIZE
                    });
                    picker.render_page();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.rows.connect_row_selected(move |list, row| {
            if let Some(picker) = weak.upgrade()
                && row.is_none_or(|row| current_row_index(list, row).is_some())
            {
                picker
                    .open
                    .set_sensitive(picker.rows.is_sensitive() && row.is_some());
            }
        });
        let weak = Rc::downgrade(self);
        self.rows.connect_row_activated(move |list, row| {
            if let Some(picker) = weak.upgrade()
                && list.is_sensitive()
                && current_row_index(list, row).is_some()
                && let Some(dialog) = picker.dialog.upgrade()
            {
                list.select_row(Some(row));
                dialog.response(gtk::ResponseType::Accept);
            }
        });
        let weak = Rc::downgrade(self);
        self.filter.connect_activate(move |_| {
            if let Some(picker) = weak.upgrade() {
                if picker.pending.borrow().is_some() {
                    picker.accept_on_ready.set(true);
                } else if picker.selected().is_some()
                    && let Some(dialog) = picker.dialog.upgrade()
                {
                    dialog.response(gtk::ResponseType::Accept);
                }
            }
        });
    }

    fn selected(&self) -> Option<PathBuf> {
        if !self.rows.is_sensitive() {
            return None;
        }
        let row = usize::try_from(self.rows.selected_row()?.index()).ok()?;
        let index = *self.matches.borrow().get(self.offset.get() + row)?;
        Some(self.projects[index].path.clone())
    }

    fn cancel(&self) {
        self.accept_on_ready.set(false);
        if let Some(pending) = self.pending.take() {
            pending.remove();
            jwm_content_ui::accessibility::set_busy(&self.rows, false);
        }
    }

    fn refilter(self: &Rc<Self>) {
        self.accept_on_ready.set(false);
        if let Some(pending) = self.pending.take() {
            pending.remove();
        } else {
            jwm_content_ui::accessibility::set_busy(&self.rows, true);
            self.rows.set_sensitive(false);
            self.open.set_sensitive(false);
            self.back.set_sensitive(false);
            self.next.set_sensitive(false);
        }
        let terms = self
            .filter
            .text()
            .split_whitespace()
            .map(|term| (term.to_lowercase(), fold_display_query(term)))
            .collect::<Vec<_>>();
        let focused = self.focused.is_active();
        let weak = Rc::downgrade(self);
        let mut matches = Vec::new();
        let mut next = 0;
        // Consecutive edits coalesce before GTK builds any rows. For large
        // catalogs, yield between groups of projects even while matching.
        let pending =
            glib::idle_add_local(move || {
                let Some(picker) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let end = (next + 512).min(picker.projects.len());
                matches.extend((next..end).filter(|&i| {
                    picker.projects[i].matches(&terms, focused, picker.multiple_roots)
                }));
                next = end;
                if next < picker.projects.len() {
                    return glib::ControlFlow::Continue;
                }
                picker.pending.take();
                let selected = picker
                    .current
                    .as_ref()
                    .and_then(|path| {
                        matches
                            .binary_search_by(|&i| picker.projects[i].path.cmp(path))
                            .ok()
                    })
                    .unwrap_or(0);
                picker.offset.set(selected / PAGE_SIZE * PAGE_SIZE);
                picker.matches.replace(std::mem::take(&mut matches));
                picker.render_page();
                picker.rows.set_sensitive(true);
                jwm_content_ui::accessibility::set_busy(&picker.rows, false);
                if picker.accept_on_ready.take()
                    && picker.selected().is_some()
                    && let Some(dialog) = picker.dialog.upgrade()
                {
                    dialog.response(gtk::ResponseType::Accept);
                }
                glib::ControlFlow::Break
            });
        self.pending.replace(Some(pending));
    }

    fn render_page(&self) {
        clear_rows(&self.rows);
        let matches = self.matches.borrow();
        let offset = self
            .offset
            .get()
            .min(matches.len().saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
        self.offset.set(offset);
        let end = (offset + PAGE_SIZE).min(matches.len());
        let visible = &matches[offset..end];
        for &index in visible {
            let project = &self.projects[index];
            let row = gtk::Box::new(gtk::Orientation::Vertical, 3);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            row.set_margin_start(8);
            row.set_margin_end(8);
            let title = gtk::Label::builder()
                .label(format!(
                    "{}{}",
                    if project.mark.starred { "★ " } else { "" },
                    project.name
                ))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build();
            title.add_css_class("heading");
            row.append(&title);
            if self.multiple_roots
                && let Some(root) = project.path.parent()
            {
                let source = gtk::Label::builder()
                    .label(display_path(root))
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .build();
                source.add_css_class("dim-label");
                row.append(&source);
            }
            let details = format!(
                "{} 份资料 · {} 份有标记 · {}",
                project.files,
                project.marked_files,
                project.mark.label.label()
            );
            let detail = gtk::Label::builder().label(&details).xalign(0.0).build();
            detail.add_css_class("dim-label");
            row.append(&detail);
            if !project.mark.note.is_empty() {
                let note = gtk::Label::builder()
                    .label(&project.mark.note)
                    .xalign(0.0)
                    .ellipsize(gtk::pango::EllipsizeMode::End)
                    .lines(2)
                    .wrap(true)
                    .build();
                note.set_tooltip_text(Some(&project.mark.note));
                row.append(&note);
            }
            let result = gtk::ListBoxRow::builder()
                .child(&row)
                .tooltip_text(display_path(&project.path))
                .build();
            self.rows.append(&result);
        }
        let selected = self
            .current
            .as_ref()
            .and_then(|current| {
                visible
                    .iter()
                    .position(|&index| &self.projects[index].path == current)
            })
            .unwrap_or(0);
        self.rows
            .select_row(self.rows.row_at_index(selected as i32).as_ref());
        self.open.set_sensitive(!visible.is_empty());
        self.back.set_sensitive(offset > 0);
        self.next.set_sensitive(end < matches.len());
        self.count.set_text(&format!(
            "{} / {} 个项目 · 第 {} 页",
            matches.len(),
            self.projects.len(),
            offset / PAGE_SIZE + 1
        ));
    }
}

impl Drop for Picker {
    fn drop(&mut self) {
        self.cancel();
    }
}
