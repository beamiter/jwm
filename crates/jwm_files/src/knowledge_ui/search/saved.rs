use super::display_path;
use gtk4::{self as gtk, prelude::*};
use jwm_knowledge::store::{ExcerptSearchHit, ExcerptSearchKind};

pub(super) const PAGE_SIZE: usize = 12;

pub(super) fn row(hit: &ExcerptSearchHit) -> gtk::ListBoxRow {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 3);
    body.set_margin_top(5);
    body.set_margin_bottom(5);
    body.set_margin_start(6);
    body.set_margin_end(6);
    let label = |text: &str| {
        gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build()
    };
    let format = match hit.kind {
        ExcerptSearchKind::Text => "原文摘录",
        ExcerptSearchKind::Pdf => "PDF 摘录",
        ExcerptSearchKind::Image => "图片批注",
        ExcerptSearchKind::Media => "音视频批注",
    };
    let matches = match (hit.quote_match, hit.comment_match) {
        (true, true) => "引文和评论",
        (true, false) => "引文",
        _ => "评论",
    };
    body.append(&label(&hit.preview));
    let detail = label(&format!("{format} · 命中{matches}"));
    detail.add_css_class("dim-label");
    body.append(&detail);
    let route = display_path(&hit.path);
    let path = label(&route);
    path.add_css_class("dim-label");
    body.append(&path);
    let row = gtk::ListBoxRow::builder().child(&body).build();
    row.set_tooltip_text(Some(&route));
    row
}
