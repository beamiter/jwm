//! Directory snapshots prepared off the GTK thread and projected on demand.
use crate::{
    path_query::PathQuery,
    remote_docker::{DockerListing, FileWitness},
    remote_location::{RemoteEntry, RemoteEntryKind},
};
use gtk4::{gio, glib, glib::subclass::prelude::ObjectSubclassIsExt, prelude::*};
use jwm_file_core::{DirectoryOrder, DirectorySortKey};
use std::{cell::RefCell, collections::HashMap, ffi::OsStr, ops::Range, sync::Arc};

#[derive(Clone, Default)]
pub(super) struct Snapshot {
    entries: Arc<Vec<RemoteEntry>>,
    indices: Arc<Projection>,
    docker: Option<Arc<DockerWitnesses>>,
    weight_bytes: usize,
}

struct DockerWitnesses {
    container: Arc<str>,
    rows: Vec<Option<FileWitness>>,
}

impl Snapshot {
    pub(super) fn new(mut entries: Vec<RemoteEntry>) -> Self {
        entries.sort_unstable_by(|left, right| compare_name(left, &right.name, right.kind));
        Self::from_sorted(entries, None)
    }

    pub(super) fn from_docker(listing: DockerListing) -> Self {
        let Some(container) = listing.container.filter(|_| !listing.witnesses.is_empty()) else {
            return Self::new(listing.entries);
        };
        let mut rows: Vec<_> = listing.entries.into_iter().zip(listing.witnesses).collect();
        rows.sort_unstable_by(|(left, _), (right, _)| compare_name(left, &right.name, right.kind));
        let (entries, rows) = rows.into_iter().unzip();
        Self::from_sorted(
            entries,
            Some(DockerWitnesses {
                container: Arc::from(container),
                rows,
            }),
        )
    }

    fn from_sorted(entries: Vec<RemoteEntry>, docker: Option<DockerWitnesses>) -> Self {
        let indices = Projection::new(&entries, None);
        // Estimate owned row and index allocations once on the scan worker.
        let weight_bytes = entries.iter().fold(
            entries
                .capacity()
                .saturating_mul(size_of::<RemoteEntry>())
                .saturating_add(indices.weight_bytes()),
            |weight, entry| weight.saturating_add(entry.name.capacity()),
        );
        let witness_bytes = docker.as_ref().map_or(0, |data| {
            data.container.len() + data.rows.capacity() * size_of::<Option<FileWitness>>()
        });
        Self {
            entries: Arc::new(entries),
            indices: Arc::new(indices),
            docker: docker.map(Arc::new),
            weight_bytes: weight_bytes.saturating_add(witness_bytes),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn weight_bytes(&self) -> usize {
        self.weight_bytes
    }

    pub(super) fn entry(&self, source: u32) -> Option<&RemoteEntry> {
        self.entries.get(source as usize)
    }

    pub(super) fn docker_witness(&self, source: u32) -> Option<(Arc<str>, FileWitness)> {
        let docker = self.docker.as_ref()?;
        Some((
            docker.container.clone(),
            docker.rows.get(source as usize).copied().flatten()?,
        ))
    }

    pub(super) fn prepare_order(
        &self,
        order: DirectoryOrder,
        cancel: &gio::Cancellable,
    ) -> Option<OrderProjection> {
        if cancel.is_cancelled() {
            return None;
        }
        if order == DirectoryOrder::NameAscending {
            return Some(OrderProjection::default());
        }

        let mut indices: Vec<_> = (0..row_count(self.len())).collect();
        if order == DirectoryOrder::NameDescending {
            let directories = self
                .entries
                .partition_point(is_directory)
                .min(indices.len());
            indices[..directories].reverse();
            indices[directories..].reverse();
        } else {
            indices.sort_unstable_by(|&left, &right| {
                order.compare_keys(
                    sort_key(&self.entries[left as usize]),
                    sort_key(&self.entries[right as usize]),
                )
            });
        }
        if cancel.is_cancelled() {
            return None;
        }

        let mut ranks = vec![0; indices.len()];
        for (rank, &source) in (0..).zip(&indices) {
            ranks[source as usize] = rank;
        }
        let projection = Projection::new(&self.entries, Some(indices));
        (!cancel.is_cancelled()).then(|| OrderProjection {
            order,
            ordered: Some(Arc::new(OrderedRows { projection, ranks })),
        })
    }
}

fn is_directory(entry: &RemoteEntry) -> bool {
    entry.kind == RemoteEntryKind::Directory
}

fn sort_key(entry: &RemoteEntry) -> DirectorySortKey<'_> {
    DirectorySortKey {
        is_directory: is_directory(entry),
        name: &entry.name,
        bytes: entry.size,
        modified: entry.modified,
    }
}

fn compare_name(left: &RemoteEntry, name: &OsStr, kind: RemoteEntryKind) -> std::cmp::Ordering {
    (left.kind != RemoteEntryKind::Directory)
        .cmp(&(kind != RemoteEntryKind::Directory))
        .then_with(|| left.name.as_encoded_bytes().cmp(name.as_encoded_bytes()))
}

#[derive(Clone, Default)]
pub(super) struct OrderProjection {
    order: DirectoryOrder,
    // Name ascending already uses the canonical snapshot and needs neither index.
    ordered: Option<Arc<OrderedRows>>,
}

struct OrderedRows {
    projection: Projection,
    ranks: Vec<u32>,
}

impl OrderProjection {
    pub(super) fn order(&self) -> DirectoryOrder {
        self.order
    }

    pub(super) fn weight_bytes(&self) -> usize {
        self.ordered.as_ref().map_or(0, |rows| {
            rows.projection
                .weight_bytes()
                .saturating_add(rows.ranks.capacity().saturating_mul(size_of::<u32>()))
        })
    }

    fn projection(&self) -> Option<&Projection> {
        self.ordered.as_ref().map(|rows| &rows.projection)
    }

    fn rank(&self, source: u32) -> u32 {
        self.ordered
            .as_ref()
            .map_or(source, |rows| rows.ranks[source as usize])
    }
}

#[derive(Default)]
pub(super) struct Projection {
    indices: Option<Vec<u32>>,
    visible: Vec<u32>,
    hidden_span: Option<Range<u32>>,
}

impl Projection {
    fn new(entries: &[RemoteEntry], indices: Option<Vec<u32>>) -> Self {
        let count = indices.as_ref().map_or(entries.len(), Vec::len);
        let mut visible = Vec::with_capacity(count);
        let mut hidden_span = None;
        for position in 0..row_count(count) {
            let index = indices
                .as_ref()
                .map_or(position, |indices| indices[position as usize]);
            if is_hidden(&entries[index as usize]) {
                hidden_span.get_or_insert(position..position + 1).end = position + 1;
            } else {
                visible.push(index);
            }
        }
        Self {
            indices,
            visible,
            hidden_span,
        }
    }

    pub(super) fn matching(
        snapshot: &Snapshot,
        order: &OrderProjection,
        text: &str,
        cancel: &gio::Cancellable,
    ) -> Option<Self> {
        let query = PathQuery::new(text);
        let mut matching = Vec::new();
        let ordered = order.projection().and_then(|p| p.indices.as_deref());
        for rank in 0..row_count(snapshot.len()) {
            if rank % 128 == 0 && cancel.is_cancelled() {
                return None;
            }
            let index = ordered.map_or(rank, |rows| rows[rank as usize]);
            let entry = &snapshot.entries[index as usize];
            if query.matches(&[&jwm_file_core::display_native_name(&entry.name)]) {
                matching.push(index);
            }
        }
        (!cancel.is_cancelled()).then(|| Self::new(&snapshot.entries, Some(matching)))
    }

    pub(super) fn weight_bytes(&self) -> usize {
        self.visible
            .capacity()
            .saturating_add(self.indices.as_ref().map_or(0, Vec::capacity))
            .saturating_mul(size_of::<u32>())
            .saturating_add(size_of::<Self>())
    }
}

fn row_count(len: usize) -> u32 {
    len.try_into().unwrap_or(u32::MAX)
}

pub(super) fn is_hidden(entry: &RemoteEntry) -> bool {
    entry.name.as_encoded_bytes().starts_with(b".")
}

#[derive(Default)]
struct Rows {
    snapshot: Snapshot,
    order: OrderProjection,
    filter: Option<Arc<Projection>>,
    show_hidden: bool,
    live: HashMap<u32, glib::WeakRef<glib::BoxedAnyObject>>,
    sweep_at: usize,
}

impl Rows {
    fn projection(&self) -> &Projection {
        self.filter
            .as_deref()
            .or_else(|| self.order.projection())
            .unwrap_or(&self.snapshot.indices)
    }

    fn display_count(&self) -> u32 {
        if self.show_hidden {
            row_count(
                self.projection()
                    .indices
                    .as_ref()
                    .map_or(self.snapshot.len(), Vec::len),
            )
        } else {
            row_count(self.projection().visible.len())
        }
    }

    fn source_position(&self, position: u32) -> Option<u32> {
        let projection = self.projection();
        if self.show_hidden {
            if let Some(indices) = &projection.indices {
                indices.get(position as usize).copied()
            } else {
                (position < self.display_count()).then_some(position)
            }
        } else {
            projection.visible.get(position as usize).copied()
        }
    }
}

mod imp {
    use super::*;
    use gio::subclass::prelude::*;

    #[derive(Default)]
    pub struct RemoteRowModel {
        pub(super) rows: RefCell<Rows>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RemoteRowModel {
        const NAME: &'static str = "JwmRemoteRowModel";
        type Type = super::RemoteRowModel;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for RemoteRowModel {}

    impl ListModelImpl for RemoteRowModel {
        fn item_type(&self) -> glib::Type {
            glib::BoxedAnyObject::static_type()
        }

        fn n_items(&self) -> u32 {
            self.rows.borrow().display_count()
        }

        fn item(&self, position: u32) -> Option<glib::Object> {
            let mut rows = self.rows.borrow_mut();
            let index = rows.source_position(position)?;
            if let Some(item) = rows.live.get(&index).and_then(glib::WeakRef::upgrade) {
                return Some(item.upcast());
            }
            let item = glib::BoxedAnyObject::new(rows.snapshot.entries[index as usize].clone());
            // The same source row retains its live object when the hidden filter changes.
            if rows.live.len() >= rows.sweep_at {
                rows.live.retain(|_, weak| weak.upgrade().is_some());
                rows.sweep_at = rows.live.len().saturating_mul(2).max(512);
            }
            rows.live.insert(index, item.downgrade());
            Some(item.upcast())
        }
    }
}

glib::wrapper! {
    pub struct RemoteRowModel(ObjectSubclass<imp::RemoteRowModel>) @implements gio::ListModel;
}

impl RemoteRowModel {
    pub(super) fn new() -> Self {
        glib::Object::new()
    }

    pub(super) fn replace(
        &self,
        snapshot: Snapshot,
        show_hidden: bool,
        order: OrderProjection,
        filter: Option<Arc<Projection>>,
    ) {
        let before = self.n_items();
        let after = {
            let mut rows = self.imp().rows.borrow_mut();
            rows.snapshot = snapshot;
            rows.order = order;
            rows.filter = filter;
            rows.show_hidden = show_hidden;
            rows.live.clear();
            rows.sweep_at = 512;
            rows.display_count()
        };
        if before != 0 || after != 0 {
            self.items_changed(0, before, after);
        }
    }

    pub(super) fn show_hidden(&self) -> bool {
        self.imp().rows.borrow().show_hidden
    }

    pub(super) fn set_show_hidden(&self, show_hidden: bool) {
        let changed = {
            let mut rows = self.imp().rows.borrow_mut();
            if rows.show_hidden == show_hidden {
                return;
            }
            let before = rows.display_count();
            rows.show_hidden = show_hidden;
            let after = rows.display_count();
            rows.projection().hidden_span.as_ref().map(|span| {
                let full_count = if show_hidden { after } else { before };
                let suffix = full_count - span.end;
                (
                    span.start,
                    before - span.start - suffix,
                    after - span.start - suffix,
                )
            })
        };
        if let Some((start, removed, added)) = changed
            && removed != added
        {
            self.items_changed(start, removed, added);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.imp().rows.borrow().snapshot.entries.is_empty()
    }

    pub(super) fn ordering(&self) -> OrderProjection {
        self.imp().rows.borrow().order.clone()
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        self.imp().rows.borrow().snapshot.clone()
    }

    pub(super) fn projection(&self) -> Option<Arc<Projection>> {
        self.imp().rows.borrow().filter.clone()
    }

    pub(super) fn is_filtered(&self) -> bool {
        self.imp().rows.borrow().filter.is_some()
    }

    pub(super) fn set_projection(&self, order: OrderProjection, filter: Option<Arc<Projection>>) {
        let before = self.n_items();
        let after = {
            let mut rows = self.imp().rows.borrow_mut();
            if rows.order.order() == order.order() && rows.filter.is_none() && filter.is_none() {
                return;
            }
            rows.order = order;
            rows.filter = filter;
            rows.display_count()
        };
        if before != 0 || after != 0 {
            self.items_changed(0, before, after);
        }
    }

    pub(super) fn entry(&self, position: u32) -> Option<RemoteEntry> {
        let rows = self.imp().rows.borrow();
        rows.snapshot
            .entry(rows.source_position(position)?)
            .cloned()
    }

    pub(super) fn docker_witness(&self, position: u32) -> Option<(Arc<str>, FileWitness)> {
        let rows = self.imp().rows.borrow();
        rows.snapshot
            .docker_witness(rows.source_position(position)?)
    }

    pub(super) fn entries_at(&self, positions: impl Iterator<Item = u32>) -> Vec<RemoteEntry> {
        let rows = self.imp().rows.borrow();
        positions
            .filter_map(|position| rows.snapshot.entry(rows.source_position(position)?))
            .cloned()
            .collect()
    }

    pub(super) fn source_position(&self, position: u32) -> Option<u32> {
        self.imp().rows.borrow().source_position(position)
    }

    pub(super) fn matching_position(&self, name: &OsStr, kind: RemoteEntryKind) -> Option<u32> {
        let source = {
            let rows = self.imp().rows.borrow();
            let entries = &rows.snapshot.entries;
            let start = entries.partition_point(|entry| compare_name(entry, name, kind).is_lt());
            let mut matching = entries[start..]
                .iter()
                .take_while(|entry| compare_name(entry, name, kind).is_eq())
                .enumerate()
                .filter(|(_, entry)| entry.kind == kind);
            let (offset, _) = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            u32::try_from(start + offset).ok()?
        };
        self.display_position(source)
    }

    pub(super) fn display_position(&self, source: u32) -> Option<u32> {
        let rows = self.imp().rows.borrow();
        if source as usize >= rows.snapshot.len() {
            return None;
        }
        let rank = rows.order.rank(source);
        let indices = if rows.show_hidden {
            let Some(indices) = rows
                .filter
                .as_ref()
                .and_then(|projection| projection.indices.as_ref())
            else {
                return Some(rank);
            };
            indices
        } else {
            &rows.projection().visible
        };
        indices
            .binary_search_by_key(&rank, |&index| rows.order.rank(index))
            .ok()
            .map(|position| position as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, ffi::OsString, os::unix::ffi::OsStringExt, rc::Rc};

    fn entry(name: impl Into<OsString>, kind: RemoteEntryKind) -> RemoteEntry {
        RemoteEntry {
            name: name.into(),
            kind,
            size: None,
            modified: None,
        }
    }

    #[test]
    fn large_snapshot_keeps_full_native_rows_and_materializes_only_requested_objects() {
        let model = RemoteRowModel::new();
        let raw = OsString::from_vec(b"z-raw\xff\n".to_vec());
        let mut entries: Vec<_> = (0..99_999)
            .rev()
            .map(|index| entry(format!("entry-{index:05}"), RemoteEntryKind::File))
            .collect();
        entries.push(entry(raw.clone(), RemoteEntryKind::File));
        let snapshot = Snapshot::new(entries);
        assert_eq!(snapshot.len(), 100_000);
        let retained = snapshot.clone();
        assert!(Arc::ptr_eq(&retained.entries, &snapshot.entries));
        assert!(Arc::ptr_eq(&retained.indices, &snapshot.indices));
        assert!(snapshot.weight_bytes() > snapshot.len() * size_of::<RemoteEntry>());
        model.replace(snapshot, false, OrderProjection::default(), None);
        assert_eq!(model.n_items(), 100_000);
        assert!(model.imp().rows.borrow().live.is_empty());
        assert!(model.item(100_000).is_none());
        assert_eq!(model.entry(0).unwrap().name, "entry-00000");
        let all = model.entries_at(0..100_000);
        assert_eq!(all.len(), 100_000);
        assert_eq!(all.last().unwrap().name, raw);
        assert!(model.imp().rows.borrow().live.is_empty());
        let last = model
            .item(99_999)
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap();
        assert_eq!(last.borrow::<RemoteEntry>().name, raw);
        for index in 0..2048 {
            assert!(model.item(index).is_some());
        }
        assert!(model.imp().rows.borrow().live.len() <= 512);
        assert_eq!(
            Some(last.clone().upcast::<glib::Object>()),
            model.item(99_999)
        );
        let order = retained
            .prepare_order(DirectoryOrder::NameDescending, &gio::Cancellable::new())
            .unwrap();
        model.set_projection(order, None);
        assert_eq!(model.n_items(), 100_000);
        assert_eq!(model.entry(99_999).unwrap().name, "entry-00000");
        assert_eq!(Some(last.upcast::<glib::Object>()), model.item(0));
    }

    #[test]
    fn hidden_projection_keeps_visible_row_identity_and_reports_only_affected_span() {
        let model = RemoteRowModel::new();
        model.replace(
            Snapshot::new(vec![
                entry("a-file", RemoteEntryKind::File),
                entry("b-dir", RemoteEntryKind::Directory),
                entry(".d-dir", RemoteEntryKind::Directory),
                entry(".c-file", RemoteEntryKind::File),
                entry("-a-dir", RemoteEntryKind::Directory),
            ]),
            false,
            OrderProjection::default(),
            None,
        );
        let changed = Rc::new(Cell::new(None));
        model.connect_items_changed({
            let changed = changed.clone();
            move |_, start, removed, added| changed.set(Some((start, removed, added)))
        });
        assert_eq!(model.n_items(), 3);
        let selected = model.item(1).unwrap();
        assert_eq!(model.entry(1).unwrap().name, "b-dir");
        let source = model.source_position(1).unwrap();
        model.set_show_hidden(true);
        assert_eq!(model.n_items(), 5);
        assert_eq!(changed.get(), Some((1, 1, 3)));
        assert_eq!(model.display_position(source), Some(2));
        assert_eq!(model.item(2), Some(selected));
        let hidden = model.source_position(1).unwrap();
        model.set_show_hidden(false);
        assert_eq!(changed.get(), Some((1, 3, 1)));
        assert_eq!(model.display_position(source), Some(1));
        assert_eq!(model.display_position(hidden), None);
    }

    #[test]
    fn name_filter_composes_with_hidden_items_and_matches_exact_native_display() {
        let model = RemoteRowModel::new();
        let raw = OsString::from_vec(b"Raw \xff report".to_vec());
        let raw_hidden = OsString::from_vec(b".raw \xff Report".to_vec());
        model.replace(
            Snapshot::new(vec![
                entry(raw.clone(), RemoteEntryKind::File),
                entry(raw_hidden.clone(), RemoteEntryKind::Directory),
                entry("raw � report", RemoteEntryKind::File),
                entry(r"raw \xFF report", RemoteEntryKind::File),
                entry("different", RemoteEntryKind::File),
            ]),
            false,
            OrderProjection::default(),
            None,
        );
        let source = model.snapshot();
        let order = model.ordering();
        let cancel = gio::Cancellable::new();
        let filter = Projection::matching(&source, &order, r"rAw \xff REPORT", &cancel).unwrap();
        let expected_entry = (0..model.n_items())
            .find(|&position| model.entry(position).unwrap().name == raw)
            .unwrap();
        let original = model.item(expected_entry).unwrap();
        model.set_projection(order.clone(), Some(Arc::new(filter)));
        assert_eq!(model.n_items(), 1);
        assert_eq!(model.entry(0).unwrap().name, raw);
        assert_eq!(model.item(0), Some(original.clone()));
        model.set_show_hidden(true);
        assert_eq!(model.n_items(), 2);
        assert_eq!(model.entry(0).unwrap().name, raw_hidden);
        assert_eq!(model.item(1), Some(original));
        model.set_projection(order.clone(), None);
        assert_eq!(model.n_items(), 5);
        assert!(!model.is_filtered());
        cancel.cancel();
        assert!(Projection::matching(&source, &order, "raw", &cancel).is_none());
    }

    #[test]
    fn selection_lookup_requires_exact_native_name_and_kind() {
        let model = RemoteRowModel::new();
        let raw = OsString::from_vec(b"raw-\xff\n".to_vec());
        model.replace(
            Snapshot::new(vec![
                entry("raw-�\n", RemoteEntryKind::File),
                entry(raw.clone(), RemoteEntryKind::Directory),
                entry(raw.clone(), RemoteEntryKind::File),
            ]),
            false,
            OrderProjection::default(),
            None,
        );
        assert_eq!(
            model.matching_position(&raw, RemoteEntryKind::Directory),
            Some(0)
        );
        assert_eq!(
            model.matching_position(&raw, RemoteEntryKind::Symlink),
            None
        );
        let file = model
            .matching_position(&raw, RemoteEntryKind::File)
            .unwrap();
        assert_eq!(model.entry(file).unwrap().name, raw);
        model.replace(
            Snapshot::new(vec![
                entry(raw.clone(), RemoteEntryKind::File),
                entry(raw.clone(), RemoteEntryKind::File),
            ]),
            true,
            OrderProjection::default(),
            None,
        );
        assert_eq!(model.matching_position(&raw, RemoteEntryKind::File), None);
    }

    #[test]
    fn ordered_matches_preserve_raw_name_ties_and_missing_metadata() {
        use std::time::{Duration, UNIX_EPOCH};

        let native = OsString::from_vec(b"report-\xff".to_vec());
        let measured = |name, bytes, seconds| RemoteEntry {
            size: Some(bytes),
            modified: Some(UNIX_EPOCH + Duration::from_secs(seconds)),
            ..entry(name, RemoteEntryKind::File)
        };
        let snapshot = Snapshot::new(vec![
            entry("report-folder", RemoteEntryKind::Directory),
            entry("report-link", RemoteEntryKind::Symlink),
            measured("report-a".into(), 16, 4),
            measured(native.clone(), 16, 4),
            measured("report-z".into(), 1, 2),
            measured(".report-hidden".into(), 25, 7),
            measured("unrelated".into(), 50, 1),
        ]);
        let model = RemoteRowModel::new();
        model.replace(snapshot.clone(), false, OrderProjection::default(), None);
        let native_row = model
            .matching_position(&native, RemoteEntryKind::File)
            .unwrap();
        let source = model.source_position(native_row).unwrap();
        let object = model.item(native_row).unwrap();
        let cancel = gio::Cancellable::new();

        for how in [
            DirectoryOrder::SizeDescending,
            DirectoryOrder::ModifiedDescending,
        ] {
            let order = snapshot.prepare_order(how, &cancel).unwrap();
            let filter = Projection::matching(&snapshot, &order, "report", &cancel).unwrap();
            model.set_projection(order, Some(Arc::new(filter)));
            assert_eq!(
                model
                    .entries_at(0..model.n_items())
                    .into_iter()
                    .map(|row| row.name)
                    .collect::<Vec<_>>(),
                [
                    "report-folder".into(),
                    "report-a".into(),
                    native.clone(),
                    "report-z".into(),
                    "report-link".into(),
                ]
            );
            assert_eq!(model.display_position(source), Some(2));
            assert_eq!(model.item(2), Some(object.clone()));
        }
        model.set_show_hidden(true);
        assert_eq!(model.entry(1).unwrap().name, ".report-hidden");
        assert_eq!(model.display_position(source), Some(3));
        cancel.cancel();
        assert!(
            snapshot
                .prepare_order(DirectoryOrder::SizeAscending, &cancel)
                .is_none()
        );
    }
}
