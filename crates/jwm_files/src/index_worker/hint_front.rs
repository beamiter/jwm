//! Opt-in catalogue route; normal builds use the staged SQL worker.
use super::{ExpansionGate, IndexScope, OPTIONS, Published, Request, SearchCursor, SearchPage};
use jwm_file_core::{
    FileIdentity, FileKind, ListError,
    watched_name_catalogue::{WatchedNameCatalogue, WatchedNameError},
};
use jwm_file_index::{IndexError, SearchKind, SearchOrder};
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path, sync::Mutex};

pub(super) struct Front {
    enabled: bool,
    probe: Option<Resident>,
}
// Field order drops the catalogue (and its watches) before releasing a slot.
struct Resident {
    probe: WatchedNameCatalogue,
    _slot: super::hint_budget::Permit<'static>,
}
impl std::ops::Deref for Resident {
    type Target = WatchedNameCatalogue;
    fn deref(&self) -> &Self::Target {
        &self.probe
    }
}
impl std::ops::DerefMut for Resident {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.probe
    }
}

impl Front {
    pub(super) fn new() -> Self {
        Self {
            enabled: std::env::var_os("JWM_FILES_WATCHED_SEARCH").is_some_and(|v| v == "1"),
            probe: None,
        }
    }
    fn publish(state: &Mutex<Published>, scope: Option<IndexScope>) {
        *state.lock().unwrap_or_else(|e| e.into_inner()) = Published {
            scope,
            ..Published::default()
        };
    }
    fn retire(&mut self, state: &Mutex<Published>) {
        Self::publish(state, None);
        // Close old watch ownership before a full traversal may begin.
        self.probe = None;
        self.enabled = false;
    }
    pub(super) fn maintain(&mut self, state: &Mutex<Published>) {
        if self.probe.as_mut().is_some_and(|p| p.check_live().is_err()) {
            self.retire(state);
        }
    }
    pub(super) fn forward(
        &mut self,
        root: &Path,
        id: FileIdentity,
        hidden: bool,
        activity: &ExpansionGate,
        state: &Mutex<Published>,
        request: Request,
    ) -> Option<Request> {
        if !self.enabled {
            return Some(request);
        }
        match request {
            Request::Prepare {
                force,
                cancel,
                reply,
            } => {
                if let Err(e) = cancel.check() {
                    let _ = reply.send(Err(IndexError::Walk(e)));
                    return None;
                }
                if force {
                    self.retire(state);
                    return Some(Request::Prepare {
                        force,
                        cancel,
                        reply,
                    });
                }
                if self.probe.is_none() {
                    let Some(slot) = super::hint_budget::LIVE_CATALOGUES.try_acquire() else {
                        self.retire(state);
                        return Some(Request::Prepare {
                            force,
                            cancel,
                            reply,
                        });
                    };
                    let Some(shared) = activity.arm_hint_prepare() else {
                        let _ = reply.send(Err(IndexError::Walk(ListError::Cancelled)));
                        return None;
                    };
                    let held = root.to_owned();
                    let build = WatchedNameCatalogue::build(
                        root,
                        id,
                        jwm_file_core::WalkOptions {
                            show_hidden: hidden,
                            ..OPTIONS
                        },
                        &shared,
                        move || super::cache::hint_mount_snapshot(&held),
                    );
                    activity.finish_hint_prepare();
                    match build {
                        Ok(probe) if shared.check().is_ok() => {
                            self.probe = Some(Resident { probe, _slot: slot })
                        }
                        Ok(_) | Err(WatchedNameError::Cancelled) => {
                            let _ = reply.send(Err(IndexError::Walk(ListError::Cancelled)));
                            return None;
                        }
                        Err(_) => {
                            self.retire(state);
                            return Some(Request::Prepare {
                                force,
                                cancel,
                                reply,
                            });
                        }
                    }
                }
                let p = self.probe.as_mut().expect("prepared catalogue");
                if p.check_live().is_err() {
                    self.retire(state);
                    return Some(Request::Prepare {
                        force,
                        cancel,
                        reply,
                    });
                }
                Self::publish(state, Some(IndexScope::Hint(p.generation())));
                let _ = reply.send(
                    cancel
                        .check()
                        .map(|_| p.summary())
                        .map_err(IndexError::Walk),
                );
                None
            }
            Request::Query {
                literal,
                after,
                order,
                kind,
                cancel,
                reply,
            } => {
                let Some(p) = self.probe.as_mut() else {
                    self.retire(state);
                    return Some(Request::Query {
                        literal,
                        after,
                        order,
                        kind,
                        cancel,
                        reply,
                    });
                };
                let cursor = match after.as_ref().map(SearchCursor::hint).transpose() {
                    Ok(cursor) => cursor,
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        return None;
                    }
                };
                let kind_hint = match kind {
                    SearchKind::Any => None,
                    SearchKind::Regular => Some(FileKind::Regular),
                    SearchKind::Directory => Some(FileKind::Directory),
                };
                match p.query_page(
                    &literal,
                    kind_hint,
                    order == SearchOrder::Relevance,
                    cursor,
                    &cancel,
                ) {
                    Ok(page) => {
                        eprintln!("[watched-name-search] page backend=hint");
                        let _ = reply.send(Ok(SearchPage::from_hint(p.generation(), page)));
                        None
                    }
                    Err(WatchedNameError::Cancelled) => {
                        let _ = reply.send(Err(IndexError::Walk(ListError::Cancelled)));
                        None
                    }
                    Err(_) if after.is_some() => {
                        if p.check_live().is_err() {
                            self.retire(state);
                        }
                        let _ = reply.send(Err(IndexError::StaleScope));
                        None
                    }
                    Err(_) => {
                        self.retire(state);
                        Some(Request::Query {
                            literal,
                            after,
                            order,
                            kind,
                            cancel,
                            reply,
                        })
                    }
                }
            }
            Request::Reveal {
                raw,
                shown_scope,
                expected,
                cancel,
                reply,
            } => {
                let result = match (self.probe.as_mut(), shown_scope, expected) {
                    (Some(p), IndexScope::Hint(owner), Some(item)) if owner == p.generation() => {
                        match item.reveal_kind() {
                            Some(kind) => p
                                .validate_member(
                                    Path::new(OsStr::from_bytes(&raw)),
                                    item.parent_identity,
                                    item.identity,
                                    kind,
                                    &cancel,
                                )
                                .map(|_| Some(item))
                                .map_err(|e| match e {
                                    WatchedNameError::Cancelled => {
                                        IndexError::Walk(ListError::Cancelled)
                                    }
                                    _ => IndexError::StaleScope,
                                }),
                            None => Ok(None),
                        }
                    }
                    _ => Err(IndexError::StaleScope),
                };
                let _ = reply.send(result);
                None
            }
        }
    }
}
