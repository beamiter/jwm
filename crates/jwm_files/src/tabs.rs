//! Independent tab records; one shared view reloads the newly active tab.
use crate::{
    find_in_folder, knowledge_ui,
    navigation::Navigation,
    remote_location::{RemoteLocation, RemoteTab},
    saved_session::{SavedTabs, remote_token},
};
use std::path::{Path, PathBuf};

const LIMIT: usize = crate::saved_session::MAX_TABS;
const CLOSED_LIMIT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TabId(u64);

impl TabId {
    pub(super) fn action_parameter(self) -> u64 {
        self.0
    }

    pub(super) fn from_action_parameter(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Clone)]
pub(super) struct Tab {
    pub(super) pinned: bool,
    pub(super) path: PathBuf,
    pub(super) navigation: Navigation,
    pub(super) first_open: Option<jwm_file_core::ObservedListedDirectory>,
    pub(super) observed_directory: Option<jwm_file_core::ObservedDirectory>,
    pub(super) finder: find_in_folder::TabState,
    pub(super) knowledge: knowledge_ui::TabState,
    // Remote tabs have their own location and never supply a native path or handle.
    pub(super) remote: Option<RemoteTab>,
}

impl Tab {
    fn new(path: PathBuf) -> Self {
        Self {
            pinned: false,
            path,
            navigation: Navigation::default(),
            first_open: None,
            observed_directory: None,
            finder: find_in_folder::TabState::default(),
            knowledge: knowledge_ui::TabState::default(),
            remote: None,
        }
    }

    fn new_remote(location: RemoteLocation) -> Self {
        Self {
            remote: Some(RemoteTab::new(location)),
            ..Self::new(PathBuf::new())
        }
    }

    fn session_token(&self) -> PathBuf {
        self.remote.as_ref().map_or_else(
            || self.path.clone(),
            |remote| remote.location().uri().into(),
        )
    }
}

pub(super) struct Tabs {
    records: Vec<(TabId, Tab)>,
    closed: Vec<ClosedTab>,
    active: usize,
    next_id: u64,
}

struct ClosedTab {
    id: TabId,
    position: usize,
    tab: Tab,
}

impl Tabs {
    pub(super) fn from_tab(tab: Tab) -> Self {
        Self {
            records: vec![(TabId(1), tab)],
            closed: Vec::new(),
            active: 0,
            next_id: 2,
        }
    }

    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            records: vec![(TabId(1), Tab::new(path))],
            closed: Vec::new(),
            active: 0,
            next_id: 2,
        }
    }

    pub(super) fn snapshot(&self) -> SavedTabs {
        SavedTabs {
            paths: self
                .records
                .iter()
                .map(|(_, tab)| tab.session_token())
                .collect(),
            active: self.active,
            pinned: self.pinned_count(),
        }
    }

    pub(super) fn from_saved(saved: SavedTabs) -> Option<Self> {
        if saved.paths.is_empty()
            || saved.paths.len() > LIMIT
            || saved.active >= saved.paths.len()
            || saved.pinned > saved.paths.len()
        {
            return None;
        }
        let records: Vec<_> = saved
            .paths
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                let mut tab = remote_token(&path).map_or_else(|| Tab::new(path), Tab::new_remote);
                tab.pinned = index < saved.pinned;
                (TabId(index as u64 + 1), tab)
            })
            .collect();
        Some(Self {
            next_id: records.len() as u64 + 1,
            records,
            active: saved.active,
            closed: Vec::new(),
        })
    }

    pub(super) fn active_id(&self) -> TabId {
        self.records[self.active].0
    }

    pub(super) fn active(&self) -> &Tab {
        &self.records[self.active].1
    }

    pub(super) fn active_mut(&mut self) -> &mut Tab {
        &mut self.records[self.active].1
    }

    pub(super) fn tab(&self, id: TabId) -> Option<&Tab> {
        self.index_of(id).map(|index| &self.records[index].1)
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = (TabId, &Path)> {
        self.records
            .iter()
            .map(|(id, tab)| (*id, tab.path.as_path()))
    }

    pub(super) fn new_next(&mut self) -> bool {
        if let Some(remote) = &self.active().remote {
            return self.new_next_remote(remote.location().clone());
        }
        self.new_next_at(self.active().path.clone())
    }

    pub(super) fn new_next_at(&mut self, path: PathBuf) -> bool {
        self.insert_next(Tab::new(path))
    }

    pub(super) fn new_remote(location: RemoteLocation) -> Self {
        Self::from_tab(Tab::new_remote(location))
    }

    pub(super) fn new_next_remote(&mut self, location: RemoteLocation) -> bool {
        self.insert_next(Tab::new_remote(location))
    }

    fn insert_next(&mut self, tab: Tab) -> bool {
        let Some(id) = self.claim_id() else {
            return false;
        };
        self.active = (self.active + 1).max(self.pinned_count());
        self.records.insert(self.active, (id, tab));
        true
    }

    pub(super) fn duplicate_after(&mut self, id: TabId) -> bool {
        let Some(source) = self.index_of(id) else {
            return false;
        };
        if !self.can_open_tabs(1) {
            return false;
        }
        let mut tab = self.records[source].1.clone();
        tab.pinned = false;
        let Some(id) = self.claim_id() else {
            return false;
        };
        self.active = (source + 1).max(self.pinned_count());
        self.records.insert(self.active, (id, tab));
        true
    }

    pub(super) fn is_full(&self) -> bool {
        self.records.len() >= LIMIT
    }

    pub(super) fn can_open_tabs(&self, count: usize) -> bool {
        count != 0
            && self
                .records
                .len()
                .checked_add(count)
                .is_some_and(|total| total <= LIMIT)
            && u64::try_from(count)
                .ok()
                .and_then(|count| self.next_id.checked_add(count))
                .is_some()
    }

    /// Insert a preflighted group in its original order. Reserve all capacity
    /// and IDs before touching the source tab or any existing tab record.
    pub(super) fn insert_verified_block(
        &mut self,
        first_path: PathBuf,
        following: Vec<jwm_file_core::ObservedListedDirectory>,
    ) -> bool {
        let Some(count) = following.len().checked_add(1) else {
            return false;
        };
        if !self.can_open_tabs(count) {
            return false;
        }
        let next_id = self.next_id + count as u64;
        let mut records = Vec::with_capacity(count);
        records.push((TabId(self.next_id), Tab::new(first_path)));
        for (index, guarded) in following.into_iter().enumerate() {
            let mut tab = Tab::new(guarded.path().to_path_buf());
            tab.first_open = Some(guarded);
            records.push((TabId(self.next_id + index as u64 + 1), tab));
        }
        let first = (self.active + 1).max(self.pinned_count());
        self.records.splice(first..first, records);
        self.next_id = next_id;
        self.active = first;
        true
    }

    fn claim_id(&mut self) -> Option<TabId> {
        if self.is_full() {
            return None;
        }
        let id = TabId(self.next_id);
        self.next_id = self.next_id.checked_add(1)?;
        Some(id)
    }

    pub(super) fn closed_tabs(&self) -> impl ExactSizeIterator<Item = (TabId, &Path)> {
        self.closed
            .iter()
            .rev()
            .map(|closed| (closed.id, closed.tab.path.as_path()))
    }

    pub(super) fn closed_remote(&self, id: TabId) -> Option<&RemoteLocation> {
        self.closed
            .iter()
            .find(|closed| closed.id == id)?
            .tab
            .remote
            .as_ref()
            .map(RemoteTab::location)
    }

    pub(super) fn reopen_latest(&mut self) -> bool {
        let Some(id) = self.closed_tabs().next().map(|(id, _)| id) else {
            return false;
        };
        self.reopen_closed(id)
    }

    pub(super) fn reopen_closed(&mut self, id: TabId) -> bool {
        let Some(index) = self.closed.iter().position(|closed| closed.id == id) else {
            return false;
        };
        if !self.can_open_tabs(1) {
            return false;
        }
        let Some(new_id) = self.claim_id() else {
            return false;
        };
        let ClosedTab {
            position, mut tab, ..
        } = self.closed.remove(index);
        tab.pinned = false;
        self.active = position.max(self.pinned_count()).min(self.records.len());
        // The original closed identity must never become a live identity again.
        self.records.insert(self.active, (new_id, tab));
        true
    }

    pub(super) fn pinned_count(&self) -> usize {
        self.records
            .iter()
            .take_while(|(_, tab)| tab.pinned)
            .count()
    }

    pub(super) fn set_pinned(&mut self, id: TabId, pinned: bool) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        if self.records[index].1.pinned == pinned {
            return false;
        }
        let active = self.active_id();
        let mut record = self.records.remove(index);
        record.1.pinned = pinned;
        let destination = self.pinned_count();
        self.records.insert(destination, record);
        self.active = self
            .index_of(active)
            .expect("pinning preserves the active tab");
        true
    }

    pub(super) fn can_close(&self, id: TabId) -> bool {
        self.records.len() > 1 && self.tab(id).is_some_and(|tab| !tab.pinned)
    }

    pub(super) fn can_close_others(&self, id: TabId) -> bool {
        self.index_of(id).is_some()
            && self
                .records
                .iter()
                .any(|(candidate, tab)| *candidate != id && !tab.pinned)
    }

    pub(super) fn can_close_right(&self, id: TabId) -> bool {
        self.index_of(id)
            .is_some_and(|index| self.records[index + 1..].iter().any(|(_, tab)| !tab.pinned))
    }

    pub(super) fn can_reopen_latest(&self) -> bool {
        !self.closed.is_empty() && self.can_open_tabs(1)
    }

    pub(super) fn close_others(&mut self, id: TabId) -> bool {
        if !self.can_close_others(id) {
            return false;
        }
        let active = self.active_id();
        let removed: Vec<_> = self
            .records
            .iter()
            .rev()
            .filter_map(|(candidate, tab)| (*candidate != id && !tab.pinned).then_some(*candidate))
            .collect();
        for candidate in removed {
            self.close(candidate);
        }
        self.active = self
            .index_of(active)
            .or_else(|| self.index_of(id))
            .expect("bulk close retains its anchor");
        true
    }

    pub(super) fn close_right(&mut self, id: TabId) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        if !self.can_close_right(id) {
            return false;
        }
        let active = self.active_id();
        let removed: Vec<_> = self.records[index + 1..]
            .iter()
            .rev()
            .filter_map(|(candidate, tab)| (!tab.pinned).then_some(*candidate))
            .collect();
        for candidate in removed {
            self.close(candidate);
        }
        self.active = self
            .index_of(active)
            .or_else(|| self.index_of(id))
            .expect("bulk close retains its anchor");
        true
    }

    pub(super) fn activate(&mut self, id: TabId) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        if self.active == index {
            return false;
        }
        self.active = index;
        true
    }

    fn index_of(&self, id: TabId) -> Option<usize> {
        self.records
            .iter()
            .position(|(candidate, _)| *candidate == id)
    }

    pub(super) fn move_tab(&mut self, source: TabId, target: TabId, after: bool) -> bool {
        let (Some(source), Some(target)) = (self.index_of(source), self.index_of(target)) else {
            return false;
        };
        if source == target || self.records[source].1.pinned != self.records[target].1.pinned {
            return false;
        }
        let destination = target + usize::from(after) - usize::from(source < target);
        if destination == source {
            return false;
        }
        let active = self.active_id();
        let tab = self.records.remove(source);
        self.records.insert(destination, tab);
        self.active = self.index_of(active).expect("the active tab was retained");
        true
    }

    pub(super) fn cycle(&mut self, backwards: bool) -> bool {
        let count = self.records.len();
        if count <= 1 {
            return false;
        }
        self.active = if backwards {
            self.active.checked_sub(1).unwrap_or(count - 1)
        } else {
            (self.active + 1) % count
        };
        true
    }

    pub(super) fn close_active(&mut self) -> bool {
        self.close(self.active_id())
    }

    pub(super) fn close(&mut self, id: TabId) -> bool {
        if !self.can_close(id) {
            return false;
        }
        self.remove(id, true)
    }

    pub(super) fn detach(&mut self, id: TabId) -> bool {
        self.remove(id, false)
    }

    fn remove(&mut self, id: TabId, remember: bool) -> bool {
        if self.records.len() <= 1 {
            return false;
        }
        let Some(index) = self.index_of(id) else {
            return false;
        };
        let (_, tab) = self.records.remove(index);
        if remember {
            if self.closed.len() == CLOSED_LIMIT {
                self.closed.remove(0);
            }
            self.closed.push(ClosedTab {
                id,
                position: index,
                tab,
            });
        }
        if index < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.records.len() - 1);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::navigation::Destination;

    fn five_tabs(active: usize) -> Tabs {
        Tabs::from_saved(SavedTabs {
            paths: ["/A", "/B", "/C", "/D", "/E"].map(PathBuf::from).into(),
            active,
            pinned: 0,
        })
        .unwrap()
    }

    #[test]
    fn typed_reopen_selects_identical_path_occurrences_without_consuming_peers() {
        let mut tabs = Tabs::new("/same".into());
        let mut ids = Vec::new();
        for branch in ["/first-only", "/second-only", "/third-only"] {
            if !ids.is_empty() {
                assert!(tabs.new_next_at("/same".into()));
            }
            navigate(&mut tabs, branch);
            navigate(&mut tabs, "/same");
            ids.push(tabs.active_id());
        }
        assert!(tabs.new_next_at("/anchor".into()));
        let anchor = tabs.active_id();
        for id in &ids {
            assert!(tabs.close(*id));
        }
        assert_eq!(tabs.closed_tabs().len(), 3);
        assert_eq!(
            tabs.closed_tabs().map(|(id, _)| id).collect::<Vec<_>>(),
            [ids[2], ids[1], ids[0]]
        );
        assert!(
            tabs.closed_tabs()
                .all(|(_, path)| path == Path::new("/same"))
        );
        assert!(tabs.reopen_closed(ids[1]));
        let restored = tabs.active_id();
        assert!(!ids.contains(&restored));
        assert_ne!(restored, anchor);
        assert_eq!(
            tabs.active().navigation.back().unwrap().path(),
            Path::new("/second-only")
        );
        assert_eq!(
            tabs.closed_tabs().map(|(id, _)| id).collect::<Vec<_>>(),
            [ids[2], ids[0]]
        );
        let next = tabs.next_id;
        assert!(!tabs.reopen_closed(ids[1]));
        assert_eq!(tabs.next_id, next);
        assert_eq!(tabs.active_id(), restored);
        assert!(tabs.reopen_closed(ids[0]));
        assert_eq!(
            tabs.active().navigation.back().unwrap().path(),
            Path::new("/first-only")
        );
        assert!(tabs.reopen_latest());
        assert_eq!(
            tabs.active().navigation.back().unwrap().path(),
            Path::new("/third-only")
        );
        assert_eq!(tabs.closed_tabs().len(), 0);
    }

    #[test]
    fn typed_reopen_preserves_closed_records_on_capacity_failure_and_pinned_boundary() {
        let mut tabs = five_tabs(4);
        let ids: Vec<_> = tabs.iter().map(|(id, _)| id).collect();
        assert!(tabs.close(ids[0]));
        assert!(tabs.set_pinned(ids[2], true));
        assert!(tabs.set_pinned(ids[1], true));
        assert!(tabs.reopen_closed(ids[0]));
        assert_eq!(tabs.active, 2);
        assert!(!tabs.active().pinned);
        let reopened = tabs.active_id();
        assert!(tabs.close(reopened));
        while !tabs.is_full() {
            assert!(tabs.new_next());
        }
        let before = tabs.snapshot();
        let next = tabs.next_id;
        assert!(!tabs.reopen_closed(reopened));
        assert!(!tabs.reopen_closed(TabId(999)));
        assert_eq!(tabs.snapshot(), before);
        assert_eq!(tabs.next_id, next);
        assert_eq!(
            tabs.closed_tabs().map(|(id, _)| id).collect::<Vec<_>>(),
            [reopened]
        );
    }

    #[test]
    fn pinning_keeps_a_stable_prefix_and_active_identity() {
        let mut tabs = five_tabs(3);
        let ids: Vec<_> = tabs.iter().map(|(id, _)| id).collect();
        let active = tabs.active_id();
        assert!(tabs.set_pinned(ids[2], true));
        assert!(tabs.set_pinned(ids[0], true));
        assert!(tabs.set_pinned(ids[4], true));
        assert_eq!(
            tabs.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [ids[2], ids[0], ids[4], ids[1], ids[3]]
        );
        assert_eq!(tabs.active_id(), active);
        assert_eq!(tabs.pinned_count(), 3);
        assert!(tabs.set_pinned(ids[0], false));
        assert_eq!(
            tabs.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [ids[2], ids[4], ids[0], ids[1], ids[3]]
        );
        assert_eq!(tabs.active_id(), active);
        assert_eq!(tabs.pinned_count(), 2);
        assert!(!tabs.set_pinned(ids[4], true));
        assert!(!tabs.set_pinned(TabId(999), true));
        let before = tabs.snapshot();
        assert!(!tabs.move_tab(ids[0], ids[2], false));
        assert!(!tabs.move_tab(ids[2], ids[0], true));
        assert_eq!(tabs.snapshot(), before);
        assert!(tabs.move_tab(ids[2], ids[4], true));
        assert!(tabs.move_tab(ids[3], ids[0], false));
        assert_eq!(tabs.active_id(), active);
        let saved = tabs.snapshot();
        assert_eq!(saved.pinned, 2);
        let restored = Tabs::from_saved(saved).unwrap();
        assert_eq!(restored.pinned_count(), 2);
        assert!(restored.records[..2].iter().all(|(_, tab)| tab.pinned));
        assert!(restored.records[2..].iter().all(|(_, tab)| !tab.pinned));
    }

    #[test]
    fn pinned_tabs_survive_close_actions_but_can_be_explicitly_detached() {
        let mut tabs = five_tabs(0);
        let ids: Vec<_> = tabs.iter().map(|(id, _)| id).collect();
        assert!(tabs.set_pinned(ids[0], true));
        assert!(tabs.set_pinned(ids[1], true));
        assert!(!tabs.can_close(ids[0]));
        assert!(!tabs.close(ids[0]));
        assert!(tabs.can_close_others(ids[2]));
        assert!(tabs.close_others(ids[2]));
        assert_eq!(tabs.active_id(), ids[0]);
        assert_eq!(
            tabs.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [ids[0], ids[1], ids[2]]
        );
        assert!(tabs.can_close_right(ids[0]));
        assert!(tabs.close_right(ids[0]));
        assert_eq!(
            tabs.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [ids[0], ids[1]]
        );
        assert!(!tabs.can_close_right(ids[0]));
        assert!(!tabs.can_close_others(ids[0]));
        assert!(!tabs.close_others(ids[0]));
        let transferred = Tabs::from_tab(tabs.tab(ids[0]).unwrap().clone());
        assert!(transferred.active().pinned);
        assert_eq!(transferred.pinned_count(), 1);
        let closed = tabs.closed.len();
        assert!(tabs.detach(ids[0]));
        assert_eq!(tabs.closed.len(), closed);
        assert_eq!(tabs.pinned_count(), 1);
        assert!(!tabs.detach(ids[1]));
    }

    #[test]
    fn new_duplicate_group_and_reopened_tabs_join_the_regular_partition() {
        let mut tabs = five_tabs(0);
        let ids: Vec<_> = tabs.iter().map(|(id, _)| id).collect();
        assert!(tabs.close(ids[0]));
        assert!(tabs.set_pinned(ids[2], true));
        assert!(tabs.set_pinned(ids[1], true));
        assert!(tabs.reopen_latest());
        assert_eq!(tabs.active().path, Path::new("/A"));
        assert!(!tabs.active().pinned);
        assert_eq!(tabs.active, 2);
        assert!(tabs.activate(ids[2]));
        assert!(tabs.new_next());
        assert_eq!(tabs.active, 2);
        assert!(!tabs.active().pinned);
        assert!(tabs.duplicate_after(ids[2]));
        assert_eq!(tabs.active, 2);
        assert!(!tabs.active().pinned);
        assert!(tabs.tab(ids[2]).unwrap().pinned);
        assert!(tabs.activate(ids[2]));
        assert!(tabs.insert_verified_block("/group-first".into(), Vec::new()));
        assert_eq!(tabs.active, 2);
        assert!(!tabs.active().pinned);
        assert_eq!(tabs.pinned_count(), 2);
        let mut invalid = tabs.snapshot();
        invalid.pinned = invalid.paths.len() + 1;
        assert!(Tabs::from_saved(invalid).is_none());
    }

    #[test]
    fn detached_tab_history_transfers_without_entering_source_closed_stack() {
        let mut source = five_tabs(2);
        let moved = source.active_id();
        navigate(&mut source, "/C");
        navigate(&mut source, "/C/inside");
        let survivor = source.records[0].0;
        assert!(source.activate(survivor));
        let mut destination = Tabs::from_tab(source.tab(moved).unwrap().clone());
        assert_eq!(destination.active_id(), TabId(1));
        assert_eq!(destination.active().path, Path::new("/C/inside"));
        assert_eq!(
            destination.active().navigation.back().unwrap().path(),
            Path::new("/C")
        );
        assert!(source.detach(moved));
        assert_eq!(source.active_id(), survivor);
        assert!(source.tab(moved).is_none());
        assert!(!source.can_reopen_latest());
        assert!(!source.reopen_latest());
        navigate(&mut destination, "/destination-only");
        assert_eq!(source.active().path, Path::new("/A"));
        assert!(destination.new_next());
        assert_eq!(destination.active_id(), TabId(2));
    }

    #[test]
    fn detach_matches_close_fallback_without_touching_previous_closed_records() {
        for (active, removed, expected) in [(0, 0, 1), (2, 2, 3), (4, 4, 3), (3, 1, 3), (1, 3, 1)] {
            let mut tabs = five_tabs(active);
            let ids: Vec<_> = tabs.iter().map(|(id, _)| id).collect();
            assert!(tabs.detach(ids[removed]));
            assert_eq!(tabs.active_id(), ids[expected]);
            assert!(tabs.closed.is_empty());
            assert!(!tabs.detach(ids[removed]));
        }
        let mut tabs = five_tabs(0);
        let existing = tabs.records[4].0;
        let detached = tabs.records[1].0;
        assert!(tabs.close(existing));
        assert!(tabs.detach(detached));
        assert_eq!(tabs.closed.len(), 1);
        assert!(tabs.reopen_latest());
        assert_eq!(tabs.active().path, Path::new("/E"));
        assert!(!tabs.can_reopen_latest());
        let mut single = Tabs::new("/only".into());
        let id = single.active_id();
        assert!(!single.detach(id));
        assert!(!single.detach(TabId(999)));
        assert_eq!(single.active_id(), id);
        assert_eq!(single.iter().len(), 1);
    }

    #[test]
    fn duplicate_inactive_tab_copies_independent_history_and_saved_view() {
        use crate::{
            listing_preview::ScrollOffsets, navigation::ViewState, selection::SavedSelection,
        };
        use jwm_file_core::{DirectoryOrder, FileIdentity};
        let mut tabs = Tabs::new("/a".into());
        navigate(&mut tabs, "/a");
        navigate(&mut tabs, "/b");
        navigate(&mut tabs, "/c");
        let back = tabs.active().navigation.back().unwrap();
        assert!(tabs.active_mut().navigation.accept(back));
        tabs.active_mut().path = "/b".into();
        let view = |inode| ViewState {
            parent: FileIdentity { device: 1, inode },
            selection: SavedSelection::default(),
            offsets: ScrollOffsets::default(),
            order: DirectoryOrder::ModifiedDescending,
        };
        tabs.active_mut().navigation.remember_view(view(1));
        let source = tabs.active_id();
        assert!(tabs.new_next_at("/other".into()));
        assert!(tabs.new_next_at("/closed".into()));
        assert!(tabs.close_active());
        let before_closed = tabs.closed.len();
        assert!(tabs.duplicate_after(source));
        let duplicate = tabs.active_id();
        assert_ne!(duplicate, source);
        assert_eq!(tabs.closed.len(), before_closed);
        assert_eq!(tabs.closed.last().unwrap().tab.path, Path::new("/closed"));
        assert_eq!(
            tabs.iter().map(|(_, path)| path).collect::<Vec<_>>(),
            [Path::new("/b"), Path::new("/b"), Path::new("/other")]
        );
        assert_eq!(
            tabs.active()
                .navigation
                .current_view()
                .unwrap()
                .parent
                .inode,
            1
        );
        assert_eq!(
            tabs.active().navigation.back().unwrap().path(),
            Path::new("/a")
        );
        assert_eq!(
            tabs.active().navigation.forward().unwrap().path(),
            Path::new("/c")
        );
        tabs.active_mut().navigation.remember_view(view(2));
        navigate(&mut tabs, "/copy-only");
        assert!(tabs.active().navigation.forward().is_none());
        assert!(tabs.activate(source));
        assert_eq!(tabs.active().path, Path::new("/b"));
        assert_eq!(
            tabs.active()
                .navigation
                .current_view()
                .unwrap()
                .parent
                .inode,
            1
        );
        assert_eq!(
            tabs.active().navigation.forward().unwrap().path(),
            Path::new("/c")
        );
    }

    #[test]
    fn duplicate_uses_reordered_source_adjacency_and_fails_without_mutation() {
        let mut tabs = five_tabs(3);
        let ids: Vec<_> = tabs.iter().map(|(id, _)| id).collect();
        assert!(tabs.move_tab(ids[4], ids[1], false));
        assert!(tabs.duplicate_after(ids[4]));
        let copied = tabs.active_id();
        assert_eq!(
            tabs.iter().map(|(id, _)| id).collect::<Vec<_>>(),
            [ids[0], ids[4], copied, ids[1], ids[2], ids[3]]
        );
        assert!(!ids.contains(&copied));
        let before = tabs.snapshot().encode().unwrap();
        let next = tabs.next_id;
        assert!(!tabs.duplicate_after(TabId(999)));
        assert_eq!(tabs.snapshot().encode().unwrap(), before);
        assert_eq!(tabs.next_id, next);
        while !tabs.is_full() {
            assert!(tabs.duplicate_after(copied));
        }
        let before = tabs.snapshot().encode().unwrap();
        let next = tabs.next_id;
        assert!(!tabs.duplicate_after(copied));
        assert_eq!(tabs.snapshot().encode().unwrap(), before);
        assert_eq!(tabs.next_id, next);
        let mut exhausted = Tabs::new("/source".into());
        exhausted.next_id = u64::MAX;
        let source = exhausted.active_id();
        assert!(!exhausted.duplicate_after(source));
        assert_eq!(exhausted.active_id(), source);
        assert_eq!(exhausted.iter().len(), 1);
    }

    #[test]
    fn bulk_close_preserves_surviving_active_and_refuses_stale_or_empty_ranges() {
        for active in [0, 2, 4] {
            let mut tabs = five_tabs(active);
            let ids: Vec<_> = tabs.iter().map(|(id, _)| id).collect();
            assert!(!tabs.close_right(TabId(999)));
            assert!(!tabs.close_others(TabId(999)));
            assert!(!tabs.close_right(ids[4]));
            assert!(tabs.closed.is_empty());
            assert!(tabs.close_right(ids[2]));
            assert_eq!(tabs.active_id(), ids[active.min(2)]);
            assert_eq!(
                tabs.iter().map(|(_, path)| path).collect::<Vec<_>>(),
                [Path::new("/A"), Path::new("/B"), Path::new("/C")]
            );
            assert!(tabs.can_reopen_latest());
            assert!(tabs.reopen_latest());
            assert_eq!(tabs.active().path, Path::new("/D"));
            assert_ne!(tabs.active_id(), ids[3]);
            assert!(tabs.reopen_latest());
            assert_eq!(tabs.active().path, Path::new("/E"));
            assert!(!tabs.can_reopen_latest());
        }
        let mut single = Tabs::new("/only".into());
        let id = single.active_id();
        assert!(!single.close_others(id));
        assert!(!single.close_right(id));
        assert!(!single.can_reopen_latest());
        let mut background_anchor = five_tabs(4);
        let anchor = background_anchor.records[1].0;
        assert!(background_anchor.close_others(anchor));
        assert_eq!(background_anchor.active_id(), anchor);
        assert_eq!(background_anchor.active().path, Path::new("/B"));
    }

    #[test]
    fn close_others_reopens_reordered_tabs_left_to_right_with_full_histories() {
        let mut tabs = five_tabs(2);
        for (_, tab) in &mut tabs.records {
            let previous = tab.path.join("before");
            assert!(tab.navigation.accept(Destination::Visit(previous)));
            assert!(tab.navigation.accept(Destination::Visit(tab.path.clone())));
        }
        let original_ids: Vec<_> = tabs.iter().map(|(id, _)| id).collect();
        let active = tabs.active_id();
        assert!(tabs.move_tab(original_ids[4], original_ids[1], false));
        let expected: Vec<_> = tabs.iter().map(|(_, path)| path.to_path_buf()).collect();
        assert!(tabs.close_others(active));
        assert_eq!(tabs.active_id(), active);
        assert_eq!(tabs.iter().len(), 1);
        for path in [&expected[0], &expected[1], &expected[2], &expected[4]] {
            assert!(tabs.can_reopen_latest());
            assert!(tabs.reopen_latest());
            assert_eq!(&tabs.active().path, path);
            assert!(!original_ids.contains(&tabs.active_id()));
            assert_eq!(
                tabs.active().navigation.back().unwrap().path(),
                path.join("before")
            );
        }
        assert_eq!(
            tabs.iter()
                .map(|(_, path)| path.to_path_buf())
                .collect::<Vec<_>>(),
            expected
        );
        assert!(!tabs.can_reopen_latest());
    }

    #[test]
    fn reopen_readiness_accounts_for_capacity_and_id_exhaustion() {
        let mut tabs = five_tabs(0);
        let last = tabs.records.last().unwrap().0;
        assert!(tabs.close(last));
        assert!(tabs.can_reopen_latest());
        while !tabs.is_full() {
            assert!(tabs.new_next());
        }
        assert!(!tabs.can_reopen_latest());
        assert!(!tabs.reopen_latest());
        assert!(tabs.close_active());
        tabs.next_id = u64::MAX;
        assert!(!tabs.can_reopen_latest());
        assert!(!tabs.reopen_latest());
    }

    #[test]
    fn verified_tab_blocks_reserve_capacity_and_ids_before_mutation() {
        let mut tabs = Tabs::from_saved(SavedTabs {
            paths: (0..LIMIT - 1)
                .map(|index| PathBuf::from(format!("/tab-{index}")))
                .collect(),
            active: 0,
            pinned: 0,
        })
        .unwrap();
        let original_id = tabs.active_id();
        assert!(!tabs.can_open_tabs(0));
        assert!(!tabs.can_open_tabs(usize::MAX));
        assert!(!tabs.can_open_tabs(2));
        assert!(tabs.can_open_tabs(1));
        assert!(tabs.insert_verified_block("/last".into(), vec![]));
        assert_eq!(tabs.iter().len(), LIMIT);
        assert_eq!(tabs.active().path, Path::new("/last"));
        assert!(tabs.active().first_open.is_none());
        let before = tabs.snapshot().encode().unwrap();
        let next = tabs.next_id;
        assert!(!tabs.insert_verified_block("/overflow".into(), vec![]));
        assert_eq!(tabs.snapshot().encode().unwrap(), before);
        assert_eq!(tabs.next_id, next);
        assert!(tabs.activate(original_id));

        let mut exhausted = Tabs::new("/source".into());
        exhausted.next_id = u64::MAX;
        assert!(!exhausted.can_open_tabs(1));
        assert!(!exhausted.insert_verified_block("/overflow".into(), vec![]));
        assert_eq!(exhausted.iter().len(), 1);
        assert_eq!(exhausted.active_id(), TabId(1));
        assert_eq!(exhausted.next_id, u64::MAX);
        exhausted.next_id = u64::MAX - 1;
        assert!(!exhausted.can_open_tabs(2));
        assert!(exhausted.insert_verified_block("/last-id".into(), vec![]));
        assert_eq!(exhausted.active_id(), TabId(u64::MAX - 1));
        assert!(!exhausted.can_open_tabs(1));
    }

    #[test]
    fn verified_tab_block_preserves_order_source_history_and_closed_guards() {
        use jwm_file_core::{
            Cancellation, DirectoryHandle, FileIdentity, ListedDirectory, ObservedDirectory,
        };
        use std::{
            fs,
            os::unix::fs::{DirBuilderExt, MetadataExt},
            sync::Arc,
            time::{SystemTime, UNIX_EPOCH},
        };
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Cleanup(
            std::env::temp_dir().join(format!("jwm-tab-block-{}-{nonce}", std::process::id())),
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let parent = Arc::new(DirectoryHandle::open(&fixture.0).unwrap());
        let first = fixture.0.join("first");
        let second = fixture.0.join("second");
        let third = fixture.0.join("third");
        for path in [&first, &second, &third] {
            fs::create_dir(path).unwrap();
        }
        let observe = |path: &Path| {
            let metadata = fs::symlink_metadata(path).unwrap();
            ListedDirectory {
                parent: parent.clone(),
                path: path.to_path_buf(),
                identity: FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                },
            }
            .observe(&Cancellation::default())
            .unwrap()
        };
        let mut tabs = Tabs::new("/source-initial".into());
        navigate(&mut tabs, "/source-initial");
        navigate(&mut tabs, "/source-current");
        let origin = tabs.active_id();
        assert!(tabs.new_next_at("/existing-tail".into()));
        let tail = tabs.active_id();
        assert!(tabs.activate(origin));
        assert!(tabs.insert_verified_block(first.clone(), vec![observe(&second), observe(&third)]));
        assert_eq!(
            tabs.iter()
                .map(|(_, path)| path.to_path_buf())
                .collect::<Vec<_>>(),
            [
                PathBuf::from("/source-current"),
                first,
                second.clone(),
                third,
                PathBuf::from("/existing-tail")
            ]
        );
        assert_eq!(tabs.active_id(), TabId(3));
        assert!(tabs.active().first_open.is_none());
        assert_eq!(
            tabs.records[2].1.first_open.as_ref().unwrap().path(),
            second
        );
        let observed =
            ObservedDirectory::capture(second.clone(), &DirectoryHandle::open(&second).unwrap());
        tabs.records[2].1.observed_directory = Some(observed.clone());
        assert_eq!(
            tabs.records[0].1.navigation.back().unwrap().path(),
            Path::new("/source-initial")
        );
        let guarded_id = tabs.records[2].0;
        assert!(tabs.close(guarded_id));
        assert!(tabs.reopen_closed(guarded_id));
        assert_ne!(tabs.active_id(), guarded_id);
        assert_eq!(tabs.active().first_open.as_ref().unwrap().path(), second);
        assert_eq!(tabs.active().observed_directory.as_ref(), Some(&observed));
        let guarded = tabs.active_id();
        let expected = tabs.active().first_open.clone();
        let closed = tabs.closed.len();
        assert!(tabs.duplicate_after(guarded));
        assert_eq!(tabs.closed.len(), closed);
        assert_eq!(tabs.active().first_open, expected);
        assert_eq!(tabs.active().observed_directory.as_ref(), Some(&observed));
        tabs.active_mut().first_open = None;
        tabs.active_mut().observed_directory = None;
        assert!(tabs.activate(guarded));
        assert_eq!(tabs.active().first_open, expected);
        assert_eq!(tabs.active().observed_directory.as_ref(), Some(&observed));
        let transferred = Tabs::from_tab(tabs.tab(guarded).unwrap().clone());
        assert_eq!(transferred.active().first_open, expected);
        assert_eq!(
            transferred.active().observed_directory.as_ref(),
            Some(&observed)
        );
        assert!(transferred.closed.is_empty());
        assert!(tabs.detach(guarded));
        assert!(tabs.closed.is_empty());
        assert!(tabs.activate(tail));
        assert_eq!(tabs.active().path, Path::new("/existing-tail"));
    }

    fn navigate(tabs: &mut Tabs, path: &str) {
        let active = tabs.active_mut();
        assert!(active.navigation.accept(Destination::Visit(path.into())));
        active.path = path.into();
    }

    #[test]
    fn reorder_and_close_inactive_keep_the_active_tab_and_closed_history() {
        let mut tabs = Tabs::new("/one".into());
        let first = tabs.active_id();
        assert!(tabs.new_next_at("/two".into()));
        navigate(&mut tabs, "/two");
        navigate(&mut tabs, "/two/sub");
        let second = tabs.active_id();
        assert!(tabs.new_next_at("/three".into()));
        let active = tabs.active_id();
        let order = |tabs: &Tabs| tabs.iter().map(|(id, _)| id).collect::<Vec<_>>();

        assert!(!tabs.move_tab(first, second, false));
        assert!(tabs.move_tab(first, active, true));
        assert_eq!(order(&tabs), [second, active, first]);
        assert!(tabs.move_tab(first, active, false));
        assert_eq!(order(&tabs), [second, first, active]);
        assert_eq!(tabs.active_id(), active);
        assert!(tabs.close(second));
        assert_eq!(tabs.active_id(), active);
        assert_eq!(tabs.active().path, Path::new("/three"));
        assert!(!tabs.close(second));
        assert!(!tabs.move_tab(second, active, true));
        assert!(tabs.reopen_latest());
        assert_ne!(tabs.active_id(), second);
        assert_eq!(tabs.active().path, Path::new("/two/sub"));
        assert_eq!(
            tabs.active().navigation.back().unwrap().path(),
            Path::new("/two")
        );
    }

    #[test]
    fn session_restores_order_but_not_navigation_or_closed_tabs() {
        let mut tabs = Tabs::new("/one".into());
        navigate(&mut tabs, "/one");
        navigate(&mut tabs, "/two");
        assert!(tabs.new_next());
        navigate(&mut tabs, "/other");
        assert!(tabs.new_next());
        assert!(tabs.close_active());
        let saved = tabs.snapshot();
        assert_eq!(saved.active, 1);
        let mut restored = Tabs::from_saved(saved).unwrap();
        assert_eq!(restored.active().path, Path::new("/other"));
        assert!(restored.active().navigation.back().is_none());
        assert!(!restored.reopen_latest());
        assert!(restored.cycle(true));
        assert_eq!(restored.active().path, Path::new("/two"));
        assert!(restored.active().navigation.back().is_none());
    }

    #[test]
    fn tabs_keep_separate_paths_and_history() {
        let mut tabs = Tabs::new("first".into());
        let first = tabs.active_id();
        navigate(&mut tabs, "first");
        navigate(&mut tabs, "shared");
        assert!(tabs.new_next());
        let second = tabs.active_id();
        assert_eq!(tabs.active().path, Path::new("shared"));
        assert!(tabs.active().navigation.back().is_none());
        navigate(&mut tabs, "shared");
        navigate(&mut tabs, "second-only");
        assert!(tabs.activate(first));
        assert_eq!(tabs.active().path, Path::new("shared"));
        assert_eq!(
            tabs.active().navigation.back().unwrap().path(),
            Path::new("first")
        );
        assert!(tabs.cycle(true));
        assert_eq!(tabs.active_id(), second);
        assert_eq!(tabs.active().path, Path::new("second-only"));
        assert_ne!(first, second);
    }

    #[test]
    fn reopen_keeps_both_history_directions_but_not_a_stale_id() {
        let mut tabs = Tabs::new("root".into());
        assert!(!tabs.reopen_latest());
        let first = tabs.active_id();
        assert!(tabs.new_next());
        let old = tabs.active_id();
        for path in ["root", "middle", "end"] {
            navigate(&mut tabs, path);
        }
        let tab = tabs.active_mut();
        let back = tab.navigation.back().unwrap();
        tab.path = back.path().into();
        assert!(tab.navigation.accept(back));
        assert!(tabs.close_active());
        assert_eq!(tabs.active_id(), first);
        assert!(tabs.reopen_latest());
        assert_eq!(tabs.active().path, Path::new("middle"));
        assert_eq!(
            tabs.active().navigation.back().unwrap().path(),
            Path::new("root")
        );
        assert_eq!(
            tabs.active().navigation.forward().unwrap().path(),
            Path::new("end")
        );
        assert_ne!(tabs.active_id(), old);
        assert!(!tabs.activate(old));
        assert!(!tabs.reopen_latest());
    }

    #[test]
    fn reopen_is_window_local_lifo_bounded_and_preserves_history_when_full() {
        let mut tabs = Tabs::new("root".into());
        for i in 0..CLOSED_LIMIT + 2 {
            assert!(tabs.new_next());
            navigate(&mut tabs, &i.to_string());
            assert!(tabs.close_active());
        }
        assert!(!Tabs::new("other".into()).reopen_latest());
        let first = tabs.active_id();
        for _ in 1..LIMIT {
            assert!(tabs.new_next());
        }
        assert!(!tabs.reopen_latest());
        assert_eq!(tabs.closed.len(), CLOSED_LIMIT);

        // Free room without creating new close records for the capacity test.
        tabs.records.truncate(1);
        assert!(tabs.activate(first));
        for expected in (3..CLOSED_LIMIT + 2).rev() {
            assert!(tabs.reopen_latest());
            assert_eq!(tabs.active().path, Path::new(&expected.to_string()));
        }
        assert!(tabs.is_full());
        assert!(!tabs.reopen_latest());
        assert_eq!(tabs.closed[0].tab.path, Path::new("2"));
    }

    #[test]
    fn closing_never_reuses_an_id_or_removes_the_last_tab() {
        let mut tabs = Tabs::new("root".into());
        let first = tabs.active_id();
        assert_eq!(
            first,
            TabId::from_action_parameter(first.action_parameter())
        );
        assert!(!tabs.close_active());
        assert!(tabs.new_next());
        let stale = tabs.active_id();
        assert!(tabs.close_active());
        assert_eq!(tabs.active_id(), first);
        assert!(tabs.new_next());
        assert_ne!(tabs.active_id(), stale);
        assert!(!tabs.activate(stale));
        let count = tabs.iter().len();
        for _ in count..LIMIT {
            assert!(tabs.new_next());
        }
        assert_eq!(tabs.iter().len(), LIMIT);
        assert!(!tabs.new_next());
    }

    #[test]
    #[ignore = "requires a private display and GTK_A11Y=test; X11 gestures also require XTEST and xdotool"]
    fn native_reorders_tabs_and_closes_inactive_without_reloading_view() {
        use gtk4::{self as gtk, gio, glib, prelude::*};
        use std::{
            cell::Cell,
            ffi::OsStr,
            fs,
            os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
            rc::Rc,
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };
        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut found = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                found.extend(descendants(&widget));
            }
            found
        }
        fn until(mut ready: impl FnMut() -> bool, reason: &str) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready() {
                assert!(
                    Instant::now() < deadline,
                    "tab arrangement timed out: {reason}"
                );
                for _ in 0..16 {
                    if !glib::MainContext::default().iteration(false) {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        fn pointer(args: &[&str]) -> String {
            let result = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        }
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let backend = std::env::var("GDK_BACKEND").unwrap();
        assert!(matches!(backend.as_str(), "x11" | "wayland"));
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("jwm-tab-arrange-{}-{nonce}", std::process::id())),
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let a = fixture.0.join(OsStr::from_bytes(b"tab%\x80"));
        let b = fixture.0.join("background");
        let c = fixture.0.join("current");
        for path in [&a, &b, &c] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
            for index in 0..200 {
                fs::write(path.join(format!("item-{index:03}.txt")), b"filler").unwrap();
            }
            fs::write(path.join("item-040-selected.txt"), b"selected view witness").unwrap();
        }
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.TabArrangementAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &a,
            &fixture.0,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        let (list, selection, model) = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let list = widget.downcast::<gtk::ListView>().ok()?;
                let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
                let model = selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()?;
                Some((list, selection, model))
            })
            .unwrap();
        let address = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .unwrap();
        let action = |name: &str, value: Option<&glib::Variant>| {
            gtk::prelude::WidgetExt::activate_action(&window, name, value).unwrap()
        };
        let buttons = || {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| {
                    let button = widget.downcast::<gtk::Button>().ok()?;
                    (button.action_name().as_deref() == Some("win.activate-tab")).then_some(button)
                })
                .collect::<Vec<_>>()
        };
        let button_id =
            |button: &gtk::Button| button.action_target_value().unwrap().get::<u64>().unwrap();
        let order = || buttons().iter().map(button_id).collect::<Vec<_>>();
        let at = |path: &Path| {
            until(
                || {
                    window.title().as_deref()
                        == Some(crate::browser_title(path.as_os_str()).as_str())
                        && model.n_items() == 201
                },
                "the arranged tab's native directory committed",
            )
        };
        let visit = |path: &Path| {
            action("win.location", None);
            address.set_text(&crate::native_path::path_text(path).0);
            address.emit_activate();
            at(path);
        };
        let selected_name = || {
            crate::selection::positions(&selection.selection())
                .map(|row| model.native_name_at(row).unwrap())
                .collect::<Vec<_>>()
        };
        let select = || {
            let row = (0..model.n_items())
                .find(|row| {
                    model.native_name_at(*row).as_deref()
                        == Some(OsStr::new("item-040-selected.txt"))
                })
                .unwrap();
            selection.select_item(row, true);
        };
        let adjustment = list.vadjustment().unwrap();
        at(&a);
        select();
        action("win.new-tab", None);
        at(&a);
        visit(&b);
        select();
        until(
            || adjustment.upper() > adjustment.page_size() + 1800.0,
            "the background viewport laid out",
        );
        adjustment.set_value(1100.0);
        let background_scroll = adjustment.value();
        action("win.new-tab", None);
        at(&b);
        visit(&c);
        select();
        until(
            || adjustment.upper() > adjustment.page_size() + 1800.0,
            "the active viewport laid out",
        );
        adjustment.set_value(1000.0);
        let active_scroll = adjustment.value();
        assert!(active_scroll > 500.0 && background_scroll > 500.0);
        let initial = order();
        assert_eq!(initial.len(), 3);
        let (a_id, b_id, c_id) = (initial[0], initial[1], initial[2]);
        let first = buttons()[0].child().expect("first tab button content");
        let label = descendants(&first)
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Label>().ok())
            .expect("label inside the first tab button");
        assert!(label.text().contains(r"\x80"));
        let changes = Rc::new(Cell::new(0));
        model.connect_items_changed({
            let changes = changes.clone();
            move |_, _, _, _| changes.set(changes.get() + 1)
        });
        let expected_order = vec![b_id, c_id, a_id];
        if backend == "x11" {
            let xid = pointer(&[
                "search",
                "--onlyvisible",
                "--pid",
                &std::process::id().to_string(),
                "--name",
                "^JWM Files · ",
            ]);
            assert_eq!(xid.lines().count(), 1);
            pointer(&["windowfocus", "--sync", &xid]);
            let source = buttons()
                .into_iter()
                .find(|button| button_id(button) == a_id)
                .unwrap();
            let destination = buttons()
                .into_iter()
                .find(|button| button_id(button) == c_id)
                .unwrap();
            until(
                || {
                    source.is_mapped()
                        && destination.is_mapped()
                        && source.width() > 5
                        && destination.width() > 5
                },
                "the actual tab drag endpoints mapped",
            );
            let controllers = source.observe_controllers();
            let drag = (0..controllers.n_items())
                .find_map(|index| controllers.item(index).and_downcast::<gtk::DragSource>())
                .unwrap();
            let start = source.compute_bounds(&window).unwrap();
            let end = destination.compute_bounds(&window).unwrap();
            let (tx, ty) = window.surface_transform();
            let x = (f64::from(start.x() + start.width() / 2.0) - tx).round() as i32;
            let y = (f64::from(start.y() + start.height() / 2.0) - ty).round() as i32;
            pointer(&[
                "mousemove",
                "--window",
                &xid,
                &x.to_string(),
                &y.to_string(),
                "mousedown",
                "1",
            ]);
            let held_until = Instant::now() + Duration::from_millis(120);
            until(
                || Instant::now() >= held_until,
                "the GTK press-to-drag threshold interval elapsed",
            );
            pointer(&[
                "mousemove",
                "--window",
                &xid,
                &(x + 20).to_string(),
                &y.to_string(),
            ]);
            until(|| drag.drag().is_some(), "XTEST began a real tab drag");
            pointer(&["mousemove", "--window", &xid, "500", "250"]);
            let leave_until = Instant::now() + Duration::from_millis(100);
            until(
                || Instant::now() >= leave_until,
                "the drag left the tab strip",
            );
            let x = (f64::from(end.x() + end.width() * 0.8) - tx).round() as i32;
            let y = (f64::from(end.y() + end.height() / 2.0) - ty).round() as i32;
            pointer(&[
                "mousemove",
                "--window",
                &xid,
                &x.to_string(),
                &y.to_string(),
            ]);
            until(
                || {
                    drag.drag()
                        .is_some_and(|drag| drag.selected_action() == gtk::gdk::DragAction::MOVE)
                },
                "the target accepted the tab move",
            );
            pointer(&["mouseup", "1"]);
            until(
                || order() == expected_order && drag.drag().is_none(),
                "dropping the tab changed only its stable-ID order",
            );
            let background = buttons()
                .into_iter()
                .find(|button| button_id(button) == b_id)
                .unwrap();
            let bounds = background.compute_bounds(&window).unwrap();
            pointer(&[
                "mousemove",
                "--window",
                &xid,
                &(f64::from(bounds.x() + bounds.width() / 2.0) - tx)
                    .round()
                    .to_string(),
                &(f64::from(bounds.y() + bounds.height() / 2.0) - ty)
                    .round()
                    .to_string(),
                "click",
                "2",
            ]);
        } else {
            action("win.move-tab", Some(&(a_id, c_id, true).to_variant()));
            until(
                || order() == expected_order,
                "the typed move action reordered stable tab IDs",
            );
            action("win.close-tab-by-id", Some(&b_id.to_variant()));
        }
        until(
            || order() == [c_id, a_id],
            "closing the inactive tab preserved its active peer",
        );
        assert_eq!(
            changes.get(),
            0,
            "arranging background tabs must not reload the active model"
        );
        assert_eq!(
            window.title().as_deref(),
            Some(crate::browser_title(c.as_os_str()).as_str())
        );
        assert_eq!(
            selected_name(),
            [OsStr::new("item-040-selected.txt").to_owned()]
        );
        assert!((adjustment.value() - active_scroll).abs() < 35.0);
        for button in buttons() {
            crate::tab_strip::assert_selected(&button, button_id(&button) == c_id);
        }
        action("win.reopen-tab", None);
        at(&b);
        until(
            || {
                selected_name() == [OsStr::new("item-040-selected.txt").to_owned()]
                    && (adjustment.value() - background_scroll).abs() < 35.0
            },
            "the reopened background tab restored its own view context",
        );
        let reopened = order();
        assert_eq!(reopened.len(), 3);
        let new_id = *reopened
            .iter()
            .find(|id| **id != a_id && **id != c_id)
            .unwrap();
        assert_ne!(new_id, b_id);
        changes.set(0);
        action("win.close-tab-by-id", Some(&b_id.to_variant()));
        action("win.move-tab", Some(&(b_id, c_id, false).to_variant()));
        assert_eq!(order(), reopened);
        assert_eq!(changes.get(), 0);
        assert_eq!(
            window.title().as_deref(),
            Some(crate::browser_title(b.as_os_str()).as_str())
        );
        assert_eq!(
            fs::read(c.join("item-040-selected.txt")).unwrap(),
            b"selected view witness"
        );
        window.close();
        println!(
            "GTK4 tab arrangement: stable-ID reordering and inactive close preserved the active model, selection and viewport"
        );
        println!(
            "GTK4 tab arrangement: reopening retained background view state under a new ID and stale actions stayed inert"
        );
    }

    #[test]
    #[ignore = "requires a private X11 or Wayland display; run in its own process"]
    fn native_opens_selected_directory_in_new_tab_without_rebinding() {
        use gtk4::{self as gtk, gio, glib, prelude::*};
        use std::{
            cell::Cell,
            ffi::OsStr,
            fs,
            os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
            rc::Rc,
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };
        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut found = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                found.extend(descendants(&widget));
            }
            found
        }
        fn until(mut ready: impl FnMut() -> bool, reason: &str) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready() {
                assert!(
                    Instant::now() < deadline,
                    "new folder tab timed out: {reason}"
                );
                for _ in 0..16 {
                    if !glib::MainContext::default().iteration(false) {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        assert!(matches!(
            std::env::var("GDK_BACKEND").unwrap().as_str(),
            "x11" | "wayland"
        ));
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-open-folder-tab-{}-{nonce}",
            std::process::id()
        )));
        let parent = fixture.0.join("parent");
        let other = fixture.0.join("other");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&parent)
            .unwrap();
        fs::DirBuilder::new().mode(0o700).create(&other).unwrap();
        let raw_name = OsStr::from_bytes(b"folder%\x80");
        let raw_folder = parent.join(raw_name);
        let other_folder = parent.join("other-folder");
        fs::create_dir(&raw_folder).unwrap();
        fs::create_dir(&other_folder).unwrap();
        fs::write(raw_folder.join("child.txt"), b"original raw folder").unwrap();
        fs::write(
            other_folder.join("older-request-only"),
            b"older folder request",
        )
        .unwrap();
        fs::write(parent.join("regular.txt"), b"ordinary file").unwrap();
        std::os::unix::fs::symlink(raw_name, parent.join("folder-link")).unwrap();
        fs::write(other.join("other-marker.txt"), b"newer normal navigation").unwrap();
        for index in 0..400 {
            fs::write(parent.join(format!("item-{index:03}.txt")), b"filler").unwrap();
        }
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.OpenFolderTabAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &parent,
            &fixture.0,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        let (list, selection, model) = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let list = widget.downcast::<gtk::ListView>().ok()?;
                let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
                let model = selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()?;
                Some((list, selection, model))
            })
            .unwrap();
        let address = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .unwrap();
        let action =
            |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
        let tabs = || {
            descendants(window.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .filter(|button| button.action_name().as_deref() == Some("win.activate-tab"))
                .count()
        };
        let at = |path: &Path, count: u32| {
            until(
                || {
                    window.title().as_deref()
                        == Some(crate::browser_title(path.as_os_str()).as_str())
                        && model.n_items() == count
                },
                "the exact tab directory committed",
            )
        };
        let choose = |names: &[&OsStr]| {
            selection.unselect_all();
            for name in names {
                let row = (0..model.n_items())
                    .find(|row| model.native_name_at(*row).as_deref() == Some(name))
                    .unwrap();
                selection.select_item(row, false);
            }
            assert!(list.grab_focus());
        };
        let selected_names = || {
            crate::selection::positions(&selection.selection())
                .map(|row| model.native_name_at(row).unwrap())
                .collect::<Vec<_>>()
        };
        let status_has = |text: &str| {
            descendants(window.upcast_ref()).iter().any(|widget| {
                widget
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.text() == text)
            })
        };
        at(&parent, 404);
        assert_eq!(tabs(), 1);
        for (names, message) in [
            (vec![OsStr::new("regular.txt")], "请选择一个文件夹。"),
            (vec![OsStr::new("folder-link")], "请选择一个文件夹。"),
            (
                vec![raw_name, OsStr::new("regular.txt")],
                "请选择要在新标签页打开的文件夹。",
            ),
        ] {
            choose(&names);
            action("win.open-folder-in-tab");
            assert_eq!(tabs(), 1);
            assert!(status_has(message));
        }
        choose(&[raw_name]);
        address.grab_focus();
        action("win.open-folder-in-tab");
        assert_eq!(tabs(), 1);
        assert!(list.grab_focus());
        let adjustment = list.vadjustment().unwrap();
        until(
            || adjustment.upper() > adjustment.page_size() + 2000.0,
            "the source viewport had a sizable scroll range",
        );
        adjustment.set_value(1800.0);
        until(
            || (adjustment.value() - 1800.0).abs() < 2.0,
            "the source tab scrolled independently of its selected folder",
        );
        let source_scroll = adjustment.value();
        assert!(
            app.accels_for_action("win.open-folder-in-tab")
                .iter()
                .any(|value| value.contains("Control") && value.contains("Return"))
        );
        action("win.open-folder-in-tab");
        at(&raw_folder, 1);
        assert_eq!(tabs(), 2);
        assert_eq!(
            model.native_name_at(0).as_deref(),
            Some(OsStr::new("child.txt"))
        );
        action("win.previous-tab");
        at(&parent, 404);
        until(
            || {
                selected_names() == [raw_name.to_owned()]
                    && (adjustment.value() - source_scroll).abs() < 35.0
            },
            "returning to the source tab restored its selected raw folder and viewport",
        );
        action("win.next-tab");
        at(&raw_folder, 1);
        action("win.close-tab");
        at(&parent, 404);
        assert_eq!(tabs(), 1);

        let bad_view_seen = Rc::new(Cell::new(false));
        fn wrong_rows(model: &impl IsA<gio::ListModel>) -> bool {
            (0..model.n_items()).any(|row| {
                model
                    .item(row)
                    .and_downcast::<glib::BoxedAnyObject>()
                    .is_some_and(|item| {
                        matches!(
                            item.borrow::<crate::row_model::RowPresentation>()
                                .name
                                .as_str(),
                            "replacement-tab-only" | "older-request-only"
                        )
                    })
            })
        }
        list.connect_model_notify({
            let seen = bad_view_seen.clone();
            move |list| {
                if list.model().is_some_and(|model| wrong_rows(&model)) {
                    seen.set(true);
                }
            }
        });
        selection.connect_items_changed({
            let seen = bad_view_seen.clone();
            move |model, _, _, _| {
                if wrong_rows(model) {
                    seen.set(true);
                }
            }
        });
        choose(&[raw_name]);
        let held = fixture.0.join("held-original-folder");
        fs::rename(&raw_folder, &held).unwrap();
        fs::create_dir(&raw_folder).unwrap();
        fs::write(
            raw_folder.join("replacement-tab-only"),
            b"replacement must not open",
        )
        .unwrap();
        action("win.open-folder-in-tab");
        until(
            || status_has("文件夹已变化或不可访问，未打开新标签页。"),
            "the selected old child identity refused a same-name replacement",
        );
        assert_eq!(tabs(), 1);
        assert_eq!(
            window.title().as_deref(),
            Some(crate::browser_title(parent.as_os_str()).as_str())
        );
        assert!(!bad_view_seen.get());
        let refresh = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let button = widget.downcast::<gtk::Button>().ok()?;
                (button.action_name().as_deref() == Some("win.refresh")).then_some(button)
            })
            .unwrap();
        refresh.emit_clicked();
        until(
            || status_has("404 项") && model.n_items() == 404,
            "the source listing explicitly refreshed before the late-request cases",
        );
        choose(&[OsStr::new("other-folder")]);
        action("win.open-folder-in-tab");
        selection.unselect_all();
        until(
            || status_has("选区已变化，未打开新标签页。"),
            "changing the same source selection canceled a completed pending folder request",
        );
        assert_eq!(tabs(), 1);
        assert!(!bad_view_seen.get());
        choose(&[OsStr::new("other-folder")]);
        action("win.open-folder-in-tab");
        action("win.location");
        address.set_text(&crate::native_path::path_text(&other).0);
        address.emit_activate();
        at(&other, 1);
        assert_eq!(tabs(), 1);
        assert_eq!(
            model.native_name_at(0).as_deref(),
            Some(OsStr::new("other-marker.txt"))
        );
        assert!(
            !bad_view_seen.get(),
            "an older folder completion changed a newer normal navigation"
        );
        assert_eq!(
            fs::read(held.join("child.txt")).unwrap(),
            b"original raw folder"
        );
        assert_eq!(
            fs::read(raw_folder.join("replacement-tab-only")).unwrap(),
            b"replacement must not open"
        );
        window.close();
        println!(
            "GTK4 folder tab: exact raw directory opened independently while the old tab retained its selection and viewport"
        );
        println!(
            "GTK4 folder tab: wrong kinds, stale child identity, changed selection and newer navigation never rebound a late tab request"
        );
    }

    #[test]
    #[ignore = "requires a private X11 or Wayland display; run in its own process"]
    fn native_tabs_restore_selection_and_scroll_by_exact_view_context() {
        use gtk4::{self as gtk, gio, glib, prelude::*};
        use std::{
            ffi::OsStr,
            fs,
            os::unix::{
                ffi::OsStrExt,
                fs::{DirBuilderExt, MetadataExt},
            },
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };

        fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
            let mut found = vec![widget.clone()];
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                found.extend(descendants(&widget));
            }
            found
        }
        fn until(mut ready: impl FnMut() -> bool, reason: &str) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready() {
                assert!(Instant::now() < deadline, "tab view timed out: {reason}");
                for _ in 0..16 {
                    if !glib::MainContext::default().iteration(false) {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        assert!(matches!(
            std::env::var("GDK_BACKEND").unwrap().as_str(),
            "x11" | "wayland"
        ));
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("jwm-tab-view-{}-{nonce}", std::process::id())),
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let a = fixture.0.join("A");
        let b = fixture.0.join("B");
        let c = fixture.0.join("C");
        for (path, prefix, count) in [(&a, "item", 400), (&b, "b-item", 200), (&c, "c-item", 200)] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
            for index in 0..count {
                fs::write(path.join(format!("{prefix}-{index:03}.txt")), b"filler").unwrap();
            }
        }
        let ordinary = OsStr::new("item-080-ordinary.txt");
        let raw = OsStr::from_bytes(b"item-081-raw%\x80.txt");
        let lookalike = OsStr::new("item-081-raw%\u{fffd}.txt");
        let b_name = OsStr::new("b-item-060-selected.txt");
        let c_name = OsStr::new("c-item-040-selected.txt");
        fs::write(a.join(ordinary), b"ordinary original").unwrap();
        fs::write(a.join(raw), b"raw original").unwrap();
        fs::write(a.join(lookalike), b"unselected lookalike").unwrap();
        fs::write(b.join(b_name), b"B original").unwrap();
        fs::write(c.join(c_name), b"C original").unwrap();
        let raw_identity = fs::metadata(a.join(raw)).unwrap();
        let ordinary_identity = fs::metadata(a.join(ordinary)).unwrap();

        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.TabViewAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &a,
            &fixture.0,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        let (list, selection, model) = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let list = widget.downcast::<gtk::ListView>().ok()?;
                let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
                let model = selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()?;
                Some((list, selection, model))
            })
            .unwrap();
        let address = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .unwrap();
        let action =
            |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
        let names = || {
            let mut names = crate::selection::positions(&selection.selection())
                .map(|row| model.native_name_at(row).unwrap())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let at = |path: &Path| {
            until(
                || {
                    window.title().as_deref()
                        == Some(crate::browser_title(path.as_os_str()).as_str())
                        && model.n_items() as usize == fs::read_dir(path).unwrap().count()
                },
                "the active tab's complete native directory committed",
            );
        };
        let visit = |path: &Path| {
            action("win.location");
            address.set_text(&crate::native_path::path_text(path).0);
            address.emit_activate();
            at(path);
        };
        let select = |wanted: &[&OsStr]| {
            selection.unselect_all();
            for name in wanted {
                let row = (0..model.n_items())
                    .find(|row| model.native_name_at(*row).as_deref() == Some(name))
                    .unwrap();
                selection.select_item(row, false);
            }
        };
        let adjustment = list.vadjustment().unwrap();
        let scroll_to = |name: &OsStr| {
            until(
                || adjustment.upper() > adjustment.page_size() + 1500.0,
                "the virtual list laid out a sizable scroll range",
            );
            let row = (0..model.n_items())
                .find(|row| model.native_name_at(*row).as_deref() == Some(name))
                .unwrap();
            let target = (row as f64 * adjustment.upper() / model.n_items() as f64 - 80.0).clamp(
                adjustment.lower(),
                adjustment.upper() - adjustment.page_size(),
            );
            adjustment.set_value(target);
            until(
                || (adjustment.value() - target).abs() < 2.0,
                "the user's list offset was applied",
            );
            assert!(adjustment.value() > 500.0);
            adjustment.value()
        };
        let restored = |path: &Path, expected: &[&OsStr], scroll: f64| {
            at(path);
            let mut wanted = expected
                .iter()
                .map(|name| name.to_os_string())
                .collect::<Vec<_>>();
            wanted.sort();
            until(
                || names() == wanted && (adjustment.value() - scroll).abs() < 35.0,
                "the exact selection and saved viewport returned together",
            );
        };
        at(&a);
        select(&[raw, ordinary]);
        let a_scroll = scroll_to(ordinary);
        action("win.new-tab");
        at(&a);
        visit(&b);
        select(&[b_name]);
        let b_scroll = scroll_to(b_name);
        action("win.previous-tab");
        restored(&a, &[ordinary, raw], a_scroll);
        action("win.next-tab");
        restored(&b, &[b_name], b_scroll);

        let held_raw = fixture.0.join("held-raw-original");
        fs::rename(a.join(raw), &held_raw).unwrap();
        fs::write(a.join(raw), b"raw same-name replacement").unwrap();
        fs::write(a.join("000-before.txt"), b"reordered row").unwrap();
        assert_ne!(fs::metadata(a.join(raw)).unwrap().ino(), raw_identity.ino());
        action("win.previous-tab");
        restored(&a, &[ordinary], a_scroll);
        assert!(!names().contains(&lookalike.to_owned()));
        action("win.close-tab");
        restored(&b, &[b_name], b_scroll);
        action("win.reopen-tab");
        restored(&a, &[ordinary], a_scroll);
        visit(&c);
        select(&[c_name]);
        let c_scroll = scroll_to(c_name);
        action("win.back");
        restored(&a, &[ordinary], a_scroll);
        action("win.forward");
        restored(&c, &[c_name], c_scroll);
        let held_ordinary = fixture.0.join("held-ordinary-original");
        fs::rename(a.join(ordinary), &held_ordinary).unwrap();
        fs::write(a.join(ordinary), b"ordinary same-name replacement").unwrap();
        assert_ne!(
            fs::metadata(a.join(ordinary)).unwrap().ino(),
            ordinary_identity.ino()
        );
        action("win.back");
        restored(&a, &[], a_scroll);
        action("win.forward");
        restored(&c, &[c_name], c_scroll);
        assert_eq!(fs::read(&held_raw).unwrap(), b"raw original");
        assert_eq!(fs::read(&held_ordinary).unwrap(), b"ordinary original");
        assert_eq!(fs::read(a.join(raw)).unwrap(), b"raw same-name replacement");
        assert_eq!(
            fs::read(a.join(lookalike)).unwrap(),
            b"unselected lookalike"
        );
        window.close();
        println!(
            "GTK4 tab view: exact raw multi-selection and sizable scroll offsets survived tab switches and closed-tab reopening"
        );
        println!(
            "GTK4 tab view: Back/Forward kept disjoint view states and same-name replacement inodes stayed unselected"
        );
    }
}
