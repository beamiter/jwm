//! Semantic navigation for the Notes and Viewer windows and their dialogs.
use super::{
    Action, App, CONFLICT_ACTIONS, CONFLICT_DESCRIPTION, CONFLICT_TITLE, Dialog, Document, Focus,
};
use accesskit::{Action as Request, ActionRequest, Node, NodeId, Role, Tree, TreeId, TreeUpdate};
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
    }

    pub(crate) fn update(&mut self, app: &App, scale: f64) -> TreeUpdate {
        let mut root = named(
            Role::Window,
            if matches!(app.document, Document::Notes(_)) {
                "JWM Notes"
            } else {
                "JWM Image Viewer"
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
        if matches!(
            &app.dialog,
            Some(Dialog::SyncPreview(_) | Dialog::SyncImport)
        ) {
            let current = app.sync_dialog_controls();
            self.sync_controls
                .retain(|(action, _)| current.iter().any(|(_, item)| item == action));
        } else {
            self.sync_controls.clear();
        }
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
                Some(Dialog::SyncPreview(_) | Dialog::SyncImport)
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
                    _ => unreachable!(),
                }
                let mut ids = Vec::new();
                for (index, (label, action)) in app.sync_dialog_controls().into_iter().enumerate() {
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
                        self.sync_controls.push((action, id));
                        id
                    };
                    let mut node = named(Role::Button, &label);
                    node.add_action(Request::Click);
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
        if self.previous.is_none() || request.target_tree != TreeId::ROOT || request.data.is_some()
        {
            return false;
        }
        if let Some(query) = query_dialog(app) {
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
            Some(Dialog::SyncPreview(_) | Dialog::SyncImport)
        ) {
            let Some((action, _)) = self
                .sync_controls
                .iter()
                .find(|(_, id)| *id == request.target_node)
            else {
                return false;
            };
            if request.action != Request::Click
                || !app
                    .sync_dialog_controls()
                    .iter()
                    .any(|(_, current)| current == action)
                || !app.hits.iter().any(|hit| hit.action == *action)
            {
                return false;
            }
            app.action(action.clone());
            return true;
        }
        if app.dialog.is_some() {
            if !app.conflict_is_current() {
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
