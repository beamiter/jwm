//! Find projects by title or review notes without changing the active file query.

use super::{SourceFile, View, clear_rows, display_path, project_path, scroll};
use gtk4::{self as gtk, prelude::*};
use jwm_knowledge::store::{AssetLabel, SourceMark};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    path::PathBuf,
    rc::Rc,
};

const PAGE_SIZE: usize = 80;
const ALL_PROJECTS: gtk::ResponseType = gtk::ResponseType::Other(1);

struct Project {
    path: PathBuf,
    name: String,
    files: usize,
    marked_files: usize,
    mark: SourceMark,
}

impl Project {
    fn matches(&self, terms: &[String], focused: bool) -> bool {
        if focused && !marked(&self.mark) && self.marked_files == 0 {
            return false;
        }
        let haystack = format!(
            "{} {} {} {}",
            self.name,
            self.mark.note,
            self.mark.label.id(),
            self.mark.label.label()
        )
        .to_lowercase();
        terms.iter().all(|term| haystack.contains(term))
    }
}

fn marked(mark: &SourceMark) -> bool {
    mark.starred || mark.label != AssetLabel::None || !mark.note.is_empty()
}

fn projects(files: &[SourceFile]) -> Vec<Project> {
    let mut projects = BTreeMap::new();
    for file in files {
        let Some(path) = project_path(file) else {
            continue;
        };
        let project = projects.entry(path).or_insert_with(|| Project {
            name: path
                .file_name()
                .map(jwm_file_core::display_native_name)
                .unwrap_or_else(|| display_path(path)),
            path: path.to_path_buf(),
            files: 0,
            marked_files: 0,
            mark: (*file.project_mark).clone(),
        });
        if !file.git_tracked {
            project.files += 1;
        }
        if marked(&file.mark) {
            project.marked_files += 1;
        }
    }
    projects.into_values().collect()
}

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::from_icon_name("system-search-symbolic");
    button.set_widget_name("jwm-knowledge-find-project");
    button.set_tooltip_text(Some("按项目名或备注查找项目"));
    crate::browser_chrome::accessible_text(&button, "查找项目", None);
    button
}

pub(super) fn connect(view: &Rc<View>, button: &gtk::Button) {
    let weak = Rc::downgrade(view);
    button.connect_clicked(move |_| {
        if let Some(view) = weak.upgrade() {
            present(&view);
        }
    });
}

struct Picker {
    projects: Vec<Project>,
    filter: gtk::SearchEntry,
    focused: gtk::CheckButton,
    rows: gtk::ListBox,
    count: gtk::Label,
    open: gtk::Widget,
    back: gtk::Button,
    next: gtk::Button,
    current: Option<PathBuf>,
    offset: Cell<usize>,
    visible: RefCell<Vec<usize>>,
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
        .placeholder_text("搜索项目名、备注或状态…")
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
        projects: projects(&view.source_browser.files.borrow()),
        filter,
        focused,
        rows,
        count,
        open,
        back,
        next,
        current: state.source_preferences.scope.project,
        offset: Cell::default(),
        visible: RefCell::default(),
    });
    picker.connect(&dialog);
    picker.render();
    let weak = Rc::downgrade(view);
    let keep = picker.clone();
    dialog.connect_response(move |dialog, response| {
        let next = match response {
            ALL_PROJECTS => Some(None),
            gtk::ResponseType::Accept => keep.selected().map(Some),
            _ => None,
        };
        dialog.destroy();
        if let Some(view) = weak
            .upgrade()
            .filter(|view| view.current().and_then(|state| state.space) == Some(space))
            && let Some(next) = next
        {
            view.change_source_folder(next.clone(), next);
        }
    });
    dialog.present();
    picker.filter.grab_focus();
}

impl Picker {
    fn connect(self: &Rc<Self>, dialog: &gtk::Dialog) {
        let weak = Rc::downgrade(self);
        self.filter.connect_changed(move |_| {
            if let Some(picker) = weak.upgrade() {
                picker.offset.set(0);
                picker.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.focused.connect_toggled(move |_| {
            if let Some(picker) = weak.upgrade() {
                picker.offset.set(0);
                picker.render();
            }
        });
        for (button, back) in [(&self.back, true), (&self.next, false)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(picker) = weak.upgrade() {
                    let offset = picker.offset.get();
                    picker.offset.set(if back {
                        offset.saturating_sub(PAGE_SIZE)
                    } else {
                        offset + PAGE_SIZE
                    });
                    picker.render();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.rows.connect_row_selected(move |_, row| {
            if let Some(picker) = weak.upgrade() {
                picker.open.set_sensitive(row.is_some());
            }
        });
        let weak = dialog.downgrade();
        self.rows.connect_row_activated(move |_, _| {
            if let Some(dialog) = weak.upgrade() {
                dialog.response(gtk::ResponseType::Accept);
            }
        });
        let weak = dialog.downgrade();
        let picker = Rc::downgrade(self);
        self.filter.connect_activate(move |_| {
            if let Some(dialog) = weak.upgrade()
                && picker
                    .upgrade()
                    .is_some_and(|picker| picker.selected().is_some())
            {
                dialog.response(gtk::ResponseType::Accept);
            }
        });
    }

    fn selected(&self) -> Option<PathBuf> {
        let row = self.rows.selected_row()?;
        let index = *self.visible.borrow().get(row.index() as usize)?;
        Some(self.projects[index].path.clone())
    }

    fn render(&self) {
        clear_rows(&self.rows);
        let needle = self.filter.text().to_lowercase();
        let terms = needle
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let matches = self
            .projects
            .iter()
            .enumerate()
            .filter(|(_, project)| project.matches(&terms, self.focused.is_active()))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let offset = self
            .offset
            .get()
            .min(matches.len().saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
        self.offset.set(offset);
        let end = (offset + PAGE_SIZE).min(matches.len());
        let visible = &matches[offset..end];
        self.visible.replace(visible.to_vec());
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
                .build();
            title.add_css_class("heading");
            row.append(&title);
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
