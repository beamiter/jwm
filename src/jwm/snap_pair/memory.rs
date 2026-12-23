//! A single explicit split bookmark. Its lifetime is independent of live
//! snap assist, minimizing a pair, and automatic session checkpoints.
use super::{Backend, Jwm, Result, WMArgEnum};
use crate::{
    backend::api::{PairMemoryPreview, PickerDetail, ToastNotification},
    jwm::{
        features::launcher::SplitLayoutAction,
        layout::{
            SavedSnapPair, SavedSnapPairError, SavedSnapPairRestore as Restore, SnapPairIdentity,
        },
        session,
    },
};
use serde::{Deserialize, Serialize};
use std::{cell::OnceCell, fs, io, path::PathBuf};

#[derive(Debug)]
pub(super) struct SplitMemory {
    path: PathBuf,
    // Status and pointer handling must not hit disk on every frame.
    cached: OnceCell<Option<SavedSnapPair>>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "version", content = "pair", deny_unknown_fields)]
enum StoredLayout {
    #[serde(rename = "1")]
    V1(SavedSnapPair),
}

impl Default for SplitMemory {
    fn default() -> Self {
        Self::new(session::session_file_path().with_file_name("split-layout.json"))
    }
}

impl SplitMemory {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            cached: OnceCell::new(),
        }
    }

    fn get(&self) -> Option<&SavedSnapPair> {
        self.cached
            .get_or_init(|| {
                let json = session::read_session_state(&self.path, 8192).ok()?;
                let StoredLayout::V1(saved) = serde_json::from_str(&json).ok()?;
                saved.is_valid().then_some(saved)
            })
            .as_ref()
    }

    fn save(&mut self, saved: SavedSnapPair) -> Result<()> {
        let data = serde_json::to_vec(&StoredLayout::V1(saved.clone()))?;
        session::atomic_write_session(&self.path, &data)?;
        self.cached = OnceCell::from(Some(saved));
        Ok(())
    }

    fn forget(&mut self) -> Result<()> {
        match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.is_file() => {
                let parent = self.path.parent().ok_or("missing state directory")?;
                session::ensure_private_directory(parent)?;
                fs::remove_file(&self.path)?;
            }
            Ok(_) => return Err("invalid split layout file".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        self.cached = OnceCell::from(None);
        Ok(())
    }
}

fn preview(saved: &SavedSnapPair) -> PairMemoryPreview {
    let label = |id: &SnapPairIdentity| {
        if saved.left.class == saved.right.class && !id.instance.is_empty() {
            id.instance.clone()
        } else {
            id.class.clone()
        }
    };
    let width = u64::from(saved.total_width);
    PairMemoryPreview {
        left_app: label(&saved.left),
        right_app: label(&saved.right),
        left_percent: ((100 * u64::from(saved.left_width) + width / 2) / width) as u8,
    }
}

fn readiness(result: Restore) -> (&'static str, &'static str) {
    match result {
        Restore::Restored => ("ready", "Both windows fit on this workspace."),
        Restore::Missing => (
            "missing",
            "Open both apps as floating windows on this workspace.",
        ),
        Restore::Ambiguous => (
            "ambiguous",
            "Leave one matching window per app on this workspace.",
        ),
        Restore::Invalid => ("invalid", "Use two distinct app identities."),
        Restore::SizeHints => ("size_hints", "The windows do not fit at the saved ratio."),
        Restore::Unavailable => ("unavailable", "Check Snap Assist and the selected display."),
    }
}

fn save_guidance(error: SavedSnapPairError) -> &'static str {
    match error {
        SavedSnapPairError::Invalid => readiness(Restore::Invalid).1,
        SavedSnapPairError::Ambiguous => readiness(Restore::Ambiguous).1,
        SavedSnapPairError::Unavailable => "Create a visible split with Snap Assist first.",
    }
}

fn detail_lines(model: &PairMemoryPreview, hint: &str) -> String {
    use crate::jwm::features::system_ui::detail_line;
    let left = model.left_percent;
    format!(
        "{}%   {}\n{}%   {}\n{hint}",
        left,
        detail_line(&model.left_app, 36),
        100 - left,
        detail_line(&model.right_app, 36)
    )
}

fn notify(backend: &mut dyn Backend, title: &str, body: &str) {
    backend.compositor_push_toast(ToastNotification {
        title: title.into(),
        body: body.into(),
        timeout_ms: 2800,
        ..Default::default()
    });
    backend.request_render();
}

fn failed(backend: &mut dyn Backend, message: &str) -> Result<()> {
    notify(backend, "Split layout unavailable", message);
    Err(message.to_owned().into())
}

impl Jwm {
    fn memory_status(&self, backend: &dyn Backend) -> Option<(PairMemoryPreview, Restore)> {
        let saved = self.features.pair_input.memory.get()?;
        Some((preview(saved), self.preview_saved_snap_pair(backend, saved)))
    }

    pub(super) fn split_memory_preview(
        &self,
        backend: &dyn Backend,
    ) -> (Option<PairMemoryPreview>, bool) {
        match self.memory_status(backend) {
            Some((model, status)) => (Some(model), status == Restore::Restored),
            None => (None, false),
        }
    }

    pub(super) fn split_memory_summary(&self, backend: &dyn Backend) -> Option<serde_json::Value> {
        let (model, status) = self.memory_status(backend)?;
        Some(serde_json::json!({
            "saved":true, "left_app":model.left_app, "right_app":model.right_app,
            "left_percent":model.left_percent, "can_recall":status == Restore::Restored,
            "reason":readiness(status).0
        }))
    }

    /// The launcher owns navigation and rendering. The current pair and
    /// eligibility are read here and rechecked on activation.
    pub(in crate::jwm) fn describe_split_action(
        &self,
        backend: &dyn Backend,
        action: SplitLayoutAction,
        detail: &mut PickerDetail,
    ) {
        let stored = self.features.pair_input.memory.get();
        let (body, caption) = match action {
            SplitLayoutAction::Save => match self.capture_saved_snap_pair(backend) {
                Ok(pair) => {
                    let (hint, caption) = if stored.is_some() {
                        ("Replace the saved layout.", "Enter to update")
                    } else {
                        ("Remember these apps and this ratio.", "Enter to save")
                    };
                    (detail_lines(&preview(&pair), hint), caption)
                }
                Err(error) => (save_guidance(error).into(), "No eligible split"),
            },
            SplitLayoutAction::Restore | SplitLayoutAction::Forget => match stored {
                None => (
                    "Right-click a split divider and choose Save first.".into(),
                    "No saved split",
                ),
                Some(saved) if action == SplitLayoutAction::Forget => (
                    detail_lines(&preview(saved), "Open windows stay in place."),
                    "Enter to forget",
                ),
                Some(saved) => {
                    let status = self.preview_saved_snap_pair(backend, saved);
                    let caption = if status == Restore::Restored {
                        "Enter to restore"
                    } else {
                        "Unavailable"
                    };
                    (detail_lines(&preview(saved), readiness(status).1), caption)
                }
            },
        };
        detail.body = body;
        detail.caption = caption.into();
    }

    fn split_memory_busy(&self) -> bool {
        self.features.pair_input.dragging()
            || self.drag_ctl.is_some()
            || self.tab_drag.is_some()
            || self.wallpaper_drag.is_some()
            || self.shortcut_passthrough_owner.is_some()
            || self.grab_holding_mode_on_screen().is_some()
    }

    pub(crate) fn snap_pair_save(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        if self.split_memory_busy() {
            return Err("finish the active gesture or panel first".into());
        }
        let saved = match self.capture_saved_snap_pair(backend) {
            Ok(saved) => saved,
            Err(error) => return failed(backend, save_guidance(error)),
        };
        if let Err(e) = self.features.pair_input.memory.save(saved) {
            log::warn!("Could not write split layout: {e}");
            return failed(backend, "Check write access to your JWM state directory.");
        }
        notify(backend, "Split layout saved", "Find “split” in Launcher.");
        Ok(())
    }

    pub(crate) fn snap_pair_load(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        if self.split_memory_busy() {
            return Err("finish the active gesture or panel first".into());
        }
        let Some(saved) = self.features.pair_input.memory.get().cloned() else {
            return failed(
                backend,
                "Right-click a split divider and choose Save first.",
            );
        };
        let result = match self.restore_saved_snap_pair(backend, &saved) {
            Ok(status) => status,
            Err(e) => {
                log::warn!("Could not apply split layout: {e}");
                return failed(backend, "Check that both windows are still available.");
            }
        };
        if result != Restore::Restored {
            return failed(backend, readiness(result).1);
        }
        let pair = self.features.snap_pair.ok_or("missing restored pair")?;
        let [left, right] = pair.members();
        let (focused, other) = if self.get_selected_client_key() == Some(right) {
            (right, left)
        } else {
            (left, right)
        };
        self.features.pair_input.restore_focus = None;
        self.features.pair_input.last_click = None;
        self.detachstack(other);
        self.attachstack(other);
        self.focus(backend, Some(focused))?;
        self.restack(backend, Some(pair.layout().monitor))?;
        self.pair_result(backend, true)
    }

    pub(crate) fn snap_pair_forget(
        &mut self,
        backend: &mut dyn Backend,
        _: &WMArgEnum,
    ) -> Result<()> {
        if self.split_memory_busy() {
            return Err("finish the active gesture or panel first".into());
        }
        if let Err(e) = self.features.pair_input.memory.forget() {
            log::warn!("Could not remove split layout: {e}");
            return failed(backend, "Check write access to your JWM state directory.");
        }
        notify(
            backend,
            "Saved split removed",
            "Your current windows stay in place.",
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fixture() -> SavedSnapPair {
        let identity = |class: &str| SnapPairIdentity {
            class: class.into(),
            instance: "desktop".into(),
        };
        SavedSnapPair {
            left: identity("Editor"),
            right: identity("Docs"),
            left_width: 345,
            total_width: 900,
        }
    }

    #[test]
    fn private_split_state_survives_restart_and_forget_leaves_the_session_alone() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.json");
        fs::write(&session, b"unrelated session").unwrap();
        let path = dir.path().join("split-layout.json");
        let mut store = SplitMemory::new(path.clone());
        assert!(store.get().is_none());
        store.save(fixture()).unwrap();
        let mut restarted = SplitMemory::new(path.clone());
        assert_eq!(restarted.get(), Some(&fixture()));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let json = fs::read_to_string(&path).unwrap();
        assert!(!json.contains("title") && !json.contains("pid") && !json.contains("window"));
        restarted.forget().unwrap();
        restarted.forget().unwrap();
        assert!(restarted.get().is_none() && !path.exists());
        assert_eq!(fs::read(session).unwrap(), b"unrelated session");
    }

    #[test]
    fn invalid_state_is_inert_and_failed_updates_cannot_replace_the_cached_split() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("split-layout.json");
        let mut store = SplitMemory::new(path.clone());
        let saved = fixture();
        store.save(saved.clone()).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        for invalid in [
            "{".to_string(),
            json.replace("\"1\"", "\"2\""),
            json.replace("900", "0"),
            json.replace("Editor", "Docs"),
            format!("{json}{}", " ".repeat(8192)),
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(SplitMemory::new(path.clone()).get().is_none());
        }
        let sibling = dir.path().join("another.json");
        fs::write(&sibling, &json).unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&sibling, &path).unwrap();
        assert!(SplitMemory::new(path).get().is_none());
        assert!(
            store
                .save(SavedSnapPair {
                    left_width: 410,
                    ..saved.clone()
                })
                .is_err()
        );
        assert!(store.forget().is_err());
        assert_eq!(store.get(), Some(&saved));
        assert_eq!(fs::read_to_string(sibling).unwrap(), json);
    }
}
