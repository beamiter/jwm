use crate::{listing_preview::ScrollOffsets, selection::SavedSelection};
use jwm_file_core::{
    DirectoryHandle, DirectoryOrder, FileIdentity, FileKind, ListedDirectory, ObservedDirectory,
    ObservedListedDirectory,
};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::{rc::Rc, sync::Arc};

const MAX_VISITS: usize = 128;

#[derive(Clone)]
pub(crate) struct ViewState {
    pub parent: FileIdentity,
    pub selection: SavedSelection,
    pub offsets: ScrollOffsets,
    pub order: DirectoryOrder,
}

#[derive(Clone)]
pub(crate) struct PublishedEntry {
    pub(crate) name: OsString,
    pub(crate) identity: FileIdentity,
    pub(crate) kind: FileKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocateKind {
    Copies,
    Moves,
    Renames,
    Restores,
}

pub(crate) type LocationFeedback = Rc<dyn Fn(Result<(), &'static str>)>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TabRevealDirectory {
    Visited(ObservedDirectory),
    Deferred(ObservedListedDirectory),
}

impl TabRevealDirectory {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Visited(directory) => &directory.path,
            Self::Deferred(directory) => directory.path(),
        }
    }

    pub(crate) fn matches(&self, tab: &crate::tabs::Tab) -> bool {
        tab.path == self.path()
            && match self {
                Self::Visited(directory) => {
                    tab.first_open.is_none() && tab.observed_directory.as_ref() == Some(directory)
                }
                Self::Deferred(directory) => tab.first_open.as_ref() == Some(directory),
            }
    }
}

#[derive(Clone)]
pub(crate) enum Destination {
    Visit(PathBuf),
    Parent {
        path: PathBuf,
        child: OsString,
        identity: FileIdentity,
    },
    History {
        index: usize,
        path: PathBuf,
    },
    Observed(ObservedDirectory),
    ObservedOutputs {
        directory: ObservedDirectory,
        entries: Vec<PublishedEntry>,
        kind: LocateKind,
        feedback: Option<LocationFeedback>,
    },
    Refresh {
        path: PathBuf,
        parent: Arc<DirectoryHandle>,
    },
    RefreshReveal {
        path: PathBuf,
        parent: Arc<DirectoryHandle>,
        name: OsString,
    },
    VisitReveal {
        path: PathBuf,
        name: OsString,
    },
    NewTab {
        directory: ListedDirectory,
        origin: crate::tabs::TabId,
        selection: gtk4::Bitset,
    },
    NewTabs {
        first: ObservedListedDirectory,
        following: Vec<ObservedListedDirectory>,
        origin: crate::tabs::TabId,
        selection: gtk4::Bitset,
        selection_epoch: u64,
    },
    FirstOpen(ObservedListedDirectory),
    RevealTab {
        directory: TabRevealDirectory,
        tab: crate::tabs::TabId,
        origin: crate::tabs::TabId,
        selection_epoch: u64,
        show_hidden: bool,
        startup: String,
    },
    IndexedRevealTab {
        path: PathBuf,
        origin: crate::tabs::TabId,
        selection_epoch: u64,
        show_hidden: bool,
    },
}

impl Destination {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Visit(path)
            | Self::Parent { path, .. }
            | Self::History { path, .. }
            | Self::Refresh { path, .. }
            | Self::RefreshReveal { path, .. }
            | Self::VisitReveal { path, .. }
            | Self::IndexedRevealTab { path, .. } => path,
            Self::Observed(directory) | Self::ObservedOutputs { directory, .. } => &directory.path,
            Self::NewTab { directory, .. } => &directory.path,
            Self::NewTabs { first, .. } => first.path(),
            Self::FirstOpen(directory) => directory.path(),
            Self::RevealTab { directory, .. } => directory.path(),
        }
    }

    pub(crate) fn includes_hidden_outputs(&self) -> bool {
        match self {
            Self::RevealTab { show_hidden, .. } | Self::IndexedRevealTab { show_hidden, .. } => {
                *show_hidden
            }
            Self::ObservedOutputs { entries, .. } => entries
                .iter()
                .any(|entry| entry.name.as_encoded_bytes().first() == Some(&b'.')),
            Self::RefreshReveal { name, .. } | Self::VisitReveal { name, .. } => {
                name.as_encoded_bytes().first() == Some(&b'.')
            }
            _ => false,
        }
    }

    pub(crate) fn location_feedback(&self) -> Option<LocationFeedback> {
        match self {
            Self::ObservedOutputs { feedback, .. } => feedback.clone(),
            _ => None,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Navigation {
    visits: Vec<Visit>,
    selected: Option<usize>,
    revision: u64,
}

#[derive(Clone)]
struct Visit {
    path: PathBuf,
    view: Option<ViewState>,
}

impl Navigation {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn visits(&self) -> impl ExactSizeIterator<Item = (usize, &Path, bool)> {
        self.visits
            .iter()
            .enumerate()
            .map(|(index, visit)| (index, visit.path.as_path(), self.selected == Some(index)))
    }

    pub(crate) fn history_destination(&self, index: usize) -> Option<Destination> {
        if self.selected == Some(index) {
            return None;
        }
        self.at(index)
    }

    pub(crate) fn remember_view(&mut self, view: ViewState) {
        if let Some(selected) = self.selected {
            self.visits[selected].view = Some(view);
        }
    }

    pub(crate) fn current_view(&self) -> Option<&ViewState> {
        self.visits.get(self.selected?)?.view.as_ref()
    }

    pub(crate) fn back(&self) -> Option<Destination> {
        self.at(self.selected?.checked_sub(1)?)
    }

    pub(crate) fn forward(&self) -> Option<Destination> {
        self.at(self.selected?.checked_add(1)?)
    }

    fn at(&self, index: usize) -> Option<Destination> {
        Some(Destination::History {
            index,
            path: self.visits.get(index)?.path.clone(),
        })
    }

    /// Failed or superseded attempts never call accept.
    pub(crate) fn accept(&mut self, destination: Destination) -> bool {
        match destination {
            Destination::NewTab { .. }
            | Destination::NewTabs { .. }
            | Destination::RevealTab { .. }
            | Destination::IndexedRevealTab { .. } => return false,
            Destination::FirstOpen(directory) => {
                return self.accept(Destination::Visit(directory.path().to_path_buf()));
            }
            Destination::History { index, path } => {
                if self
                    .visits
                    .get(index)
                    .is_none_or(|visit| visit.path != path)
                {
                    return false;
                }
                if self.selected != Some(index) {
                    self.selected = Some(index);
                    self.revision = self.revision.wrapping_add(1);
                }
            }
            Destination::Visit(path)
            | Destination::Parent { path, .. }
            | Destination::Observed(ObservedDirectory { path, .. })
            | Destination::ObservedOutputs {
                directory: ObservedDirectory { path, .. },
                ..
            }
            | Destination::Refresh { path, .. }
            | Destination::RefreshReveal { path, .. }
            | Destination::VisitReveal { path, .. } => {
                if let Some(selected) = self.selected {
                    if self.visits[selected].path == path {
                        return true;
                    }
                    self.visits.truncate(selected + 1);
                }
                if self.visits.len() == MAX_VISITS {
                    self.visits.remove(0);
                }
                self.visits.push(Visit { path, view: None });
                self.selected = Some(self.visits.len() - 1);
                self.revision = self.revision.wrapping_add(1);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn visit(history: &mut Navigation, path: &str) {
        assert!(history.accept(Destination::Visit(path.into())));
    }

    #[test]
    fn history_api_distinguishes_duplicate_occurrences_and_stable_refresh() {
        let mut history = Navigation::default();
        assert_eq!(history.revision(), 0);
        assert_eq!(history.visits().len(), 0);
        visit(&mut history, "alpha");
        visit(&mut history, "beta");
        visit(&mut history, "alpha");
        let rows: Vec<_> = history.visits().collect();
        assert_eq!(
            rows,
            vec![
                (0, Path::new("alpha"), false),
                (1, Path::new("beta"), false),
                (2, Path::new("alpha"), true)
            ]
        );
        assert!(history.history_destination(2).is_none());
        assert!(history.history_destination(3).is_none());
        let before = history.revision();
        assert!(history.accept(history.history_destination(0).unwrap()));
        assert_eq!(history.revision(), before.wrapping_add(1));
        let before = history.revision();
        visit(&mut history, "alpha");
        assert_eq!(history.revision(), before);
        assert!(history.accept(Destination::History {
            index: 0,
            path: "alpha".into()
        }));
        assert_eq!(history.revision(), before);
        assert!(!history.accept(Destination::History {
            index: 0,
            path: "wrong".into()
        }));
        assert_eq!(history.revision(), before);
        assert!(history.forward().is_some());
    }

    #[test]
    fn history_revision_detects_slot_aba_and_eviction() {
        let mut history = Navigation::default();
        visit(&mut history, "alpha");
        visit(&mut history, "beta");
        let original = history.revision();
        let original_target = history.history_destination(0).unwrap();
        assert!(history.accept(original_target));
        visit(&mut history, "gamma");
        assert!(history.accept(history.back().unwrap()));
        visit(&mut history, "beta");
        // The old slot and path exist again, but menu revision is stale.
        assert_eq!(history.visits().nth(1).unwrap().1, Path::new("beta"));
        assert_ne!(history.revision(), original);
        for n in 0..MAX_VISITS {
            visit(&mut history, &format!("new-{n}"));
        }
        assert_eq!(history.visits().len(), MAX_VISITS);
        assert_eq!(history.visits().next().unwrap().1, Path::new("new-0"));
        let revision = history.revision();
        history.revision = u64::MAX;
        visit(&mut history, "wrapped");
        assert_eq!(history.revision(), 0);
        assert_ne!(revision, history.revision());
    }

    #[test]
    fn parent_hint_keeps_visit_history_semantics() {
        let mut history = Navigation::default();
        visit(&mut history, "/parent/child");
        let parent = Destination::Parent {
            path: "/parent".into(),
            child: "child".into(),
            identity: FileIdentity {
                device: 1,
                inode: 2,
            },
        };
        assert_eq!(parent.path(), Path::new("/parent"));
        assert!(history.accept(parent));
        let back = history.back().unwrap();
        assert_eq!(back.path(), Path::new("/parent/child"));
        assert!(history.accept(back));
        let forward = history.forward().unwrap();
        assert_eq!(forward.path(), Path::new("/parent"));
        assert!(history.accept(forward));
    }

    #[test]
    fn back_forward_only_changes_on_success_and_refresh_keeps_the_forward_branch() {
        let mut history = Navigation::default();
        visit(&mut history, "alpha");
        visit(&mut history, "beta");
        let back = history.back().unwrap();
        assert_eq!(back.path(), Path::new("alpha"));
        assert!(history.forward().is_none());
        assert!(history.accept(back));
        visit(&mut history, "alpha");
        assert_eq!(history.forward().unwrap().path(), Path::new("beta"));
        visit(&mut history, "gamma");
        assert!(history.forward().is_none());
        assert_eq!(history.back().unwrap().path(), Path::new("alpha"));
    }

    #[test]
    fn stale_history_target_does_not_move_the_cursor() {
        let mut history = Navigation::default();
        visit(&mut history, "alpha");
        visit(&mut history, "beta");
        assert!(history.accept(history.back().unwrap()));
        let stale = history.forward().unwrap();
        visit(&mut history, "gamma");
        assert!(!history.accept(stale));
        assert_eq!(history.back().unwrap().path(), Path::new("alpha"));
    }

    #[test]
    fn history_is_bounded_and_keeps_the_most_recent_visits() {
        let mut history = Navigation::default();
        for n in 0..MAX_VISITS + 5 {
            visit(&mut history, &n.to_string());
        }
        assert_eq!(history.visits.len(), MAX_VISITS);
        assert_eq!(history.visits[0].path, Path::new("5"));
        assert!(history.forward().is_none());
    }

    #[test]
    fn each_visit_keeps_its_view_until_the_forward_branch_is_replaced() {
        let view = |inode| ViewState {
            parent: FileIdentity { device: 1, inode },
            selection: SavedSelection::default(),
            offsets: ScrollOffsets::default(),
            order: DirectoryOrder::ModifiedDescending,
        };
        let mut history = Navigation::default();
        history.remember_view(view(99));
        assert!(history.current_view().is_none());
        visit(&mut history, "alpha");
        history.remember_view(view(1));
        visit(&mut history, "beta");
        assert!(history.current_view().is_none());
        history.remember_view(view(2));
        let back = history.back().unwrap();
        assert_eq!(history.current_view().unwrap().parent.inode, 2);
        assert!(history.accept(back));
        assert_eq!(history.current_view().unwrap().parent.inode, 1);
        assert_eq!(
            history.current_view().unwrap().order,
            DirectoryOrder::ModifiedDescending
        );
        visit(&mut history, "alpha");
        assert!(history.forward().is_some());
        assert_eq!(history.current_view().unwrap().parent.inode, 1);
        assert!(history.accept(history.forward().unwrap()));
        assert_eq!(history.current_view().unwrap().parent.inode, 2);
        assert!(history.accept(history.back().unwrap()));
        visit(&mut history, "gamma");
        assert!(history.current_view().is_none());
        assert!(history.forward().is_none());
        assert!(history.accept(history.back().unwrap()));
        assert_eq!(history.current_view().unwrap().parent.inode, 1);
    }
}
