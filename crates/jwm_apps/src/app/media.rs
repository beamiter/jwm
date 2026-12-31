//! Read-only media windows, attachment previews, and explicit voice capture.
use super::{Action, App, AttachmentPreview, Dialog, Document, Effect, Focus, Hit, Rect, ui};
use crate::{
    notes_media::{self, MediaPreview},
    notes_recording::Recording,
};
use std::path::{Path, PathBuf};
use winit::keyboard::{Key, ModifiersState, NamedKey};

pub(super) fn title(media: &MediaPreview) -> String {
    let name = media
        .path()
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    format!("{} · {name}", media.kind().label())
}

// One action list for both previews, including tab and accessibility order.
type Button = (String, Action, f64);

pub(super) fn controls(view: &MediaPreview) -> Vec<Button> {
    if view.is_playable() {
        vec![
            (
                format!("{} · 空格", view.playback_label()),
                Action::TogglePlayback,
                102.,
            ),
            ("−5 秒".into(), Action::MediaSkip(false), 64.),
            ("+5 秒".into(), Action::MediaSkip(true), 64.),
            ("停止".into(), Action::MediaStop, 62.),
        ]
    } else {
        vec![
            ("缩小 −".into(), Action::ZoomOut, 72.),
            ("放大 +".into(), Action::ZoomIn, 72.),
            (
                format!("适应 · {:.0}%", view.zoom() * 100.),
                Action::Fit,
                118.,
            ),
        ]
    }
}

pub(super) fn timeline(rect: Rect, revision: u64) -> Hit {
    Hit {
        rect,
        action: Action::MediaTimeline(revision),
        label: "点击进度条定位 · ← → 前后 5 秒".into(),
    }
}

fn dialog_body(r: Rect) -> Rect {
    Rect::new(r.x + 16., r.y + 52., r.w - 32., r.h - 116.)
}

impl App {
    pub(super) fn inline_media(&mut self, revision: u64, offset: usize) -> Result<(), String> {
        let Document::Notes(notes) = &mut self.document else {
            return Ok(());
        };
        if self.dialog.is_some()
            || notes.editor.revision != revision
            || !notes.preview.enabled
            || !notes
                .preview
                .media_hits()
                .iter()
                .any(|(_, at, _)| *at == offset)
        {
            return Ok(());
        }
        // Step inside the image, away from the inclusive end of a preceding link.
        let offset = offset + 1;
        if notes.open_attachment_at(offset)? {
            if let Some(preview) = notes.attachment_ready.take() {
                self.show_attachment(preview);
            }
        } else if let Some(path) = notes_media::links::target(&notes.editor.text, offset)
            && let Some(document) = notes
                .document
                .as_ref()
                .and_then(|file| gio::prelude::FileExt::path(&file.file))
        {
            self.show_media(notes_media::links::open(&document, &path)?);
        }
        Ok(())
    }

    pub(super) fn show_media(&mut self, media: MediaPreview) {
        self.media_revision = self.media_revision.wrapping_add(1);
        self.dialog_focus = None;
        self.dragging = false;
        self.hits.clear();
        self.dialog = Some(Dialog::Media(Box::new(media)));
    }

    pub(super) fn show_attachment(&mut self, attachment: AttachmentPreview) {
        let path = Path::new(&attachment.title);
        if notes_media::kind(path).is_some() {
            match attachment.into_media() {
                Ok(media) => self.show_media(media),
                Err(error) => self.error(error),
            }
        } else {
            self.dialog = Some(Dialog::Attachment(Box::new(attachment)));
        }
    }

    pub(super) fn open_notes_path(&mut self, path: PathBuf) {
        if matches!(self.document, Document::Notes(_)) && notes_media::kind(&path).is_some() {
            match MediaPreview::open(&path) {
                Ok(media) => self.show_media(media),
                Err(error) => self.error(error),
            }
        } else {
            self.effects.push(Effect::OpenNote(path));
        }
    }

    pub(crate) fn install_preview_wake(&self, wake: &crate::worker_wake::Wake) {
        if let Document::Notes(notes) = &self.document
            && notes.preview.enabled
        {
            notes.preview.install_wake(wake);
        }
        if let Some(view) = self.active_media()
            && view.loading()
        {
            view.install_wake(wake);
        }
    }

    pub(super) fn active_media(&self) -> Option<&MediaPreview> {
        match (&self.dialog, &self.document) {
            (Some(Dialog::Media(view)), _) | (None, Document::Media(view)) => Some(view),
            _ => None,
        }
    }

    pub(super) fn active_media_mut(&mut self) -> Option<&mut MediaPreview> {
        match (&mut self.dialog, &mut self.document) {
            (Some(Dialog::Media(view)), _) | (None, Document::Media(view)) => Some(view),
            _ => None,
        }
    }

    pub(super) fn over_zoomed_image(&self) -> bool {
        if !self.active_media().is_some_and(MediaPreview::can_pan) {
            return false;
        }
        let area = if self.dialog.is_some() {
            dialog_body(self.dialog_rect())
        } else {
            self.body()
        };
        area.contains(self.pointer.0, self.pointer.1)
    }

    pub(super) fn media_action(&mut self, action: Action) {
        let seek = if let Action::MediaTimeline(revision) = action {
            let body = if self.dialog.is_some() {
                dialog_body(self.dialog_rect())
            } else {
                self.body()
            };
            let Some(rect) = self
                .active_media()
                .and_then(|view| view.timeline_rect(body))
            else {
                return;
            };
            if revision != self.media_revision || !rect.contains(self.pointer.0, self.pointer.1) {
                return;
            }
            (self.pointer.0 - rect.x) / rect.w
        } else {
            0.
        };
        let Some(view) = self.active_media_mut() else {
            return;
        };
        let result = match action {
            Action::TogglePlayback if view.is_playable() => view.toggle_pause(),
            Action::MediaSkip(forward) if view.is_playable() => {
                view.seek_by(if forward { 5. } else { -5. })
            }
            Action::MediaTimeline(_) => view.seek_to_fraction(seek),
            Action::MediaStop if view.is_playable() => return view.stop(),
            Action::ZoomIn => return view.zoom_by(1.25),
            Action::ZoomOut => return view.zoom_by(0.8),
            Action::Fit => return view.reset_zoom(),
            _ => return,
        };
        if let Err(error) = result {
            self.error(error);
        }
    }

    pub(super) fn media_key(&mut self, key: &Key, mods: ModifiersState, repeat: bool) -> bool {
        let Some(view) = self.active_media() else {
            return false;
        };
        if mods.alt_key() || mods.super_key() {
            return false;
        }
        let action = if view.is_playable() && mods.is_empty() {
            match key {
                Key::Named(NamedKey::Space) => Action::TogglePlayback,
                Key::Named(NamedKey::ArrowLeft) => Action::MediaSkip(false),
                Key::Named(NamedKey::ArrowRight) => Action::MediaSkip(true),
                Key::Character(k) if k.eq_ignore_ascii_case("s") => Action::MediaStop,
                _ => return false,
            }
        } else if !view.is_playable() {
            match key {
                Key::Character(k) if k == "+" || k == "=" => Action::ZoomIn,
                Key::Character(k) if k == "-" => Action::ZoomOut,
                Key::Character(k) if k == "0" => Action::Fit,
                _ => return false,
            }
        } else {
            return false;
        };
        // Holding seek must not repeatedly respawn the external player.
        if !repeat || matches!(action, Action::ZoomIn | Action::ZoomOut) {
            self.action(action);
        }
        true
    }

    pub(super) fn media_scroll(&mut self, dy: f64) -> bool {
        let Some(view) = self.active_media() else {
            return false;
        };
        let body = if self.dialog.is_some() {
            dialog_body(self.dialog_rect())
        } else {
            self.body()
        };
        if !view.is_playable()
            && dy.is_finite()
            && dy != 0.
            && body.contains(self.pointer.0, self.pointer.1)
        {
            self.action(if dy > 0. {
                Action::ZoomIn
            } else {
                Action::ZoomOut
            });
        }
        true
    }

    pub(super) fn draw_media_buttons(
        &mut self,
        cr: &cairo::Context,
        mut x: f64,
        y: f64,
        controls: &[Button],
    ) {
        for (label, action, width) in controls {
            self.text_button(
                cr,
                Rect::new(x, y, *width, 32.),
                label,
                action.clone(),
                *action == Action::TogglePlayback,
            );
            x += width + 8.;
        }
    }

    pub(super) fn record_voice(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        let Document::Notes(notes) = &self.document else {
            return;
        };
        if !notes.managed {
            return;
        }
        if !notes.can_record() {
            self.error("请在笔记正文放置光标，取消选区并等待其他操作完成。".into());
            return;
        }
        match Recording::start() {
            Ok(recording) => {
                self.media_revision = self.media_revision.wrapping_add(1);
                self.hits.clear();
                self.dragging = false;
                self.dialog_focus = None;
                self.dialog = Some(Dialog::Recording(Box::new(recording)));
            }
            Err(error) => self.error(error),
        }
    }

    pub(super) fn poll_recording(&mut self) -> bool {
        let Some(Dialog::Recording(recording)) = &mut self.dialog else {
            return false;
        };
        let path = match recording.poll() {
            Ok(None) => return false,
            Ok(Some(path)) => path,
            Err(error) => {
                self.hits.clear();
                self.error(error);
                return true;
            }
        };
        let Some(Dialog::Recording(recording)) = self.dialog.take() else {
            unreachable!()
        };
        self.dialog_focus = None;
        self.hits.clear();
        if let Document::Notes(notes) = &mut self.document {
            self.focus = Focus::Editor;
            if let Err(error) = notes.attach_recording(&path, *recording) {
                self.show_save_error(error);
            }
        }
        true
    }

    pub(super) fn draw_media_dialog(&mut self, cr: &cairo::Context, r: Rect, media: &MediaPreview) {
        ui::text(
            cr,
            &title(media),
            Rect::new(r.x + 24., r.y + 12., r.w - 48., 36.),
            16.,
            ui::text_color(),
        );
        let area = dialog_body(r);
        media.draw(cr, area);
        if let Some(rect) = media.timeline_rect(area) {
            self.hits.push(timeline(rect, self.media_revision));
        }
        self.draw_media_buttons(cr, r.x + 24., r.y + r.h - 52., &controls(media));
        self.text_button(
            cr,
            Rect::new(r.x + r.w - 124., r.y + r.h - 52., 100., 32.),
            "关闭 · Esc",
            Action::Cancel,
            false,
        );
    }

    pub(super) fn draw_recording_dialog(
        &mut self,
        cr: &cairo::Context,
        r: Rect,
        recording: &Recording,
    ) {
        ui::text(
            cr,
            "语音便签",
            Rect::new(r.x + 28., r.y + 20., r.w - 56., 32.),
            16.,
            ui::muted(),
        );
        ui::text(
            cr,
            &recording.status(),
            Rect::new(r.x + 28., r.y + 64., r.w - 56., 56.),
            24.,
            ui::text_color(),
        );
        ui::text(
            cr,
            "使用默认麦克风 · 最长 5 分钟，到时自动插入",
            Rect::new(r.x + 28., r.y + 134., r.w - 56., 30.),
            14.,
            ui::muted(),
        );
        ui::text(
            cr,
            "录音作为 WAV 附件保存在当前笔记本。",
            Rect::new(r.x + 28., r.y + 166., r.w - 56., 28.),
            14.,
            ui::muted(),
        );
        let y = r.y + r.h - 62.;
        self.text_button(
            cr,
            Rect::new(r.x + 28., y, 126., 36.),
            "放弃 · Esc",
            Action::Cancel,
            false,
        );
        if !recording.finishing() {
            self.text_button(
                cr,
                Rect::new(r.x + r.w - 208., y, 180., 36.),
                "停止并插入 · Enter",
                Action::FinishRecording,
                true,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn media_completion_wakes_the_current_preview_and_hidden_caret_stays_idle() {
        use crate::worker_wake::Wake;
        use std::{sync::mpsc, time::Duration};

        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        fs::create_dir(&root).unwrap();
        let path = root.join("source.md");
        fs::write(&path, "note").unwrap();
        let picture = root.join("picture.png");
        let mut app = App::new(true, vec![path]).unwrap();
        app.focused = true;
        for valid in [true, false] {
            if valid {
                image::RgbaImage::new(256, 128).save(&picture).unwrap();
            } else {
                fs::write(&picture, "not an image").unwrap();
            }
            app.dropped(picture.clone());
            let (send, events) = mpsc::channel();
            let callback: Wake = std::sync::Arc::new(move || {
                let _ = send.send(());
            });
            app.install_preview_wake(&callback);
            // A fast decoder may publish before registration. The first
            // poll handles that case, otherwise the worker must wake us.
            if !app.active_media_mut().unwrap().poll() {
                events.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(app.tick());
            }
            let view = app.active_media().unwrap();
            assert!(!view.loading());
            assert_eq!(view.status().contains("图片预览"), valid);
            app.next_blink = std::time::Instant::now();
            assert!(!app.tick());
            app.action(Action::Cancel);
            assert!(app.active_media().is_none());
            app.next_blink = std::time::Instant::now();
            assert!(app.tick());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn image_drop_is_modal_and_preserves_the_unsaved_editor_and_navigation() {
        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        fs::create_dir(&root).unwrap();
        let path = root.join("source.md");
        fs::write(&path, "saved").unwrap();
        let picture = root.join("picture.png");
        image::RgbaImage::new(40, 20).save(&picture).unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.ime("unsaved ".into(), true);
        app.dropped(picture.clone());
        assert_eq!(app.ime_target(), 0);
        assert!(app.effects.is_empty());
        assert!(matches!(&app.dialog, Some(Dialog::Media(view)) if !view.is_playable()));
        app.ime("hidden input".into(), true);
        app.action(Action::Cancel);
        let Document::Notes(notes) = &app.document else {
            unreachable!()
        };
        assert!(notes.dirty);
        assert_eq!(notes.editor.text, "unsaved saved");
        assert_eq!(notes.editor.cursor, "unsaved ".len());
        assert_eq!(fs::read_to_string(&path).unwrap(), "saved");
        let mut standalone = App::new(true, vec![picture.clone()]).unwrap();
        assert!(matches!(standalone.document, Document::Media(_)));
        assert_eq!(standalone.ime_target(), 0);
        standalone.ime("no edits".into(), true);
        standalone.action(Action::Close);
        assert!(matches!(standalone.effects.as_slice(), [Effect::Close]));
        assert!(image::open(picture).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preview_refuses_bytes_changed_after_attachment_verification() {
        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        fs::create_dir(&root).unwrap();
        let path = root.join("clip.wav");
        fs::write(&path, "initial").unwrap();
        let file = fs::File::open(&path).unwrap();
        let version = jwm_content_core::FileVersion::from(&file.metadata().unwrap());
        fs::write(&path, "unverified replacement").unwrap();
        assert!(MediaPreview::from_verified(&path, file, version).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
