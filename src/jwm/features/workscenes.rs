//! Named, previewed desktop scenes. Layout restoration and application/session
//! restoration are separate explicit actions. No scene stores or matches a PID.
use super::launcher::AgentEntry;
use super::system_ui::{LaunchEntry, ListKind, ListRow, RowData, SystemUiState};
use crate::backend::api::{Backend, OutputInfo};
use crate::config::{CONFIG, Config};
use crate::core::layout::LayoutEnum;
use crate::core::models::MonitorKey;
use crate::jwm::Jwm;
use crate::jwm::types::WMArgEnum;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SceneOutput {
    /// EDID stable key or connector. Empty means the output selected at preview time.
    #[serde(default)]
    pub output: String,
    /// One-based workspace number, independent of monitor enumeration.
    pub tag: u8,
    #[serde(default)]
    pub layout: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Workscene {
    pub name: String,
    #[serde(default)]
    pub outputs: Vec<SceneOutput>,
    #[serde(default)]
    pub sessions: Vec<String>,
    /// Exact desktop catalog entry names. Each missing app requires its own click.
    #[serde(default)]
    pub applications: Vec<String>,
}

pub fn defaults() -> Vec<Workscene> {
    ["JWM 开发", "机器人训练", "沟通与文档", "专注"]
        .into_iter()
        .enumerate()
        .map(|(index, name)| Workscene {
            name: name.into(),
            outputs: vec![SceneOutput {
                output: String::new(),
                tag: index as u8 + 1,
                layout: String::new(),
            }],
            sessions: Vec::new(),
            applications: Vec::new(),
        })
        .collect()
}

fn initial_selection_candidate(row: &ListRow) -> bool {
    // Keep a disabled layout selected even after catalog updates. Enter
    // should never turn into an unintended app launch when undocked.
    matches!(row.key.as_str(), "layout" | "unavailable-layout")
        || row.key.starts_with("session:")
        || row.key.starts_with("session-review:")
        || row.key.starts_with("application:")
}

fn app_identity_matches(class: &str, instance: &str, name: &str, program: &str) -> bool {
    [class, instance].iter().any(|identity| {
        identity.eq_ignore_ascii_case(name)
            || (!program.is_empty()
                && (identity.eq_ignore_ascii_case(program)
                    || identity
                        .rsplit('.')
                        .next()
                        .is_some_and(|tail| tail.eq_ignore_ascii_case(program))))
    })
}

fn declared_identity_matches(
    class: &str,
    instance: &str,
    desktop_id: Option<&str>,
    startup_wm_class: Option<&str>,
) -> bool {
    // JWM's X11 property layer normalizes WM_CLASS to lowercase. Compare
    // the whole declared identity, not a case-sensitive form or a suffix.
    [class, instance].iter().any(|identity| {
        [desktop_id, startup_wm_class]
            .into_iter()
            .flatten()
            .any(|declared| identity.eq_ignore_ascii_case(declared))
    })
}

fn catalog_identity_matches(class: &str, instance: &str, entry: &LaunchEntry) -> bool {
    declared_identity_matches(
        class,
        instance,
        entry.desktop_id.as_deref(),
        entry.startup_wm_class.as_deref(),
    ) || app_identity_matches(
        class,
        instance,
        &entry.name,
        entry
            .command
            .first()
            .and_then(|program| std::path::Path::new(program).file_name())
            .and_then(|program| program.to_str())
            .unwrap_or(""),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorksceneOutcome {
    LayoutApplied,
    SessionRevealRequested,
    SessionReviewReady,
    ApplicationLaunchRequested,
}

impl WorksceneOutcome {
    fn message(self) -> &'static str {
        match self {
            Self::LayoutApplied => "Workspace layout applied",
            Self::SessionRevealRequested => {
                "Terminal focused; session reveal requested, awaiting provider confirmation"
            }
            Self::SessionReviewReady => "Session updated; select Reveal again to continue",
            Self::ApplicationLaunchRequested => "Application launch requested",
        }
    }
}

struct SceneSession {
    id: String,
    row: usize,
    entry: Option<AgentEntry>,
    review: bool,
}

impl SceneSession {
    fn ready(&self) -> Option<&AgentEntry> {
        self.entry
            .as_ref()
            .filter(|entry| Self::target(Some(entry)).is_some())
    }

    fn target(entry: Option<&AgentEntry>) -> Option<(&str, &str, u64)> {
        let entry = entry.filter(|entry| entry.can_reveal && entry.status != "disconnected")?;
        Some((
            &entry.host_id,
            entry.association_token.as_deref()?,
            entry.revision,
        ))
    }

    fn row(&self, index: usize) -> ListRow {
        let (key, text) = match self.ready() {
            Some(entry) if self.review => (
                format!("session-review:{index}"),
                format!("Review updated session · {}", entry.row()),
            ),
            Some(entry) => (
                format!("session:{index}"),
                format!("Reveal {}", entry.row()),
            ),
            None => match &self.entry {
                Some(entry) => (
                    "unavailable-session".into(),
                    format!("Cannot reveal {}", entry.row()),
                ),
                None => (
                    "missing".into(),
                    format!(
                        "Unavailable session {} · provider has not registered it",
                        self.id
                    ),
                ),
            },
        };
        ListRow {
            key,
            text,
            data: RowData::Workscene,
        }
    }
}

#[derive(Debug)]
struct PlannedOutput {
    monitor: MonitorKey,
    selector: String,
    mask: u32,
    layout: Option<LayoutEnum>,
}

pub(crate) struct WorkscenePlan {
    config: Arc<Config>,
    outputs: Vec<PlannedOutput>,
    sessions: Vec<SceneSession>,
    applications: Vec<LaunchEntry>,
    pending_applications: Vec<(usize, String)>,
}
impl std::fmt::Debug for WorkscenePlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkscenePlan")
            .field("outputs", &self.outputs)
            .finish_non_exhaustive()
    }
}

impl Jwm {
    // Use a single snapshot for the whole layout, including both connector
    // and EDID matches. A connector and EDID on the same head count once.
    fn named_scene_monitor(&self, live: &[OutputInfo], name: &str) -> Option<MonitorKey> {
        let mut matching = live.iter().filter(|output| {
            output.identity.connector == name || output.identity.stable_key == name
        });
        let id = matching.next()?.id;
        if matching.next().is_some() {
            return None;
        }
        let mut monitors = self.state.monitor_order.iter().copied().filter(|&key| {
            self.state.output_map.get(key) == Some(&id) && self.state.monitors.contains_key(key)
        });
        let monitor = monitors.next()?;
        monitors.next().is_none().then_some(monitor)
    }

    pub(crate) fn open_workscene_preview(
        &mut self,
        backend: &mut dyn Backend,
        scene: Workscene,
    ) -> Result<(), String> {
        if scene.name.is_empty()
            || scene.name.len() > 256
            || scene.outputs.len() > 64
            || scene.sessions.len() > 128
            || scene.applications.len() > 128
        {
            return Err("Scene exceeds its identity or size limits".into());
        }
        let config = CONFIG.load_full();
        let mut outputs = Vec::new();
        let mut details = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut live = None;
        let mut rows = Vec::new();
        for target in scene.outputs {
            let monitor = if target.output.is_empty() {
                self.state.sel_mon.ok_or("No selected output")?
            } else {
                let snapshot = live.get_or_insert_with(|| backend.output_ops().enumerate_outputs());
                let Some(key) = self.named_scene_monitor(snapshot, &target.output) else {
                    let reason = format!("Output {} is absent or ambiguous", target.output);
                    if scene.sessions.is_empty() && scene.applications.is_empty() {
                        return Err(reason);
                    }
                    // Undocked: retain independent actions, never a partial layout.
                    outputs.clear();
                    rows.push(ListRow {
                        key: "unavailable-layout".into(),
                        text: format!("Layout unavailable · {reason}"),
                        data: RowData::Workscene,
                    });
                    break;
                };
                key
            };
            if !seen.insert(monitor) {
                return Err("A scene cannot assign two workspaces to one output".into());
            }
            let tag = usize::from(target.tag)
                .checked_sub(1)
                .filter(|tag| *tag < config.tags_length())
                .ok_or("Scene workspace no longer exists")?;
            let mask = 1u32
                .checked_shl(tag as u32)
                .ok_or("Scene workspace is out of range")?;
            let layout = if target.layout.is_empty() {
                None
            } else {
                Some(
                    LayoutEnum::from_name(&target.layout)
                        .ok_or("Unknown scene layout")?
                        .clone(),
                )
            };
            let number = self.state.monitors[monitor].num;
            details.push(format!(
                "Display {} → Tag {}{}",
                number + 1,
                target.tag,
                layout
                    .as_ref()
                    .map(|layout| format!(" / {}", layout.label()))
                    .unwrap_or_default()
            ));
            outputs.push(PlannedOutput {
                monitor,
                selector: target.output,
                mask,
                layout,
            });
        }
        let snapshot = self.agent_sessions_snapshot();
        let registered = AgentEntry::from_snapshot(&snapshot);
        let mut sessions = Vec::new();
        let mut applications = Vec::new();
        let mut pending_applications = Vec::new();
        let indexing = self.features.launcher_catalog_refreshed_at.is_none()
            && super::connectivity::job_in_flight(self.features.launcher_catalog_job.as_ref());
        if !outputs.is_empty() {
            rows.push(ListRow {
                key: "layout".into(),
                text: format!("Apply workspace layout · {}", details.join("; ")),
                data: RowData::Workscene,
            });
        }
        // Preserve the first occurrence. A repeated entry in configuration is
        // not a second explicit request to reveal the same session.
        let mut seen_sessions = std::collections::HashSet::new();
        for id in &scene.sessions {
            if !seen_sessions.insert(id.as_str()) {
                continue;
            }
            let session = SceneSession {
                id: id.clone(),
                row: rows.len(),
                entry: registered
                    .iter()
                    .find(|entry| &entry.session_id == id)
                    .cloned(),
                review: false,
            };
            rows.push(session.row(sessions.len()));
            sessions.push(session);
        }
        // In particular, duplicates must share the same single-use launch row
        // even before the application's first window becomes visible.
        let mut seen_applications = std::collections::HashSet::new();
        for name in &scene.applications {
            if !seen_applications.insert(name.as_str()) {
                continue;
            }
            if indexing {
                let index = rows.len();
                rows.push(ListRow {
                    key: "indexing".into(),
                    text: format!("Looking up {name} · indexing applications"),
                    data: RowData::Workscene,
                });
                pending_applications.push((index, name.clone()));
            } else {
                rows.push(self.workscene_application_row(name, &mut applications));
            }
        }
        let selected = rows
            .iter()
            .position(initial_selection_candidate)
            .unwrap_or(0);
        self.features.workscene_preview = Some(WorkscenePlan {
            config,
            outputs,
            sessions,
            applications,
            pending_applications,
        });
        self.features.system_ui = SystemUiState::ListPanel {
            list_scroll: None,
            row_limit: None,
            kind: ListKind::Workscene,
            rows,
            row_icons: Vec::new(),
            source_rows: None,
            notice_scope: None,
            clipboard_selection: None,
            selected,
            message: format!(
                "{} · preview only · choose each action; Esc cancels",
                scene.name
            ),
            prompt: None,
            query: String::new(),
            query_history: Default::default(),
            empty: "No actions configured for this scene".into(),
        };
        self.sync_system_ui(backend);
        Ok(())
    }

    pub(crate) fn refresh_workscene_sessions(&mut self, snapshot: &serde_json::Value) -> bool {
        let SystemUiState::ListPanel {
            kind: ListKind::Workscene,
            rows,
            selected,
            ..
        } = &mut self.features.system_ui
        else {
            return false;
        };
        let Some(plan) = &mut self.features.workscene_preview else {
            return false;
        };
        if !Arc::ptr_eq(&plan.config, &CONFIG.load_full()) || plan.sessions.is_empty() {
            return false;
        }
        let sessions = AgentEntry::from_snapshot(snapshot);
        let mut changed = false;
        for (index, slot) in plan.sessions.iter_mut().enumerate() {
            let Some(row) = rows.get_mut(slot.row) else {
                continue;
            };
            let entry = sessions.iter().find(|entry| entry.session_id == slot.id);
            let previous_target = SceneSession::target(slot.entry.as_ref());
            let target = SceneSession::target(entry);
            // Never let an already-highlighted row silently reveal a new target.
            slot.review = target.is_some()
                && (slot.review || (slot.row == *selected && previous_target != target));
            slot.entry = entry.cloned();
            let updated = slot.row(index);
            if *row != updated {
                *row = updated;
                changed = true;
            }
        }
        changed
    }

    fn workscene_application_row(
        &self,
        name: &str,
        applications: &mut Vec<LaunchEntry>,
    ) -> ListRow {
        let entry = self
            .features
            .launcher_catalog
            .iter()
            .find(|entry| entry.name == name);
        if self.state.clients.values().any(|client| {
            entry.map_or_else(
                || app_identity_matches(&client.class, &client.instance, name, ""),
                |entry| catalog_identity_matches(&client.class, &client.instance, entry),
            )
        }) {
            return ListRow {
                key: "present".into(),
                text: format!("Already open: {name} · process preserved"),
                data: RowData::Workscene,
            };
        }
        if let Some(entry) = entry {
            let index = applications.len();
            applications.push(entry.clone());
            ListRow {
                key: format!("application:{index}"),
                text: format!("Start {name} · normal window placement"),
                data: RowData::Workscene,
            }
        } else {
            ListRow {
                key: "missing".into(),
                text: format!("Missing catalog entry: {name} · refresh applications first"),
                data: RowData::Workscene,
            }
        }
    }

    pub(crate) fn resolve_pending_workscene_applications(&mut self) -> bool {
        if !self.features.system_ui.is_workscene_preview() {
            return false;
        }
        let Some(mut plan) = self.features.workscene_preview.take() else {
            return false;
        };
        if !Arc::ptr_eq(&plan.config, &CONFIG.load_full()) || plan.pending_applications.is_empty() {
            self.features.workscene_preview = Some(plan);
            return false;
        }
        // Resolve only the rows that could not be classified before the
        // initial scan. Keep the panel and existing actions intact.
        let replacements: Vec<_> = std::mem::take(&mut plan.pending_applications)
            .into_iter()
            .map(|(index, name)| {
                let row = self.workscene_application_row(&name, &mut plan.applications);
                (index, row)
            })
            .collect();
        self.features.workscene_preview = Some(plan);
        let SystemUiState::ListPanel { rows, selected, .. } = &mut self.features.system_ui else {
            return false;
        };
        // Row zero is the placeholder only when no action existed at all.
        // Do not override a working layout/session or a move to another row.
        let default_placeholder = *selected == 0 && !rows.iter().any(initial_selection_candidate);
        let mut changed = false;
        for (index, row) in replacements {
            if let Some(pending) = rows.get_mut(index)
                && pending.key == "indexing"
            {
                *pending = row;
                changed = true;
            }
        }
        if changed && default_placeholder {
            *selected = rows
                .iter()
                .position(initial_selection_candidate)
                .unwrap_or(*selected);
        }
        changed
    }

    pub(crate) fn perform_workscene_selection(&mut self, backend: &mut dyn Backend) {
        let result = self.activate_workscene_action(backend);
        let body = match result {
            Ok(outcome) => outcome.message().into(),
            Err(error) => error,
        };
        backend.compositor_push_toast(crate::backend::api::ToastNotification {
            title: "Work scene".into(),
            body,
            app: "JWM".into(),
            ..Default::default()
        });
    }

    fn apply_workscene_layout(
        &mut self,
        backend: &mut dyn Backend,
        outputs: &[PlannedOutput],
    ) -> Result<WorksceneOutcome, String> {
        if outputs.is_empty() {
            return Err("No workspace layout in this scene".into());
        }
        // Validate all targets up front. An output remap can leave the old
        // monitor key alive.
        let mut live = None;
        for output in outputs {
            if !self.state.monitors.contains_key(output.monitor) {
                return Err("A scene output disconnected; reopen to apply the layout".into());
            }
            if !output.selector.is_empty() {
                let snapshot = live.get_or_insert_with(|| backend.output_ops().enumerate_outputs());
                if self.named_scene_monitor(snapshot, &output.selector) != Some(output.monitor) {
                    return Err(format!(
                        "Output {} changed; reopen to apply the layout",
                        output.selector
                    ));
                }
            }
            if self.monitor_key_is_locked(output.monitor) {
                return Err("Unlock scene outputs first".into());
            }
        }
        for output in outputs {
            self.view_on_monitor(backend, output.monitor, output.mask)
                .map_err(|e| e.to_string())?;
            if let Some(layout) = &output.layout {
                self.set_layout_on_monitor(backend, output.monitor, Rc::new(layout.clone()))
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(WorksceneOutcome::LayoutApplied)
    }

    pub(crate) fn activate_workscene_action(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<WorksceneOutcome, String> {
        let action = self
            .features
            .system_ui
            .selected_workscene_action()
            .ok_or("No scene action")?
            .to_owned();
        let mut plan = self
            .features
            .workscene_preview
            .take()
            .ok_or("Scene preview expired")?;
        let result =
            (|| {
                if !Arc::ptr_eq(&plan.config, &CONFIG.load_full()) {
                    return Err("Scene changed; open a new preview".into());
                }
                if action == "layout" {
                    // Only layout depends on these outputs. Session and application
                    // actions use their own live identities and normal placement.
                    self.apply_workscene_layout(backend, &plan.outputs)
                } else if let Some(index) = action
                    .strip_prefix("session-review:")
                    .and_then(|index| index.parse::<usize>().ok())
                {
                    let slot = plan
                        .sessions
                        .get_mut(index)
                        .ok_or("Session preview expired")?;
                    if !slot.review || slot.ready().is_none() {
                        return Err("Session cannot be revealed from this preview".into());
                    }
                    let SystemUiState::ListPanel { rows, .. } = &mut self.features.system_ui else {
                        return Err("Scene preview expired".into());
                    };
                    let row = rows.get_mut(slot.row).ok_or("Session preview expired")?;
                    slot.review = false;
                    *row = slot.row(index);
                    Ok(WorksceneOutcome::SessionReviewReady)
                } else if let Some(index) = action
                    .strip_prefix("session:")
                    .and_then(|index| index.parse::<usize>().ok())
                {
                    let entry = plan
                        .sessions
                        .get(index)
                        .filter(|slot| !slot.review)
                        .and_then(SceneSession::ready)
                        .ok_or("Session preview expired")?;
                    self.activate_scene_agent_session(backend, entry)?;
                    Ok(WorksceneOutcome::SessionRevealRequested)
                } else if let Some(index) = action
                    .strip_prefix("application:")
                    .and_then(|index| index.parse::<usize>().ok())
                {
                    let entry = plan
                        .applications
                        .get_mut(index)
                        .ok_or("Application preview expired")?;
                    if entry.command.is_empty() {
                        return Err("Application already requested; awaiting its window".into());
                    }
                    if self.state.clients.values().any(|client| {
                        catalog_identity_matches(&client.class, &client.instance, entry)
                    }) {
                        return Err(
                            "Application opened since preview; use window search to return to it"
                                .into(),
                        );
                    }
                    let command = super::launcher::launch_command(
                        &Config::get_terminal_exec_prefix(),
                        &entry.command,
                        entry.terminal,
                    );
                    self.spawn(backend, &WMArgEnum::StringVec(command))
                        .map_err(|e| e.to_string())?;
                    // An accepted spawn is single-use even before the new window appears.
                    entry.command.clear();
                    Ok(WorksceneOutcome::ApplicationLaunchRequested)
                } else if action == "unavailable-layout" {
                    Err("Check scene outputs and reopen to apply the layout".into())
                } else if action == "unavailable-session" {
                    Err("Session cannot be revealed from this preview".into())
                } else if action == "indexing" {
                    Err("Still indexing applications; wait for the catalog to load".into())
                } else {
                    Err("This object is unavailable; no action was dispatched".into())
                }
            })();
        self.features.workscene_preview = Some(plan);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scene_preview_has_no_side_effects_and_disconnected_targets_are_rejected() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.sel_mon.unwrap();
        let scene = Workscene {
            name: "Preview test".into(),
            outputs: vec![SceneOutput {
                output: String::new(),
                tag: 2,
                layout: String::new(),
            }],
            sessions: Vec::new(),
            applications: Vec::new(),
        };
        jwm.open_workscene_preview(&mut backend, scene.clone())
            .unwrap();
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 1);
        assert_eq!(
            jwm.activate_workscene_action(&mut backend).unwrap(),
            WorksceneOutcome::LayoutApplied
        );
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 2);
        jwm.open_workscene_preview(&mut backend, scene).unwrap();
        jwm.state.monitors.remove(monitor);
        assert!(
            jwm.activate_workscene_action(&mut backend)
                .unwrap_err()
                .contains("disconnected")
        );
    }

    #[test]
    fn named_scene_rechecks_one_snapshot_before_changing_any_monitor() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        use std::sync::atomic::Ordering;

        let mut backend = DisplaySpyBackend::new(vec![
            output(1, 0, 0, 1920, 1080),
            output(2, 1920, 0, 1280, 800),
            output(3, 3200, 0, 1280, 800),
        ]);
        backend.output_ops.outputs[1].identity.stable_key = "edid:desk".into();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let scene = Workscene {
            name: "Two outputs".into(),
            outputs: vec![
                SceneOutput {
                    output: "Spy-1".into(),
                    tag: 2,
                    layout: String::new(),
                },
                SceneOutput {
                    output: "edid:desk".into(),
                    tag: 3,
                    layout: String::new(),
                },
            ],
            sessions: Vec::new(),
            applications: Vec::new(),
        };
        let scans = |backend: &DisplaySpyBackend| {
            backend
                .output_ops
                .enumeration_count
                .swap(0, Ordering::Relaxed)
        };
        scans(&backend);
        jwm.open_workscene_preview(&mut backend, scene.clone())
            .unwrap();
        assert_eq!(scans(&backend), 1);

        // A new ambiguous EDID, then the original EDID on a different
        // monitor. All three monitor keys survive both transitions.
        backend.output_ops.outputs[2].identity.stable_key = "edid:desk".into();
        for second in ["edid:desk", "edid:other"] {
            backend.output_ops.outputs[1].identity.stable_key = second.into();
            assert!(
                jwm.activate_workscene_action(&mut backend)
                    .unwrap_err()
                    .contains("edid:desk changed")
            );
            assert_eq!(scans(&backend), 1);
            assert!(
                jwm.state
                    .monitors
                    .values()
                    .all(|m| m.get_active_tags() == 1)
            );
        }

        // A fresh preview follows the unique, newly mapped EDID.
        jwm.open_workscene_preview(&mut backend, scene).unwrap();
        jwm.activate_workscene_action(&mut backend).unwrap();
        for (key, id) in &jwm.state.output_map {
            assert_eq!(
                jwm.state.monitors[key].get_active_tags(),
                match id.0 {
                    1 => 2,
                    2 => 1,
                    3 => 4,
                    _ => unreachable!(),
                }
            );
        }
    }

    #[test]
    fn undocked_scene_keeps_independent_actions_without_a_partial_layout() {
        use crate::jwm::features::connectivity::BackgroundJob;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mut scene = Workscene {
            name: "Office".into(),
            outputs: vec![
                SceneOutput {
                    output: String::new(),
                    tag: 2,
                    layout: String::new(),
                },
                SceneOutput {
                    output: "DP-1".into(),
                    tag: 3,
                    layout: String::new(),
                },
            ],
            sessions: Vec::new(),
            applications: Vec::new(),
        };
        assert!(
            jwm.open_workscene_preview(&mut backend, scene.clone())
                .unwrap_err()
                .contains("DP-1")
        );

        let (job, publish) = BackgroundJob::controlled_for_test();
        jwm.features.launcher_catalog_job = Some(job);
        scene.applications.push("Notes".into());
        jwm.open_workscene_preview(&mut backend, scene).unwrap();
        publish(Arc::from([LaunchEntry::new(
            "Notes".into(),
            vec!["notes".into()],
            false,
            None,
            "notes".into(),
        )]));
        jwm.poll_launcher_catalog_job();
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("unavailable-layout")
        );
        assert!(
            jwm.features
                .workscene_preview
                .as_ref()
                .unwrap()
                .outputs
                .is_empty()
        );
        assert!(
            jwm.activate_workscene_action(&mut backend)
                .unwrap_err()
                .contains("reopen")
        );
        assert_eq!(
            jwm.state.monitors[jwm.state.sel_mon.unwrap()].get_active_tags(),
            1
        );
        jwm.features.system_ui.move_selection(1);
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("application:0")
        );
    }

    #[test]
    fn scene_unplug_blocks_the_layout_but_not_an_independent_app_action() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![
            output(1, 0, 0, 1920, 1080),
            output(2, 1920, 0, 1280, 800),
        ]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let active = jwm.state.sel_mon.unwrap();
        let unplugged = *jwm
            .state
            .monitor_order
            .iter()
            .find(|&&key| key != active)
            .unwrap();
        let mut notes = LaunchEntry::new(
            "JWM Notes".into(),
            vec!["jwm-notes".into()],
            false,
            None,
            "jwm notes".into(),
        );
        notes.desktop_id = Some("org.jwm.Notes".into());
        jwm.features.launcher_catalog = Arc::from([notes]);
        let scene = Workscene {
            name: "Two displays and Notes".into(),
            outputs: vec![
                SceneOutput {
                    output: String::new(),
                    tag: 2,
                    layout: String::new(),
                },
                SceneOutput {
                    output: jwm
                        .output_connector_for_monitor(&backend, unplugged)
                        .unwrap(),
                    tag: 3,
                    layout: String::new(),
                },
            ],
            sessions: Vec::new(),
            applications: vec!["JWM Notes".into()],
        };
        jwm.open_workscene_preview(&mut backend, scene).unwrap();

        let before = jwm.state.monitors[active].get_active_tags();
        jwm.state.monitors.remove(unplugged);
        assert!(
            jwm.activate_workscene_action(&mut backend)
                .unwrap_err()
                .contains("output disconnected")
        );
        assert_eq!(jwm.state.monitors[active].get_active_tags(), before);

        let SystemUiState::ListPanel { rows, selected, .. } = &mut jwm.features.system_ui else {
            panic!("expected workscene preview");
        };
        *selected = rows
            .iter()
            .position(|row| row.key == "application:0")
            .unwrap();

        // The application action reaches its live duplicate check after unplug,
        // rather than refusing the whole preview or launching another copy.
        let mut notes = WMClient::new(WindowId::from_raw(12));
        notes.class = "org.jwm.notes".into();
        jwm.state.clients.insert(notes);
        assert!(
            jwm.activate_workscene_action(&mut backend)
                .unwrap_err()
                .contains("Application opened since preview")
        );
        assert_eq!(jwm.state.monitors[active].get_active_tags(), before);
    }

    #[test]
    fn scene_without_outputs_selects_the_first_action_and_cannot_apply_a_layout() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.sel_mon.unwrap();
        let notes = LaunchEntry::new(
            "JWM Notes".into(),
            vec!["jwm-notes".into()],
            false,
            None,
            "jwm notes".into(),
        );
        jwm.features.launcher_catalog = Arc::from([notes]);
        let mut scene = Workscene {
            name: "Notes only".into(),
            outputs: Vec::new(),
            sessions: Vec::new(),
            applications: vec!["Missing catalog entry".into(), "JWM Notes".into()],
        };

        jwm.open_workscene_preview(&mut backend, scene.clone())
            .unwrap();
        let SystemUiState::ListPanel { rows, .. } = &jwm.features.system_ui else {
            panic!("expected workscene preview");
        };
        assert!(rows.iter().all(|row| row.key != "layout"));
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("application:0")
        );

        scene.applications.clear();
        jwm.open_workscene_preview(&mut backend, scene).unwrap();
        assert_eq!(jwm.features.system_ui.selected_workscene_action(), None);
        assert_eq!(
            jwm.activate_workscene_action(&mut backend).unwrap_err(),
            "No scene action"
        );
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 1);
    }

    #[test]
    fn scene_lists_each_exact_reference_once_in_first_occurrence_order() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let entry = |name: &str, program: &str| {
            LaunchEntry::new(name.into(), vec![program.into()], false, None, name.into())
        };
        jwm.features.launcher_catalog = Arc::from([
            entry("JWM Notes", "jwm-notes"),
            entry("Terminal", "jwm-test-terminal"),
        ]);
        let scene = Workscene {
            name: "Repeated references".into(),
            outputs: Vec::new(),
            sessions: vec!["first".into(), "second".into(), "first".into()],
            applications: vec![
                "Terminal".into(),
                "JWM Notes".into(),
                "Terminal".into(),
                "JWM Notes".into(),
            ],
        };
        jwm.open_workscene_preview(&mut backend, scene).unwrap();
        let SystemUiState::ListPanel { rows, selected, .. } = &jwm.features.system_ui else {
            panic!("expected workscene preview");
        };
        assert_eq!(rows.len(), 4);
        assert!(rows[0].text.starts_with("Unavailable session first ·"));
        assert!(rows[1].text.starts_with("Unavailable session second ·"));
        assert_eq!(rows[2].key, "application:0");
        assert_eq!(rows[3].key, "application:1");
        assert_eq!(*selected, 2);
        let plan = jwm.features.workscene_preview.as_ref().unwrap();
        assert_eq!(plan.applications.len(), 2);
        assert_eq!(plan.applications[0].name, "Terminal");
        assert_eq!(plan.applications[1].name, "JWM Notes");
    }

    #[test]
    fn workscene_updates_session_rows_without_default_selection_or_target_theft() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        use serde_json::json;

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.state
            .clients
            .insert(WMClient::new(WindowId::from_raw(12)));
        jwm.features.launcher_catalog = Arc::from([LaunchEntry::new(
            "JWM Notes".into(),
            vec!["jwm-notes".into()],
            false,
            None,
            "jwm notes".into(),
        )]);
        let context = jwm.eva_execution_context();
        let mut args = json!({
            "wm_instance_id": context["wm_instance_id"],
            "session": {
                "session_id": "session-one",
                "project_id": "project-one",
                "provider": "forge",
                "host_id": "host-one",
                "host_incarnation": "boot-one",
                "pane_id": "pane-one",
                "window_token": context["windows"][0]["target_token"],
                "title": "Terminal session",
                "status": "disconnected",
                "can_reveal": true,
                "revision": 1
            }
        });
        jwm.agent_session_command(&mut backend, "register_agent_session", &args)
            .unwrap();

        let scene = Workscene {
            name: "Terminal and Notes".into(),
            outputs: Vec::new(),
            sessions: vec!["session-one".into()],
            applications: vec!["JWM Notes".into()],
        };
        jwm.open_workscene_preview(&mut backend, scene).unwrap();
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("application:0")
        );
        let SystemUiState::ListPanel { rows, selected, .. } = &mut jwm.features.system_ui else {
            panic!("expected workscene preview");
        };
        assert_eq!(rows[0].key, "unavailable-session");
        *selected = 0;
        assert!(
            jwm.activate_workscene_action(&mut backend)
                .unwrap_err()
                .contains("cannot be revealed")
        );
        assert!(
            jwm.features.workscene_preview.as_ref().unwrap().sessions[0]
                .ready()
                .is_none()
        );
        jwm.features.system_ui.move_selection(1);

        args["session"]["status"] = json!("waiting");
        args["session"]["revision"] = json!(2);
        jwm.agent_session_command(&mut backend, "register_agent_session", &args)
            .unwrap();
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("application:0")
        );
        jwm.features.system_ui.move_selection(-1);
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("session:0")
        );

        // An already-highlighted action must not silently target a new pane.
        args["session"]["pane_id"] = json!("pane-two");
        args["session"]["revision"] = json!(3);
        jwm.agent_session_command(&mut backend, "register_agent_session", &args)
            .unwrap();
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("session-review:0")
        );
        assert_eq!(
            jwm.activate_workscene_action(&mut backend).unwrap(),
            WorksceneOutcome::SessionReviewReady
        );
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("session:0")
        );
        let host = json!({"host_id": "host-one", "host_incarnation": "boot-one"});
        assert_eq!(jwm.agent_session_requests(&host)["requests"], json!([]));

        args["session"]["status"] = json!("disconnected");
        args["session"]["revision"] = json!(4);
        jwm.agent_session_command(&mut backend, "register_agent_session", &args)
            .unwrap();
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("unavailable-session")
        );
        assert!(jwm.activate_workscene_action(&mut backend).is_err());
        assert_eq!(jwm.agent_session_requests(&host)["requests"], json!([]));
    }

    #[test]
    fn cold_scene_catalog_updates_pending_rows_after_worker_publication() {
        use crate::jwm::features::connectivity::BackgroundJob;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let (job, publish) = BackgroundJob::controlled_for_test();
        jwm.features.launcher_catalog_job = Some(job);
        let scene = Workscene {
            name: "Cold catalog".into(),
            outputs: Vec::new(),
            sessions: Vec::new(),
            applications: vec!["Not installed".into(), "JWM Notes".into()],
        };
        jwm.open_workscene_preview(&mut backend, scene).unwrap();
        jwm.poll_launcher_catalog_job();
        let SystemUiState::ListPanel { rows, selected, .. } = &jwm.features.system_ui else {
            panic!("expected workscene preview");
        };
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.key == "indexing"));
        assert_eq!(*selected, 0);
        assert_eq!(
            jwm.activate_workscene_action(&mut backend).unwrap_err(),
            "Still indexing applications; wait for the catalog to load"
        );

        publish(Arc::from([LaunchEntry::new(
            "JWM Notes".into(),
            vec!["jwm-notes".into()],
            false,
            None,
            "jwm notes".into(),
        )]));
        jwm.poll_launcher_catalog_job();
        assert!(jwm.features.launcher_catalog_refreshed_at.is_some());
        assert_eq!(
            jwm.features.system_ui.selected_workscene_action(),
            Some("application:0")
        );
        let SystemUiState::ListPanel { rows, .. } = &jwm.features.system_ui else {
            panic!("expected workscene preview");
        };
        assert_eq!(rows.len(), 2);
        assert!(rows[1].text.starts_with("Start JWM Notes"));
        assert_eq!(rows[0].key, "missing");
        assert!(
            rows[0]
                .text
                .starts_with("Missing catalog entry: Not installed")
        );
        let plan = jwm.features.workscene_preview.as_ref().unwrap();
        assert!(plan.pending_applications.is_empty());
        assert_eq!(plan.applications.len(), 1);
        assert_eq!(plan.applications[0].command, ["jwm-notes"]);
    }

    #[test]
    fn scene_outcomes_distinguish_local_success_from_requested_actions() {
        assert_eq!(
            WorksceneOutcome::LayoutApplied.message(),
            "Workspace layout applied"
        );
        assert_eq!(
            WorksceneOutcome::ApplicationLaunchRequested.message(),
            "Application launch requested"
        );
        assert!(
            WorksceneOutcome::SessionRevealRequested
                .message()
                .contains("awaiting provider confirmation")
        );
    }

    #[test]
    fn scene_layout_keeps_the_active_screen_and_uses_its_visible_fallback() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        // The output order should not determine where the next key goes.
        for reverse in [false, true] {
            let mut backend = DisplaySpyBackend::new(vec![
                output(1, 0, 0, 1920, 1080),
                output(2, 1920, 0, 1280, 800),
            ]);
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let active = jwm.state.sel_mon.unwrap();
            let background = *jwm
                .state
                .monitor_order
                .iter()
                .find(|&&m| m != active)
                .unwrap();
            let mut add_window = |id, monitor, tags| {
                let mut client = WMClient::new(WindowId::from_raw(id));
                client.mon = Some(monitor);
                client.state.tags = tags;
                let key = jwm.insert_client(client);
                jwm.attach_to_monitor(key, monitor);
                key
            };
            let old = add_window(20, active, 1);
            let visible = add_window(21, active, 2);
            let other = add_window(22, background, 4);
            jwm.focus(&mut backend, Some(old)).unwrap();
            assert_eq!(jwm.state.monitors[active].sel, Some(old));
            let mut outputs = vec![
                SceneOutput {
                    output: jwm.output_connector_for_monitor(&backend, active).unwrap(),
                    tag: 2,
                    layout: "float".into(),
                },
                SceneOutput {
                    output: jwm
                        .output_connector_for_monitor(&backend, background)
                        .unwrap(),
                    tag: 3,
                    layout: "monocle".into(),
                },
            ];
            if reverse {
                outputs.reverse();
            }
            let scene = Workscene {
                name: "Preserve focus".into(),
                outputs,
                sessions: Vec::new(),
                applications: Vec::new(),
            };
            let expected = Some(jwm.state.clients[visible].win);
            let never = Some(jwm.state.clients[other].win);
            for reapply in [false, true] {
                jwm.open_workscene_preview(&mut backend, scene.clone())
                    .unwrap();
                backend.focus_requests.clear();
                jwm.activate_workscene_action(&mut backend).unwrap();
                assert_eq!(jwm.state.sel_mon, Some(active));
                assert_eq!(jwm.state.monitors[active].sel, Some(visible));
                assert_eq!(jwm.state.monitors[active].get_active_tags(), 2);
                assert_eq!(jwm.state.monitors[background].get_active_tags(), 4);
                assert_eq!(*jwm.state.monitors[active].lt, LayoutEnum::FLOAT);
                assert_eq!(*jwm.state.monitors[background].lt, LayoutEnum::MONOCLE);
                assert!(!backend.focus_requests.contains(&never));
                if reapply {
                    assert!(backend.focus_requests.is_empty());
                } else {
                    assert!(backend.focus_requests.contains(&expected));
                }
            }
        }
    }

    #[test]
    fn scene_rechecks_the_exact_application_id_at_activation() {
        use crate::backend::common_define::WindowId;
        use crate::core::models::WMClient;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let mut catalog = LaunchEntry::new(
            "JWM Notes".into(),
            vec!["jwm-notes".into()],
            false,
            None,
            "jwm notes".into(),
        );
        catalog.desktop_id = Some("org.jwm.Notes".into());
        jwm.features.launcher_catalog = Arc::from([catalog]);
        let scene = Workscene {
            name: "Notebook test scene".into(),
            outputs: vec![SceneOutput {
                output: String::new(),
                tag: 1,
                layout: String::new(),
            }],
            sessions: Vec::new(),
            applications: vec!["JWM Notes".into()],
        };

        let mut lookalike = WMClient::new(WindowId::from_raw(11));
        lookalike.class = "org.unrelated.Notes".into();
        jwm.state.clients.insert(lookalike);
        jwm.open_workscene_preview(&mut backend, scene.clone())
            .unwrap();
        let SystemUiState::ListPanel { rows, selected, .. } = &mut jwm.features.system_ui else {
            panic!("expected workscene preview");
        };
        *selected = rows
            .iter()
            .position(|row| row.key == "application:0")
            .unwrap();

        let mut notes = WMClient::new(WindowId::from_raw(12));
        notes.class = "org.jwm.notes".into();
        jwm.state.clients.insert(notes);
        assert!(
            jwm.activate_workscene_action(&mut backend)
                .unwrap_err()
                .contains("Application opened since preview")
        );

        jwm.open_workscene_preview(&mut backend, scene).unwrap();
        let SystemUiState::ListPanel { rows, .. } = &jwm.features.system_ui else {
            panic!("expected workscene preview");
        };
        assert!(
            rows.iter()
                .any(|row| row.key == "present" && row.text.contains("JWM Notes"))
        );
        assert!(!rows.iter().any(|row| row.key.starts_with("application:")));
    }

    #[test]
    fn exact_desktop_identity_matches_notes_without_a_fuzzy_dotted_suffix() {
        let notes_id = Some("org.jwm.Notes");
        assert!(!app_identity_matches(
            "org.jwm.Notes",
            "",
            "JWM Notes",
            "jwm-notes"
        ));
        assert!(declared_identity_matches(
            "org.jwm.notes",
            "",
            notes_id,
            None
        ));
        assert!(declared_identity_matches(
            "LegacyClass",
            "org.jwm.notes",
            None,
            notes_id
        ));
        assert!(!declared_identity_matches(
            "org.unrelated.Notes",
            "Notes",
            notes_id,
            notes_id
        ));
        assert!(!declared_identity_matches("", "", None, None));
    }

    #[test]
    fn matching_application_identity_avoids_repeat_terminal_spawns() {
        assert!(app_identity_matches(
            "org.jwm.Forge",
            "forge",
            "Forge",
            "forge"
        ));
        assert!(app_identity_matches(
            "org.mozilla.firefox",
            "Navigator",
            "Firefox Web Browser",
            "firefox"
        ));
        assert!(!app_identity_matches(
            "browser", "browser", "Forge", "forge"
        ));
    }

    #[test]
    fn scene_schema_contains_stable_references_and_no_process_identity() {
        let scenes = defaults();
        assert_eq!(scenes.len(), 4);
        let json = serde_json::to_value(&scenes).unwrap();
        assert!(!json.to_string().contains("pid"));
        assert_eq!(json[0]["outputs"][0]["tag"], 1);
        assert!(serde_json::from_value::<Vec<Workscene>>(json).is_ok());
    }
}
