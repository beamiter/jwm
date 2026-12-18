use gtk::{glib, prelude::*};
use jwm_content_core::commands::Command;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Id {
    Open,
    OpenUrl,
    CancelNetwork,
    Enqueue,
    Next,
    RestoreQueue,
    History,
    PlayPause,
    Resume,
    Step,
    Screenshot,
    Subtitles,
    MarkA,
    MarkB,
    ClearRepeat,
    Information,
    ResetSubtitleDelay,
}
impl Id {
    fn icon(self) -> &'static str {
        match self {
            Self::Open => "document-open-symbolic",
            Self::OpenUrl => "network-server-symbolic",
            Self::CancelNetwork => "process-stop-symbolic",
            Self::Enqueue => "list-add-symbolic",
            Self::Next => "media-skip-forward-symbolic",
            Self::RestoreQueue => "edit-undo-symbolic",
            Self::History => "document-open-recent-symbolic",
            Self::PlayPause | Self::Resume => "media-playback-start-symbolic",
            Self::Step => "media-seek-forward-symbolic",
            Self::Screenshot => "camera-photo-symbolic",
            Self::Subtitles => "media-view-subtitles-symbolic",
            Self::MarkA => "go-first-symbolic",
            Self::MarkB => "go-last-symbolic",
            Self::ClearRepeat => "edit-clear-symbolic",
            Self::Information => "dialog-information-symbolic",
            Self::ResetSubtitleDelay => "view-refresh-symbolic",
        }
    }
}
fn command(id: Id) -> Command<Id> {
    let (title, keywords): (&'static str, &'static [&'static str]) = match id {
        Id::OpenUrl => (
            "Open network URL",
            &["network", "http", "https", "stream", "网络视频"],
        ),
        Id::CancelNetwork => (
            "Cancel network video",
            &["network", "cancel", "stop", "取消网络视频"],
        ),
        Id::Open => ("Open video", &["open", "file", "打开", "视频"]),
        Id::Enqueue => ("Enqueue videos", &["queue", "add", "playlist", "加入队列"]),
        Id::Next => ("Play next queued video", &["next", "queue", "下一部"]),
        Id::RestoreQueue => ("Restore queue", &["queue", "restore", "恢复队列"]),
        Id::History => ("Playback history", &["history", "recent", "播放历史"]),
        Id::PlayPause => ("Play / pause video", &["play", "pause", "播放", "暂停"]),
        Id::Resume => ("Resume last video", &["resume", "last", "恢复播放"]),
        Id::Step => ("Next frame", &["frame", "step", "逐帧", "下一帧"]),
        Id::Screenshot => (
            "Save screenshot",
            &["screenshot", "capture", "save", "截图"],
        ),
        Id::Subtitles => ("Load subtitles", &["subtitle", "caption", "字幕"]),
        Id::MarkA => (
            "Set repeat start A",
            &["repeat", "loop", "start", "循环起点"],
        ),
        Id::MarkB => ("Set repeat end B", &["repeat", "loop", "end", "循环终点"]),
        Id::ClearRepeat => ("Clear A–B repeat", &["repeat", "clear", "清除循环"]),
        Id::ResetSubtitleDelay => (
            "Reset subtitle delay",
            &["subtitle", "delay", "reset", "字幕延迟", "重置字幕延迟"],
        ),
        Id::Information => (
            "Playback information",
            &["information", "decoder", "capabilities", "播放信息"],
        ),
    };
    Command {
        id,
        title,
        keywords,
        shortcut: None,
    }
}
fn modal_child(parent: &gtk::Window) -> bool {
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
        .any(|window| {
            if !window.is_visible() || !window.is_modal() {
                return false;
            }
            let mut ancestor = window.transient_for();
            for _ in 0..16 {
                match ancestor {
                    Some(ref window) if window == parent => return true,
                    Some(window) => ancestor = window.transient_for(),
                    None => break,
                }
            }
            false
        })
}
/// Reuse the existing controls so timeline, identity and capture guards stay authoritative.
pub fn install(parent: &impl IsA<gtk::Window>, bindings: Vec<(Id, gtk::Button)>) {
    let weak = parent.as_ref().downgrade();
    let controller = gtk::ShortcutController::new();
    controller.set_scope(gtk::ShortcutScope::Global);
    controller.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("<Control>k"),
        Some(gtk::CallbackAction::new(move |_, _| {
            let Some(parent) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if modal_child(&parent) {
                return glib::Propagation::Proceed;
            }
            let commands = bindings
                .iter()
                .filter(|(_, button)| button.is_sensitive())
                .map(|(id, _)| command(*id))
                .collect();
            let execute = bindings.clone();
            let parent_weak = parent.downgrade();
            jwm_content_ui::present_with_icons(&parent, commands, Id::icon, move |id| {
                if parent_weak.upgrade().is_none() {
                    return;
                }
                if let Some((_, button)) = execute.iter().find(|(candidate, _)| *candidate == id)
                    && button.is_sensitive()
                {
                    button.emit_clicked();
                }
            });
            glib::Propagation::Stop
        })),
    ));
    parent.as_ref().add_controller(controller);
}
