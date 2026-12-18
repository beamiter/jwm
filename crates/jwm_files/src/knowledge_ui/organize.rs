//! Remove Knowledge records without opening or changing a source file.

use super::{Job, TabId, View, error_text};
use gtk4::{self as gtk, prelude::*};
use jwm_knowledge::store::{CollectionId, SpaceId, VersionId};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Eq, PartialEq)]
pub(super) struct DocumentTarget {
    tab: TabId,
    pub space: SpaceId,
    pub document: String,
    pub collection: Option<CollectionId>,
}

impl DocumentTarget {
    pub fn current(view: &View) -> Option<Self> {
        let state = view.current()?;
        Some(Self {
            tab: view.displayed.get()?,
            space: state.space?,
            document: state.document?,
            collection: state.collection,
        })
    }

    pub fn is_current(&self, view: &View) -> bool {
        Self::current(view).as_ref() == Some(self)
    }
}

pub(super) fn document_actions(
    view: &Rc<View>,
    parent: &gtk::Window,
    body: &gtk::Box,
    target: &DocumentTarget,
    in_collection: bool,
    document_name: String,
) {
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    if let Some(collection) = target.collection.filter(|_| in_collection) {
        let remove = gtk::Button::with_label("从当前集合移除");
        remove.set_widget_name("jwm-knowledge-remove-collection-member");
        remove.set_tooltip_text(Some("保留资料在知识空间中的归属"));
        let (view, parent, target) = (Rc::downgrade(view), parent.downgrade(), target.clone());
        remove.connect_clicked(move |_| {
            if let (Some(view), Some(parent)) = (view.upgrade(), parent.upgrade()) {
                remove_document(&view, &parent, &target, Some(collection));
            }
        });
        actions.append(&remove);
    }

    let remove = gtk::Button::with_label("从知识空间移除…");
    remove.set_widget_name("jwm-knowledge-remove-space-member");
    let (view, parent, target) = (Rc::downgrade(view), parent.downgrade(), target.clone());
    remove.connect_clicked(move |_| {
        let (Some(view), Some(parent)) = (view.upgrade(), parent.upgrade()) else {
            return;
        };
        if !target.is_current(&view) || view.pending.borrow().is_some() {
            return;
        }
        let space = view.catalog.borrow().spaces.iter()
            .find(|(space, _)| *space == target.space)
            .map(|(_, name)| name.clone())
            .unwrap_or_default();
        let detail = format!(
            "从知识空间“{space}”移除“{document_name}”？\n\n这个空间的集合归属、阅读状态和空间标签将清除。原文件和摘录会保留。\n\nNotes 中指向这些摘录的链接暂时无法打开。重新收藏同一个可验证的来源可恢复链接。"
        );
        let (view, weak_parent, target) =
            (Rc::downgrade(&view), parent.downgrade(), target.clone());
        confirm(
            &parent,
            "jwm-knowledge-confirm-space-removal",
            "从知识空间移除",
            &detail,
            "移除资料",
            move || {
                if let (Some(view), Some(parent)) = (view.upgrade(), weak_parent.upgrade()) {
                    remove_document(&view, &parent, &target, None);
                }
            },
        );
    });
    actions.append(&remove);
    body.append(&actions);
}

fn remove_document(
    view: &Rc<View>,
    parent: &gtk::Window,
    target: &DocumentTarget,
    collection: Option<CollectionId>,
) {
    if !target.is_current(view) || view.pending.borrow().is_some() {
        return;
    }
    let target = target.clone();
    let affected = target.clone();
    parent.close();
    view.run(
        Job::Write,
        None,
        move |store, _| {
            match collection {
                Some(collection) => {
                    store.set_membership(target.space, collection, &target.document, false)
                }
                None => store.remove_document(target.space, &target.document),
            }
            .map_err(error_text)
        },
        move |view, ()| {
            if !affected.is_current(view) {
                return;
            }
            let Some(state) = view.update(|state| {
                state.document = None;
                state.pdf_page = None;
                state.incoming_excerpt = None;
                state.query.clear_saved_metadata_search();
            }) else {
                return;
            };
            view.clear_reader();
            view.status.set_text(if collection.is_some() {
                "已从当前集合移除。"
            } else {
                "已从知识空间移除，保留原文件和摘录。"
            });
            view.refresh(state);
        },
    );
}

fn selected_excerpt(view: &View) -> Option<(String, VersionId)> {
    let row = view.excerpts.selected_row()?;
    let excerpts = view.saved_excerpts.borrow();
    let excerpt = excerpts.get(row.index() as usize)?;
    Some((excerpt.id().to_owned(), excerpt.version()))
}

pub(super) fn delete_selected_excerpt(view: &Rc<View>) {
    if view.pending.borrow().is_some() {
        return;
    }
    let (Some(target), Some(excerpt), Some(parent)) = (
        DocumentTarget::current(view),
        selected_excerpt(view),
        view.reader.root().and_downcast::<gtk::Window>(),
    ) else {
        return;
    };
    let caption = view
        .excerpts
        .selected_row()
        .and_then(|row| row.child())
        .and_downcast::<gtk::Label>()
        .map_or_else(String::new, |label| {
            label.text().chars().take(160).collect()
        });
    let detail = format!(
        "{caption}\n\n所选摘录和评论将永久删除。Notes 中指向这一摘录的来源链接将无法打开。原文件和其他摘录会保留。"
    );
    let weak = Rc::downgrade(view);
    confirm(
        &parent,
        "jwm-knowledge-confirm-excerpt-delete",
        "永久删除摘录",
        &detail,
        "永久删除摘录",
        move || {
            let Some(view) = weak.upgrade().filter(|view| {
                target.is_current(view)
                    && view.pending.borrow().is_none()
                    && selected_excerpt(view).as_ref() == Some(&excerpt)
            }) else {
                return;
            };
            let (id, version) = excerpt;
            let affected = target.clone();
            let removed_id = id.clone();
            view.run(
                Job::Write,
                None,
                move |store, _| {
                    store
                        .delete_excerpt(target.space, &target.document, &id, version)
                        .map_err(error_text)
                },
                move |view, deleted| {
                    if !affected.is_current(view) {
                        return;
                    }
                    let mut remaining = view.saved_excerpts.take();
                    remaining.retain(|excerpt| {
                        excerpt.id() != removed_id || excerpt.version() != version
                    });
                    view.show_saved_excerpts(remaining);
                    view.backlinks.clear();
                    view.status.set_text(if deleted {
                        "摘录已永久删除。"
                    } else {
                        "这条摘录已不在当前资料中。"
                    });
                    if view.current().is_some_and(|state| state.query.submitted) {
                        view.submit_search();
                    }
                },
            );
        },
    );
}

pub(super) fn confirm_remove_root(
    parent: &gtk::Window,
    space_name: &str,
    root_display: &str,
    accept: impl FnOnce() + 'static,
) {
    let detail = format!(
        "从知识空间“{space_name}”移除来源目录“{root_display}”？\n\n原文件和已有收藏资料会保留，仅停止将该目录作为此空间的授权来源与索引范围。"
    );
    confirm(
        parent,
        "jwm-knowledge-confirm-root-removal",
        "移除来源目录",
        &detail,
        "移除来源",
        accept,
    );
}

fn confirm(
    parent: &gtk::Window,
    name: &str,
    title: &str,
    detail: &str,
    action: &str,
    accept: impl FnOnce() + 'static,
) {
    let dialog = gtk::Dialog::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(430)
        .build();
    dialog.set_widget_name(name);
    crate::browser_chrome::style(&dialog);
    let message = gtk::Label::builder()
        .label(detail)
        .xalign(0.0)
        .wrap(true)
        .margin_top(14)
        .margin_bottom(14)
        .margin_start(14)
        .margin_end(14)
        .build();
    dialog.content_area().append(&message);
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    let confirm = dialog.add_button(action, gtk::ResponseType::Accept);
    confirm.add_css_class("destructive-action");
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let accept = Cell::new(Some(accept));
    dialog.connect_response(move |dialog, response| {
        let accept = accept.take();
        dialog.destroy();
        if response == gtk::ResponseType::Accept
            && let Some(accept) = accept
        {
            accept();
        }
    });
    dialog.present();
}
