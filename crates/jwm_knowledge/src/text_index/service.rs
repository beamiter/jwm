//! Drive authorized index work without a Files window or display connection.

use super::{
    FilesystemIdentity, IndexRefreshOutcome, LiveIndexWatch, Result, TextIndex, TextIndexError,
    refresh::worker_lock,
};
use crate::store::{IndexRefreshJob, Root, SpaceId, Store, profile_directory_from_environment};
use jwm_file_core::{Cancellation, ScopedFlock};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const IDLE_INTERVAL: Duration = Duration::from_secs(1);
const ACTIVE_INTERVAL: Duration = Duration::from_millis(150);
const WATCH_RETRY: Duration = Duration::from_secs(3);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Run as the current Knowledge profile's background index worker.
/// A successfully running peer already holds the lease when this returns
/// immediately.
pub fn run_index_service() -> Result<()> {
    let directory = profile_directory_from_environment()?;
    let witness = Store::profile_witness_from_environment()?;
    let Some((profile, store)) = ServiceProfile::open(directory, witness)? else {
        return Ok(());
    };
    let index = TextIndex::from_environment()?;
    let cancel = Cancellation::default();
    let mut service = Service::default();
    let mut discovery_delay = IDLE_INTERVAL;
    loop {
        profile.verify()?;
        match service.poll(&store, &index, &cancel) {
            Ok(changed) => {
                discovery_delay = IDLE_INTERVAL;
                thread::sleep(if changed {
                    ACTIVE_INTERVAL
                } else {
                    IDLE_INTERVAL
                });
            }
            Err(error) => {
                eprintln!("jwm-contentd: list Knowledge roots: {error}");
                thread::sleep(discovery_delay);
                discovery_delay = (discovery_delay * 2).min(MAX_BACKOFF);
            }
        }
    }
}

struct ServiceProfile {
    directory: PathBuf,
    witness: FilesystemIdentity,
    database: FilesystemIdentity,
    lease_identity: FilesystemIdentity,
    _directory_fd: File,
    _database_fd: File,
    _lease: ScopedFlock<File>,
}

impl ServiceProfile {
    fn open(directory: PathBuf, expected: (u64, u64)) -> Result<Option<(Self, Store)>> {
        let directory_fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&directory)?;
        let metadata = directory_fd.metadata()?;
        if (metadata.dev(), metadata.ino()) != expected {
            return Err(profile_changed());
        }
        let Some(lease) = worker_lock(&directory.join("contentd.lock"))? else {
            return Ok(None);
        };
        let store = Store::at(&directory)?;
        let database_fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join("knowledge.sqlite"))?;
        let profile = Self {
            directory,
            witness: metadata.into(),
            database: database_fd.metadata()?.into(),
            lease_identity: lease.metadata()?.into(),
            _directory_fd: directory_fd,
            _database_fd: database_fd,
            _lease: lease,
        };
        profile.verify()?;
        Ok(Some((profile, store)))
    }

    fn verify(&self) -> Result<()> {
        let current =
            |path: &Path, directory: bool, expected: &FilesystemIdentity| -> Result<bool> {
                let metadata = fs::symlink_metadata(path)?;
                let right_kind = if directory {
                    metadata.is_dir()
                } else {
                    metadata.is_file() && metadata.nlink() == 1
                };
                Ok(right_kind
                    && metadata.uid() == unsafe { libc::geteuid() }
                    && metadata.mode() & 0o077 == 0
                    && &FilesystemIdentity::from(metadata) == expected)
            };
        if !current(&self.directory, true, &self.witness)?
            || !current(
                &self.directory.join("knowledge.sqlite"),
                false,
                &self.database,
            )?
            || !current(
                &self.directory.join("contentd.lock"),
                false,
                &self.lease_identity,
            )?
        {
            return Err(profile_changed());
        }
        Ok(())
    }
}

fn profile_changed() -> TextIndexError {
    io::Error::other("Knowledge profile changed while the index worker was running").into()
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
struct SourceKey {
    path: PathBuf,
    identity: Vec<u8>,
}

impl From<&Root> for SourceKey {
    fn from(root: &Root) -> Self {
        Self {
            path: root.path.clone(),
            identity: root.identity.clone(),
        }
    }
}

struct Target {
    root: Root,
    spaces: Vec<SpaceId>,
    jobs: Vec<IndexRefreshJob>,
}

fn targets(store: &Store) -> Result<BTreeMap<SourceKey, Target>> {
    let mut targets = BTreeMap::<_, Target>::new();
    for (space, _) in store.spaces()? {
        for root in store.roots(space)? {
            targets
                .entry(SourceKey::from(&root))
                .or_insert_with(|| Target {
                    root,
                    spaces: Vec::new(),
                    jobs: Vec::new(),
                })
                .spaces
                .push(space);
        }
        for job in store.pending_index_refreshes(space)? {
            if let Some(target) = targets.get_mut(&SourceKey::from(job.root()))
                && target.spaces.contains(&space)
            {
                target.jobs.push(job);
            }
        }
    }
    Ok(targets)
}

struct Source {
    watch: Option<(SpaceId, LiveIndexWatch)>,
    watch_after: Instant,
    retry_after: Instant,
    retry: Duration,
    over_budget: Vec<IndexRefreshJob>,
}

impl Source {
    fn new(now: Instant) -> Self {
        Self {
            watch: None,
            watch_after: now,
            retry_after: now,
            retry: IDLE_INTERVAL,
            over_budget: Vec::new(),
        }
    }

    fn refresh_failed(&mut self, jobs: &[IndexRefreshJob], error: TextIndexError) {
        if matches!(&error, TextIndexError::Catalog(cause) if cause.is::<jwm_content_index::ResearchLimit>())
        {
            // Keep the durable requests and any previous index. Only pause this
            // exact batch: an explicit refresh issues a fresh request token.
            self.over_budget = jobs.to_vec();
            eprintln!("jwm-contentd: pausing oversized Knowledge source: {error}");
        } else {
            self.failed(error);
        }
    }

    fn failed(&mut self, error: TextIndexError) {
        self.watch = None;
        self.retry_after = Instant::now() + self.retry;
        self.retry = (self.retry * 2).min(MAX_BACKOFF);
        eprintln!("jwm-contentd: update Knowledge source: {error}");
    }

    fn recovered(&mut self) {
        self.retry = IDLE_INTERVAL;
        self.retry_after = Instant::now();
    }
}

#[derive(Default)]
struct Service {
    sources: BTreeMap<SourceKey, Source>,
    last_job: Option<SourceKey>,
}

impl Service {
    fn poll(&mut self, store: &Store, index: &TextIndex, cancel: &Cancellation) -> Result<bool> {
        let targets = targets(store)?;
        let mut changed = false;
        self.sources.retain(|key, _| targets.contains_key(key));
        for (key, target) in &targets {
            let now = Instant::now();
            let source = self
                .sources
                .entry(key.clone())
                .or_insert_with(|| Source::new(now));
            if source
                .watch
                .as_ref()
                .is_some_and(|(space, _)| !target.spaces.contains(space))
            {
                source.watch = None;
                source.watch_after = now;
                source.recovered();
            }
            if Instant::now() < source.retry_after {
                continue;
            }
            match Self::step_watch(source, target, store, index, cancel) {
                Ok(update) => changed |= update,
                Err(error) => source.failed(error),
            }
        }

        // A slow source should not prevent later sources from getting a turn.
        // A single round starts at most one complete scan.
        let now = Instant::now();
        let eligible = || {
            targets.iter().filter(|(key, target)| {
                let source = &self.sources[*key];
                !target.jobs.is_empty()
                    && source.over_budget != target.jobs
                    && source.retry_after <= now
            })
        };
        let next = eligible()
            .find(|(key, _)| self.last_job.as_ref().is_none_or(|last| *key > last))
            .or_else(|| eligible().next());
        if let Some((key, target)) = next {
            self.last_job = Some(key.clone());
            let source = self.sources.get_mut(key).expect("discovered source");
            let job = target
                .jobs
                .iter()
                .find(|job| {
                    source
                        .watch
                        .as_ref()
                        .is_some_and(|(space, _)| *space == job.space)
                })
                .unwrap_or(&target.jobs[0]);
            match index.run_index_refresh(store, job, cancel) {
                Ok(IndexRefreshOutcome::Indexed(_)) => {
                    source.recovered();
                    if source.watch.is_none() {
                        source.watch_after = Instant::now();
                    }
                    changed = true;
                    // This full scan started after these requests were seen.
                    // The exact old token cannot acknowledge a newer request.
                    for other in target.jobs.iter().filter(|other| *other != job) {
                        store.finish_index_refresh(other)?;
                    }
                }
                Ok(IndexRefreshOutcome::Superseded) => source.recovered(),
                Ok(IndexRefreshOutcome::Waiting) => {
                    source.retry_after = Instant::now() + IDLE_INTERVAL;
                }
                Err(error) => source.refresh_failed(&target.jobs, error),
            }
        }
        Ok(changed)
    }

    fn step_watch(
        source: &mut Source,
        target: &Target,
        store: &Store,
        index: &TextIndex,
        cancel: &Cancellation,
    ) -> Result<bool> {
        let now = Instant::now();
        if source.watch.is_none() && now >= source.watch_after {
            source.watch_after = now + WATCH_RETRY;
            let published = match index.existing_catalog(&target.root)? {
                Some(catalog) => catalog
                    .scope_at(&target.root.path)?
                    .is_some_and(|scope| scope.is_indexed()),
                None => false,
            };
            if published {
                let space = target
                    .jobs
                    .first()
                    .map_or(target.spaces[0], |job| job.space);
                source.watch = index
                    .watch_index_source(store, space, &target.root, cancel)?
                    .map(|watch| (space, watch));
            }
        }
        if let Some((space, watch)) = &mut source.watch
            && (target.jobs.is_empty() || target.jobs.iter().any(|job| job.space == *space))
        {
            let update = index.step_index_source(store, *space, watch, cancel)?;
            source.recovered();
            return Ok(update != super::LiveIndexUpdate::Idle);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{local_source::root_identity, markdown::new_id};
    use std::os::unix::fs::DirBuilderExt;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("jwm-contentd-{}", new_id().unwrap()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn root(&self, name: &str) -> Root {
            let path = self.0.join(name);
            fs::create_dir(&path).unwrap();
            let identity = root_identity(&path).unwrap().key_bytes().to_vec();
            Root { path, identity }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn oversized_request_waits_for_a_new_token_without_blocking_other_roots() {
        let _worker = super::super::INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let cancel = Cancellation::default();
        let space = store.create_space("Research").unwrap();
        let outputs = fixture.root("outputs");
        let other = fixture.root("reports");
        for root in [&outputs, &other] {
            store.allow_root(space, &root.path, &root.identity).unwrap();
            fs::write(root.path.join("note.md"), "Measured subject").unwrap();
        }

        let original = store.request_index_refresh(space, &outputs).unwrap();
        let mut worker = Service::default();
        let mut source = Source::new(Instant::now());
        source.refresh_failed(
            std::slice::from_ref(&original),
            TextIndexError::Catalog(jwm_content_index::ResearchLimit::Payload.into()),
        );
        worker.sources.insert(SourceKey::from(&outputs), source);
        store.request_index_refresh(space, &other).unwrap();
        assert!(worker.poll(&store, &index, &cancel).unwrap());
        assert_eq!(store.pending_index_refreshes(space).unwrap(), [original]);
        assert!(!index.catalog_directory(&outputs).exists());

        store.request_index_refresh(space, &outputs).unwrap();
        assert!(worker.poll(&store, &index, &cancel).unwrap());
        assert!(
            index
                .index_revision(&store, space, &outputs)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn background_worker_coalesces_shared_jobs_and_observes_authorized_edits() {
        let _worker = super::super::INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let cancel = Cancellation::default();
        let first = store.create_space("First").unwrap();
        let second = store.create_space("Second").unwrap();
        let shared = fixture.root("shared");
        let unindexed = fixture.root("unindexed");
        for space in [first, second] {
            store
                .allow_root(space, &shared.path, &shared.identity)
                .unwrap();
        }
        store
            .allow_root(first, &unindexed.path, &unindexed.identity)
            .unwrap();
        let document = shared.path.join("research.md");
        fs::write(&document, "Initial measured subject").unwrap();
        fs::write(unindexed.path.join("private.md"), "Unindexed private text").unwrap();
        let mut worker = Service::default();
        assert!(!worker.poll(&store, &index, &cancel).unwrap());
        assert!(!index.catalog_directory(&shared).exists());
        assert!(!index.catalog_directory(&unindexed).exists());

        store.request_index_refresh(first, &shared).unwrap();
        store.request_index_refresh(second, &shared).unwrap();
        assert!(worker.poll(&store, &index, &cancel).unwrap());
        assert!(store.pending_index_refreshes(first).unwrap().is_empty());
        assert!(store.pending_index_refreshes(second).unwrap().is_empty());
        for space in [first, second] {
            assert_eq!(
                index
                    .search(&store, space, "measured subject", &cancel)
                    .unwrap()
                    .hits
                    .len(),
                1
            );
        }
        let shared_key = SourceKey::from(&shared);
        // Watch startup reconciles the interval before ownership was acquired.
        assert!(worker.poll(&store, &index, &cancel).unwrap());
        assert_eq!(
            worker.sources[&shared_key]
                .watch
                .as_ref()
                .map(|(space, _)| *space),
            Some(first)
        );
        assert!(worker.poll(&store, &index, &cancel).unwrap());
        assert!(store.pending_index_refreshes(first).unwrap().is_empty());

        fs::write(&document, "Exact result from watcher").unwrap();
        assert!(worker.poll(&store, &index, &cancel).unwrap());
        assert_eq!(
            index
                .search(&store, second, "from watcher", &cancel)
                .unwrap()
                .hits
                .len(),
            1
        );
        assert!(!index.catalog_directory(&unindexed).exists());

        store.revoke_root(first, &shared.path).unwrap();
        worker.poll(&store, &index, &cancel).unwrap();
        assert_eq!(
            worker.sources[&shared_key]
                .watch
                .as_ref()
                .map(|(space, _)| *space),
            Some(second)
        );
        store.revoke_root(second, &shared.path).unwrap();
        worker.poll(&store, &index, &cancel).unwrap();
        assert!(!worker.sources.contains_key(&shared_key));
    }

    #[test]
    fn background_lease_is_exclusive_and_detects_a_replaced_profile_database() {
        let fixture = Fixture::new();
        let directory = fixture.0.join("profile");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let metadata = directory.metadata().unwrap();
        let witness = (metadata.dev(), metadata.ino());
        let (first, original) = ServiceProfile::open(directory.clone(), witness)
            .unwrap()
            .unwrap();
        assert!(
            ServiceProfile::open(directory.clone(), witness)
                .unwrap()
                .is_none()
        );
        first.verify().unwrap();

        fs::rename(
            directory.join("knowledge.sqlite"),
            directory.join("former.sqlite"),
        )
        .unwrap();
        let replacement = Store::at(&directory).unwrap();
        assert!(first.verify().is_err());
        assert!(
            ServiceProfile::open(directory.clone(), witness)
                .unwrap()
                .is_none()
        );
        drop(first);
        assert!(ServiceProfile::open(directory, witness).unwrap().is_some());
        drop((original, replacement));
    }
}
