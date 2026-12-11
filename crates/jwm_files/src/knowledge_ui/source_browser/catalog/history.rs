//! Streaming metadata traversal independent of the retained browse inventory.
use super::*;
use std::time::Instant;

const DEPTH: usize = 8;
const MAX_TIME: Duration = Duration::from_secs(90);

#[derive(Default)]
pub(in crate::knowledge_ui) struct HistoryOutcome {
    pub(in crate::knowledge_ui) visited: usize,
    pub(in crate::knowledge_ui) truncated: bool,
    pub(in crate::knowledge_ui) git_partial: bool,
    pub(in crate::knowledge_ui) timed_out: bool,
    /// Emissions are provisional until this final root continuity check passes.
    pub(in crate::knowledge_ui) invalid_roots: Vec<PathBuf>,
}

/// Call on a worker. Visitors receive every verified eligible asset, not a
/// retained recent-file prefix. Discard emissions from `invalid_roots`; opening
/// a result still requires the original SourceFile witnesses to be rechecked.
pub(in crate::knowledge_ui) fn visit_history(
    roots: &[Root],
    collected: &[(PathBuf, String)],
    cancel: &Cancellation,
    mut emit: impl FnMut(SourceFile),
) -> Result<HistoryOutcome, ()> {
    let collected: HashMap<_, _> = collected.iter().map(|(p, id)| (p, id)).collect();
    let mut outcome = HistoryOutcome::default();
    for root in roots {
        cancel.check().map_err(|_| ())?;
        let Ok(identity) = local_source::root_identity(&root.path) else {
            outcome.invalid_roots.push(root.path.clone());
            outcome.truncated = true;
            continue;
        };
        if identity.key_bytes().as_slice() != root.identity {
            outcome.invalid_roots.push(root.path.clone());
            outcome.truncated = true;
            continue;
        }
        let root_identity = FileIdentity {
            device: identity.device,
            inode: identity.inode,
        };
        let mut seen = HashSet::new();
        let mut git = Classifier::new(&root.path, cancel);
        let started = Instant::now();
        let walking = Cancellation::default();
        let mut timed_out = false;
        let result = visit_local_index(
            &root.path,
            root_identity,
            jwm_file_core::WalkOptions {
                depth: DEPTH,
                ..RESEARCH_WALK_OPTIONS
            },
            &walking,
            |entry| {
                if cancel.check().is_err() {
                    walking.cancel();
                    return;
                }
                if started.elapsed() >= MAX_TIME {
                    timed_out = true;
                    walking.cancel();
                    return;
                }
                if entry.kind == FileKind::Directory {
                    git.inspect(&root.path.join(entry.relative), &walking);
                    return;
                }
                if entry.kind != FileKind::Regular {
                    return;
                }
                let full = root.path.join(entry.relative);
                let tracked = git.contains(&full);
                if entry
                    .relative
                    .parent()
                    .into_iter()
                    .flat_map(Path::components)
                    .any(|part| GENERATED_DIRS.iter().any(|name| part.as_os_str() == *name))
                    && !tracked
                {
                    return;
                }
                let Some(category) =
                    FileCategory::of_path(entry.relative).or(tracked.then_some(FileCategory::Code))
                else {
                    return;
                };
                if !seen.insert(full.clone()) {
                    return;
                }
                if let Some(file) = observe_file(
                    root,
                    root_identity,
                    entry.relative,
                    entry.parent_identity,
                    entry.identity,
                    Classification {
                        category,
                        git_tracked: tracked,
                        collected_id: collected.get(&full).map(|id| (*id).clone()),
                    },
                    &walking,
                ) {
                    outcome.visited += 1;
                    emit(file);
                } else {
                    outcome.truncated = true;
                }
            },
        );
        cancel.check().map_err(|_| ())?;
        outcome.git_partial |= git.incomplete;
        outcome.truncated |= result.as_ref().map_or(true, |s| s.incomplete_within_depth);
        // Tracked files in hidden/generated paths are intentionally absent from
        // the ordinary walker, but use the same confined parent and leaf checks.
        if !timed_out {
            for full in git.paths_within(&root.path) {
                cancel.check().map_err(|_| ())?;
                if started.elapsed() >= MAX_TIME {
                    timed_out = true;
                    break;
                }
                if seen.contains(&full) {
                    continue;
                }
                let Ok(relative) = full.strip_prefix(&root.path) else {
                    continue;
                };
                if relative.components().count() > DEPTH + 1 {
                    continue;
                }
                let Some(parent) = relative.parent() else {
                    continue;
                };
                let parent_path = if parent.as_os_str().is_empty() {
                    root.path.clone()
                } else {
                    root.path.join(parent)
                };
                let Ok(directory) = local_source::root_identity(&parent_path) else {
                    outcome.truncated = true;
                    continue;
                };
                let parent_identity = FileIdentity {
                    device: directory.device,
                    inode: directory.inode,
                };
                let Some(name) = relative.file_name() else {
                    continue;
                };
                let key = jwm_file_core::IndexChildKey {
                    directory: parent.into(),
                    directory_identity: parent_identity,
                    name: name.into(),
                };
                let item = match jwm_file_core::observe_index_child(
                    &root.path,
                    root_identity,
                    &key,
                    cancel,
                ) {
                    Ok(jwm_file_core::IndexChildState::Present {
                        kind: FileKind::Regular,
                        identity,
                    }) => identity,
                    // Deleted tracked files and non-regular entries have a known
                    // ineligible current state, rather than unknown coverage.
                    Ok(_) => continue,
                    Err(_) => {
                        outcome.truncated = true;
                        continue;
                    }
                };
                let category = FileCategory::of_path(relative).unwrap_or(FileCategory::Code);
                if let Some(file) = observe_file(
                    root,
                    root_identity,
                    relative,
                    parent_identity,
                    item,
                    Classification {
                        category,
                        git_tracked: true,
                        collected_id: collected.get(&full).map(|id| (*id).clone()),
                    },
                    cancel,
                ) {
                    seen.insert(full);
                    outcome.visited += 1;
                    emit(file);
                } else {
                    outcome.truncated = true;
                }
            }
        }
        outcome.timed_out |= timed_out;
        outcome.truncated |= timed_out;
        if local_source::root_identity(&root.path).ok() != Some(identity) {
            outcome.invalid_roots.push(root.path.clone());
            outcome.truncated = true;
        }
    }
    cancel.check().map_err(|_| ())?;
    Ok(outcome)
}
