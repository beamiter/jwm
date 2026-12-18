//! Show the verified indexed context for the selected PDF's matching pages.

use super::{Job, Query, TextIndex, View, index_error};
use gtk4::{self as gtk, prelude::*};
use jwm_knowledge::text_index::PdfPageMatch;
use std::rc::Rc;

pub(super) fn open(view: &Rc<View>) {
    if view.pending.borrow().is_some() {
        return;
    }
    let Some(state) = view.current().filter(|state| state.query.submitted) else {
        return;
    };
    let Some(row) = view.search.results.selected_row().map(|row| row.index()) else {
        return;
    };
    let (Some(space), Some(hit)) = (state.space, view.search.hit(row)) else {
        return;
    };
    let Some(hold) = view.hold(&hit.path()) else {
        return;
    };
    let query = state.query;
    let draft = query.draft().to_owned();
    let title = hit.title().to_owned();
    view.run(
        Job::Search,
        Some(hold),
        move |store, cancel| {
            TextIndex::from_environment()
                .and_then(|index| index.matching_pdf_pages(&store, space, &hit, &draft, &cancel))
                .map_err(index_error)
        },
        move |view, pages| {
            if still_selected(view, &query, row) {
                if pages.is_empty() {
                    view.status
                        .set_text("没有同时匹配这些搜索词的已索引 PDF 页面。");
                } else {
                    present(view, title, query, row, pages);
                }
            }
        },
    );
}

fn still_selected(view: &View, query: &Query, row: i32) -> bool {
    view.current().is_some_and(|state| &state.query == query)
        && view
            .search
            .results
            .selected_row()
            .is_some_and(|selected| selected.index() == row)
        && view.search.hit(row).is_some()
}

fn present(view: &Rc<View>, title: String, query: Query, row: i32, pages: Vec<PdfPageMatch>) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let dialog = gtk::Dialog::builder()
        .title("PDF 匹配页")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(510)
        .default_height(420)
        .build();
    dialog.set_widget_name("jwm-knowledge-search-pdf-matches-dialog");
    crate::browser_chrome::style(&dialog);
    let body = dialog.content_area();
    body.append(
        &gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .wrap(true)
            .build(),
    );
    let list = gtk::ListBox::new();
    list.set_widget_name("jwm-knowledge-search-pdf-matching-pages");
    list.add_css_class("jwm-knowledge-list");
    list.set_activate_on_single_click(false);
    for page in &pages {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
        content.set_margin_top(6);
        content.set_margin_bottom(6);
        content.set_margin_start(10);
        content.set_margin_end(10);
        let heading = gtk::Label::builder()
            .label(format!("第 {} 页（物理页码）", page.page))
            .xalign(0.0)
            .build();
        heading.add_css_class("heading");
        content.append(&heading);
        content.append(
            &gtk::Label::builder()
                .label(&page.context)
                .xalign(0.0)
                .wrap(true)
                .build(),
        );
        list.append(&content);
    }
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .min_content_height(180)
        .child(&list)
        .build();
    body.append(&scroll);
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    let accept = dialog.add_button("收藏并打开此页", gtk::ResponseType::Accept);
    accept.set_sensitive(false);
    dialog.set_default_response(gtk::ResponseType::Accept);
    list.connect_row_selected(move |_, selected| accept.set_sensitive(selected.is_some()));
    let weak_dialog = dialog.downgrade();
    list.connect_row_activated(move |_, _| {
        if let Some(dialog) = weak_dialog.upgrade() {
            dialog.response(gtk::ResponseType::Accept);
        }
    });
    let weak = Rc::downgrade(view);
    dialog.connect_response(move |dialog, response| {
        let page = list
            .selected_row()
            .and_then(|selected| pages.get(selected.index() as usize));
        dialog.destroy();
        if response == gtk::ResponseType::Accept
            && let Some(view) = weak.upgrade()
            && let Some(page) = page
            && still_selected(&view, &query, row)
        {
            view.collect_search_page(row, Some(page.page));
        }
    });
    dialog.present();
}
