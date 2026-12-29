//! Semantic navigation for the Notes and Viewer windows and their dialogs.
use super::{
    Action, App, CONFLICT_ACTIONS, CONFLICT_DESCRIPTION, CONFLICT_TITLE, Dialog, Document, Focus,
};
use accesskit::{
    Action as Request, ActionData, ActionRequest, Node, NodeId, Role, Tree, TreeId, TreeUpdate,
};
use gio::prelude::FileExt;
use jwm_content_core::FileVersion;
use std::{collections::HashMap, path::PathBuf};

const ROOT: NodeId = NodeId(0);
const SEARCH: NodeId = NodeId(1);
const EDITOR: NodeId = NodeId(2);
const RESULTS: NodeId = NodeId(3);
const MODAL: NodeId = NodeId(4);
const REFRESH: NodeId = NodeId(5);
const RELOAD: NodeId = NodeId(6);
const SEARCH_PHASE: NodeId = NodeId(7);

type PaletteControls = (u64, u64, Vec<(NodeId, Action)>);

/// Buttons without session-bearing Actions need a scope so a request from an
/// earlier dialog cannot operate on its replacement, even before the next draw.
#[derive(Clone, PartialEq, Eq)]
enum ControlScope {
    Sync,
    MediaDialog(u64),
    RecordingDialog(u64),
    MediaDocument(u64),
    Notes {
        media: u64,
        document: Option<PathBuf>,
        version: Option<FileVersion>,
        source_revision: u64,
        find: (bool, bool, u64, u64),
        modes: (bool, bool),
        reading: bool,
        selection: std::ops::Range<usize>,
    },
}

fn control_scope(app: &App) -> Option<ControlScope> {
    match &app.dialog {
        Some(Dialog::SyncPreview(_) | Dialog::SyncImport) => Some(ControlScope::Sync),
        Some(Dialog::Media(_)) => Some(ControlScope::MediaDialog(app.media_revision)),
        Some(Dialog::Recording(_)) => Some(ControlScope::RecordingDialog(app.media_revision)),
        Some(_) => None,
        None => match &app.document {
            Document::Media(_) => Some(ControlScope::MediaDocument(app.media_revision)),
            Document::Notes(notes) => Some(ControlScope::Notes {
                media: app.media_revision,
                document: notes
                    .document
                    .as_ref()
                    .and_then(|document| document.file.path()),
                version: notes.open_version(),
                source_revision: notes.editor.revision,
                modes: (notes.find.case_sensitive(), notes.find.whole_word()),
                reading: app.reading.is_some(),
                find: (
                    notes.find.enabled,
                    notes.find.replace_enabled,
                    notes.find.query.revision,
                    notes.find.replacement.revision,
                ),
                selection: notes.editor.selection(),
            }),
            Document::Image(_) => None,
        },
    }
}

fn same_note_controls(previous: Option<&ControlScope>, current: Option<&ControlScope>) -> bool {
    match (previous, current) {
        (
            Some(ControlScope::Notes {
                media: old_media,
                document: old_document,
                find: old_find,
                ..
            }),
            Some(ControlScope::Notes {
                media,
                document,
                find,
                ..
            }),
        ) => {
            old_media == media
                && old_document == document
                && (old_find.0, old_find.1) == (find.0, find.1)
        }
        _ => false,
    }
}

fn media_control(action: &Action, revision: u64) -> bool {
    if let Action::MediaTimeline(drawn_revision) = action {
        return *drawn_revision == revision;
    }
    matches!(
        action,
        Action::TogglePlayback
            | Action::MediaStop
            | Action::MediaSkip(_)
            | Action::MediaTimeline(_)
            | Action::ZoomIn
            | Action::ZoomOut
            | Action::Fit
    )
}

fn notes_control(notes: &super::Notes, action: &Action) -> bool {
    match action {
        Action::FindCase
        | Action::FindWord
        | Action::FindField
        | Action::FindNext(_)
        | Action::FindClose
        | Action::ToggleReplace => notes.find.enabled,
        Action::ReplacementField => notes.find.enabled && notes.find.replace_enabled,
        Action::ReplaceMatch(..) => {
            notes.find.enabled
                && notes.find.replace_enabled
                && notes.find.total > 0
                && notes.editor.preedit.is_empty()
                && notes.find.query.preedit.is_empty()
                && notes.find.replacement.preedit.is_empty()
        }
        Action::InlineMedia(revision, _) => {
            notes.preview.enabled && *revision == notes.editor.revision
        }
        Action::ToggleReading
        | Action::ToggleFormatBar
        | Action::Format(_)
        | Action::RecordVoice
        | Action::Find
        | Action::FindReplace
        | Action::Outline
        | Action::GoToLine
        | Action::TogglePreview
        | Action::ToggleCodeView
        | Action::Attach
        | Action::FollowLink
        | Action::Backlinks
        | Action::History => true,
        _ => false,
    }
}

fn current_controls(app: &App) -> Vec<(String, Action)> {
    let visible = |action: &Action| {
        app.hits
            .iter()
            .find(|hit| hit.action == *action)
            .map(|hit| (hit.label.clone(), action.clone()))
    };
    match &app.dialog {
        Some(Dialog::SyncPreview(_) | Dialog::SyncImport) => app.sync_dialog_controls(),
        Some(Dialog::Media(_) | Dialog::Recording(_)) => app
            .dialog_actions()
            .iter()
            .filter_map(visible)
            .chain(
                app.hits
                    .iter()
                    .filter(|hit| matches!(hit.action, Action::MediaTimeline(revision) if revision == app.media_revision))
                    .map(|hit| (hit.label.clone(), hit.action.clone())),
            )
            .collect(),
        None => app
            .hits
            .iter()
            .filter(|hit| match &app.document {
                Document::Media(_) => media_control(&hit.action, app.media_revision),
                Document::Notes(notes) => notes_control(notes, &hit.action),
                Document::Image(_) => false,
            })
            .map(|hit| (hit.label.clone(), hit.action.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

fn field_focus(action: &Action) -> Option<Focus> {
    match action {
        Action::FindField => Some(Focus::Find),
        Action::ReplacementField => Some(Focus::Replace),
        _ => None,
    }
}

/// Values belong to their input fields. Descriptions never copy source text,
/// search terms or replacement text into unrelated buttons or status nodes.
fn control_node(app: &App, label: &str, action: &Action) -> Node {
    if field_focus(action).is_some() {
        let mut node = named(Role::TextInput, label);
        node.add_action(Request::Focus);
        node.add_action(Request::Click);
        if let Document::Notes(notes) = &app.document {
            node.set_value(if *action == Action::FindField {
                notes.find.query.text.as_str()
            } else {
                notes.find.replacement.text.as_str()
            });
            node.set_description(notes.find.label(&notes.editor));
        }
        return node;
    }
    if matches!(action, Action::MediaTimeline(_)) {
        let mut node = named(Role::Slider, "媒体进度");
        node.add_action(Request::Increment);
        node.add_action(Request::Decrement);
        node.add_action(Request::SetValue);
        node.set_min_numeric_value(0.);
        node.set_numeric_value_step(5.);
        if let Some(view) = app.active_media() {
            node.set_numeric_value(view.position());
            if let Some(duration) = view.duration() {
                node.set_max_numeric_value(duration);
            }
        }
        return node;
    }
    let mut node = named(Role::Button, label);
    node.add_action(Request::Click);
    if app.dialog.is_some() && app.dialog_actions().contains(action) {
        node.add_action(Request::Focus);
    }
    node
}

struct QueryDialog<'a> {
    session: u64,
    revision: u64,
    title: &'static str,
    field_label: &'static str,
    value: &'a str,
    field: Action,
}

impl QueryDialog<'_> {
    fn includes(&self, action: &Action) -> bool {
        if *action == self.field || *action == Action::Cancel {
            return true;
        }
        match (&self.field, action) {
            (Action::PaletteField, Action::PaletteExecute(_, session, revision))
            | (Action::PaletteField, Action::PaletteClear(session, revision))
            | (Action::PhotoSearchField, Action::PhotoSearchHit(_, session, revision)) => {
                (*session, *revision) == (self.session, self.revision)
            }
            _ => false,
        }
    }
}

fn query_dialog(app: &App) -> Option<QueryDialog<'_>> {
    let (session, query, title, field_label, field) = match &app.dialog {
        Some(Dialog::Palette(view)) => (
            view.session,
            &view.query,
            view.catalog.title(),
            view.catalog.field_label(),
            Action::PaletteField,
        ),
        Some(Dialog::PhotoSearch(view)) => (
            view.session,
            &view.query,
            "搜索图片",
            "图片搜索",
            Action::PhotoSearchField,
        ),
        _ => return None,
    };
    Some(QueryDialog {
        session,
        revision: query.revision,
        title,
        field_label,
        value: &query.text,
        field,
    })
}

pub(crate) struct Semantics {
    rows: HashMap<PathBuf, NodeId>,
    row_generation: Option<u64>,
    conflict_controls: Option<(u64, [NodeId; CONFLICT_ACTIONS.len()])>,
    palette_controls: Option<PaletteControls>,
    sync_controls: Vec<(Action, NodeId)>,
    control_scope: Option<ControlScope>,
    next_id: u64,
    previous: Option<Vec<(NodeId, Node)>>,
}

impl Default for Semantics {
    fn default() -> Self {
        Self {
            rows: HashMap::new(),
            row_generation: None,
            conflict_controls: None,
            palette_controls: None,
            sync_controls: Vec::new(),
            control_scope: None,
            next_id: 8,
            previous: None,
        }
    }
}

fn named(role: Role, label: &str) -> Node {
    let mut node = Node::new(role);
    node.set_label(label);
    node
}

impl Semantics {
    pub(crate) fn reset(&mut self) {
        self.previous = None;
        self.rows.clear();
        self.row_generation = None;
        self.conflict_controls = None;
        self.sync_controls.clear();
        self.control_scope = None;
    }

    pub(crate) fn update(&mut self, app: &App, scale: f64) -> TreeUpdate {
        let mut root = named(
            Role::Window,
            match &app.document {
                Document::Notes(_) | Document::Media(_) => "JWM Notes",
                Document::Image(_) => "JWM Image Viewer",
            },
        );
        let mut children = Vec::new();
        let mut nodes = Vec::new();
        let mut focus = ROOT;
        let conflict = app.conflict_is_current().then_some(app.conflict_revision);
        if self
            .conflict_controls
            .is_some_and(|(revision, _)| Some(revision) != conflict)
        {
            self.conflict_controls = None;
        }
        let scope = control_scope(app);
        if self.control_scope != scope {
            // Keep text input identities through typing and match navigation.
            // Each replacement Action still carries its exact document target.
            if !same_note_controls(self.control_scope.as_ref(), scope.as_ref()) {
                self.sync_controls.clear();
            }
            self.control_scope = scope;
        }
        let current = current_controls(app);
        self.sync_controls
            .retain(|(action, _)| current.iter().any(|(_, item)| item == action));
        if app.dialog.is_some() {
            // Do not keep underlying nodes actionable in a modal scope.
            self.rows.clear();
            let mut modal = named(Role::Dialog, "备忘录对话框");
            modal.set_modal();
            focus = MODAL;
            if let Some(query) = query_dialog(app) {
                modal.set_label(query.title);
                let key = (query.session, query.revision);
                if let Some(Dialog::PhotoSearch(view)) = &app.dialog {
                    modal.set_description(view.status());
                }
                if self
                    .palette_controls
                    .as_ref()
                    .is_none_or(|(session, revision, controls)| {
                        (*session, *revision) != key
                            || controls.iter().map(|(_, action)| action).ne(app
                                .hits
                                .iter()
                                .filter(|hit| query.includes(&hit.action))
                                .map(|hit| &hit.action))
                    })
                {
                    let previous = self
                        .palette_controls
                        .as_ref()
                        .filter(|(session, _, _)| *session == key.0)
                        .map(|(_, _, controls)| controls.as_slice())
                        .unwrap_or_default();
                    let next_id = &mut self.next_id;
                    let controls = app
                        .hits
                        .iter()
                        .filter(|hit| query.includes(&hit.action))
                        .map(|hit| {
                            let id = previous
                                .iter()
                                .find_map(|(id, action)| (*action == hit.action).then_some(*id))
                                .unwrap_or_else(|| {
                                    let id = NodeId(*next_id);
                                    *next_id += 1;
                                    id
                                });
                            (id, hit.action.clone())
                        })
                        .collect();
                    self.palette_controls = Some((key.0, key.1, controls));
                }
                let controls = &self.palette_controls.as_ref().unwrap().2;
                modal.set_children(controls.iter().map(|(id, _)| *id).collect::<Vec<_>>());
                for (id, action) in controls {
                    let field = *action == query.field;
                    let hit = app.hits.iter().find(|hit| hit.action == *action);
                    let mut node = named(
                        if field { Role::TextInput } else { Role::Button },
                        if field {
                            query.field_label
                        } else {
                            hit.map_or("命令", |hit| hit.label.as_str())
                        },
                    );
                    node.add_action(if field {
                        Request::Focus
                    } else {
                        Request::Click
                    });
                    if field {
                        node.set_value(query.value);
                        if let Some(Dialog::Palette(view)) = &app.dialog {
                            if let super::palette::Catalog::LineJump(jump) = &view.catalog {
                                node.set_description(jump.status.as_str());
                                if jump.target.is_none() && !query.value.trim().is_empty() {
                                    node.set_invalid(accesskit::Invalid::True);
                                }
                            } else if let Some(index) = view.matches.get(view.selected) {
                                let (title, detail) = view.catalog.row(*index);
                                let mut description = format!("{} · {title}", view.position());
                                if let Some(detail) = detail {
                                    description.push_str(" · ");
                                    description.push_str(detail);
                                }
                                node.set_description(description);
                            } else {
                                node.set_description(view.catalog.empty_label());
                            }
                        }
                        focus = *id;
                    }
                    if let Some(hit) = hit {
                        node.set_bounds(bounds(hit.rect, scale));
                    }
                    nodes.push((*id, node));
                }
            } else if let Some(Dialog::Picker(picker)) = &app.dialog
                && matches!(
                    picker.mode,
                    super::PickerMode::VideoCitation
                        | super::PickerMode::PictureCitation
                        | super::PickerMode::SyncPair
                        | super::PickerMode::SyncOfferPair
                )
            {
                modal.set_label(picker.mode.title());
            } else if matches!(
                &app.dialog,
                Some(
                    Dialog::SyncPreview(_)
                        | Dialog::SyncImport
                        | Dialog::Media(_)
                        | Dialog::Recording(_)
                )
            ) {
                match &app.dialog {
                    Some(Dialog::SyncPreview(view)) => {
                        modal.set_label(view.title());
                        modal.set_description(view.message());
                    }
                    Some(Dialog::SyncImport) => {
                        modal.set_label(super::sync_import::TITLE);
                        if let Some(job) = &app.sync_import {
                            modal.set_description(job.message());
                        }
                    }
                    Some(Dialog::Media(view)) => {
                        modal.set_label(view.kind().label());
                        modal.set_description(view.status());
                    }
                    Some(Dialog::Recording(recording)) => {
                        modal.set_label("录制语音便签");
                        modal.set_description(recording.status());
                    }
                    _ => unreachable!(),
                }
                let mut ids = Vec::new();
                for (index, (label, action)) in current_controls(app).into_iter().enumerate() {
                    let Some(hit) = app.hits.iter().find(|hit| hit.action == action) else {
                        continue;
                    };
                    let id = if let Some((_, id)) = self
                        .sync_controls
                        .iter()
                        .find(|(current, _)| *current == action)
                    {
                        *id
                    } else {
                        let id = NodeId(self.next_id);
                        self.next_id += 1;
                        self.sync_controls.push((action.clone(), id));
                        id
                    };
                    let mut node = control_node(app, &label, &action);
                    node.set_bounds(bounds(hit.rect, scale));
                    ids.push(id);
                    if app.dialog_focus == Some(index) {
                        focus = id;
                    }
                    nodes.push((id, node));
                }
                modal.set_children(ids);
            } else if let Some(Dialog::ImageMetadata(view)) = &app.dialog {
                modal.set_label("图片信息");
                modal.set_description(format!("{}\n{}", view.title, view.details));
            } else if let Some(revision) = conflict {
                let (_, ids) = self.conflict_controls.get_or_insert_with(|| {
                    let ids = std::array::from_fn(|_| {
                        let id = NodeId(self.next_id);
                        self.next_id += 1;
                        id
                    });
                    (revision, ids)
                });
                modal.set_label(CONFLICT_TITLE);
                modal.set_description(CONFLICT_DESCRIPTION);
                modal.set_children(ids.to_vec());
                for (id, (label, action)) in ids.iter().zip(&CONFLICT_ACTIONS) {
                    let mut node = named(Role::Button, label);
                    node.add_action(Request::Click);
                    if let Some(hit) = app.hits.iter().find(|hit| &hit.action == action) {
                        node.set_bounds(bounds(hit.rect, scale));
                    }
                    nodes.push((*id, node));
                }
                if let Some(index) = app.dialog_focus
                    && let Some(id) = ids.get(index)
                {
                    focus = *id;
                }
            }
            children.push(MODAL);
            nodes.push((MODAL, modal));
        } else if app.reading.is_some() {
            self.rows.clear();
            root.set_description("阅读模式 · F8 或 Esc 返回");
        } else if let Document::Notes(notes) = &app.document {
            if notes.managed {
                let mut search = named(Role::TextInput, "搜索备忘录");
                search.add_action(Request::Focus);
                if let Some(hit) = app.hits.iter().find(|hit| hit.action == Action::Search) {
                    search.set_bounds(bounds(hit.rect, scale));
                }
                children.extend([SEARCH, RESULTS]);
                nodes.push((SEARCH, search));
                if let Some(hit) = app
                    .hits
                    .iter()
                    .find(|hit| hit.action == Action::RefreshNotebook)
                {
                    let mut refresh = named(Role::Button, &hit.label);
                    refresh.add_action(Request::Click);
                    refresh.set_bounds(bounds(hit.rect, scale));
                    children.push(REFRESH);
                    nodes.push((REFRESH, refresh));
                }
                if app.focus == Focus::Search {
                    focus = SEARCH;
                }

                // Keep identity across reorder/rename of the visible label. A
                // removed/filtered-out path cannot reuse its previous node ID.
                let generation = notes.current_rows();
                let mut old_rows = if self.row_generation == generation {
                    std::mem::take(&mut self.rows)
                } else {
                    self.rows.clear();
                    HashMap::new()
                };
                self.row_generation = generation;
                let mut result_ids = Vec::new();
                // The scene already materializes only rows inside the viewport.
                // Offscreen notes become exposed when the user scrolls them into view.
                for hit in &app.hits {
                    let Action::Note(path, drawn_generation) = &hit.action else {
                        continue;
                    };
                    if generation != Some(*drawn_generation) {
                        continue;
                    }
                    let id = old_rows.remove(path).unwrap_or_else(|| {
                        let id = NodeId(self.next_id);
                        self.next_id = self
                            .next_id
                            .checked_add(1)
                            .expect("accessibility node IDs exhausted");
                        id
                    });
                    self.rows.insert(path.clone(), id);
                    let mut result = named(Role::Button, &hit.label);
                    result.add_action(Request::Click);
                    if app.focus == Focus::Results && app.result_path.as_ref() == Some(path) {
                        focus = id;
                    }
                    result.set_bounds(bounds(hit.rect, scale));
                    result_ids.push(id);
                    nodes.push((id, result));
                }
                if !notes.provisional_titles().is_empty() {
                    // Announce work without exposing an unverified path or
                    // creating a focusable or actionable result.
                    // AccessKit takes a Label's accessible name from its value.
                    let mut phase = Node::new(Role::Label);
                    phase.set_value("预览 · 正在核对…");
                    phase.set_live(accesskit::Live::Polite);
                    result_ids.push(SEARCH_PHASE);
                    nodes.push((SEARCH_PHASE, phase));
                }
                let mut results = named(Role::Group, "搜索结果");
                results.set_children(result_ids);
                nodes.push((RESULTS, results));
            } else if let Some(hit) = app
                .hits
                .iter()
                .find(|hit| hit.action == Action::ReloadExternal)
            {
                let mut reload = named(Role::Button, &hit.label);
                reload.add_action(Request::Click);
                reload.set_bounds(bounds(hit.rect, scale));
                children.push(RELOAD);
                nodes.push((RELOAD, reload));
            }
            let mut editor = named(Role::MultilineTextInput, "备忘录正文");
            editor.set_read_only(); // No accessibility text/value/selection interface yet.
            editor.add_action(Request::Focus);
            if let Some(hit) = app.hits.iter().find(|hit| hit.action == Action::Edit) {
                editor.set_bounds(bounds(hit.rect, scale));
            }
            children.push(EDITOR);
            nodes.push((EDITOR, editor));
            if app.focus == Focus::Editor {
                focus = EDITOR;
            }
        }
        if app.dialog.is_none() {
            if let Document::Media(view) = &app.document {
                root.set_description(format!("{} · {}", view.kind().label(), view.status()));
            }
            for (label, action) in current_controls(app) {
                let Some(hit) = app.hits.iter().find(|hit| hit.action == action) else {
                    continue;
                };
                let id = self
                    .sync_controls
                    .iter()
                    .find_map(|(current, id)| (*current == action).then_some(*id))
                    .unwrap_or_else(|| {
                        let id = NodeId(self.next_id);
                        self.next_id += 1;
                        self.sync_controls.push((action.clone(), id));
                        id
                    });
                let mut node = control_node(app, &label, &action);
                node.set_bounds(bounds(hit.rect, scale));
                if field_focus(&action) == Some(app.focus) {
                    focus = id;
                }
                children.push(id);
                nodes.push((id, node));
            }
        }
        if app.dialog.is_none()
            && let Document::Image(viewer) = &app.document
        {
            root.set_description(if viewer.has_navigation_source() {
                viewer.status.clone()
            } else {
                viewer.message.clone()
            });
        }
        root.set_children(children);
        nodes.push((ROOT, root));
        let initial = self.previous.is_none();
        let changed = self.previous.as_ref().is_none_or(|old| old != &nodes);
        let update = TreeUpdate {
            nodes: if changed { nodes.clone() } else { Vec::new() },
            tree: initial.then(|| Tree::new(ROOT)),
            tree_id: TreeId::ROOT,
            focus,
        };
        self.previous = Some(nodes);
        update
    }

    pub(crate) fn action(&self, app: &mut App, request: ActionRequest) -> bool {
        if self.previous.is_none() || request.target_tree != TreeId::ROOT {
            return false;
        }
        if request.data.is_some() && request.action != Request::SetValue {
            return false;
        }
        if let Some(query) = query_dialog(app) {
            if request.data.is_some() {
                return false;
            }
            let Some((session, revision, controls)) = &self.palette_controls else {
                return false;
            };
            if (*session, *revision) != (query.session, query.revision) {
                return false;
            }
            let Some((_, action)) = controls.iter().find(|(id, _)| *id == request.target_node)
            else {
                return false;
            };
            if !app.hits.iter().any(|hit| hit.action == *action) {
                return false;
            }
            if *action == query.field && request.action == Request::Focus {
                return true;
            }
            if request.action != Request::Click || *action == query.field {
                return false;
            }
            app.action(action.clone());
            return true;
        }
        if matches!(
            &app.dialog,
            Some(
                Dialog::SyncPreview(_)
                    | Dialog::SyncImport
                    | Dialog::Media(_)
                    | Dialog::Recording(_)
            )
        ) {
            if self.control_scope != control_scope(app) {
                return false;
            }
            let Some((action, _)) = self
                .sync_controls
                .iter()
                .find(|(_, id)| *id == request.target_node)
            else {
                return false;
            };
            if !current_controls(app)
                .iter()
                .any(|(_, current)| current == action)
                || !app.hits.iter().any(|hit| hit.action == *action)
            {
                return false;
            }
            return dispatch_control(app, action, &request);
        }
        if app.dialog.is_some() {
            if request.data.is_some() || !app.conflict_is_current() {
                return false;
            }
            let Some((published_revision, ids)) = &self.conflict_controls else {
                return false;
            };
            if *published_revision != app.conflict_revision || request.action != Request::Click {
                return false;
            }
            let Some(index) = ids.iter().position(|id| *id == request.target_node) else {
                return false;
            };
            app.action(CONFLICT_ACTIONS[index].1.clone());
            return true;
        }
        if let Some((action, _)) = self
            .sync_controls
            .iter()
            .find(|(_, id)| *id == request.target_node)
        {
            if self.control_scope != control_scope(app)
                || !current_controls(app)
                    .iter()
                    .any(|(_, current)| current == action)
                || !app.hits.iter().any(|hit| hit.action == *action)
            {
                return false;
            }
            return dispatch_control(app, action, &request);
        }
        if request.data.is_some() || app.reading.is_some() {
            return false;
        }
        let Document::Notes(notes) = &app.document else {
            return false;
        };
        let action = match (request.target_node, request.action) {
            (SEARCH, Request::Focus) if notes.managed => Action::Search,
            (EDITOR, Request::Focus) => Action::Edit,
            (REFRESH, Request::Click) if notes.managed => Action::RefreshNotebook,
            (RELOAD, Request::Click) if !notes.managed => Action::ReloadExternal,
            (id, Request::Click) if notes.managed => {
                let Some(generation) = notes.current_rows() else {
                    return false;
                };
                if self.row_generation != Some(generation) {
                    return false;
                }
                let Some((path, _)) = notes
                    .rows
                    .iter()
                    .find(|(path, _)| self.rows.get(path) == Some(&id))
                else {
                    return false;
                };
                Action::Note(path.clone(), generation)
            }
            _ => return false,
        };
        let opens_note = matches!(action, Action::Note(..));
        app.dragging = false;
        app.action(action);
        if opens_note && app.dialog.is_none() {
            // Action::Note also permits clicking the already open document.
            app.action(Action::Edit);
        }
        true
    }
}

fn dispatch_control(app: &mut App, action: &Action, request: &ActionRequest) -> bool {
    if matches!(action, Action::MediaTimeline(revision) if *revision == app.media_revision) {
        let Some(view) = app.active_media() else {
            return false;
        };
        let seconds = match (&request.action, &request.data) {
            (Request::Increment, None) => view.position() + 5.,
            (Request::Decrement, None) => (view.position() - 5.).max(0.),
            (Request::SetValue, Some(ActionData::NumericValue(seconds)))
                if seconds.is_finite() && *seconds >= 0. =>
            {
                *seconds
            }
            _ => return false,
        };
        let Some(duration) = view.duration().filter(|duration| *duration > 0.) else {
            return false;
        };
        if seconds > duration && request.action == Request::SetValue {
            return false;
        }
        let seconds = seconds.min(duration);
        let view = match (&mut app.dialog, &mut app.document) {
            (Some(Dialog::Media(view)), _) | (None, Document::Media(view)) => view,
            _ => return false,
        };
        if let Err(error) = view.seek_to_fraction(seconds / duration) {
            app.error(error);
        }
        return true;
    }
    if request.data.is_some() {
        return false;
    }
    if field_focus(action).is_some() && matches!(request.action, Request::Click | Request::Focus) {
        app.action(action.clone());
        return true;
    }
    if request.action == Request::Focus
        && app.dialog.is_some()
        && let Some(index) = app
            .dialog_actions()
            .iter()
            .position(|current| current == action)
    {
        app.dialog_focus = Some(index);
        return true;
    }
    if request.action != Request::Click {
        return false;
    }
    app.action(action.clone());
    true
}

fn bounds(rect: super::Rect, scale: f64) -> accesskit::Rect {
    accesskit::Rect::new(
        rect.x * scale,
        rect.y * scale,
        (rect.x + rect.w) * scale,
        (rect.y + rect.h) * scale,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gio::prelude::FileExt;
    use std::fs;

    fn native_hit(action: Action, label: &str) -> super::super::Hit {
        super::super::Hit {
            rect: super::super::Rect::new(10., 20., 100., 30.),
            action,
            label: label.into(),
        }
    }

    fn draw_controls(app: &mut App) {
        let cr = cairo::Context::new(
            cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap(),
        )
        .unwrap();
        app.draw(&cr, 960., 680., false);
    }

    fn node_with_label(tree: &TreeUpdate, label: &str) -> NodeId {
        tree.nodes
            .iter()
            .find(|(_, node)| node.label() == Some(label))
            .unwrap()
            .0
    }

    #[test]
    fn find_fields_expose_native_focus_and_statistics_while_rejecting_stale_replacements() {
        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        fs::create_dir(&root).unwrap();
        let path = root.join("private.md");
        fs::write(&path, "PRIVATE_BODY needle needle").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.action(Action::FindReplace);
        app.ime("needle".into(), true);
        app.action(Action::ReplacementField);
        app.ime("PRIVATE_REPLACEMENT".into(), true);
        draw_controls(&mut app);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 2.);
        let query = node_with_label(&tree, "文内查找");
        let replacement = node_with_label(&tree, "替换为");
        let stale = node_with_label(&tree, "全部替换 · Ctrl+Enter");
        assert_eq!(tree.focus, replacement);
        assert!(tree.nodes.iter().all(|(_, node)| {
            node.description()
                .is_none_or(|value| !value.contains("PRIVATE_") && !value.contains("needle"))
        }));
        assert!(tree.nodes.iter().any(|(id, node)| *id == query
            && node.value() == Some("needle")
            && node.role() == Role::TextInput
            && node.supports_action(Request::Focus)));
        assert!(
            tree.nodes
                .iter()
                .any(|(id, node)| *id == EDITOR && node.value().is_none())
        );
        assert!(semantics.action(&mut app, request(query, Request::Focus)));
        assert!(app.focus == Focus::Find);
        assert_eq!(semantics.update(&app, 2.).focus, query);
        assert!(semantics.action(&mut app, request(replacement, Request::Click)));
        assert!(app.focus == Focus::Replace);
        app.ime("_NEW".into(), true);
        assert!(!semantics.action(&mut app, request(stale, Request::Click)));
        draw_controls(&mut app);
        let tree = semantics.update(&app, 1.);
        let fresh = node_with_label(&tree, "全部替换 · Ctrl+Enter");
        assert_eq!(node_with_label(&tree, "文内查找"), query);
        assert_eq!(node_with_label(&tree, "替换为"), replacement);
        assert_ne!(fresh, stale);
        assert!(semantics.action(&mut app, request(fresh, Request::Click)));
        assert!(!semantics.action(&mut app, request(fresh, Request::Click)));
        let Document::Notes(notes) = &app.document else {
            unreachable!()
        };
        assert_eq!(
            notes.editor.text,
            "PRIVATE_BODY PRIVATE_REPLACEMENT_NEW PRIVATE_REPLACEMENT_NEW"
        );
        assert!(notes.dirty);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "PRIVATE_BODY needle needle"
        );
        draw_controls(&mut app);
        let tree = semantics.update(&app, 1.);
        let close = node_with_label(&tree, "关闭查找 (Esc)");
        assert!(semantics.action(&mut app, request(close, Request::Click)));
        assert!(!semantics.action(&mut app, request(replacement, Request::Focus)));
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn image_media_controls_and_modal_focus_use_the_current_visible_controls() {
        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        fs::create_dir(&root).unwrap();
        let path = root.join("image.png");
        image::RgbaImage::new(40, 20).save(&path).unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        draw_controls(&mut app);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        let zoom = node_with_label(&tree, "放大 +");
        assert!(semantics.action(&mut app, request(zoom, Request::Click)));
        assert_eq!(app.active_media().unwrap().zoom(), 1.25);
        app.media_revision += 1;
        app.dialog = Some(Dialog::Media(Box::new(
            crate::notes_media::MediaPreview::open(&path).unwrap(),
        )));
        assert!(!semantics.action(&mut app, request(zoom, Request::Click)));
        draw_controls(&mut app);
        let tree = semantics.update(&app, 1.);
        let modal_zoom = node_with_label(&tree, "放大 +");
        assert_ne!(modal_zoom, zoom);
        assert!(semantics.action(&mut app, request(modal_zoom, Request::Focus)));
        assert_eq!(
            app.dialog_focus,
            app.dialog_actions()
                .iter()
                .position(|action| *action == Action::ZoomIn)
        );
        assert!(semantics.action(&mut app, request(modal_zoom, Request::Click)));
        draw_controls(&mut app);
        let tree = semantics.update(&app, 1.);
        let fit = node_with_label(&tree, "适应 · 125%");
        assert!(semantics.action(&mut app, request(fit, Request::Click)));
        assert_eq!(app.active_media().unwrap().zoom(), 1.);
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires local ffmpeg and ffprobe; does not play audio"]
    fn media_slider_uses_numeric_requests_without_a_pointer_or_automatic_playback() {
        let root = std::env::temp_dir().join(jwm_knowledge::markdown::new_id().unwrap());
        fs::create_dir(&root).unwrap();
        let path = root.join("silence.wav");
        let data_length = 16000_u32 * 2 * 10;
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(data_length + 36).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&16000_u32.to_le_bytes());
        wav.extend_from_slice(&32000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_length.to_le_bytes());
        wav.resize(wav.len() + data_length as usize, 0);
        fs::write(&path, wav).unwrap();
        let mut app = App::new(true, vec![path]).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while app.active_media().unwrap().loading() {
            app.tick();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        draw_controls(&mut app);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        let slider = node_with_label(&tree, "媒体进度");
        assert!(tree.nodes.iter().any(|(id, node)| *id == slider
            && node.role() == Role::Slider
            && node.numeric_value() == Some(0.)
            && node.max_numeric_value() == Some(10.)
            && node.supports_action(Request::SetValue)));
        app.pointer = (-500., -500.);
        let mut set = request(slider, Request::SetValue);
        set.data = Some(ActionData::NumericValue(3.5));
        assert!(semantics.action(&mut app, set.clone()));
        assert_eq!(app.active_media().unwrap().position(), 3.5);
        assert!(!app.active_media().unwrap().is_playing());
        assert!(semantics.action(&mut app, request(slider, Request::Increment)));
        assert_eq!(app.active_media().unwrap().position(), 8.5);
        assert!(semantics.action(&mut app, request(slider, Request::Increment)));
        assert_eq!(app.active_media().unwrap().position(), 10.);
        assert!(semantics.action(&mut app, request(slider, Request::Decrement)));
        assert_eq!(app.active_media().unwrap().position(), 5.);
        for value in [f64::NAN, f64::INFINITY, -1., 11.] {
            set.data = Some(ActionData::NumericValue(value));
            assert!(!semantics.action(&mut app, set.clone()));
            assert_eq!(app.active_media().unwrap().position(), 5.);
        }
        let stop = node_with_label(&tree, "停止");
        assert!(semantics.action(&mut app, request(stop, Request::Click)));
        assert_eq!(app.active_media().unwrap().position(), 0.);
        app.media_revision += 1;
        assert!(!semantics.action(&mut app, request(slider, Request::Increment)));
        assert!(
            semantics
                .update(&app, 1.)
                .nodes
                .iter()
                .all(|(_, node)| node.role() != Role::Slider)
        );
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inline_media_nodes_keep_editor_focus_and_expire_when_source_changes() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(notes) = &mut app.document else {
            unreachable!()
        };
        notes.preview.enabled = true;
        let revision = notes.editor.revision;
        app.focus = Focus::Editor;
        app.hits = vec![native_hit(Action::InlineMedia(revision, 0), "打开内嵌图片")];
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.5);
        let image = node_with_label(&tree, "打开内嵌图片");
        assert_eq!(tree.focus, EDITOR);
        assert!(
            tree.nodes
                .iter()
                .any(|(id, node)| *id == image && node.supports_action(Request::Click))
        );
        let Document::Notes(notes) = &mut app.document else {
            unreachable!()
        };
        notes.editor.insert("changed");
        assert!(!semantics.action(&mut app, request(image, Request::Click)));
        assert!(app.focus == Focus::Editor);
    }

    #[test]
    fn recording_toolbar_scope_tracks_the_note_and_visible_button() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-record-access-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir(&directory).unwrap();
        let first = directory.join("first.md");
        let second = directory.join("second.md");
        fs::write(&first, "Title\nPRIVATE_BODY").unwrap();
        fs::write(&second, "Second\nPRIVATE_SECOND_BODY").unwrap();
        let mut app = App::new(true, vec![first]).unwrap();
        app.hits = vec![native_hit(Action::RecordVoice, "录制语音")];
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 2.);
        let (record, node) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("录制语音"))
            .unwrap();
        let record = *record;
        assert!(node.supports_action(Request::Click));
        assert_eq!(
            node.bounds(),
            Some(accesskit::Rect::new(20., 40., 220., 100.))
        );
        assert!(tree.nodes.iter().all(|(_, node)| node.value().is_none()
            && node.label().is_none_or(|text| !text.contains("PRIVATE_"))));
        assert!(!semantics.action(&mut app, request(record, Request::Focus)));
        app.hits.clear();
        assert!(!semantics.action(&mut app, request(record, Request::Click)));
        app.hits = vec![native_hit(Action::RecordVoice, "录制语音")];
        app.document = Document::Notes(Box::new(crate::notes::Notes::new(Some(second)).unwrap()));
        assert!(!semantics.action(&mut app, request(record, Request::Click)));
        let next = semantics.update(&app, 1.);
        let fresh = next
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("录制语音"))
            .unwrap()
            .0;
        assert_ne!(record, fresh);
        app.action(Action::Open);
        assert!(!semantics.action(&mut app, request(fresh, Request::Click)));
        drop(app);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recording_dialog_exposes_current_buttons_without_body_or_microphone_access() {
        let mut app = App::new(true, Vec::new()).unwrap();
        if let Document::Notes(notes) = &mut app.document {
            notes.editor = crate::editor::Editor::new("PRIVATE_RECORDING_BODY".into());
        }
        app.media_revision += 1;
        app.dialog = Some(Dialog::Recording(Box::new(
            crate::notes_recording::Recording::fixture(),
        )));
        app.hits = vec![
            native_hit(Action::FinishRecording, "停止并插入"),
            native_hit(Action::Cancel, "放弃录音"),
        ];
        app.dialog_focus = app
            .dialog_actions()
            .iter()
            .position(|action| *action == Action::Cancel);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        let cancel = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("放弃录音"))
            .unwrap()
            .0;
        let finish = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("停止并插入"))
            .unwrap()
            .0;
        assert_eq!(tree.focus, cancel);
        assert!(
            tree.nodes
                .iter()
                .any(|(id, node)| *id == MODAL && node.label() == Some("录制语音便签"))
        );
        assert!(!tree.nodes.iter().any(|(id, node)| {
            *id == EDITOR
                || node.value().is_some()
                || node
                    .description()
                    .is_some_and(|value| value.contains("PRIVATE_"))
        }));
        assert!(semantics.action(&mut app, request(finish, Request::Focus)));
        assert_eq!(
            app.dialog_focus,
            app.dialog_actions()
                .iter()
                .position(|action| *action == Action::FinishRecording)
        );
        assert!(semantics.action(&mut app, request(cancel, Request::Click)));
        assert!(app.dialog.is_none());
        app.media_revision += 1;
        app.dialog = Some(Dialog::Recording(Box::new(
            crate::notes_recording::Recording::fixture(),
        )));
        app.hits = vec![
            native_hit(Action::FinishRecording, "停止并插入"),
            native_hit(Action::Cancel, "放弃录音"),
        ];
        assert!(!semantics.action(&mut app, request(cancel, Request::Click)));
        assert!(!semantics.action(&mut app, request(finish, Request::Click)));
        let tree = semantics.update(&app, 1.);
        let fresh_finish = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("停止并插入"))
            .unwrap()
            .0;
        assert_ne!(fresh_finish, finish);
        assert!(semantics.action(&mut app, request(fresh_finish, Request::Click)));
        assert!(matches!(&app.dialog, Some(Dialog::Recording(recording)) if recording.finishing()));
    }

    #[test]
    fn media_controls_are_scoped_between_document_and_each_modal() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-media-access-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("preview.wav");
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&38_u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&16000_u32.to_le_bytes());
        wav.extend_from_slice(&32000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&2_u32.to_le_bytes());
        wav.extend_from_slice(&[0, 0]);
        fs::write(&path, wav).unwrap();
        let mut app = App::new(true, Vec::new()).unwrap();
        app.document = Document::Media(Box::new(
            crate::notes_media::MediaPreview::open(&path).unwrap(),
        ));
        // Model the visible playback control without invoking real playback.
        app.hits = vec![native_hit(Action::TogglePlayback, "播放")];
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        let playback = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("播放"))
            .unwrap()
            .0;
        assert!(
            tree.nodes
                .iter()
                .any(|(id, node)| *id == playback && node.supports_action(Request::Click))
        );
        assert!(!semantics.action(&mut app, request(playback, Request::Focus)));
        app.hits.clear();
        assert!(!semantics.action(&mut app, request(playback, Request::Click)));
        app.media_revision += 1;
        app.dialog = Some(Dialog::Media(Box::new(
            crate::notes_media::MediaPreview::open(&path).unwrap(),
        )));
        app.hits = vec![
            native_hit(Action::TogglePlayback, "播放"),
            native_hit(Action::Cancel, "关闭媒体"),
        ];
        assert!(!semantics.action(&mut app, request(playback, Request::Click)));
        let tree = semantics.update(&app, 1.);
        let modal_playback = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("播放"))
            .unwrap()
            .0;
        let cancel = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("关闭媒体"))
            .unwrap()
            .0;
        assert_ne!(playback, modal_playback);
        assert!(semantics.action(&mut app, request(cancel, Request::Click)));
        app.media_revision += 1;
        app.dialog = Some(Dialog::Media(Box::new(
            crate::notes_media::MediaPreview::open(&path).unwrap(),
        )));
        app.hits = vec![
            native_hit(Action::TogglePlayback, "播放"),
            native_hit(Action::Cancel, "关闭媒体"),
        ];
        assert!(!semantics.action(&mut app, request(cancel, Request::Click)));
        assert!(!semantics.action(&mut app, request(modal_playback, Request::Click)));
        let _ = semantics.update(&app, 1.);
        assert!(!semantics.action(&mut app, request(cancel, Request::Click)));
        drop(app);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn scoped_sync_offer_pages_have_current_accessible_actions_and_preserve_draft() {
        use crate::notes_scope::NotebookScope;
        let root = std::env::temp_dir().join(format!(
            "jwm-offer-access-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let notebook = root.join("notes");
        fs::create_dir_all(&notebook).unwrap();
        let path = notebook.join("draft.md");
        fs::write(&path, "saved").unwrap();
        let scope = NotebookScope::open(&notebook).unwrap();
        let mut app = App::new_scoped(scope.clone(), Some(path.clone()), None).unwrap();
        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        notes.editor.insert("dirty");
        let draft = notes.editor.text.clone();
        let revision = notes.editor.revision;
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 720, 480).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let mut semantics = Semantics::default();
        app.action(Action::Palette);
        app.ime("ssh".into(), true);
        app.draw(&cr, 720., 480., false);
        let tree = semantics.update(&app, 1.);
        let command = tree
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some(super::super::sync_preview::OFFERS_TITLE))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(command, Request::Click)));
        assert!(
            matches!(&app.dialog,Some(Dialog::Picker(p)) if matches!(p.mode,super::super::PickerMode::SyncOfferPair))
        );
        app.action(Action::Cancel);
        let view = super::super::sync_preview::fixture_offers(&root, scope, 5, 5);
        app.dialog = Some(Dialog::SyncPreview(Box::new(view)));
        app.draw(&cr, 540., 360., false);
        let page_hits: Vec<_> = app
            .hits
            .iter()
            .filter(|hit| {
                matches!(
                    hit.action,
                    Action::SyncSelect(..) | Action::SyncPage(..) | Action::SyncDismiss(_)
                )
            })
            .collect();
        assert_eq!(page_hits.len(), 6);
        assert_eq!(app.dialog_actions().len(), 6);
        assert!(app.dialog_focus.is_none());
        for hit in page_hits {
            assert!(
                hit.rect.x >= 0.
                    && hit.rect.y >= 0.
                    && hit.rect.x + hit.rect.w <= 540.
                    && hit.rect.y + hit.rect.h <= 360.
            );
        }
        app.draw(&cr, 720., 480., false);
        let tree = semantics.update(&app, 1.);
        let modal = tree.nodes.iter().find(|(id, _)| *id == MODAL).unwrap();
        assert!(modal.1.description().unwrap().contains("0000 研究.md"));
        let row = tree
            .nodes
            .iter()
            .find(|(_, n)| n.label().is_some_and(|s| s.starts_with("查看 • 0002")))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(row, Request::Click)));
        app.draw(&cr, 540., 360., false);
        let details = semantics.update(&app, 1.);
        let modal = details.nodes.iter().find(|(id, _)| *id == MODAL).unwrap();
        assert_eq!(modal.1.label(), Some("SSH 远程笔记详情"));
        assert!(modal.1.description().unwrap().contains("0002 研究.md"));
        assert!(!semantics.action(&mut app, request(row, Request::Click)));
        let back = details
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("返回列表"))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(back, Request::Click)));
        app.draw(&cr, 720., 480., false);
        let tree = semantics.update(&app, 1.);
        assert!(!semantics.action(&mut app, request(row, Request::Click)));
        let next = tree
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("下一页"))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(next, Request::Click)));
        app.draw(&cr, 720., 480., false);
        let tree = semantics.update(&app, 1.);
        assert!(!semantics.action(&mut app, request(next, Request::Click)));
        assert!(
            tree.nodes
                .iter()
                .find(|(id, _)| *id == MODAL)
                .unwrap()
                .1
                .description()
                .unwrap()
                .contains("0004 研究.md")
        );
        let previous = tree
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("上一页"))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(previous, Request::Click)));
        app.draw(&cr, 720., 480., false);
        let tree = semantics.update(&app, 1.);
        let close = tree
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("关闭"))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(close, Request::Click)));
        let Document::Notes(notes) = &app.document else {
            panic!()
        };
        assert_eq!(notes.editor.text, draft);
        assert_eq!(notes.editor.revision, revision);
        assert_eq!(fs::read_to_string(path).unwrap(), "saved");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sync_import_requires_final_detail_and_explicit_feature() {
        use crate::notes_scope::NotebookScope;
        let root = std::env::temp_dir().join(format!(
            "jwm-confirm-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let notebook = root.join("notes");
        fs::create_dir_all(&notebook).unwrap();
        let path = notebook.join("draft.md");
        fs::write(&path, "saved").unwrap();
        let scope = NotebookScope::open(&notebook).unwrap();
        let mut app = App::new_scoped(scope.clone(), Some(path.clone()), None).unwrap();
        let mut view = super::super::sync_preview::fixture_offers(&root, scope, 5, 5);
        assert!(view.select(view.revision(), 1));
        let stale = view.revision();
        assert!(!view.can_confirm());
        while view.can_page(true) {
            view.turn_page(view.revision(), true);
        }
        let revision = view.revision();
        assert_ne!(stale, revision);
        app.dialog = Some(Dialog::SyncPreview(Box::new(view)));
        app.action(Action::SyncConfirm(41, stale));
        assert!(!app.sync_import_active());
        let cr = cairo::Context::new(
            cairo::ImageSurface::create(cairo::Format::ARgb32, 540, 360).unwrap(),
        )
        .unwrap();
        app.draw(&cr, 540., 360., false);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        let confirmation = tree
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("导入新笔记"))
            .map(|(id, _)| *id);
        if !cfg!(feature = "experimental-notes-import") {
            assert!(confirmation.is_none());
            app.action(Action::SyncConfirm(41, revision));
            assert!(!app.sync_import_active());
            fs::remove_dir_all(root).unwrap();
            return;
        }
        let confirmation = confirmation.expect("experimental explicit button");
        assert!(app.dialog_focus.is_none());
        // A saved draft is required; don't autosave or alter the draft to
        // make the import eligible. First try an intentionally dirty draft.
        let (saved, rev) = match &mut app.document {
            Document::Notes(n) => {
                let old = (n.editor.text.clone(), n.editor.revision);
                n.dirty = true;
                old
            }
            _ => panic!(),
        };
        assert!(semantics.action(&mut app, request(confirmation, Request::Click)));
        assert!(!app.sync_import_active());
        assert!(matches!(&app.dialog,Some(Dialog::Error(e)) if e.contains("保存")));
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        assert_eq!(n.editor.text, saved);
        assert_eq!(n.editor.revision, rev);
        assert!(n.dirty);
        n.dirty = false;
        // Re-select a fresh receipt after explicit refusal.
        let scope = NotebookScope::open(&notebook).unwrap();
        let mut view = super::super::sync_preview::fixture_offers(&root, scope, 5, 5);
        assert!(view.select(view.revision(), 1));
        while view.can_page(true) {
            view.turn_page(view.revision(), true);
        }
        let revision = view.revision();
        app.dialog = Some(Dialog::SyncPreview(Box::new(view)));
        app.action(Action::SyncConfirm(41, revision));
        assert!(app.sync_import_active());
        assert!(app.loading());
        app.action(Action::SyncConfirm(41, revision)); // no second worker
        app.action(Action::SyncImportDismiss(41)); // pending cannot dismiss
        app.action(Action::New);
        app.action(Action::Save);
        app.action(Action::Cancel);
        app.ime("不应插入".into(), true);
        app.dropped(root.join("other.md"));
        assert!(!app.write_as(&root.join("unexpected.md"), false, false));
        app.show_error("unrelated async error".into());
        app.close(); // cancellation request only
        assert!(app.effects.is_empty());
        assert!(matches!(app.dialog, Some(Dialog::SyncImport)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while app.loading() {
            assert!(std::time::Instant::now() < deadline);
            app.tick();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(app.sync_import_active()); // receipt retained after completion
        app.draw(&cr, 540., 360., false);
        let tree = semantics.update(&app, 1.);
        assert!(!semantics.action(&mut app, request(confirmation, Request::Click)));
        let close = tree
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("关闭"))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(close, Request::Click)));
        assert!(!app.sync_import_active());
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.text, saved);
        assert_eq!(n.editor.revision, rev);
        assert_eq!(fs::read_to_string(&path).unwrap(), "saved");
        assert!(!root.join("unexpected.md").exists());
        assert!(!notebook.join("0001 研究.md").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scoped_sync_preview_is_read_only_and_stale_controls_cannot_cancel_new_session() {
        use crate::notes_scope::NotebookScope;
        use jwm_knowledge::notes_sync::PreviewCounts;
        use std::sync::atomic::Ordering;
        let root = std::env::temp_dir().join(format!(
            "jwm-sync-ui-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("draft.md");
        fs::write(&path, "saved").unwrap();
        let scope = NotebookScope::open(&root).unwrap();
        let mut app = App::new_scoped(scope.clone(), Some(path.clone()), None).unwrap();
        let Document::Notes(notes) = &mut app.document else {
            panic!()
        };
        notes.editor.insert("dirty");
        let draft = notes.editor.text.clone();
        let revision = notes.editor.revision;
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 720, 480).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let mut semantics = Semantics::default();
        app.action(Action::Palette);
        app.ime("ssh".into(), true);
        app.draw(&cr, 720., 480., false);
        let palette = semantics.update(&app, 1.);
        let command = palette
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(super::super::sync_preview::TITLE))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(command, Request::Click)));
        assert!(
            matches!(&app.dialog, Some(Dialog::Picker(picker)) if matches!(picker.mode, super::super::PickerMode::SyncPair))
        );
        app.action(Action::Cancel);
        let (view, sender, token) =
            super::super::sync_preview::SyncPreview::fixture(1, scope.clone());
        app.dialog = Some(Dialog::SyncPreview(Box::new(view)));
        app.draw(&cr, 720., 480., false);
        let tree = semantics.update(&app, 1.);
        let cancel = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("取消"))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(cancel, Request::Click)));
        assert!(token.load(Ordering::Acquire));
        assert!(sender.send(Ok(PreviewCounts::default().into())).is_err());
        let (view, sender, token) = super::super::sync_preview::SyncPreview::fixture(2, scope);
        app.dialog = Some(Dialog::SyncPreview(Box::new(view)));
        app.draw(&cr, 720., 480., false);
        let _ = semantics.update(&app, 1.);
        assert!(!semantics.action(&mut app, request(cancel, Request::Click)));
        assert!(!token.load(Ordering::Acquire));
        sender
            .send(Ok(PreviewCounts {
                identical: 1,
                local_only: 2,
                peer_only: 3,
                different: 4,
                path_conflict: 5,
            }
            .into()))
            .unwrap();
        app.tick();
        app.draw(&cr, 720., 480., false);
        let tree = semantics.update(&app, 1.);
        let modal = &tree.nodes.iter().find(|(id, _)| *id == MODAL).unwrap().1;
        assert_eq!(modal.label(), Some(super::super::sync_preview::TITLE));
        assert!(
            modal
                .description()
                .unwrap()
                .contains("内容差异 4 · 路径冲突 5")
        );
        let Document::Notes(notes) = &app.document else {
            panic!()
        };
        assert_eq!(notes.editor.text, draft);
        assert_eq!(notes.editor.revision, revision);
        assert_eq!(fs::read_to_string(&path).unwrap(), "saved");
        assert!(app.effects.is_empty());
        drop(app);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn citation_pickers_expose_their_distinct_visual_title_to_accesskit() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 720, 480).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let mut semantics = Semantics::default();
        for (query, command, title) in [
            ("video", "插入 Video A–B 片段", "选择已收录的 Video 文件"),
            (
                "picture",
                "插入 Picture 区域引用",
                "选择已收录的 Picture 文件",
            ),
        ] {
            app.action(Action::Palette);
            app.ime(query.into(), true);
            app.draw(&cr, 720., 480., false);
            let palette = semantics.update(&app, 1.);
            let row = palette
                .nodes
                .iter()
                .find(|(_, node)| node.label() == Some(command))
                .unwrap()
                .0;
            assert!(semantics.action(&mut app, request(row, Request::Click)));
            app.draw(&cr, 720., 480., false);
            let tree = semantics.update(&app, 1.);
            assert!(
                matches!(&app.dialog, Some(Dialog::Picker(picker)) if picker.mode.title() == title)
            );
            let modal = tree.nodes.iter().find(|(id, _)| *id == MODAL).unwrap();
            assert_eq!(modal.1.label(), Some(title));
            app.action(Action::Cancel);
        }
    }

    #[test]
    fn line_jump_exposes_invalid_input_and_an_actionable_destination() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = crate::editor::Editor::new("a\n文档".into());
        app.action(Action::GoToLine);
        app.ime("2:4".into(), true);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 720, 480).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 720., 480., false);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        let field = tree.nodes.iter().find(|(id, _)| *id == tree.focus).unwrap();
        assert_eq!(field.1.invalid(), Some(accesskit::Invalid::True));
        assert_eq!(
            field.1.description(),
            Some("列号超出范围，第 2 行最后可用的列号是 3")
        );
        app.active_editor().unwrap().select_all();
        app.ime("２：２".into(), true);
        app.draw(&cr, 720., 480., false);
        let tree = semantics.update(&app, 1.);
        assert!(
            tree.nodes
                .iter()
                .any(|(id, node)| *id == tree.focus && node.invalid().is_none())
        );
        let &(row, _) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("第 2 行 · 第 2 列 · 共 2 行"))
            .unwrap();
        assert!(semantics.action(&mut app, request(row, Request::Click)));
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.cursor, "a\n文".len());
        assert!(!semantics.action(&mut app, request(row, Request::Click)));
    }

    #[test]
    fn palette_field_describes_selection_and_clear_cannot_replay_a_stale_request() {
        let mut app = App::new(true, Vec::new()).unwrap();
        app.action(Action::Palette);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 540, 360).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let mut semantics = Semantics::default();
        app.draw(&cr, 540., 360., false);
        let tree = semantics.update(&app, 1.);
        let (field, node) = tree.nodes.iter().find(|(id, _)| *id == tree.focus).unwrap();
        let description = node.description().unwrap();
        assert!(description.starts_with("1 / ") && description.contains("打开文件 · Ctrl+O"));
        app.ime("unmatchedQuery".into(), true);
        app.draw(&cr, 540., 360., false);
        let empty = semantics.update(&app, 1.);
        assert_eq!(empty.focus, *field);
        assert!(
            empty
                .nodes
                .iter()
                .any(|(id, node)| *id == *field && node.description() == Some("没有匹配的命令"))
        );
        let (id, _) = empty
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("清空输入 (Ctrl+U)"))
            .unwrap();
        assert!(semantics.action(&mut app, request(*id, Request::Click)));
        assert!(app.active_editor().unwrap().text.is_empty());
        assert!(!semantics.action(&mut app, request(*id, Request::Click)));
    }

    #[test]
    fn viewer_palette_exposes_scoped_controls_and_rejects_stale_hits() {
        let mut app = App::new(false, Vec::new()).unwrap();
        app.action(Action::Palette);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        assert!(tree.nodes.iter().any(
            |(_, node)| node.role() == Role::TextInput && node.supports_action(Request::Focus)
        ));
        let stale = semantics
            .palette_controls
            .as_ref()
            .unwrap()
            .2
            .iter()
            .find(|(_, action)| matches!(action, Action::PaletteExecute(..)))
            .unwrap()
            .0;
        app.ime("open".into(), true);
        assert!(!semantics.action(&mut app, request(stale, Request::Click)));
        app.draw(&cr, 960., 680., false);
        semantics.update(&app, 1.);
        let fresh = semantics
            .palette_controls
            .as_ref()
            .unwrap()
            .2
            .iter()
            .find(|(_, action)| matches!(action, Action::PaletteExecute(..)))
            .unwrap()
            .0;
        assert!(semantics.action(&mut app, request(fresh, Request::Click)));
        assert!(matches!(app.dialog, Some(Dialog::Picker(_))));
        assert!(!semantics.action(&mut app, request(fresh, Request::Click)));
    }

    #[test]
    fn outline_exposes_titles_with_distinct_line_numbers() {
        let mut app = App::new(true, Vec::new()).unwrap();
        let Document::Notes(n) = &mut app.document else {
            panic!()
        };
        n.editor = crate::editor::Editor::new("# 相同\n## 相同\n".into());
        app.action(Action::Outline);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 720, 480).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 720., 480., false);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        assert!(
            tree.nodes
                .iter()
                .any(|(id, node)| *id == tree.focus && node.label() == Some("搜索标题"))
        );
        let &(row, _) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("相同 · H2 · 第 2 行"))
            .unwrap();
        assert!(semantics.action(&mut app, request(row, Request::Click)));
        let Document::Notes(n) = &app.document else {
            panic!()
        };
        assert_eq!(n.editor.cursor, "# 相同\n".len());
        assert!(!semantics.action(&mut app, request(row, Request::Click)));
    }

    #[test]
    fn conflict_dialog_exposes_only_live_recovery_actions() {
        let path = std::env::temp_dir().join(format!(
            "jwm-notes-atspi-conflict-{}.md",
            std::process::id()
        ));
        fs::write(&path, "original").unwrap();
        let mut app = App::new(true, vec![path.clone()]).unwrap();
        app.ime("draft ".into(), true);
        fs::write(&path, "outside change").unwrap();
        app.action(Action::Save);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        let (_, ids) = semantics.conflict_controls.unwrap();
        assert_eq!(tree.focus, MODAL);
        assert_eq!(tree.nodes.len(), 5);
        for (id, (label, _)) in ids.iter().zip(&CONFLICT_ACTIONS) {
            let (_, button) = tree.nodes.iter().find(|(node, _)| node == id).unwrap();
            assert_eq!(button.label(), Some(*label));
            assert!(button.supports_action(Request::Click));
        }
        assert!(!semantics.action(&mut app, request(EDITOR, Request::Focus)));
        assert!(semantics.action(&mut app, request(ids[0], Request::Click)));
        let Document::Notes(notes) = &mut app.document else {
            panic!("expected notes");
        };
        notes.managed = true;
        notes.due = Some(std::time::Instant::now());
        assert!(app.tick());
        assert!(!semantics.action(&mut app, request(ids[2], Request::Click)));
        semantics.update(&app, 1.);
        let (_, new_ids) = semantics.conflict_controls.unwrap();
        assert_ne!(new_ids, ids);
        assert!(!semantics.action(&mut app, request(ids[2], Request::Click)));
        assert!(semantics.action(&mut app, request(new_ids[2], Request::Click)));
        assert!(matches!(
            app.effects.as_slice(),
            [super::super::Effect::KeepConflictCopy(revision)] if *revision == app.conflict_revision
        ));
        fs::remove_file(path).unwrap();
    }

    fn request(node: NodeId, action: Request) -> ActionRequest {
        ActionRequest {
            action,
            target_tree: TreeId::ROOT,
            target_node: node,
            data: None,
        }
    }

    #[test]
    fn semantics_focus_actions_and_modal_staleness() {
        let dir = std::env::temp_dir().join(format!("jwm-a11y-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let first = dir.join("first.txt");
        let second = dir.join("second.txt");
        fs::write(&first, "First title\nPRIVATE_FIRST_BODY").unwrap();
        fs::write(&second, "Second title\nPRIVATE_SECOND_BODY").unwrap();
        let mut app = App::new(true, vec![first.clone()]).unwrap();
        if let Document::Notes(notes) = &mut app.document {
            notes.managed = true;
            notes.directory = dir.clone();
            notes.refresh();
        }

        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 960, 680).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        app.draw(&cr, 960., 680., false);
        let mut semantics = Semantics::default();
        let tree = semantics.update(&app, 1.);
        assert_eq!(tree.focus, EDITOR);
        assert!(tree.tree.is_some());
        let second_id = semantics.rows[&second];
        let node = |id| {
            tree.nodes
                .iter()
                .find(|(candidate, _)| *candidate == id)
                .map(|(_, node)| node)
                .unwrap()
        };
        assert_eq!(node(SEARCH).label(), Some("搜索备忘录"));
        assert_eq!(node(second_id).label(), Some("Second title"));
        assert!(node(second_id).supports_action(Request::Click));
        assert_eq!(node(EDITOR).label(), Some("备忘录正文"));
        assert!(node(EDITOR).value().is_none());
        assert!(!node(EDITOR).supports_action(Request::SetValue));
        assert!(tree.nodes.iter().all(|(_, n)| n.value().is_none()
            && n.label().is_none_or(|label| !label.contains("PRIVATE_"))));
        assert!(semantics.update(&app, 1.).nodes.is_empty());

        assert!(semantics.action(&mut app, request(SEARCH, Request::Focus)));
        assert_eq!(semantics.update(&app, 1.).focus, SEARCH);
        if let Document::Notes(notes) = &mut app.document {
            notes.rows.reverse();
            notes.editor.insert("Pending ");
            notes.edited();
        }
        app.draw(&cr, 960., 680., false);
        semantics.update(&app, 1.);
        assert_eq!(semantics.rows[&second], second_id);
        assert!(semantics.action(&mut app, request(second_id, Request::Click)));
        let Document::Notes(notes) = &app.document else {
            panic!("expected note");
        };
        assert_eq!(
            notes.document.as_ref().unwrap().file.path(),
            Some(second.clone())
        );
        assert_eq!(
            fs::read_to_string(&first).unwrap(),
            "Pending First title\nPRIVATE_FIRST_BODY"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while matches!(&app.document, Document::Notes(notes) if notes.search_pending()) {
            assert!(
                std::time::Instant::now() < deadline,
                "result refresh timed out"
            );
            app.poll_search();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        app.draw(&cr, 960., 680., false);
        assert_eq!(semantics.update(&app, 1.).focus, EDITOR);

        // A save conflict must preserve the current unsaved document and not
        // perform any fall-through focus action.
        let first_id = semantics.rows[&first];
        assert!(semantics.action(&mut app, request(SEARCH, Request::Focus)));
        if let Document::Notes(notes) = &mut app.document {
            notes.editor.insert("Unsaved ");
            notes.edited();
        }
        fs::write(&second, "external bytes changed").unwrap();
        assert!(semantics.action(&mut app, request(first_id, Request::Click)));
        assert!(app.focus == Focus::Search);
        let Document::Notes(notes) = &app.document else {
            panic!("expected note");
        };
        assert!(notes.dirty);
        assert_eq!(
            notes.document.as_ref().unwrap().file.path(),
            Some(second.clone())
        );
        assert_eq!(
            fs::read_to_string(&second).unwrap(),
            "external bytes changed"
        );
        assert!(app.dialog.is_some());
        app.action(Action::Cancel);

        app.action(Action::Open);
        assert!(!semantics.action(&mut app, request(second_id, Request::Click)));
        let modal = semantics.update(&app, 1.);
        assert_eq!(modal.nodes.len(), 2);
        assert!(
            modal
                .nodes
                .iter()
                .any(|(id, node)| *id == MODAL && node.role() == Role::Dialog)
        );
        assert!(!semantics.action(&mut app, request(EDITOR, Request::Focus)));
        app.action(Action::Cancel);
        app.draw(&cr, 960., 680., false);
        semantics.update(&app, 1.);
        assert_ne!(semantics.rows[&second], second_id);
        assert!(!semantics.action(&mut app, request(second_id, Request::Click)));

        assert!(semantics.action(&mut app, request(SEARCH, Request::Focus)));
        app.ime("No results".into(), true);
        let old_first = semantics.rows[&first];
        assert!(!semantics.action(&mut app, request(old_first, Request::Click)));
        app.draw(&cr, 960., 680., false);
        semantics.update(&app, 1.);
        assert!(semantics.rows.is_empty());
        assert!(!semantics.action(&mut app, request(EDITOR, Request::SetValue)));
        fs::remove_dir_all(dir).unwrap();
    }
}
