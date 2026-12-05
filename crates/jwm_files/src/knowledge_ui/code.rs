//! Presentation of verified working-tree and historical code excerpts.

use super::{View, display_path, unavailable};
use gtk4::prelude::*;
use jwm_knowledge::{
    anchors::AnchorUnavailable,
    code_anchors::CodeAnchor,
    code_workspace::{CodeResolution, CodeSource, ReopenedCode},
};
use std::sync::Arc;

pub(super) fn location(anchor: &CodeAnchor) -> String {
    let lines = anchor.lines();
    if lines.first() == lines.last() {
        format!("代码第 {} 行", lines.first())
    } else {
        format!("代码第 {}–{} 行", lines.first(), lines.last())
    }
}

impl View {
    pub(super) fn display_reopened_code(&self, reopened: ReopenedCode) {
        self.open.take();
        self.capture.set_sensitive(false);
        self.text_reader.show_code_snapshot();
        self.reader_stack.set_visible_child_name("text");
        self.reader.buffer().set_text("");
        match (reopened.resolution, reopened.source) {
            (CodeResolution::Exact(range), Some(CodeSource::Workspace(source))) => {
                let source = Arc::new(source);
                self.show_text_source(source.clone());
                self.highlight(source.text(), range, "已定位核对后的原始代码行。");
            }
            (CodeResolution::Exact(range), Some(CodeSource::Git { path, text })) => {
                self.title.set_text(&display_path(&path));
                self.reader.buffer().set_text(&text);
                self.highlight(&text, range, "已定位保存提交中的代码行。");
            }
            (CodeResolution::VersionChanged, _) => {
                self.status
                    .set_text("工作区代码版本已变化。请重新读取后保存新摘录。");
            }
            (CodeResolution::Unavailable(reason), _) => {
                self.status
                    .set_text(unavailable(AnchorUnavailable::Source(reason)));
            }
            _ => self.status.set_text("无法核对原始代码行。"),
        }
    }
}
