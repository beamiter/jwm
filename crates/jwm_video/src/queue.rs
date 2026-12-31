use super::*;
use std::collections::VecDeque;

const LIMIT: usize = 128;

/// A single occurrence in a live queue. Two enqueues of the same path,
/// including a restore, always produce distinct handles. Holding a handle
/// keeps only the display path alive, never the pinned file descriptor.
#[derive(Clone, Debug)]
pub struct QueuedVideo(Arc<Path>);

impl QueuedVideo {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl PartialEq for QueuedVideo {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for QueuedVideo {}

struct Entry {
    video: QueuedVideo,
    stamp: Vec<u8>,
    file: File,
}
#[derive(Default)]
pub(crate) struct Queue {
    entries: VecDeque<Entry>,
}
impl Entry {
    fn pin(path: &Path, expected: Option<&[u8]>) -> Result<Self, String> {
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|e| e.to_string())?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("Queue accepts regular local video files".into());
        }
        let stamp = resume::stamp(&metadata);
        if expected.is_some_and(|value| value != stamp) {
            return Err("Queued video changed; enqueue it again explicitly".into());
        }
        Ok(Self {
            video: QueuedVideo(Arc::from(path)),
            stamp,
            file,
        })
    }
}
impl Engine {
    pub fn queued_paths(&self) -> Vec<PathBuf> {
        self.queued_paths_if_changed(&[]).unwrap_or_default()
    }
    /// Clone the ordered paths only when the displayed queue needs to change.
    /// A poisoned lock retains the existing empty-snapshot behavior.
    pub fn queued_paths_if_changed(&self, shown: &[PathBuf]) -> Option<Vec<PathBuf>> {
        self.queue_if_changed(
            shown,
            |video, path| video.path() == path,
            |video| video.path().to_owned(),
        )
    }

    /// Snapshot by occurrence for interactive rows, including path-identical
    /// replacements. Unchanged refreshes allocate nothing.
    pub fn queued_videos_if_changed(&self, shown: &[QueuedVideo]) -> Option<Vec<QueuedVideo>> {
        self.queue_if_changed(shown, QueuedVideo::eq, QueuedVideo::clone)
    }

    fn queue_if_changed<T>(
        &self,
        shown: &[T],
        same: impl Fn(&QueuedVideo, &T) -> bool,
        snapshot: impl Fn(&QueuedVideo) -> T,
    ) -> Option<Vec<T>> {
        let Ok(queue) = self.inner.queue.lock() else {
            return (!shown.is_empty()).then(Vec::new);
        };
        if queue.entries.len() == shown.len()
            && queue
                .entries
                .iter()
                .zip(shown)
                .all(|(entry, item)| same(&entry.video, item))
        {
            return None;
        }
        Some(
            queue
                .entries
                .iter()
                .map(|entry| snapshot(&entry.video))
                .collect(),
        )
    }

    pub fn has_queued_paths(&self) -> bool {
        self.inner
            .queue
            .lock()
            .is_ok_and(|queue| !queue.entries.is_empty())
    }

    pub fn enqueue(&self, paths: &[PathBuf]) -> Result<(), String> {
        if self.is_remote() {
            return Err("Queues are available for local videos".into());
        }
        if paths.is_empty() {
            return Ok(());
        }
        let mut queue = self.inner.queue.lock().map_err(|e| e.to_string())?;
        if queue.entries.len() + paths.len() > LIMIT {
            return Err("Queue is limited to 128 videos".into());
        }
        let entries = paths
            .iter()
            .map(|p| Entry::pin(p, None))
            .collect::<Result<Vec<_>, _>>()?;
        let original_len = queue.entries.len();
        queue.entries.extend(entries);
        if let Err(error) = self.persist_queue(&queue) {
            queue.entries.truncate(original_len);
            return Err(error);
        }
        Ok(())
    }
    fn persist_queue(&self, queue: &Queue) -> Result<(), String> {
        if let Some(store) = self
            .inner
            .resume
            .lock()
            .map_err(|e| e.to_string())?
            .as_mut()
        {
            store.save_queue_refs(
                queue
                    .entries
                    .iter()
                    .map(|e| (e.video.path(), e.stamp.as_slice())),
            )?;
        }
        Ok(())
    }
    pub fn remove_queued_if(&self, index: usize, expected: &Path) -> Result<(), String> {
        self.remove_matching(|queue| {
            queue
                .entries
                .get(index)
                .filter(|entry| entry.video.path() == expected)
                .map(|_| index)
        })
    }
    /// Remove the intended occurrence even if an earlier row has disappeared.
    pub fn remove_queued_video(&self, video: &QueuedVideo) -> Result<(), String> {
        self.remove_matching(|queue| queue.entries.iter().position(|entry| &entry.video == video))
    }
    fn remove_matching(&self, find: impl FnOnce(&Queue) -> Option<usize>) -> Result<(), String> {
        let mut q = self.inner.queue.lock().map_err(|e| e.to_string())?;
        let index = find(&q).ok_or("Queue changed; select the current entry again")?;
        let removed = q
            .entries
            .remove(index)
            .ok_or("Queue entry is no longer available")?;
        if let Err(error) = self.persist_queue(&q) {
            q.entries.insert(index, removed);
            return Err(error);
        }
        Ok(())
    }
    pub fn restore_queue(&self) -> Result<(), String> {
        if self.is_remote() {
            return Err("Queues are available for local videos".into());
        }
        let saved = self
            .inner
            .resume
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .ok_or("Playback history unavailable")?
            .load_queue()?;
        let entries = saved
            .iter()
            .map(|(p, s)| Entry::pin(p, Some(s)))
            .collect::<Result<VecDeque<_>, _>>()?;
        self.inner.queue.lock().map_err(|e| e.to_string())?.entries = entries;
        Ok(())
    }
    /// Queue transitions start at zero; history activation retains saved resume state.
    pub fn play_next(&self) -> Result<bool, String> {
        if self.is_remote() {
            return Err("Queues are available for local videos".into());
        }
        let mut q = self.inner.queue.lock().map_err(|e| e.to_string())?;
        let Some(entry) = q.entries.front() else {
            return Ok(false);
        };
        if resume::stamp(&entry.file.metadata().map_err(|e| e.to_string())?) != entry.stamp {
            return Err("Queued video changed; enqueue it again explicitly".into());
        }
        self.open_versioned_mode(entry.video.path(), Some(&entry.stamp), false)?;
        q.entries.pop_front();
        if let Err(error) = self.persist_queue(&q) {
            self.notice(format!("Queue retention failed: {error}"));
        }
        Ok(true)
    }
    pub fn playback_history(&self) -> Result<Vec<SavedPlayback>, String> {
        self.inner
            .resume
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .ok_or("Playback history unavailable")?
            .history()
    }
    pub fn open_history(&self, saved: &SavedPlayback) -> Result<(), String> {
        self.open_versioned(&saved.path, Some(&saved.stamp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn occurrence_removal_tracks_moves_rollback_and_restore() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-occurrences-{}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let path = root.join("duplicate.mp4");
        std::fs::write(&path, b"fixture").unwrap();
        let state = root.join("state");
        let engine = Engine::new(true).unwrap();
        engine.enable_resume(&state).unwrap();
        engine.enqueue(&vec![path.clone(); 3]).unwrap();
        let shown = engine.queued_videos_if_changed(&[]).unwrap();
        assert_ne!(shown[0], shown[1]);
        assert_eq!(shown[0].path(), shown[1].path());
        assert_eq!(engine.queued_videos_if_changed(&shown), None);
        let db = rusqlite::Connection::open(state.join("resume.sqlite3")).unwrap();
        db.execute_batch("CREATE TRIGGER reject_remove BEFORE DELETE ON video_queue BEGIN SELECT RAISE(ABORT,'remove fault'); END;").unwrap();
        assert!(
            engine
                .remove_queued_video(&shown[0])
                .unwrap_err()
                .contains("remove fault")
        );
        assert_eq!(engine.queued_videos_if_changed(&shown), None);
        db.execute_batch("DROP TRIGGER reject_remove").unwrap();

        engine.remove_queued_video(&shown[0]).unwrap();
        engine.enqueue(std::slice::from_ref(&path)).unwrap();
        let changed = engine.queued_videos_if_changed(&shown).unwrap();
        assert_eq!(&changed[..2], &shown[1..]);
        assert!(!shown.contains(&changed[2]));
        assert!(engine.remove_queued_video(&shown[0]).is_err());
        engine.remove_queued_video(&shown[2]).unwrap();
        let remaining = engine.queued_videos_if_changed(&changed).unwrap();
        assert_eq!(remaining, [shown[1].clone(), changed[2].clone()]);

        engine.restore_queue().unwrap();
        let restored = engine.queued_videos_if_changed(&remaining).unwrap();
        assert_eq!(restored.len(), 2);
        assert!(engine.remove_queued_video(&remaining[0]).is_err());
        assert_eq!(engine.queued_videos_if_changed(&restored), None);
        engine.remove_queued_video(&restored[0]).unwrap();
        engine.remove_queued_video(&restored[1]).unwrap();
        assert_eq!(engine.queued_videos_if_changed(&restored), Some(vec![]));
        engine.shutdown().unwrap();
        drop(engine);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_atomic_selection_and_stale_remove_guard() {
        let root =
            std::env::temp_dir().join(format!("jwm-video-queue-select-{}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let a = root.join("a");
        let b = root.join("b");
        std::fs::write(&a, b"one").unwrap();
        std::fs::write(&b, b"two").unwrap();
        let engine = Engine::new(true).unwrap();
        assert!(engine.enqueue(&[a.clone(), root.join("missing")]).is_err());
        assert!(engine.queued_paths().is_empty());
        assert!(!engine.has_queued_paths());
        assert_eq!(engine.queued_paths_if_changed(&[]), None);
        engine.enqueue(&[a.clone(), b.clone()]).unwrap();
        assert!(engine.remove_queued_if(0, &b).is_err());
        assert_eq!(engine.queued_paths(), [a.clone(), b.clone()]);
        assert!(engine.has_queued_paths());
        let shown = engine.queued_paths_if_changed(&[]).unwrap();
        assert_eq!(shown, [a.clone(), b.clone()]);
        assert_eq!(engine.queued_paths_if_changed(&shown), None);
        assert_eq!(
            engine.queued_paths_if_changed(&[b.clone(), a.clone()]),
            Some(shown.clone())
        );
        engine.remove_queued_if(0, &a).unwrap();
        assert!(engine.remove_queued_if(0, &a).is_err());
        assert!(engine.enqueue(&vec![a.clone(); 128]).is_err());
        assert_eq!(engine.queued_paths(), std::slice::from_ref(&b));
        assert_eq!(
            engine.queued_paths_if_changed(&shown),
            Some(vec![b.clone()])
        );
        let shown = engine.queued_paths();
        engine.enqueue(&[b.clone(), b.clone()]).unwrap();
        assert_eq!(
            engine.queued_paths_if_changed(&shown),
            Some(vec![b.clone(); 3])
        );
        engine.remove_queued_if(1, &b).unwrap();
        engine.remove_queued_if(1, &b).unwrap();
        assert_eq!(engine.queued_paths_if_changed(&shown), None);
        engine.remove_queued_if(0, &b).unwrap();
        assert!(!engine.has_queued_paths());
        assert_eq!(engine.queued_paths_if_changed(&shown), Some(vec![]));
        engine.shutdown().unwrap();
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }
}
