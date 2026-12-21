//! Space & collection rename/delete dialogs, Tag Browser, and Unlinked Mentions
//! built on the shared `jwm_content_ui::forms` layer.

use super::{Job, View, clear_rows, display_path, error_text};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::forms::{self, Action, Tone};
use jwm_file_core::Cancellation;
use jwm_knowledge::{graph::find_unlinked_mentions, store::Store};
use std::{cell::RefCell, rc::Rc};

pub(super) fn rename_current_space(view: &Rc<View>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let Some(space) = view.current().and_then(|s| s.space) else {
        view.status.set_text("请先选择要重命名的知识空间。");
        return;
    };
    let current_name = view.spaces.active_text().unwrap_or_default().to_string();
    let dialog = forms::dialog(
        &parent,
        "重命名知识空间",
        420,
        "取消",
        "保存名称",
        Action::Submit,
    );
    dialog.set_widget_name("jwm-knowledge-rename-space");
    crate::browser_chrome::style(&dialog);

    let form = forms::Form::new(
        &dialog,
        "document-edit-symbolic",
        "重命名知识空间",
        "更新当前知识空间的显示名称，不会改动任何源文件。",
    );
    let entry = gtk::Entry::builder()
        .text(&current_name)
        .placeholder_text("新的空间名称")
        .max_length(80)
        .activates_default(true)
        .build();
    entry.set_widget_name("jwm-knowledge-rename-space-entry");
    let feedback = forms::feedback();
    form.field("新空间名称", &entry);
    form.root.append(&feedback);
    dialog.content_area().append(&form.root);

    let entry_read = entry.clone();
    let fb_read = feedback.clone();
    let old_name = current_name.clone();
    let weak_view = Rc::downgrade(view);
    forms::present_editor(
        &dialog,
        &entry,
        move || {
            let next = entry_read.text().trim().to_owned();
            if next.is_empty() {
                forms::set_field_feedback(&entry_read, &fb_read, Tone::Error, "空间名称不能为空。");
                return None;
            }
            if next == old_name {
                forms::set_field_feedback(&entry_read, &fb_read, Tone::Warning, "名称未发生变化。");
                return None;
            }
            Some(next)
        },
        move |value| {
            let (Some(next), Some(view)) = (value, weak_view.upgrade()) else {
                return;
            };
            view.run(
                Job::Write,
                None,
                move |store, _| store.rename_space(space, &next).map_err(error_text),
                |view, changed| {
                    if changed {
                        view.status.set_text("已重命名知识空间。");
                        if let Some(state) = view.current() {
                            view.refresh(state);
                        }
                    }
                },
            );
        },
    );
}

pub(super) fn delete_current_space(view: &Rc<View>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let Some(space) = view.current().and_then(|s| s.space) else {
        view.status.set_text("请先选择要删除的知识空间。");
        return;
    };
    let current_name = view.spaces.active_text().unwrap_or_default().to_string();
    let dialog = forms::dialog(
        &parent,
        "删除知识空间",
        430,
        "取消",
        "删除空间",
        Action::Destructive,
    );
    dialog.set_widget_name("jwm-knowledge-delete-space");
    crate::browser_chrome::style(&dialog);
    let form = forms::Form::new(
        &dialog,
        "user-trash-symbolic",
        &format!("确定删除空间「{current_name}」？"),
        "此操作仅移除该空间的集合、摘录记录和 AI 会话，绝不会删除磁盘上的原始文件。",
    );
    dialog.content_area().append(&form.root);

    let weak_view = Rc::downgrade(view);
    forms::present_confirmation(&dialog, move |confirmed| {
        if !confirmed {
            return;
        }
        let Some(view) = weak_view.upgrade() else {
            return;
        };
        view.run(
            Job::Write,
            None,
            move |mut store, _| store.delete_space(space).map_err(error_text),
            |view, deleted| {
                if deleted {
                    view.update(|state| {
                        state.space = None;
                        state.collection = None;
                        state.root = None;
                        state.document = None;
                    });
                    view.status.set_text("已删除知识空间（原始文件保持不变）。");
                    if let Some(state) = view.current() {
                        view.refresh(state);
                    }
                }
            },
        );
    });
}

pub(super) fn rename_current_collection(view: &Rc<View>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let Some((space, collection)) = view.current().and_then(|s| s.space.zip(s.collection)) else {
        view.status.set_text("请先选择一个具体集合后再重命名。");
        return;
    };
    let current_name = view
        .collections
        .active_text()
        .unwrap_or_default()
        .to_string();
    let dialog = forms::dialog(
        &parent,
        "重命名集合",
        400,
        "取消",
        "保存名称",
        Action::Submit,
    );
    dialog.set_widget_name("jwm-knowledge-rename-collection");
    crate::browser_chrome::style(&dialog);

    let form = forms::Form::new(
        &dialog,
        "document-edit-symbolic",
        "重命名集合",
        "更新当前集合的显示名称。",
    );
    let entry = gtk::Entry::builder()
        .text(&current_name)
        .placeholder_text("新的集合名称")
        .max_length(80)
        .activates_default(true)
        .build();
    let feedback = forms::feedback();
    form.field("新集合名称", &entry);
    form.root.append(&feedback);
    dialog.content_area().append(&form.root);

    let entry_read = entry.clone();
    let fb_read = feedback.clone();
    let old_name = current_name.clone();
    let weak_view = Rc::downgrade(view);
    forms::present_editor(
        &dialog,
        &entry,
        move || {
            let next = entry_read.text().trim().to_owned();
            if next.is_empty() {
                forms::set_field_feedback(&entry_read, &fb_read, Tone::Error, "集合名称不能为空。");
                return None;
            }
            if next == old_name {
                forms::set_field_feedback(&entry_read, &fb_read, Tone::Warning, "名称未发生变化。");
                return None;
            }
            Some(next)
        },
        move |value| {
            let (Some(next), Some(view)) = (value, weak_view.upgrade()) else {
                return;
            };
            view.run(
                Job::Write,
                None,
                move |store, _| {
                    store
                        .rename_collection(space, collection, &next)
                        .map_err(error_text)
                },
                |view, changed| {
                    if changed {
                        view.status.set_text("已重命名集合。");
                        if let Some(state) = view.current() {
                            view.refresh(state);
                        }
                    }
                },
            );
        },
    );
}

pub(super) fn delete_current_collection(view: &Rc<View>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let Some((space, collection)) = view.current().and_then(|s| s.space.zip(s.collection)) else {
        view.status.set_text("请先选择一个具体集合后再删除。");
        return;
    };
    let current_name = view
        .collections
        .active_text()
        .unwrap_or_default()
        .to_string();
    let dialog = forms::dialog(
        &parent,
        "删除集合",
        410,
        "取消",
        "删除集合",
        Action::Destructive,
    );
    dialog.set_widget_name("jwm-knowledge-delete-collection");
    crate::browser_chrome::style(&dialog);
    let form = forms::Form::new(
        &dialog,
        "user-trash-symbolic",
        &format!("确定删除集合「{current_name}」？"),
        "集合内的已收藏资料和原始文件均会保留在当前知识空间中。",
    );
    dialog.content_area().append(&form.root);

    let weak_view = Rc::downgrade(view);
    forms::present_confirmation(&dialog, move |confirmed| {
        if !confirmed {
            return;
        }
        let Some(view) = weak_view.upgrade() else {
            return;
        };
        view.run(
            Job::Write,
            None,
            move |mut store, _| {
                store
                    .delete_collection(space, collection)
                    .map_err(error_text)
            },
            |view, deleted| {
                if deleted {
                    view.update(|state| state.collection = None);
                    view.status.set_text("已删除集合（资料保留在空间中）。");
                    if let Some(state) = view.current() {
                        view.refresh(state);
                    }
                }
            },
        );
    });
}

pub(super) fn open_tag_browser(view: &Rc<View>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let Some(space) = view.current().and_then(|s| s.space) else {
        view.status.set_text("请先选择知识空间后再浏览标签。");
        return;
    };
    let dialog = gtk::Window::builder()
        .title("标签浏览器")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(460)
        .default_height(460)
        .build();
    dialog.set_widget_name("jwm-knowledge-tag-browser");
    crate::browser_chrome::style(&dialog);

    let form = forms::Form::new(
        &dialog,
        "mail-mark-important-symbolic",
        "空间标签浏览器",
        "聚合当前空间内全部文档标签与 Markdown YAML/#tag；点击任意标签立即筛选。",
    );
    let filter = gtk::SearchEntry::builder()
        .placeholder_text("筛选标签…")
        .build();
    form.root.append(&filter);

    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("jwm-knowledge-list");
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .min_content_height(220)
        .child(&list)
        .build();
    form.root.append(&scroll);

    let status = forms::feedback();
    forms::set_feedback(&status, Tone::Info, "正在统计空间标签…");
    form.root.append(&status);

    let close_btn = gtk::Button::with_label("关闭");
    form.root.append(&forms::actions(&[&close_btn]));
    dialog.set_child(Some(&form.root));

    {
        let weak = dialog.downgrade();
        close_btn.connect_clicked(move |_| {
            if let Some(d) = weak.upgrade() {
                d.close();
            }
        });
    }
    let keys = gtk::EventControllerKey::new();
    let weak_d = dialog.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape
            && let Some(d) = weak_d.upgrade()
        {
            d.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(keys);

    let all_tags: Rc<RefCell<Vec<(String, usize)>>> = Rc::new(RefCell::default());
    let render_tags = {
        let list = list.clone();
        let all_tags = all_tags.clone();
        let view_weak = Rc::downgrade(view);
        let dialog_weak = dialog.downgrade();
        Rc::new(move |needle: &str| {
            clear_rows(&list);
            let q = needle.trim().to_lowercase();
            for (tag, count) in all_tags.borrow().iter() {
                if !q.is_empty() && !tag.to_lowercase().contains(&q) {
                    continue;
                }
                let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                row_box.set_margin_top(5);
                row_box.set_margin_bottom(5);
                row_box.set_margin_start(8);
                row_box.set_margin_end(8);
                let name = gtk::Label::builder()
                    .label(format!("#{tag}"))
                    .xalign(0.0)
                    .hexpand(true)
                    .build();
                let badge = gtk::Label::new(Some(&count.to_string()));
                badge.add_css_class("jwm-knowledge-badge");
                row_box.append(&name);
                row_box.append(&badge);
                let btn = gtk::Button::builder().child(&row_box).build();
                btn.add_css_class("flat");
                let tag_copy = tag.clone();
                let vw = view_weak.clone();
                let dw = dialog_weak.clone();
                btn.connect_clicked(move |_| {
                    if let Some(d) = dw.upgrade() {
                        d.close();
                    }
                    if let Some(view) = vw.upgrade() {
                        view.run_tag_search(&tag_copy);
                    }
                });
                list.append(&btn);
            }
        })
    };

    {
        let render = render_tags.clone();
        filter.connect_search_changed(move |entry| {
            render(&entry.text());
        });
    }

    dialog.present();
    filter.grab_focus();

    let status_weak = status.downgrade();
    let all_tags_fill = all_tags.clone();
    glib::spawn_future_local(async move {
        let res = gio::spawn_blocking(move || {
            let store = Store::from_environment().map_err(error_text)?;
            store.space_tag_counts(space).map_err(error_text)
        })
        .await;
        match res {
            Ok(Ok(tags)) => {
                let count = tags.len();
                all_tags_fill.replace(tags);
                render_tags("");
                if let Some(st) = status_weak.upgrade() {
                    forms::set_feedback(
                        &st,
                        Tone::Info,
                        if count == 0 {
                            "当前空间暂无标签。可在 Markdown 中写入 YAML tags: 或行内 #tag。"
                        } else {
                            "点击任意标签即可检索对应资料。"
                        },
                    );
                }
            }
            Ok(Err(err)) => {
                if let Some(st) = status_weak.upgrade() {
                    forms::set_feedback(&st, Tone::Error, &err);
                }
            }
            Err(_) => {}
        }
    });
}

pub(super) fn open_unlinked_mentions(view: &Rc<View>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let Some((space, document)) = view.current().and_then(|s| s.space.zip(s.document)) else {
        view.status
            .set_text("请先打开一份已收藏资料，再查看未链接提及。");
        return;
    };
    let dialog = gtk::Window::builder()
        .title("未链接提及（Unlinked Mentions）")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(540)
        .default_height(460)
        .build();
    dialog.set_widget_name("jwm-knowledge-unlinked-mentions");
    crate::browser_chrome::style(&dialog);

    let form = forms::Form::new(
        &dialog,
        "edit-find-symbolic",
        "未链接提及",
        "发现空间内提到当前资料标题但尚未建立 [[双链]] 的其他笔记，点击即可直达对应行。",
    );
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("jwm-knowledge-list");
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .min_content_height(240)
        .child(&list)
        .build();
    form.root.append(&scroll);

    let status = forms::feedback();
    forms::set_feedback(&status, Tone::Info, "正在扫描空间笔记中的未链接提及…");
    form.root.append(&status);

    let close_btn = gtk::Button::with_label("关闭");
    form.root.append(&forms::actions(&[&close_btn]));
    dialog.set_child(Some(&form.root));

    {
        let weak = dialog.downgrade();
        close_btn.connect_clicked(move |_| {
            if let Some(d) = weak.upgrade() {
                d.close();
            }
        });
    }
    let keys = gtk::EventControllerKey::new();
    let weak_d = dialog.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape
            && let Some(d) = weak_d.upgrade()
        {
            d.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(keys);
    dialog.present();

    let cancel = Cancellation::default();
    let abort = cancel.clone();
    dialog.connect_destroy(move |_| abort.cancel());

    let list_weak = list.downgrade();
    let status_weak = status.downgrade();
    let view_weak = Rc::downgrade(view);
    let dialog_weak = dialog.downgrade();
    glib::spawn_future_local(async move {
        let res = gio::spawn_blocking(move || {
            let store = Store::from_environment().map_err(error_text)?;
            find_unlinked_mentions(&store, space, &document, &cancel).map_err(error_text)
        })
        .await;
        let (Some(list), Some(st)) = (list_weak.upgrade(), status_weak.upgrade()) else {
            return;
        };
        match res {
            Ok(Ok(mentions)) => {
                if mentions.is_empty() {
                    forms::set_feedback(&st, Tone::Info, "未发现尚未建立双链的提及。");
                    return;
                }
                forms::set_feedback(
                    &st,
                    Tone::Info,
                    &format!(
                        "共发现 {} 处潜在未链接提及，点击即可定位原文。",
                        mentions.len()
                    ),
                );
                for mention in mentions {
                    let item = gtk::Box::new(gtk::Orientation::Vertical, 2);
                    item.set_margin_top(6);
                    item.set_margin_bottom(6);
                    item.set_margin_start(8);
                    item.set_margin_end(8);
                    let head = gtk::Label::builder()
                        .label(format!(
                            "{} · 第 {} 行 · {}",
                            mention.source_title,
                            mention.line,
                            display_path(&mention.source_path)
                        ))
                        .xalign(0.0)
                        .ellipsize(gtk::pango::EllipsizeMode::End)
                        .build();
                    let body = gtk::Label::builder()
                        .label(&mention.snippet)
                        .xalign(0.0)
                        .wrap(true)
                        .build();
                    body.add_css_class("dim-label");
                    item.append(&head);
                    item.append(&body);
                    let btn = gtk::Button::builder().child(&item).build();
                    btn.add_css_class("flat");
                    let vw = view_weak.clone();
                    let dw = dialog_weak.clone();
                    let path = mention.source_path.clone();
                    let range = mention.range.clone();
                    btn.connect_clicked(move |_| {
                        if let Some(d) = dw.upgrade() {
                            d.close();
                        }
                        if let Some(view) = vw.upgrade() {
                            view.open_local_path_at(None, path.clone(), None, Some(range.clone()));
                        }
                    });
                    list.append(&btn);
                }
            }
            Ok(Err(err)) => forms::set_feedback(&st, Tone::Error, &err),
            Err(_) => forms::set_feedback(&st, Tone::Error, "扫描未链接提及失败。"),
        }
    });
}
