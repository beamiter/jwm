use gtk::prelude::*;
use jwm_music::effects::{ReplayGain, Settings as EffectSettings};
use jwm_music::gapless::{PreparedGapless, QueueToken};
use jwm_music::lyrics::{
    self, Document as LyricsDocument, Reply as LyricsReply, Request as LyricsRequest,
};
use jwm_music::{
    Library, QueueEntry, QueuePlayback, ScanCancellationSet, SearchRevision, Track, audio::Engine,
};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

// Opt-in, bounded diagnostics for transport intent ordering. Never print
// paths, metadata, queue IDs, or environment contents.
fn trace_transport(event: &'static str, generation: u64, current: Option<u64>, queued: bool) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    static START: OnceLock<Instant> = OnceLock::new();
    static COUNT: AtomicU64 = AtomicU64::new(0);
    if !*ENABLED.get_or_init(|| {
        std::env::var_os("JWM_MUSIC_TRACE_TRANSPORT").as_deref() == Some(std::ffi::OsStr::new("1"))
    }) {
        return;
    }
    let sequence = COUNT.fetch_add(1, Ordering::Relaxed);
    if sequence < 128 {
        let elapsed = START.get_or_init(Instant::now).elapsed().as_micros();
        eprintln!(
            "MUSIC_TRANSPORT seq={sequence} us={elapsed} event={event} generation={generation} current={current:?} queued={queued}"
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MusicCommand {
    PlayPause,
    Stop,
    Next,
    Previous,
    PlayQueue,
    Enqueue,
    RemoveQueued,
    ClearQueue,
    AddFolder,
    ScanFolder,
    RemoveFolder,
    Search,
    Effects,
    ResetEffects,
}
impl MusicCommand {
    fn icon(self) -> &'static str {
        match self {
            Self::PlayPause | Self::PlayQueue => "media-playback-start-symbolic",
            Self::Stop => "media-playback-stop-symbolic",
            Self::Next => "media-skip-forward-symbolic",
            Self::Previous => "media-skip-backward-symbolic",
            Self::Enqueue => "list-add-symbolic",
            Self::RemoveQueued | Self::RemoveFolder => "list-remove-symbolic",
            Self::ClearQueue => "edit-clear-all-symbolic",
            Self::AddFolder => "folder-new-symbolic",
            Self::ScanFolder => "view-refresh-symbolic",
            Self::Search => "system-search-symbolic",
            Self::Effects => "preferences-system-symbolic",
            Self::ResetEffects => "edit-undo-symbolic",
        }
    }

    fn descriptor(self) -> jwm_content_ui::Command<Self> {
        use MusicCommand::*;
        let (title, keywords, shortcut): (
            &'static str,
            &'static [&'static str],
            Option<&'static str>,
        ) = match self {
            PlayPause => (
                "Play or pause",
                &["transport", "resume", "播放", "暂停", "继续"],
                Some("Ctrl+P"),
            ),
            Stop => ("Stop playback", &["transport", "halt", "停止播放"], None),
            Next => (
                "Next queued track",
                &["skip", "forward", "下一首", "队列"],
                None,
            ),
            Previous => (
                "Previous queued track",
                &["back", "restart", "上一首", "队列"],
                None,
            ),
            PlayQueue => ("Play queue", &["playlist", "resume", "播放队列"], None),
            Enqueue => (
                "Add selected track to queue",
                &["enqueue", "playlist", "加入队列", "添加到队列"],
                Some("Ctrl+Enter"),
            ),
            RemoveQueued => (
                "Remove selected queued track",
                &["playlist", "delete", "移出队列", "从队列移除"],
                None,
            ),
            ClearQueue => ("Clear queue", &["playlist", "empty", "清空队列"], None),
            AddFolder => (
                "Add music folder",
                &["library", "root", "import", "添加音乐文件夹", "导入"],
                None,
            ),
            ScanFolder => (
                "Scan selected music folder",
                &["library", "refresh", "index", "扫描音乐文件夹", "刷新"],
                None,
            ),
            RemoveFolder => (
                "Remove selected music folder",
                &["library", "root", "unindex", "移除音乐文件夹"],
                None,
            ),
            Search => (
                "Search music library",
                &["find", "artist", "album", "搜索音乐库", "歌手", "专辑"],
                None,
            ),
            Effects => (
                "Show audio effects",
                &["equalizer", "replaygain", "sound", "音效", "均衡器"],
                None,
            ),
            ResetEffects => (
                "Reset audio effects",
                &[
                    "equalizer",
                    "replaygain",
                    "neutral",
                    "重置音效",
                    "重置均衡器",
                ],
                None,
            ),
        };
        jwm_content_ui::Command {
            id: self,
            title,
            keywords,
            shortcut,
        }
    }
}

struct NowPlaying {
    id: u64,
    path: String,
}
#[derive(Clone, Copy)]
struct NavigationProof {
    current: i64,
    neighbor: i64,
    checked: Instant,
}
#[derive(Clone, Copy)]
struct RestoreSeek {
    generation: u64,
    position: i64,
    requested: bool,
    started: Instant,
    target_state: &'static str,
}
struct MusicControls {
    engine: Rc<Engine>,
    current: Rc<RefCell<Option<NowPlaying>>>,
    generation: Rc<Cell<u64>>,
    window: gtk::glib::WeakRef<gtk::ApplicationWindow>,
    queue_active: Rc<Cell<Option<i64>>>,
    queue_epoch: Rc<Cell<Option<i64>>>,
    next_proof: Rc<Cell<Option<NavigationProof>>>,
    previous_proof: Rc<Cell<Option<NavigationProof>>>,
    pending_transport: Rc<Cell<Option<(u64, &'static str)>>>,
    jobs: mpsc::SyncSender<PlaybackJob>,
    closing: Rc<Cell<bool>>,
    restore_seek: Rc<Cell<Option<RestoreSeek>>>,
}
impl MusicControls {
    fn suspend_queue(&self) {
        self.queue_active.set(None);
        self.queue_epoch.set(None);
        self.restore_seek.set(None);
        self.next_proof.set(None);
        self.previous_proof.set(None);
        if self.engine.disarm_gapless().is_err() {
            self.engine.stop();
        }
    }
}
impl jwm_mpris::Controls for MusicControls {
    fn snapshot(&self) -> jwm_mpris::Snapshot {
        let current = self.current.borrow();
        let metadata = self.engine.metadata();
        let duration = self.engine.duration();
        let mut snapshot = jwm_mpris::Snapshot {
            status: self.engine.status(),
            position_us: (self.engine.position() * 1_000_000.) as i64,
            volume: self.engine.current_volume(),
            can_play: self.engine.can_play(),
            can_seek: self.engine.can_seek(),
            length_us: (duration > 0. && duration < i64::MAX as f64 / 1_000_000.)
                .then_some((duration * 1_000_000.) as i64),
            ..Default::default()
        };
        if let Some(current) = current.as_ref() {
            snapshot.track_id = Some(format!("/org/jwm/Music/track_{}", current.id));
            snapshot.uri = gtk::gio::File::for_path(&current.path).uri().to_string();
            snapshot.title = if metadata.title.is_empty() {
                PathBuf::from(&current.path)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            } else {
                metadata.title
            };
            snapshot.artists = if metadata.artist.is_empty() {
                Vec::new()
            } else {
                vec![metadata.artist]
            };
            snapshot.album = metadata.album;
        }
        snapshot
    }
    fn can_go_previous(&self) -> bool {
        !self.closing.get()
            && self.pending_transport.get().is_none()
            && self.previous_proof.get().is_some_and(|proof| {
                self.queue_active.get() == Some(proof.current)
                    && proof.neighbor < proof.current
                    && proof.checked.elapsed() < Duration::from_millis(1500)
            })
    }
    fn previous(&self) -> Result<(), String> {
        if !self.can_go_previous() {
            return Err("No retrievable preceding queued track".into());
        }
        let before = self.queue_active.get().ok_or("No active music queue")?;
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.previous_proof.set(None);
        self.next_proof.set(None);
        self.pending_transport
            .set(Some((generation, self.engine.status())));
        if self
            .jobs
            .try_send(PlaybackJob::QueuePrevious(generation, before))
            .is_err()
        {
            self.pending_transport.set(None);
            return Err("Queue is busy. Try again.".into());
        }
        Ok(())
    }
    fn can_go_next(&self) -> bool {
        !self.closing.get()
            && self.pending_transport.get().is_none()
            && self.next_proof.get().is_some_and(|proof| {
                self.queue_active.get() == Some(proof.current)
                    && proof.neighbor > proof.current
                    && proof.checked.elapsed() < Duration::from_millis(1500)
            })
    }
    fn next(&self) -> Result<(), String> {
        if !self.can_go_next() {
            return Err("No retrievable following queued track".into());
        }
        let after = self.queue_active.get().ok_or("No active music queue")?;
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.next_proof.set(None);
        self.pending_transport
            .set(Some((generation, self.engine.status())));
        if self
            .jobs
            .try_send(PlaybackJob::QueueNext(generation, after))
            .is_err()
        {
            self.pending_transport.set(None);
            return Err("Queue is busy. Try again.".into());
        }
        Ok(())
    }
    fn command(&self, command: jwm_mpris::Command) -> Result<(), String> {
        use jwm_mpris::Command;
        if self.closing.get() && !matches!(command, Command::Raise | Command::Quit) {
            return Err("Queued playback is being saved before closing".into());
        }
        match command {
            Command::Play => {
                if let Some(mut restore) = self.restore_seek.get() {
                    restore.target_state = "Playing";
                    self.restore_seek.set(Some(restore));
                    return Ok(());
                }
                if let Some((id, _)) = self.pending_transport.get() {
                    self.pending_transport.set(Some((id, "Playing")));
                }
                self.engine.play()
            }
            Command::Pause => {
                if let Some(mut restore) = self.restore_seek.get() {
                    restore.target_state = "Paused";
                    self.restore_seek.set(Some(restore));
                    return Ok(());
                }
                if let Some((id, _)) = self.pending_transport.get() {
                    self.pending_transport.set(Some((id, "Paused")));
                }
                if self.engine.status() == "Stopped" {
                    Ok(())
                } else {
                    self.engine.pause()
                }
            }
            Command::Toggle => {
                if let Some(mut restore) = self.restore_seek.get() {
                    restore.target_state = if restore.target_state == "Playing" {
                        "Paused"
                    } else {
                        "Playing"
                    };
                    self.restore_seek.set(Some(restore));
                    return Ok(());
                }
                if let Some((id, state)) = self.pending_transport.get() {
                    self.pending_transport.set(Some((
                        id,
                        if state == "Playing" {
                            "Paused"
                        } else {
                            "Playing"
                        },
                    )));
                }
                if self.engine.playing() {
                    self.engine.pause()
                } else {
                    self.engine.play()
                }
            }
            Command::Stop => {
                self.restore_seek.set(None);
                self.generation.set(self.generation.get().wrapping_add(1));
                trace_transport(
                    "mpris-stop",
                    self.generation.get(),
                    None,
                    self.queue_active.get().is_some(),
                );
                self.pending_transport.set(None);
                self.engine.stop();
                Ok(())
            }
            Command::SeekTo(position) => {
                self.restore_seek.set(None);
                self.engine.seek(position as f64 / 1_000_000.)
            }
            Command::Volume(volume) => {
                self.engine.volume(volume);
                Ok(())
            }
            Command::Raise => {
                if let Some(window) = self.window.upgrade() {
                    window.present();
                }
                Ok(())
            }
            Command::Quit => {
                let window = self.window.clone();
                gtk::glib::timeout_add_local_once(Duration::from_millis(50), move || {
                    if let Some(window) = window.upgrade() {
                        window.close();
                    }
                });
                Ok(())
            }
        }
    }
}
fn acknowledged_transport(
    pending: &Cell<Option<(u64, &'static str)>>,
    generation: u64,
) -> Option<&'static str> {
    let (requested, state) = pending.get()?;
    if requested != generation {
        return None;
    }
    pending.set(None);
    Some(state)
}
struct QueryJob(u64, String);

// Coalesce changes within a main-loop turn, but don't wait for the next
// 50 ms playback/UI polling tick when the one-slot worker queue is available.
// The periodic tick remains a bounded retry for a busy worker or starved idle.
struct QueryDispatch {
    jobs: mpsc::SyncSender<QueryJob>,
    pending: RefCell<Option<QueryJob>>,
    idle: Cell<bool>,
}

impl QueryDispatch {
    fn new(jobs: mpsc::SyncSender<QueryJob>) -> Self {
        Self {
            jobs,
            pending: RefCell::new(None),
            idle: Cell::new(false),
        }
    }

    fn replace(&self, job: QueryJob) {
        *self.pending.borrow_mut() = Some(job);
    }

    // Return false only when a pending request could not reach the worker.
    // Never block the GTK thread or change the generation of a queued job.
    fn flush(&self) -> bool {
        let Some(job) = self.pending.borrow_mut().take() else {
            return true;
        };
        match self.jobs.try_send(job) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(job)) => {
                self.replace(job);
                true
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }

    fn schedule_idle(self: &Rc<Self>, action: impl FnOnce(&Self) + 'static) {
        if self.idle.replace(true) {
            return;
        }
        let dispatch = Rc::clone(self);
        gtk::glib::idle_add_local_once(move || {
            dispatch.idle.set(false);
            action(&dispatch);
        });
    }

    fn request(
        self: &Rc<Self>,
        job: QueryJob,
        window: gtk::glib::WeakRef<gtk::ApplicationWindow>,
        status: gtk::glib::WeakRef<gtk::Label>,
    ) {
        self.replace(job);
        self.schedule_idle(move |dispatch| {
            if window.upgrade().is_some()
                && !dispatch.flush()
                && let Some(status) = status.upgrade()
            {
                status.set_text("Music search worker is unavailable. Restart the application.");
            }
        });
    }
}

enum Job {
    Add(PathBuf),
    Scan(PathBuf, Arc<AtomicBool>),
    Remove(PathBuf),
}
// A StreamStart is visible to the player before the worker returns the new
// queue epoch. A close in that interval can only use that exact handover.
#[derive(Clone, Copy)]
enum CheckpointSession {
    Committed(QueueToken),
    Handover { generation: u64, target: i64 },
}
impl CheckpointSession {
    fn resolve(self, handover: Option<(u64, QueueToken)>) -> Option<QueueToken> {
        match self {
            Self::Committed(token) => Some(token),
            Self::Handover { generation, target } => handover
                .filter(|(id, token)| *id == generation && token.id == target)
                .map(|(_, token)| token),
        }
    }
}

struct Checkpoint {
    session: CheckpointSession,
    position_us: i64,
    state: &'static str,
}
impl Checkpoint {
    fn capture(session: CheckpointSession, engine: &Engine) -> Self {
        Self {
            session,
            position_us: (engine.position() * 1_000_000.) as i64,
            state: engine.status(),
        }
    }

    fn save(
        self,
        library: &mut Library,
        handover: Option<(u64, QueueToken)>,
        closing: bool,
    ) -> Result<bool, String> {
        let Some(token) = self.session.resolve(handover) else {
            // Removed or superseded during handover. Discard the checkpoint
            // just as the library does for a stale cursor or epoch.
            return Ok(false);
        };
        let playback = QueuePlayback {
            queue_id: token.id,
            session_epoch: token.epoch,
            position_us: self.position_us,
            state: self.state.into(),
        };
        if closing {
            library.save_queue_playback(&playback)
        } else {
            library.try_save_queue_playback(&playback)
        }
        .map_err(|error| error.to_string())
    }
}

enum PlaybackJob {
    Play(u64, PathBuf),
    Open(u64, PathBuf),
    QueueAdd(PathBuf),
    QueueRemove(i64),
    QueueClear,
    QueuePlay(u64, Option<i64>),
    QueueNext(u64, i64),
    QueuePrevious(u64, i64),
    QueueRead,
    NavigationProbe(i64),
    Checkpoint(Checkpoint, bool),
    GaplessCommit(u64, QueueToken, i64),
    QueueAutoNext(u64, QueueToken),
}
enum Event {
    Results(u64, Vec<Track>, Option<SearchRevision>),
    QueryError(u64, String),
    Roots(Vec<PathBuf>),
    Changed(String),
    Error(String),
    Audio(
        u64,
        std::fs::File,
        String,
        Option<(i64, i64)>,
        Option<QueuePlayback>,
        Option<PreparedGapless>,
    ),
    GaplessCommitted(u64, i64, i64, Option<PreparedGapless>),
    GaplessFailed(u64, String),
    CheckpointDone(bool, Result<bool, String>),
    Queue(Vec<QueueEntry>, String),
    QueueEnded(u64),
    NavigationProof(i64, Option<i64>, Option<i64>, Instant),
    PlaybackError(u64, String),
}
fn worker(jobs: mpsc::Receiver<Job>, events: mpsc::SyncSender<Event>) {
    let mut library = match Library::open_default() {
        Ok(library) => Some(library),
        Err(error) => {
            if events.send(Event::Error(error.to_string())).is_err() {
                return;
            }
            None
        }
    };
    if let Some(library) = &library
        && events
            .send(Event::Roots(library.roots().unwrap_or_default()))
            .is_err()
    {
        return;
    }
    while let Ok(job) = jobs.recv() {
        let Some(library) = library.as_mut() else {
            if events.send(Event::Error("Music library is unavailable. Check the state directory permissions and restart.".into())).is_err() { return; }
            continue;
        };
        let result = match job {
            Job::Add(path) => library
                .add_root(&path)
                .map(|_| Event::Changed("Folder added. Select it and scan to index music.".into())),
            Job::Remove(path) => library
                .remove_root(&path)
                .map(|_| Event::Changed("Folder removed from the library".into())),
            Job::Scan(path, cancel) => library.scan_cancellable(&path, cancel).map(|summary| {
                Event::Changed(format!(
                    "Indexed {}, unchanged {}, removed {}, rejected {}",
                    summary.indexed, summary.unchanged, summary.removed, summary.rejected
                ))
            }),
        };
        let changed = matches!(&result, Ok(Event::Changed(_)));
        let event = result.unwrap_or_else(|error| Event::Error(error.to_string()));
        if events.send(event).is_err() {
            return;
        }
        if changed
            && events
                .send(Event::Roots(library.roots().unwrap_or_default()))
                .is_err()
        {
            return;
        }
    }
}
// The one-slot FIFO may contain a request that became obsolete while the
// running query was busy. Skip it before entering SQLite, but keep the UI's
// generation checks for requests superseded during execution.
fn dispatch_latest_queries(
    jobs: mpsc::Receiver<QueryJob>,
    latest: &AtomicU64,
    mut respond: impl FnMut(u64, &str) -> bool,
) {
    if latest.load(Ordering::Acquire) == 0 && !respond(0, "") {
        return;
    }
    while let Ok(QueryJob(id, query)) = jobs.recv() {
        if id == latest.load(Ordering::Acquire) && !respond(id, &query) {
            return;
        }
    }
}

// Queue identity and order are authoritative. A catalog refresh or playback
// cursor update often changes no rows, or only the two current markers.
// Compare the visible fields, keeping the latest full entries for playback.
fn queue_row_updates(before: &[QueueEntry], after: &[QueueEntry]) -> Option<Vec<usize>> {
    if before.len() != after.len() {
        return None;
    }
    let mut updates = Vec::new();
    for (index, (old, new)) in before.iter().zip(after).enumerate() {
        if old.id != new.id {
            return None;
        }
        if old.path != new.path
            || old.title != new.title
            || old.current != new.current
            || old.unchanged != new.unchanged
        {
            updates.push(index);
        }
    }
    Some(updates)
}

fn queue_row_text(entry: &QueueEntry) -> String {
    let title = if entry.title.is_empty() {
        &entry.path
    } else {
        &entry.title
    };
    format!(
        "{}{}{}",
        if entry.current { "▶ " } else { "" },
        title,
        if entry.unchanged {
            ""
        } else {
            " — changed; add again"
        }
    )
}

fn queue_selected_index(entries: &[QueueEntry], selected: Option<i64>) -> Option<i32> {
    let selected = selected.or_else(|| {
        entries
            .iter()
            .find(|entry| entry.current)
            .map(|entry| entry.id)
    });
    selected
        .and_then(|id| entries.iter().position(|entry| entry.id == id))
        .and_then(|index| i32::try_from(index).ok())
}

fn queue_label(entry: &QueueEntry) -> gtk::Label {
    let label = gtk::Label::new(Some(&queue_row_text(entry)));
    label.set_xalign(0.);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_tooltip_text(Some(&entry.path));
    label
}

// The queue is append-only at enqueue time (ORDER BY q.id). Preserve every
// old row only when the incoming snapshot proves the exact existing ID prefix.
// A disappearing selection, unexpected widget, or reordered prefix must
// still use the established rebuild path.
fn queue_append_updates(before: &[QueueEntry], after: &[QueueEntry]) -> Option<Vec<usize>> {
    if before.is_empty() || after.len() <= before.len() || after.len() > 512 {
        return None;
    }
    if !after.windows(2).all(|pair| pair[0].id < pair[1].id) {
        return None;
    }
    queue_row_updates(before, &after[..before.len()])
}

fn try_append_queue_rows(
    list: &gtk::ListBox,
    before: &[QueueEntry],
    after: &[QueueEntry],
    selected: Option<i64>,
) -> bool {
    let Some(updates) = queue_append_updates(before, after) else {
        return false;
    };
    // Keep the exact selected row and its index, or the original empty
    // selection. If the established selection policy would change it,
    // use the rebuild path.
    let index = queue_selected_index(before, selected);
    if selected.is_some() && index.is_none()
        || list.selected_row().map(|row| row.index()) != index
        || queue_selected_index(after, selected) != index
        || list.row_at_index(before.len() as i32).is_some()
    {
        return false;
    }
    // Validate all existing rows before any mutation. This also protects a
    // duplicate title/path: IDs come from the model, not from label text.
    let mut labels = Vec::with_capacity(updates.len());
    let mut pending = updates.into_iter().peekable();
    for (index, entry) in before.iter().enumerate() {
        let Some(label) = list
            .row_at_index(index as i32)
            .and_then(|row| row.child())
            .and_then(|child| child.downcast::<gtk::Label>().ok())
        else {
            return false;
        };
        if label.tooltip_text().as_deref() != Some(entry.path.as_str())
            || label.text().as_str() != queue_row_text(entry)
        {
            return false;
        }
        if pending.peek() == Some(&index) {
            pending.next();
            labels.push((index, label));
        }
    }
    for (index, label) in labels {
        let entry = &after[index];
        label.set_label(&queue_row_text(entry));
        label.set_tooltip_text(Some(&entry.path));
    }
    for entry in &after[before.len()..] {
        list.append(&queue_label(entry));
    }
    true
}

fn refresh_queue_rows(
    list: &gtk::ListBox,
    entries: &[QueueEntry],
    updates: Option<Vec<usize>>,
    selected: Option<i64>,
) -> bool {
    // Validate the shape and all affected widgets before changing any label.
    // Unexpected UI state or changed IDs/order falls back to the old rebuild.
    let reuse = updates.and_then(|updates| {
        let count = i32::try_from(entries.len()).ok()?;
        if list.row_at_index(count).is_some()
            || (count > 0 && list.row_at_index(count - 1).is_none())
        {
            return None;
        }
        updates
            .iter()
            .map(|&index| {
                let row = list.row_at_index(i32::try_from(index).ok()?)?;
                let label = row.child()?.downcast::<gtk::Label>().ok()?;
                Some((index, label))
            })
            .collect::<Option<Vec<_>>>()
    });
    let reused = reuse.is_some();
    if let Some(labels) = reuse {
        for (index, label) in labels {
            let entry = &entries[index];
            label.set_label(&queue_row_text(entry));
            label.set_tooltip_text(Some(&entry.path));
        }
    } else {
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        for entry in entries {
            list.append(&queue_label(entry));
        }
    }
    let desired = queue_selected_index(entries, selected);
    if !reused || list.selected_row().map(|row| row.index()) != desired {
        list.unselect_all();
        if let Some(index) = desired {
            list.select_row(list.row_at_index(index).as_ref());
        }
    }
    reused
}

fn current_library_row(list: &gtk::ListBox, row: &gtk::ListBoxRow) -> bool {
    // A retained row may already have been removed by a newer result.
    // GTK's row index lookup is not safe on a detached row on all versions.
    // Verify its actual widget parent before consulting the list sequence.
    if !list.is_sensitive() || row.parent().as_ref() != Some(list.upcast_ref::<gtk::Widget>()) {
        return false;
    }
    let index = row.index();
    index >= 0 && list.row_at_index(index).as_ref() == Some(row)
}

fn refresh_library_rows(
    list: &gtk::ListBox,
    scroll: &gtk::ScrolledWindow,
    found: &[Track],
    identical_snapshot: bool,
) -> bool {
    // Only the already-selected top-of-list case is equivalent to the old
    // rebuild's reset behavior. Never preserve a different selection, focused
    // library row, scroll position, or a widget across catalog revisions.
    let focus_in_list = list
        .root()
        .and_then(|root| root.focus())
        .is_some_and(|focus| focus == *list.upcast_ref::<gtk::Widget>() || focus.is_ancestor(list));
    let top = scroll.vadjustment().value() == scroll.vadjustment().lower()
        && scroll.hadjustment().value() == scroll.hadjustment().lower();
    let reuse = identical_snapshot
        && !found.is_empty()
        && !list.is_sensitive()
        && !focus_in_list
        && top
        && list.selected_row().is_some_and(|row| row.index() == 0)
        && list.row_at_index(found.len() as i32).is_none()
        && found.iter().enumerate().all(|(index, track)| {
            list.row_at_index(index as i32)
                .and_then(|row| row.child())
                .and_then(|child| child.downcast::<gtk::Label>().ok())
                .is_some_and(|label| label.tooltip_text().as_deref() == Some(track.path.as_str()))
        });
    if !reuse {
        while let Some(child) = list.first_child() {
            list.remove(&child);
        }
        for track in found {
            let title = if track.title.is_empty() {
                PathBuf::from(&track.path)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            } else {
                track.title.clone()
            };
            let label = gtk::Label::new(Some(&format!(
                "{}\n{}  ·  {}",
                title, track.artist, track.album
            )));
            label.set_xalign(0.);
            label.set_margin_top(8);
            label.set_margin_bottom(8);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            label.set_tooltip_text(Some(&track.path));
            list.append(&label);
        }
    }
    // The caller publishes the new model before making the list actionable.
    reuse
}

// Read committed catalog snapshots on a separate connection while filesystem
// enumeration and metadata extraction occupy the mutation worker.
fn query_worker(
    jobs: mpsc::Receiver<QueryJob>,
    events: mpsc::SyncSender<Event>,
    mut library: jwm_music::Result<Library>,
    latest: &Arc<AtomicU64>,
    mut wake: impl FnMut(),
) {
    dispatch_latest_queries(jobs, latest, |id, query| {
        let generation = Arc::clone(latest);
        let result = library
            .as_mut()
            .map_err(|error| error.to_string())
            .and_then(|library| {
                library
                    .search_while_current_snapshot(query, 50, move || {
                        generation.load(Ordering::Acquire) == id
                    })
                    .map_err(|error| error.to_string())
            });
        if latest.load(Ordering::Acquire) != id {
            return true;
        }
        let sent = events
            .send(match result {
                Ok(Some(result)) => Event::Results(id, result.tracks, result.revision),
                Ok(None) => return true,
                Err(error) => Event::QueryError(id, error),
            })
            .is_ok();
        if sent {
            wake();
        }
        sent
    });
}
fn playback_worker(jobs: mpsc::Receiver<PlaybackJob>, events: mpsc::SyncSender<Event>) {
    let mut library = Library::open_default();
    if let Ok(library) = &library
        && let Ok(queue) = library.queue()
        && events.send(Event::Queue(queue, String::new())).is_err()
    {
        return;
    }
    if let Ok(library) = &library {
        match library.restore_queue_playback() {
            Ok(Some((saved, path, file))) => {
                if events
                    .send(Event::Audio(
                        0,
                        file,
                        path.display().to_string(),
                        Some((saved.queue_id, saved.session_epoch)),
                        Some(saved),
                        None,
                    ))
                    .is_err()
                {
                    return;
                }
            }
            Ok(None) => (),
            Err(error) => {
                if events
                    .send(Event::Error(format!(
                        "Saved queued playback unavailable: {error}"
                    )))
                    .is_err()
                {
                    return;
                }
            }
        }
    }
    // The commit and a later close share this FIFO. Never infer an epoch
    // from the current database cursor, which another session can replace.
    let mut committed_handover = None;
    while let Ok(job) = jobs.recv() {
        let intent = match &job {
            PlaybackJob::Play(id, _) => Some(("worker-play", *id, false)),
            PlaybackJob::Open(id, _) => Some(("worker-open", *id, false)),
            PlaybackJob::QueuePlay(id, _) => Some(("worker-queue-play", *id, true)),
            PlaybackJob::QueueNext(id, _) => Some(("worker-next", *id, true)),
            PlaybackJob::QueuePrevious(id, _) => Some(("worker-previous", *id, true)),
            PlaybackJob::GaplessCommit(id, _, _) => Some(("worker-gapless", *id, true)),
            PlaybackJob::QueueAutoNext(id, _) => Some(("worker-auto-next", *id, true)),
            _ => None,
        };
        if let Some((event, id, queued)) = intent {
            trace_transport(event, id, None, queued);
        }
        if let PlaybackJob::Checkpoint(saved, closing) = job {
            let result = match library.as_mut() {
                Ok(library) => saved.save(library, committed_handover, closing),
                Err(error) => Err(error.to_string()),
            };
            if events.send(Event::CheckpointDone(closing, result)).is_err() {
                return;
            }
            continue;
        }
        if let PlaybackJob::GaplessCommit(generation, from, target) = job {
            committed_handover = None;
            let event = match library.as_mut() {
                Ok(library) => match library.commit_gapless(from, target) {
                    Ok(epoch) => {
                        let token = QueueToken { id: target, epoch };
                        committed_handover = Some((generation, token));
                        let prepared = library.prepare_gapless(token).ok().flatten();
                        Event::GaplessCommitted(generation, target, epoch, prepared)
                    }
                    Err(error) => Event::GaplessFailed(generation, error.to_string()),
                },
                Err(error) => Event::GaplessFailed(generation, error.to_string()),
            };
            if events.send(event).is_err() {
                return;
            }
            continue;
        }
        let request_generation = match &job {
            PlaybackJob::Play(id, _)
            | PlaybackJob::Open(id, _)
            | PlaybackJob::QueuePlay(id, _)
            | PlaybackJob::QueueNext(id, _)
            | PlaybackJob::QueuePrevious(id, _)
            | PlaybackJob::QueueAutoNext(id, _) => Some(*id),
            _ => None,
        };
        let result = match job {
            PlaybackJob::Open(id, path) => direct_open(id, path),
            job => match library.as_mut() {
                Ok(library) => queue_job(library, job),
                Err(error) => Err(error.to_string().into()),
            },
        };
        let audio = matches!(&result, Ok(Event::Audio(_, _, _, Some(_), _, _)));
        if events
            .send(result.unwrap_or_else(|error| match request_generation {
                Some(id) => Event::PlaybackError(id, error.to_string()),
                None => Event::Error(error.to_string()),
            }))
            .is_err()
        {
            return;
        }
        if audio
            && let Ok(library) = &library
            && let Ok(queue) = library.queue()
            && events.send(Event::Queue(queue, String::new())).is_err()
        {
            return;
        }
    }
}
fn queue_job(library: &mut Library, job: PlaybackJob) -> jwm_music::Result<Event> {
    match job {
        PlaybackJob::Play(id, path) => library
            .open_track(&path)
            .map(|file| Event::Audio(id, file, path.display().to_string(), None, None, None)),
        PlaybackJob::QueuePlay(generation, selected) => {
            let source = library.open_queued_session(selected)?;
            Ok(queued_audio(library, generation, source))
        }
        PlaybackJob::QueueAutoNext(generation, from) => {
            match library.open_next_queued_session(from)? {
                Some(source) => Ok(queued_audio(library, generation, source)),
                None => {
                    let _ = library.save_queue_playback(&QueuePlayback {
                        queue_id: from.id,
                        session_epoch: from.epoch,
                        position_us: 0,
                        state: "Stopped".into(),
                    });
                    Ok(Event::QueueEnded(generation))
                }
            }
        }
        PlaybackJob::QueuePrevious(generation, before) => match library.previous_queued(before)? {
            Some(previous) => {
                queue_job(library, PlaybackJob::QueuePlay(generation, Some(previous)))
            }
            None => Err("No preceding queued track".into()),
        },
        PlaybackJob::QueueNext(generation, after) => match library.next_queued(after)? {
            Some(next) => queue_job(library, PlaybackJob::QueuePlay(generation, Some(next))),
            None => Ok(Event::QueueEnded(generation)),
        },
        PlaybackJob::QueueAdd(path) => {
            library.enqueue(&path)?;
            Ok(Event::Queue(
                library.queue()?,
                "Track added to queue".into(),
            ))
        }
        PlaybackJob::QueueRemove(id) => {
            library.remove_queued(id)?;
            Ok(Event::Queue(
                library.queue()?,
                "Track removed from queue".into(),
            ))
        }
        PlaybackJob::QueueClear => {
            library.clear_queue()?;
            Ok(Event::Queue(Vec::new(), "Queue cleared".into()))
        }
        PlaybackJob::NavigationProbe(after) => {
            let next = library
                .next_queued(after)?
                .filter(|next| library.queued_available(*next));
            let previous = library
                .previous_queued(after)?
                .filter(|id| library.queued_available(*id));
            Ok(Event::NavigationProof(
                after,
                previous,
                next,
                Instant::now(),
            ))
        }
        PlaybackJob::QueueRead => Ok(Event::Queue(library.queue()?, String::new())),
        PlaybackJob::Checkpoint(_, _) => unreachable!("Checkpoint handled by playback worker"),
        PlaybackJob::GaplessCommit(_, _, _) => {
            unreachable!("Gapless commit handled by playback worker")
        }
        PlaybackJob::Open(_, _) => unreachable!("Explicit opens bypass the catalog"),
    }
}
fn queued_audio(library: &Library, generation: u64, source: jwm_music::QueuedSource) -> Event {
    let prepared = library
        .prepare_gapless(QueueToken {
            id: source.id,
            epoch: source.session_epoch,
        })
        .ok()
        .flatten();
    Event::Audio(
        generation,
        source.file,
        source.path.display().to_string(),
        Some((source.id, source.session_epoch)),
        None,
        prepared,
    )
}
fn direct_open(id: u64, path: PathBuf) -> jwm_music::Result<Event> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    if !file.metadata()?.is_file() {
        return Err("Choose a local regular audio file".into());
    }
    Ok(Event::Audio(
        id,
        file,
        path.display().to_string(),
        None,
        None,
        None,
    ))
}
type ExternalOpen = Box<dyn Fn(PathBuf)>;
fn main() -> gtk::glib::ExitCode {
    let app = gtk::Application::builder()
        .application_id("org.jwm.Music")
        .flags(gtk::gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let external: Rc<RefCell<Option<ExternalOpen>>> = Rc::new(RefCell::new(None));
    {
        let external = Rc::clone(&external);
        app.connect_activate(move |app| {
            if let Some(window) = app.active_window() {
                window.present();
                return;
            }
            *external.borrow_mut() = Some(open(app));
        });
    }
    app.connect_open(move |app, files, _| {
        if app.active_window().is_none() {
            *external.borrow_mut() = Some(open(app));
        }
        if let Some(window) = app.active_window() {
            window.present();
        }
        if let Some(path) = files.first().and_then(|file| file.path())
            && let Some(open) = external.borrow().as_ref()
        {
            open(path);
        }
    });
    let status = app.run();
    jwm_content_recent::flush_pending();
    status
}

// Both paths own one reducer, and never process the same queue concurrently.
// A nested GTK loop can dispatch another source while a widget callback runs;
// skip that invocation and leave the existing periodic fallback armed.
fn schedule_reply_pump(
    mut notifications: futures_channel::mpsc::Receiver<()>,
    tick: impl FnMut(bool) -> gtk::glib::ControlFlow + 'static,
) {
    use gtk::glib::ControlFlow::{Break, Continue};
    let tick = Rc::new(RefCell::new(tick));
    let weak_tick = Rc::downgrade(&tick);
    let stopped = Rc::new(Cell::new(false));
    let wake_stopped = stopped.clone();
    let task = gtk::glib::MainContext::default().spawn_local(async move {
        while notifications.recv().await.is_ok() {
            if wake_stopped.get() {
                break;
            }
            let Some(tick) = weak_tick.upgrade() else {
                break;
            };
            let flow = tick
                .try_borrow_mut()
                .map_or(Continue, |mut tick| tick(true));
            if matches!(flow, Break) {
                wake_stopped.set(true);
                break;
            }
            // An always-ready worker cannot monopolize a single main-context
            // dispatch; render/input sources get another scheduling turn.
            gtk::glib::timeout_future(Duration::ZERO).await;
        }
    });
    gtk::glib::timeout_add_local(Duration::from_millis(50), move || {
        if stopped.get()
            || matches!(
                tick.try_borrow_mut()
                    .map_or(Continue, |mut tick| tick(false)),
                Break
            )
        {
            stopped.set(true);
            task.abort();
            Break
        } else {
            Continue
        }
    });
}

fn open(app: &gtk::Application) -> ExternalOpen {
    let engine = match Engine::new(false) {
        Ok(engine) => Rc::new(engine),
        Err(error) => {
            eprintln!("Cannot start JWM Music audio engine: {error}");
            return Box::new(|_| ());
        }
    };
    let (jobs, requests) = mpsc::sync_channel(8);
    let (query_jobs, query_requests) = mpsc::sync_channel(1);
    let (play_jobs, playback_requests) = mpsc::sync_channel(8);
    let (events, replies) = mpsc::sync_channel(16);
    let scan_cancellations = Rc::new(RefCell::new(ScanCancellationSet::default()));
    let playback_events = events.clone();
    let query_events = events.clone();
    let query_generation = Arc::new(AtomicU64::new(0));
    let latest = Arc::clone(&query_generation);
    // One sender and a zero-size buffer reserve exactly one wake slot.
    // The event stream itself stays in the original bounded FIFO.
    let (mut query_wake, notifications) = futures_channel::mpsc::channel(0);
    std::thread::spawn(move || {
        query_worker(
            query_requests,
            query_events,
            Library::open_default(),
            &latest,
            move || {
                // Full means a wake is already pending. The periodic drain
                // remains a fallback even if the receiver closes.
                let _ = query_wake.try_send(());
            },
        );
    });
    std::thread::spawn(move || playback_worker(playback_requests, playback_events));
    std::thread::spawn(move || worker(requests, events));
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("JWM Music")
        .default_width(840)
        .default_height(640)
        .build();
    let layout = gtk::Box::new(gtk::Orientation::Vertical, 12);
    layout.set_margin_top(16);
    layout.set_margin_bottom(16);
    layout.set_margin_start(16);
    layout.set_margin_end(16);
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search titles, artists, albums or paths"));
    let search_label = gtk::Label::new(Some("_Search music"));
    search_label.set_use_underline(true);
    search_label.set_xalign(0.);
    search_label.set_mnemonic_widget(Some(&search));
    layout.append(&search_label);
    layout.append(&search);
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let roots = gtk::DropDown::from_strings(&[]);
    roots.set_hexpand(true);
    roots.set_tooltip_text(Some("Explicitly added music folders"));
    let add = gtk::Button::with_label("Add folder");
    let scan = gtk::Button::with_label("Scan folder");
    let remove = gtk::Button::with_label("Remove folder");
    let cancel = gtk::Button::with_label("Cancel scan");
    for widget in [&add, &scan, &remove, &cancel] {
        toolbar.append(widget);
    }
    layout.append(&roots);
    layout.append(&toolbar);
    let list = gtk::ListBox::new();
    list.set_activate_on_single_click(false);
    list.set_focusable(true);
    let library_label = gtk::Label::new(Some("_Library"));
    library_label.set_use_underline(true);
    library_label.set_xalign(0.);
    library_label.set_mnemonic_widget(Some(&list));
    layout.append(&library_label);
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .child(&list)
        .build();
    layout.append(&scroll);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let play = gtk::Button::with_label("Play / Pause");
    let stop = gtk::Button::with_label("Stop");
    let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0., 1., 0.1);
    seek.set_draw_value(false);
    seek.set_hexpand(true);
    let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0., 1., 0.01);
    volume.set_value(1.);
    volume.set_width_request(120);
    volume.set_tooltip_text(Some("Volume"));
    controls.append(&play);
    controls.append(&stop);
    controls.append(&seek);
    controls.append(&volume);
    let effects_button = gtk::MenuButton::new();
    effects_button.set_label("Audio effects");
    let effects_popover = gtk::Popover::new();
    use jwm_content_ui::forms::{self, Form, Tone};
    let effects = Form::new(
        &effects_popover,
        "audio-volume-high-symbolic",
        "Audio effects",
        "Set loudness normalization and equalization.",
    );
    let rg_modes = [
        gtk::ToggleButton::with_label("Off"),
        gtk::ToggleButton::with_label("Track"),
        gtk::ToggleButton::with_label("Album"),
    ];
    let rg_row = forms::segments(&[&rg_modes[0], &rg_modes[1], &rg_modes[2]]);
    rg_modes[0].set_active(true);
    effects.field_row("_ReplayGain", &rg_row, &rg_modes[0]);
    let mut eq_sliders = Vec::new();
    for name in ["Bass (100 Hz)", "Mid (1.1 kHz)", "Treble (11 kHz)"] {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let label = gtk::Label::new(Some(name));
        label.set_width_chars(16);
        label.set_xalign(0.);
        let slider = gtk::Scale::with_range(gtk::Orientation::Horizontal, -24., 12., 0.5);
        slider.set_width_request(220);
        slider.set_value(0.);
        slider.set_draw_value(true);
        slider.set_value_pos(gtk::PositionType::Right);
        slider.set_tooltip_text(Some(name));
        label.set_mnemonic_widget(Some(&slider));
        slider.set_format_value_func(|_, value| format!("{value:+.1} dB"));
        row.append(&label);
        row.append(&slider);
        effects.root.append(&row);
        eq_sliders.push(slider);
    }
    let effects_status = forms::feedback();
    forms::set_feedback(&effects_status, Tone::Info, "Neutral");
    effects_status.set_max_width_chars(48);
    let effects_reset = gtk::Button::with_label("Reset audio effects");
    effects.root.append(&effects_status);
    effects.root.append(&forms::actions(&[&effects_reset]));
    effects_popover.set_child(Some(&effects.root));
    effects_button.set_popover(Some(&effects_popover));
    controls.append(&effects_button);
    let effects_updating = Rc::new(Cell::new(false));
    let effect_settings = Rc::new(Cell::new(EffectSettings::default()));
    for (index, slider) in eq_sliders.iter().enumerate() {
        let engine = Rc::clone(&engine);
        let settings = Rc::clone(&effect_settings);
        let status = effects_status.clone();
        let updating = Rc::clone(&effects_updating);
        slider.connect_value_changed(move |slider| {
            if updating.get() {
                return;
            }
            let mut next = settings.get();
            next.bands_db[index] = slider.value();
            match engine.set_effects(next) {
                Ok(()) => settings.set(next),
                Err(error) => forms::set_feedback(&status, Tone::Error, &error),
            }
        });
    }
    for (index, mode) in rg_modes.iter().enumerate() {
        let engine = Rc::clone(&engine);
        let settings = Rc::clone(&effect_settings);
        let status = effects_status.clone();
        let updating = Rc::clone(&effects_updating);
        mode.connect_toggled(move |mode| {
            if updating.get() || !mode.is_active() {
                return;
            }
            let replay_gain = match index {
                1 => ReplayGain::Track,
                2 => ReplayGain::Album,
                _ => ReplayGain::Off,
            };
            let next = EffectSettings {
                replay_gain,
                ..settings.get()
            };
            match engine.set_effects(next) {
                Ok(()) => settings.set(next),
                Err(error) => forms::set_feedback(&status, Tone::Error, &error),
            }
        });
    }
    {
        let engine = Rc::clone(&engine);
        let mode = rg_modes[0].clone();
        let sliders = eq_sliders.clone();
        let settings = Rc::clone(&effect_settings);
        let status = effects_status.clone();
        let updating = Rc::clone(&effects_updating);
        effects_reset.connect_clicked(move |_| {
            if let Err(error) = engine.set_effects(EffectSettings::default()) {
                forms::set_feedback(&status, Tone::Error, &error);
                return;
            }
            settings.set(EffectSettings::default());
            updating.set(true);
            mode.set_active(true);
            for slider in &sliders {
                slider.set_value(0.);
            }
            updating.set(false);
        });
    }
    if let Err(error) = engine.effects() {
        effects_button.set_sensitive(false);
        effects_button.set_tooltip_text(Some(&format!("Audio effects unavailable: {error}")));
    }
    layout.append(&controls);
    let lyrics_frame = gtk::Frame::new(Some("Local lyrics"));
    let lyrics_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let lyric_current = gtk::Label::new(None);
    lyric_current.set_xalign(0.);
    lyric_current.set_wrap(true);
    lyric_current.set_selectable(false);
    lyric_current.set_max_width_chars(90);
    lyric_current.set_tooltip_text(Some("Current timed lyric"));
    let lyric_next = gtk::Label::new(None);
    lyric_next.set_xalign(0.);
    lyric_next.set_wrap(true);
    lyric_next.set_selectable(false);
    lyric_next.set_max_width_chars(90);
    lyric_next.add_css_class("dim-label");
    lyric_next.set_tooltip_text(Some("Next timed lyric"));
    let lyric_plain = gtk::TextView::new();
    lyric_plain.set_editable(false);
    lyric_plain.set_cursor_visible(false);
    lyric_plain.set_wrap_mode(gtk::WrapMode::WordChar);
    lyrics_box.append(&lyric_current);
    lyrics_box.append(&lyric_next);
    let lyrics_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(48)
        .max_content_height(140)
        .propagate_natural_height(true)
        .child(&lyrics_box)
        .build();
    let plain_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(80)
        .max_content_height(140)
        .propagate_natural_height(true)
        .child(&lyric_plain)
        .build();
    let lyrics_panes = gtk::Box::new(gtk::Orientation::Vertical, 0);
    lyrics_panes.append(&lyrics_scroll);
    lyrics_panes.append(&plain_scroll);
    plain_scroll.set_visible(false);
    lyrics_frame.set_child(Some(&lyrics_panes));
    lyrics_frame.set_visible(false);
    layout.append(&lyrics_frame);
    let lyrics_client = lyrics::spawn().ok();
    let mut lyrics_pending = None;
    let mut lyrics_source = None::<u64>;
    let mut lyrics_document = None::<Arc<LyricsDocument>>;
    let mut lyric_displayed = None::<Option<usize>>;
    let mut lyrics_refresh = Instant::now();
    let queue_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let enqueue = gtk::Button::with_label("Add selected to queue");
    let queue_play = gtk::Button::with_label("Play queue");
    let queue_next = gtk::Button::with_label("Next queued");
    let queue_previous = gtk::Button::with_label("Previous queued");
    let queue_remove = gtk::Button::with_label("Remove queued");
    let queue_clear = gtk::Button::with_label("Clear queue");
    for button in [
        &enqueue,
        &queue_play,
        &queue_previous,
        &queue_next,
        &queue_remove,
        &queue_clear,
    ] {
        queue_header.append(button);
    }
    layout.append(&queue_header);
    let queue_list = gtk::ListBox::new();
    queue_list.set_activate_on_single_click(false);
    let queue_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(100)
        .max_content_height(180)
        .child(&queue_list)
        .build();
    layout.append(&queue_scroll);
    let status = gtk::Label::new(Some(
        "Add a music folder, then scan it. Double-click a track to play.",
    ));
    status.set_wrap(true);
    status.set_xalign(0.);
    layout.append(&status);
    window.set_child(Some(&layout));
    let tracks: Rc<RefCell<Vec<Track>>> = Rc::new(RefCell::new(Vec::new()));
    let root_paths = Rc::new(RefCell::new(Vec::<PathBuf>::new()));
    let play_generation = Rc::new(Cell::new(0u64));
    let current = Rc::new(RefCell::new(None));
    let queue_entries = Rc::new(RefCell::new(Vec::<QueueEntry>::new()));
    let queue_active = Rc::new(Cell::new(None::<i64>));
    let queue_epoch = Rc::new(Cell::new(None::<i64>));
    let next_proof = Rc::new(Cell::new(None::<NavigationProof>));
    let previous_proof = Rc::new(Cell::new(None::<NavigationProof>));
    let pending_transport = Rc::new(Cell::new(None::<(u64, &'static str)>));
    let mut last_probe = Instant::now() - Duration::from_secs(1);
    let restore_seek = Rc::new(Cell::new(None::<RestoreSeek>));
    let closing = Rc::new(Cell::new(false));
    let close_ready = Rc::new(Cell::new(false));
    let mut last_checkpoint = Instant::now();
    let end_after_commit = Cell::new(None::<u64>);
    let media_controls = Rc::new(MusicControls {
        engine: Rc::clone(&engine),
        current: Rc::clone(&current),
        generation: Rc::clone(&play_generation),
        window: window.downgrade(),
        queue_active: Rc::clone(&queue_active),
        queue_epoch: Rc::clone(&queue_epoch),
        next_proof: Rc::clone(&next_proof),
        previous_proof: Rc::clone(&previous_proof),
        pending_transport: Rc::clone(&pending_transport),
        jobs: play_jobs.clone(),
        closing: Rc::clone(&closing),
        restore_seek: Rc::clone(&restore_seek),
    });
    let mpris = jwm_mpris::Service::new(
        "org.mpris.MediaPlayer2.jwm_music",
        "JWM Music",
        "org.jwm.Music",
        media_controls.clone(),
    )
    .map_err(|error| eprintln!("System media controls unavailable: {error}"))
    .ok();
    let query_dispatch = Rc::new(QueryDispatch::new(query_jobs));
    let pending_seek = Rc::new(Cell::new(None::<f64>));
    let updating_seek = Rc::new(Cell::new(false));
    {
        let generation = Arc::clone(&query_generation);
        let dispatch = Rc::clone(&query_dispatch);
        let list = list.clone();
        let window = window.downgrade();
        let status = status.downgrade();
        search.connect_changed(move |search| {
            list.set_sensitive(false);
            let id = generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            dispatch.request(
                QueryJob(id, search.text().to_string()),
                window.clone(),
                status.clone(),
            );
        });
    }
    {
        let jobs = jobs.clone();
        let status = status.clone();
        let weak = window.downgrade();
        add.connect_clicked(move |_| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let chooser = gtk::FileChooserNative::new(
                Some("Add music folder"),
                Some(&window),
                gtk::FileChooserAction::SelectFolder,
                Some("Add folder"),
                Some("Cancel"),
            );
            let jobs = jobs.clone();
            let status = status.clone();
            chooser.connect_response(move |chooser, response| {
                if response == gtk::ResponseType::Accept
                    && let Some(path) = chooser.file().and_then(|file| file.path())
                    && jobs.try_send(Job::Add(path)).is_err()
                {
                    status.set_text("Library is busy. Try adding the folder again.");
                }
                chooser.destroy();
            });
            chooser.show();
        });
    }
    for (button, scanning) in [(&scan, true), (&remove, false)] {
        let jobs = jobs.clone();
        let scan_cancellations = Rc::clone(&scan_cancellations);
        let paths = Rc::clone(&root_paths);
        let roots = roots.clone();
        let status = status.clone();
        button.connect_clicked(move |_| {
            let Some(path) = paths.borrow().get(roots.selected() as usize).cloned() else {
                status.set_text("Add and select a music folder first");
                return;
            };
            let job = if scanning {
                Job::Scan(path, scan_cancellations.borrow_mut().new_scan())
            } else {
                Job::Remove(path)
            };
            if jobs.try_send(job).is_err() {
                status.set_text("Library is busy. Try again.");
            } else if scanning {
                status.set_text("Scanning music in the background…");
            }
        });
    }
    {
        let scan_cancellations = Rc::clone(&scan_cancellations);
        cancel.connect_clicked(move |_| scan_cancellations.borrow_mut().cancel_all());
    }
    {
        let jobs = play_jobs.clone();
        let controls = Rc::clone(&media_controls);
        let tracks = Rc::clone(&tracks);
        let generation = Rc::clone(&play_generation);
        let pending_transport = Rc::clone(&pending_transport);
        let status = status.clone();
        list.connect_row_activated(move |list, row| {
            if !current_library_row(list, row) {
                return;
            }
            let tracks = tracks.borrow();
            let Some(track) = tracks.get(row.index() as usize) else {
                return;
            };
            controls.suspend_queue();
            generation.set(generation.get().wrapping_add(1));
            trace_transport("library-row-activate", generation.get(), None, false);
            pending_transport.set(Some((generation.get(), "Playing")));
            if jobs
                .try_send(PlaybackJob::Play(
                    generation.get(),
                    PathBuf::from(&track.path),
                ))
                .is_err()
            {
                pending_transport.set(None);
                status.set_text("Library is busy. Try playing the track again.");
            }
        });
    }
    {
        let list = list.clone();
        let tracks = Rc::clone(&tracks);
        let jobs = play_jobs.clone();
        let status = status.clone();
        enqueue.connect_clicked(move |_| {
            if !list.is_sensitive() {
                status.set_text("Wait for the current search results");
                return;
            }
            let Some(row) = list.selected_row() else {
                status.set_text("Select a library track to add");
                return;
            };
            if let Some(track) = tracks.borrow().get(row.index() as usize)
                && jobs
                    .try_send(PlaybackJob::QueueAdd(PathBuf::from(&track.path)))
                    .is_err()
            {
                status.set_text("Queue is busy. Try again.");
            }
        });
    }
    // The same button action is reachable from the library using Ctrl+Return.
    {
        let enqueue = enqueue.clone();
        let play = play.clone();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if key == gtk::gdk::Key::Return
                && modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
            {
                enqueue.emit_clicked();
                gtk::glib::Propagation::Stop
            } else if key == gtk::gdk::Key::p
                && modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
            {
                play.emit_clicked();
                gtk::glib::Propagation::Stop
            } else {
                gtk::glib::Propagation::Proceed
            }
        });
        window.add_controller(keys);
    }
    {
        let jobs = play_jobs.clone();
        let engine = Rc::clone(&engine);
        let generation = Rc::clone(&play_generation);
        let pending_transport = Rc::clone(&pending_transport);
        let list = queue_list.clone();
        let entries = Rc::clone(&queue_entries);
        let status = status.clone();
        queue_play.connect_clicked(move |_| {
            generation.set(generation.get().wrapping_add(1));
            trace_transport("queue-play-click", generation.get(), None, true);
            let _ = engine.disarm_gapless();
            pending_transport.set(Some((generation.get(), "Playing")));
            let selected = list.selected_row().and_then(|row| {
                entries
                    .borrow()
                    .get(row.index() as usize)
                    .map(|entry| entry.id)
            });
            let job = PlaybackJob::QueuePlay(generation.get(), selected);
            if jobs.try_send(job).is_err() {
                pending_transport.set(None);
                status.set_text("Queue is busy. Try again.");
            }
        });
    }
    {
        let controls = Rc::clone(&media_controls);
        let status = status.clone();
        queue_previous.connect_clicked(move |_| {
            if let Err(error) = jwm_mpris::Controls::previous(controls.as_ref()) {
                status.set_text(&error);
            }
        });
    }
    {
        let controls = Rc::clone(&media_controls);
        let status = status.clone();
        queue_next.connect_clicked(move |_| {
            if let Err(error) = jwm_mpris::Controls::next(controls.as_ref()) {
                status.set_text(&error);
            }
        });
    }
    {
        let jobs = play_jobs.clone();
        let engine = Rc::clone(&engine);
        let generation = Rc::clone(&play_generation);
        let pending_transport = Rc::clone(&pending_transport);
        let entries = Rc::clone(&queue_entries);
        let status = status.clone();
        queue_list.connect_row_activated(move |_, row| {
            if let Some(entry) = entries.borrow().get(row.index() as usize) {
                generation.set(generation.get().wrapping_add(1));
                trace_transport("queue-row-activate", generation.get(), None, true);
                let _ = engine.disarm_gapless();
                pending_transport.set(Some((generation.get(), "Playing")));
                if jobs
                    .try_send(PlaybackJob::QueuePlay(generation.get(), Some(entry.id)))
                    .is_err()
                {
                    pending_transport.set(None);
                    status.set_text("Queue is busy. Try again.");
                }
            }
        });
    }
    {
        let jobs = play_jobs.clone();
        let list = queue_list.clone();
        let entries = Rc::clone(&queue_entries);
        let status = status.clone();
        queue_remove.connect_clicked(move |_| {
            if let Some(id) = list.selected_row().and_then(|row| {
                entries
                    .borrow()
                    .get(row.index() as usize)
                    .map(|entry| entry.id)
            }) {
                if jobs.try_send(PlaybackJob::QueueRemove(id)).is_err() {
                    status.set_text("Queue is busy. Try again.");
                }
            } else {
                status.set_text("Select a queued track to remove");
            }
        });
    }
    {
        let jobs = play_jobs.clone();
        let active = Rc::clone(&queue_active);
        let status = status.clone();
        queue_clear.connect_clicked(move |_| {
            if jobs.try_send(PlaybackJob::QueueClear).is_err() {
                status.set_text("Queue is busy. Try again.");
            } else {
                active.set(None);
            }
        });
    }
    {
        let controls = Rc::clone(&media_controls);
        let status = status.clone();
        let list = list.clone();
        let tracks = Rc::clone(&tracks);
        let jobs = play_jobs.clone();
        play.connect_clicked(move |_| {
            if !controls.engine.can_play() && !list.is_sensitive() {
                status.set_text("Wait for the current search results");
                return;
            }
            if !controls.engine.can_play()
                && let Some(track) = list.selected_row().and_then(|row| {
                    tracks
                        .borrow()
                        .get(row.index() as usize)
                        .map(|track| track.path.clone())
                })
            {
                controls.suspend_queue();
                let id = controls.generation.get().wrapping_add(1);
                controls.generation.set(id);
                controls.pending_transport.set(Some((id, "Playing")));
                if jobs
                    .try_send(PlaybackJob::Play(id, PathBuf::from(track)))
                    .is_err()
                {
                    controls.pending_transport.set(None);
                    status.set_text("Playback is busy. Try again.");
                }
                return;
            }
            if let Err(error) =
                jwm_mpris::Controls::command(controls.as_ref(), jwm_mpris::Command::Toggle)
            {
                status.set_text(&error);
            }
        });
    }
    {
        let engine = Rc::clone(&engine);
        let generation = Rc::clone(&play_generation);
        let pending_transport = Rc::clone(&pending_transport);
        let restore_seek = Rc::clone(&restore_seek);
        stop.connect_clicked(move |_| {
            generation.set(generation.get().wrapping_add(1));
            pending_transport.set(None);
            restore_seek.set(None);
            engine.stop();
        });
    }
    {
        let engine = Rc::clone(&engine);
        volume.connect_value_changed(move |slider| engine.volume(slider.value()));
    }
    {
        let pending = Rc::clone(&pending_seek);
        let updating = Rc::clone(&updating_seek);
        seek.connect_value_changed(move |slider| {
            if !updating.get() {
                pending.set(Some(slider.value()));
            }
        });
    }
    {
        let scan_cancellations = Rc::clone(&scan_cancellations);
        let engine = Rc::clone(&engine);
        let active = Rc::clone(&queue_active);
        let current = Rc::clone(&current);
        let queue_epoch = Rc::clone(&queue_epoch);
        let closing = Rc::clone(&closing);
        let ready = Rc::clone(&close_ready);
        let restore = Rc::clone(&restore_seek);
        let jobs = play_jobs.clone();
        let status = status.clone();
        let layout = layout.clone();
        window.connect_close_request(move |_| {
            if closing.get() {
                return gtk::glib::Propagation::Stop;
            }
            let source = current.borrow().as_ref().map(|source| source.id);
            let Some((id, generation)) = active
                .get()
                .zip(source)
                .filter(|_| !ready.get() && restore.get().is_none() && engine.settled())
            else {
                scan_cancellations.borrow_mut().cancel_all();
                engine.stop();
                return gtk::glib::Propagation::Proceed;
            };
            let session = match queue_epoch.get() {
                Some(epoch) => CheckpointSession::Committed(QueueToken { id, epoch }),
                None => CheckpointSession::Handover {
                    generation,
                    target: id,
                },
            };
            let checkpoint = Checkpoint::capture(session, &engine);
            if jobs
                .try_send(PlaybackJob::Checkpoint(checkpoint, true))
                .is_err()
            {
                status.set_text("Playback is busy. Try closing again.");
                return gtk::glib::Propagation::Stop;
            }
            scan_cancellations.borrow_mut().cancel_all();
            closing.set(true);
            layout.set_sensitive(false);
            let _ = engine.pause();
            status.set_text("Saving queued playback…");
            gtk::glib::Propagation::Stop
        });
    }
    let external_jobs = play_jobs.clone();
    let external_controls = Rc::clone(&media_controls);
    let external_generation = Rc::clone(&play_generation);
    let external_transport = Rc::clone(&pending_transport);
    let external_status = status.clone();
    // Commands dispatch the same guarded callbacks as the visible controls.
    {
        use MusicCommand::*;
        let actions = vec![
            (PlayPause, play.clone()),
            (Stop, stop.clone()),
            (Next, queue_next.clone()),
            (Previous, queue_previous.clone()),
            (PlayQueue, queue_play.clone()),
            (Enqueue, enqueue.clone()),
            (RemoveQueued, queue_remove.clone()),
            (ClearQueue, queue_clear.clone()),
            (AddFolder, add.clone()),
            (ScanFolder, scan.clone()),
            (RemoveFolder, remove.clone()),
            (ResetEffects, effects_reset.clone()),
        ];
        let weak = window.downgrade();
        let library = list.clone();
        let queue = queue_list.clone();
        let roots = roots.clone();
        let entries = Rc::clone(&queue_entries);
        let engine = Rc::clone(&engine);
        let search = search.clone();
        let effects = effects_button.clone();
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if !matches!(key, gtk::gdk::Key::k | gtk::gdk::Key::K)
                || !modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                || modifiers.intersects(
                    gtk::gdk::ModifierType::ALT_MASK | gtk::gdk::ModifierType::SUPER_MASK,
                )
            {
                return gtk::glib::Propagation::Proceed;
            }
            let Some(window) = weak.upgrade() else {
                return gtk::glib::Propagation::Proceed;
            };
            let available = actions
                .iter()
                .filter(|(id, button)| {
                    button.is_sensitive()
                        && match id {
                            PlayPause => {
                                engine.can_play()
                                    || (library.is_sensitive() && library.selected_row().is_some())
                            }
                            Stop => engine.can_play(),
                            Enqueue => library.is_sensitive() && library.selected_row().is_some(),
                            RemoveQueued => queue.selected_row().is_some(),
                            ClearQueue | PlayQueue => !entries.borrow().is_empty(),
                            ScanFolder | RemoveFolder => {
                                roots.selected() != gtk::INVALID_LIST_POSITION
                            }
                            ResetEffects => effects.is_sensitive(),
                            _ => true,
                        }
                })
                .cloned()
                .collect::<Vec<_>>();
            let mut commands = available
                .iter()
                .map(|(id, _)| id.descriptor())
                .collect::<Vec<_>>();
            commands.push(Search.descriptor());
            if effects.is_sensitive() {
                commands.push(Effects.descriptor());
            }
            let search = search.clone();
            let effects = effects.clone();
            jwm_content_ui::present_with_icons(&window, commands, MusicCommand::icon, move |id| {
                match id {
                    Search => {
                        search.grab_focus();
                    }
                    Effects if effects.is_sensitive() => effects.popup(),
                    _ => {
                        if let Some((_, button)) =
                            available.iter().find(|(action, _)| *action == id)
                            && button.is_sensitive()
                        {
                            button.emit_clicked();
                        }
                    }
                }
            });
            gtk::glib::Propagation::Stop
        });
        window.add_controller(keys);
    }
    let weak = window.downgrade();
    let mut rendered_revision = None;
    schedule_reply_pump(notifications, move |only_replies| {
        if weak.upgrade().is_none() {
            return gtk::glib::ControlFlow::Break;
        }
        if !only_replies && !query_dispatch.flush() {
            status.set_text("Music search worker is unavailable. Restart the application.");
        }
        for _ in 0..16 {
            let Ok(event) = replies.try_recv() else {
                break;
            };
            if let Event::Audio(id, _, _, queued, _, _) = &event {
                trace_transport(
                    "audio-reply",
                    *id,
                    Some(play_generation.get()),
                    queued.is_some(),
                );
            }
            match event {
                Event::Results(id, found, revision)
                    if id == query_generation.load(Ordering::Acquire) =>
                {
                    let identical_snapshot = revision.is_some()
                        && revision == rendered_revision
                        && *tracks.borrow() == found;
                    refresh_library_rows(&list, &scroll, &found, identical_snapshot);
                    rendered_revision = revision;
                    *tracks.borrow_mut() = found;
                    list.select_row(list.row_at_index(0).as_ref());
                    list.set_sensitive(true);
                }
                Event::Roots(paths) => {
                    let selected = root_paths.borrow().get(roots.selected() as usize).cloned();
                    let names: Vec<_> = paths
                        .iter()
                        .map(|path| path.to_string_lossy().into_owned())
                        .collect();
                    roots.set_model(Some(&gtk::StringList::new(
                        &names.iter().map(String::as_str).collect::<Vec<_>>(),
                    )));
                    if let Some(index) = selected
                        .and_then(|selected| paths.iter().position(|path| *path == selected))
                    {
                        roots.set_selected(index as u32);
                    }
                    *root_paths.borrow_mut() = paths;
                }
                Event::Changed(message) => {
                    rendered_revision = None;
                    let _ = play_jobs.try_send(PlaybackJob::QueueRead);
                    status.set_text(&message);
                    // Reject any result started before the newly published
                    // catalog, even if the search text did not change.
                    query_generation.fetch_add(1, Ordering::AcqRel);
                    list.set_sensitive(false);
                    query_dispatch.request(
                        QueryJob(
                            query_generation.load(Ordering::Acquire),
                            search.text().to_string(),
                        ),
                        weak.clone(),
                        status.downgrade(),
                    );
                }
                Event::QueryError(id, message)
                    if id == query_generation.load(Ordering::Acquire) =>
                {
                    rendered_revision = None;
                    status.set_text(&message);
                }
                Event::Queue(entries, message) => {
                    if let Some((from, target)) = engine.prepared_pair()
                        && ![from, target].iter().all(|id| {
                            entries
                                .iter()
                                .any(|entry| entry.id == *id && entry.unchanged)
                        })
                        && let Err(error) = engine.disarm_gapless()
                    {
                        status.set_text(&error);
                    }
                    next_proof.set(None);
                    previous_proof.set(None);
                    last_probe = Instant::now() - Duration::from_secs(1);
                    let (selected, updates, appended) = {
                        let before = queue_entries.borrow();
                        let selected = queue_list
                            .selected_row()
                            .and_then(|row| before.get(row.index() as usize).map(|entry| entry.id));
                        let appended =
                            try_append_queue_rows(&queue_list, &before, &entries, selected);
                        let updates = if appended {
                            None
                        } else {
                            queue_row_updates(&before, &entries)
                        };
                        (selected, updates, appended)
                    };
                    if !appended {
                        refresh_queue_rows(&queue_list, &entries, updates, selected);
                    }
                    *queue_entries.borrow_mut() = entries;
                    if !message.is_empty() {
                        status.set_text(&message);
                    }
                }
                Event::NavigationProof(after, previous, next, checked)
                    if queue_active.get() == Some(after) =>
                {
                    previous_proof.set(previous.map(|next| NavigationProof {
                        current: after,
                        neighbor: next,
                        checked,
                    }));
                    next_proof.set(next.map(|next| NavigationProof {
                        current: after,
                        neighbor: next,
                        checked,
                    }));
                }
                Event::PlaybackError(id, message) if id == play_generation.get() => {
                    pending_transport.set(None);
                    next_proof.set(None);
                    previous_proof.set(None);
                    status.set_text(&message);
                }
                Event::QueueEnded(id) if id == play_generation.get() => {
                    pending_transport.set(None);
                    engine.stop();
                    queue_active.set(None);
                    status.set_text("Queue finished");
                }
                Event::GaplessCommitted(id, target, epoch, prepared)
                    if current
                        .borrow()
                        .as_ref()
                        .is_some_and(|source| source.id == id)
                        && queue_active.get() == Some(target) =>
                {
                    queue_epoch.set(Some(epoch));
                    let desired = acknowledged_transport(&pending_transport, id);
                    let prepared = if pending_transport.get().is_none() {
                        prepared
                    } else {
                        None
                    };
                    engine.bind_queue(QueueToken { id: target, epoch }, prepared);
                    match desired {
                        Some("Paused") if end_after_commit.get().is_none() => {
                            let _ = engine.pause();
                        }
                        Some("Stopped") => engine.stop(),
                        _ => (),
                    }
                    let ended = end_after_commit.take() == Some(play_generation.get());
                    if ended && desired == Some("Playing") && !closing.get() {
                        play_generation.set(play_generation.get().wrapping_add(1));
                        pending_transport.set(Some((play_generation.get(), "Playing")));
                        if play_jobs
                            .try_send(PlaybackJob::QueueAutoNext(
                                play_generation.get(),
                                QueueToken { id: target, epoch },
                            ))
                            .is_err()
                        {
                            pending_transport.set(None);
                            status.set_text("Queue is busy. Select Next queued to continue.");
                        }
                    }
                    let _ = play_jobs.try_send(PlaybackJob::QueueRead);
                }
                Event::GaplessFailed(id, message)
                    if current
                        .borrow()
                        .as_ref()
                        .is_some_and(|source| source.id == id)
                        && queue_active.get().is_some()
                        && queue_epoch.get().is_none() =>
                {
                    engine.stop();
                    queue_active.set(None);
                    queue_epoch.set(None);
                    let _ = acknowledged_transport(&pending_transport, id);
                    status.set_text(&format!(
                        "Gapless queue transition was not committed: {message}"
                    ));
                }
                Event::CheckpointDone(true, result) => {
                    closing.set(false);
                    match result {
                        Ok(_) => {
                            close_ready.set(true);
                            if let Some(window) = weak.upgrade() {
                                window.close();
                            }
                            return gtk::glib::ControlFlow::Break;
                        }
                        Err(error) => {
                            close_ready.set(true);
                            layout.set_sensitive(true);
                            status.set_text(&format!(
                                "Could not save playback: {error}. Close again to exit."
                            ));
                        }
                    }
                }
                Event::CheckpointDone(false, result) => {
                    if result.is_ok() && !closing.get() {
                        close_ready.set(false);
                    }
                }
                Event::Error(message) => status.set_text(&message),
                Event::Audio(id, file, path, queued, saved, prepared)
                    if id == play_generation.get() && !closing.get() =>
                {
                    if let Some(saved) = saved {
                        let transport = if saved.state == "Stopped" {
                            "Stopped"
                        } else {
                            "Paused"
                        };
                        pending_transport.set(Some((id, transport)));
                        if saved.position_us > 0 && transport != "Stopped" {
                            restore_seek.set(Some(RestoreSeek {
                                generation: id,
                                position: saved.position_us,
                                requested: false,
                                started: Instant::now(),
                                target_state: "Paused",
                            }));
                        }
                    }
                    end_after_commit.set(None);
                    queue_active.set(queued.map(|(id, _)| id));
                    queue_epoch.set(queued.map(|(_, epoch)| epoch));
                    let transport = pending_transport
                        .take()
                        .filter(|(generation, _)| *generation == id)
                        .map(|(_, state)| state)
                        .unwrap_or("Playing");
                    next_proof.set(None);
                    previous_proof.set(None);
                    last_probe = Instant::now() - Duration::from_secs(1);
                    let token = queued.map(|(id, epoch)| QueueToken { id, epoch });
                    match engine.open_indexed(file, transport, token, prepared) {
                        Ok(()) => {
                            trace_transport("audio-accepted", id, None, queued.is_some());
                            *current.borrow_mut() = Some(NowPlaying {
                                id,
                                path: path.clone(),
                            });
                            status.set_text(&path);
                        }
                        Err(error) => status.set_text(&error),
                    }
                }
                _ => (),
            }
        }
        // Wakes only advance replies in their existing FIFO order. Audio
        // polling, seek/checkpoint and lyric timers keep their original cadence.
        if only_replies {
            return gtk::glib::ControlFlow::Continue;
        }
        if let Some(mut restore) = restore_seek.get() {
            if restore.generation != play_generation.get() {
                restore_seek.set(None);
            } else if restore.started.elapsed() > Duration::from_secs(5) {
                restore_seek.set(None);
                engine.stop();
                status.set_text("Saved playback position could not be restored");
            } else if !restore.requested && engine.can_seek() {
                if restore.position as f64 >= engine.duration() * 1_000_000. {
                    restore_seek.set(None);
                    engine.stop();
                    status.set_text("Saved queued track was already at its end");
                } else {
                    match engine.seek(restore.position as f64 / 1_000_000.) {
                        Ok(()) => {
                            restore.requested = true;
                            restore_seek.set(Some(restore));
                        }
                        Err(error) => {
                            restore_seek.set(None);
                            engine.stop();
                            status.set_text(&error);
                        }
                    }
                }
            } else if restore.requested
                && ((engine.position() * 1_000_000.) as i64).abs_diff(restore.position) <= 300_000
            {
                restore_seek.set(None);
                if restore.target_state == "Playing"
                    && let Err(error) = engine.play()
                {
                    status.set_text(&error);
                }
            }
        }
        if last_checkpoint.elapsed() >= Duration::from_secs(1)
            && !closing.get()
            && restore_seek.get().is_none()
            && engine.settled()
        {
            if let Some((id, epoch)) = queue_active.get().zip(queue_epoch.get()) {
                let saved = Checkpoint::capture(
                    CheckpointSession::Committed(QueueToken { id, epoch }),
                    &engine,
                );
                let _ = play_jobs.try_send(PlaybackJob::Checkpoint(saved, false));
            }
            last_checkpoint = Instant::now();
        }
        let was_playing = engine.playing();
        if let Some(message) = engine.poll() {
            status.set_text(&message);
        }
        if let Some(handover) = engine.take_handover() {
            if !closing.get()
                && queue_active.get() == Some(handover.from.id)
                && queue_epoch.get() == Some(handover.from.epoch)
            {
                let generation = play_generation.get().wrapping_add(1);
                play_generation.set(generation);
                trace_transport("gapless-accepted", generation, None, true);
                queue_active.set(Some(handover.target));
                queue_epoch.set(None);
                pending_transport.set(Some((generation, engine.status())));
                *current.borrow_mut() = Some(NowPlaying {
                    id: generation,
                    path: handover.path.display().to_string(),
                });
                status.set_text(&handover.path.display().to_string());
                next_proof.set(None);
                previous_proof.set(None);
                if play_jobs
                    .try_send(PlaybackJob::GaplessCommit(
                        generation,
                        handover.from,
                        handover.target,
                    ))
                    .is_err()
                {
                    engine.stop();
                    queue_active.set(None);
                    pending_transport.set(None);
                    status.set_text("Gapless queue commit is busy; playback stopped");
                }
            } else {
                engine.stop();
            }
        }
        if engine.take_finished() && was_playing && restore_seek.get().is_none() {
            if let Some((id, epoch)) = queue_active.get().zip(queue_epoch.get()) {
                if pending_transport.get().is_none() {
                    play_generation.set(play_generation.get().wrapping_add(1));
                    trace_transport("eos-auto-next", play_generation.get(), None, true);
                    pending_transport.set(Some((play_generation.get(), "Playing")));
                    if play_jobs
                        .try_send(PlaybackJob::QueueAutoNext(
                            play_generation.get(),
                            QueueToken { id, epoch },
                        ))
                        .is_err()
                    {
                        pending_transport.set(None);
                        status.set_text("Queue is busy. Select Next queued to continue.");
                    }
                }
            } else if queue_active.get().is_some() && queue_epoch.get().is_none() {
                end_after_commit.set(Some(play_generation.get()));
            }
        }
        if let Some(seconds) = pending_seek.take() {
            restore_seek.set(None);
            match engine.seek(seconds) {
                Ok(()) => {
                    if let Some(service) = &mpris {
                        service.expect_seek((seconds * 1_000_000.) as i64);
                    }
                }
                Err(error) => status.set_text(&error),
            }
        }
        if last_probe.elapsed() >= Duration::from_millis(500) {
            if let Some(after) = queue_active.get() {
                let _ = play_jobs.try_send(PlaybackJob::NavigationProbe(after));
            }
            last_probe = Instant::now();
        }
        queue_next.set_sensitive(jwm_mpris::Controls::can_go_next(media_controls.as_ref()));
        queue_previous.set_sensitive(jwm_mpris::Controls::can_go_previous(
            media_controls.as_ref(),
        ));
        let active = current
            .borrow()
            .as_ref()
            .map(|source| (source.id, PathBuf::from(&source.path)));
        if active.as_ref().map(|(id, _)| *id) != lyrics_source {
            lyrics_source = active.as_ref().map(|(id, _)| *id);
            lyrics_document = None;
            lyric_displayed = None;
            lyric_current.set_text("");
            lyric_next.set_text("");
            lyric_plain.buffer().set_text("");
            lyric_plain.set_visible(false);
            plain_scroll.set_visible(false);
            lyrics_scroll.set_visible(true);
            lyric_next.set_visible(false);
            lyrics_frame.set_visible(active.is_some());
            if let Some((id, path)) = active {
                lyric_current.set_text("Loading local lyrics…");
                lyric_current.set_visible(true);
                match engine.duplicate_source() {
                    Ok(Some(media)) => {
                        if let Ok(opened) = media.try_clone() {
                            jwm_content_recent::publish_opened(
                                path.clone(),
                                jwm_content_recent::Kind::Music,
                                opened,
                            );
                        }
                        lyrics_pending = Some(LyricsRequest::Load { id, path, media })
                    }
                    _ => lyric_current.set_text("Local lyrics source is unavailable"),
                }
                lyrics_refresh = Instant::now();
            } else {
                lyrics_pending = None;
            }
        }
        if let Some((requests, replies)) = &lyrics_client {
            if let Some(request) = lyrics_pending.take() {
                match requests.try_send(request) {
                    Ok(()) => (),
                    Err(mpsc::TrySendError::Full(request)) => lyrics_pending = Some(request),
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        lyric_current.set_text("Local lyrics worker is unavailable")
                    }
                }
            }
            for _ in 0..2 {
                let Ok(reply) = replies.try_recv() else {
                    break;
                };
                match reply {
                    LyricsReply::Ready(id, document) if lyrics_source == Some(id) => {
                        match document.as_ref() {
                            LyricsDocument::Plain(text) => {
                                lyric_plain.buffer().set_text(text);
                                lyric_plain.set_visible(true);
                                plain_scroll.set_visible(true);
                                lyrics_scroll.set_visible(false);
                                lyric_current.set_visible(false);
                                lyric_next.set_visible(false);
                                lyrics_frame.set_visible(!text.is_empty());
                            }
                            LyricsDocument::Timed(_) => {
                                lyric_plain.set_visible(false);
                                plain_scroll.set_visible(false);
                                lyrics_scroll.set_visible(true);
                                lyric_current.set_visible(true);
                                lyric_next.set_visible(true);
                                lyrics_frame.set_visible(true);
                            }
                        }
                        lyrics_document = Some(document);
                        lyric_displayed = None;
                    }
                    LyricsReply::Missing(id) if lyrics_source == Some(id) => {
                        lyrics_document = None;
                        lyrics_frame.set_visible(false);
                    }
                    LyricsReply::Unavailable(id, error) if lyrics_source == Some(id) => {
                        lyrics_document = None;
                        lyric_current.set_text(&error);
                        lyric_current.set_visible(true);
                        lyric_next.set_visible(false);
                        lyric_plain.set_visible(false);
                        plain_scroll.set_visible(false);
                        lyrics_scroll.set_visible(true);
                        lyrics_frame.set_visible(true);
                    }
                    _ => (),
                }
            }
            if lyrics_pending.is_none() && lyrics_refresh.elapsed() >= Duration::from_secs(1) {
                if let Some(id) = lyrics_source {
                    let _ = requests.try_send(LyricsRequest::Refresh(id));
                }
                lyrics_refresh = Instant::now();
            }
        } else if lyrics_source.is_some() {
            lyric_current.set_text("Local lyrics worker is unavailable");
        }
        if let Some(document) = &lyrics_document
            && let LyricsDocument::Timed(cues) = document.as_ref()
        {
            let index = document.active((engine.position() * 1_000_000.) as i64);
            if lyric_displayed != Some(index) {
                lyric_current.set_text(index.map(|index| cues[index].text.as_ref()).unwrap_or(""));
                let next = index.map_or(0, |index| index + 1);
                lyric_next.set_text(cues.get(next).map(|cue| cue.text.as_ref()).unwrap_or(""));
                lyric_displayed = Some(index);
            }
        }
        if let Some(service) = &mpris {
            service.publish();
        }
        if let Ok(snapshot) = engine.effects() {
            let text = match snapshot.settings.replay_gain {
                ReplayGain::Off => {
                    if snapshot.peak_protection {
                        "Equalizer active · peak protection".to_owned()
                    } else {
                        "Neutral".to_owned()
                    }
                }
                _ => match snapshot.gain_db {
                    Some(gain) => format!(
                        "{} gain {gain:+.1} dB · applied {:+.1} dB · peak protection",
                        if snapshot.album_gain {
                            "Album"
                        } else {
                            "Track"
                        },
                        snapshot.applied_db
                    ),
                    None => "ReplayGain unavailable for this track · peak protection".to_owned(),
                },
            };
            if effects_status.text().as_str() != text {
                forms::set_feedback(&effects_status, Tone::Info, &text);
            }
        }
        if (volume.value() - engine.current_volume()).abs() > 0.0001 {
            volume.set_value(engine.current_volume());
        }
        updating_seek.set(true);
        seek.set_range(0., engine.duration().max(1.));
        seek.set_value(engine.position());
        updating_seek.set(false);
        play.set_label(if engine.playing() { "Pause" } else { "Play" });
        gtk::glib::ControlFlow::Continue
    });
    window.present();
    Box::new(move |path| {
        external_controls.suspend_queue();
        external_generation.set(external_generation.get().wrapping_add(1));
        trace_transport("external-open", external_generation.get(), None, false);
        external_transport.set(Some((external_generation.get(), "Playing")));
        if external_jobs
            .try_send(PlaybackJob::Open(external_generation.get(), path))
            .is_err()
        {
            trace_transport(
                "external-open-rejected",
                external_generation.get(),
                None,
                false,
            );
            external_transport.set(None);
            external_status.set_text("Library is busy. Try opening the file again.");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_during_handover_requires_the_exact_committed_source() {
        let token = QueueToken { id: 9, epoch: 42 };
        let pending = CheckpointSession::Handover {
            generation: 12,
            target: 9,
        };
        assert_eq!(pending.resolve(Some((12, token))), Some(token));
        assert_eq!(pending.resolve(None), None);
        assert_eq!(pending.resolve(Some((11, token))), None);
        assert_eq!(
            pending.resolve(Some((12, QueueToken { id: 8, ..token }))),
            None
        );
        // An acknowledged older session never adopts a newer epoch for the
        // same queue row. SQLite still checks the original lease at save.
        let older = QueueToken { epoch: 40, ..token };
        assert_eq!(
            CheckpointSession::Committed(older).resolve(Some((12, token))),
            Some(older)
        );
    }

    #[test]
    fn cancelled_handover_discards_the_final_save_without_blocking_close() {
        let mut library = Library::open(std::path::Path::new(":memory:")).unwrap();
        let checkpoint = Checkpoint {
            session: CheckpointSession::Handover {
                generation: 12,
                target: 9,
            },
            state: "Paused",
            position_us: 1_500_000,
        };
        assert_eq!(checkpoint.save(&mut library, None, true), Ok(false));
        assert!(library.restore_queue_playback().unwrap().is_none());
    }

    // GLib idle and timeout sources target the process-default context.
    // Keep the lock through teardown so unrelated tests can still run in parallel.
    static MAIN_CONTEXT_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    #[ignore = "requires a private GTK display"]
    fn native_command_palette_matches_music_shortcuts_and_chinese_keywords() {
        use MusicCommand::*;

        fn find_search(widget: &gtk::Widget) -> Option<gtk::SearchEntry> {
            if let Some(search) = widget.downcast_ref::<gtk::SearchEntry>() {
                return Some(search.clone());
            }
            let mut child = widget.first_child();
            while let Some(next) = child {
                if let Some(search) = find_search(&next) {
                    return Some(search);
                }
                child = next.next_sibling();
            }
            None
        }

        gtk::init().expect("GTK display");
        let owner = gtk::Window::new();
        owner.present();
        for (query, expected) in [
            ("快捷键：Ｃｔｒｌ＋回车", Enqueue),
            ("key:Ctrl 暂停", PlayPause),
            ("key:any 队列", Enqueue),
            ("快捷键：无 队列", ClearQueue),
            ("均衡器", Effects),
            ("重置音效", ResetEffects),
        ] {
            let commands = [ClearQueue, ResetEffects, Effects, PlayPause, Enqueue]
                .map(MusicCommand::descriptor)
                .to_vec();
            let result = Rc::new(Cell::new(None));
            let selected = result.clone();
            jwm_content_ui::present_with_icons(&owner, commands, MusicCommand::icon, move |id| {
                selected.set(Some(id));
            });
            let search = gtk::Window::list_toplevels()
                .into_iter()
                .filter(|window| {
                    window.widget_name() == "jwm-command-palette" && window.is_visible()
                })
                .find_map(|window| find_search(&window))
                .expect("music command search");
            search.set_text("key:Ctrl+");
            search.emit_activate();
            assert!(result.get().is_none());
            search.set_text(query);
            search.emit_activate();
            assert!(result.get() == Some(expected), "{query}");
        }
        owner.close();
    }

    fn queue_fixture(count: usize, current: usize, changed: Option<usize>) -> Vec<QueueEntry> {
        (0..count)
            .map(|index| QueueEntry {
                id: index as i64 + 1,
                path: format!("/fixture/track-{index}.flac"),
                title: if index % 7 == 0 {
                    String::new()
                } else {
                    format!("Track {index}")
                },
                artist: "Fixture".into(),
                current: index == current,
                unchanged: changed != Some(index),
            })
            .collect()
    }

    #[test]
    fn queue_row_update_plan_keeps_order_and_visible_identity() {
        let before = queue_fixture(1024, 1, None);
        let mut after = queue_fixture(1024, 999, Some(500));
        assert_eq!(queue_row_updates(&before, &before), Some(vec![]));
        assert_eq!(queue_row_updates(&before, &after), Some(vec![1, 500, 999]));
        assert_eq!(queue_selected_index(&after, Some(2)), Some(1));
        assert_eq!(queue_selected_index(&after, None), Some(999));
        assert_eq!(queue_selected_index(&after, Some(9000)), None);
        after[5].artist = "Different artist".into();
        assert_eq!(queue_row_updates(&before, &after), Some(vec![1, 500, 999]));
        after[5].path = "/fixture/replaced.flac".into();
        assert_eq!(
            queue_row_updates(&before, &after),
            Some(vec![1, 5, 500, 999])
        );
        after.swap(0, 1);
        assert_eq!(queue_row_updates(&before, &after), None);
        after.pop();
        assert_eq!(queue_row_updates(&before, &after), None);
    }

    #[test]
    fn queue_append_plan_requires_exact_increasing_id_prefix() {
        let before = queue_fixture(511, 1, None);
        let mut after = queue_fixture(512, 510, Some(470));
        assert_eq!(
            queue_append_updates(&before, &after),
            Some(vec![1, 470, 510])
        );
        after[511].path = after[0].path.clone();
        after[511].title = after[0].title.clone();
        assert_eq!(
            queue_append_updates(&before, &after),
            Some(vec![1, 470, 510])
        );
        after[511].id = after[510].id;
        assert_eq!(queue_append_updates(&before, &after), None);
        after[511].id = 512;
        after.swap(0, 1);
        assert_eq!(queue_append_updates(&before, &after), None);
        assert_eq!(queue_append_updates(&[], &after), None);
        assert_eq!(queue_append_updates(&before, &before), None);
        assert_eq!(
            queue_append_updates(&before, &queue_fixture(513, 1, None)),
            None
        );
        assert_eq!(queue_append_updates(&before, &before[..510]), None);
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn native_queue_append_retains_widgets_and_selected_identity() {
        gtk::init().expect("GTK display");
        const COUNT: usize = 512;
        let before = queue_fixture(COUNT - 1, 1, None);
        let mut after = queue_fixture(COUNT, 510, Some(470));
        // Duplicate path/title is legal: queue ID, not the label, is the
        // identity of an enqueued occurrence.
        after[COUNT - 1].path = after[0].path.clone();
        after[COUNT - 1].title = after[0].title.clone();
        let selected = Some(471);
        let list = gtk::ListBox::new();
        let reference = gtk::ListBox::new();
        let mut results = Vec::new();
        let verify = |list: &gtk::ListBox, entries: &[QueueEntry]| {
            assert!(list.row_at_index(entries.len() as i32).is_none());
            assert_eq!(list.selected_row().unwrap().index(), 470);
            for (i, entry) in entries.iter().enumerate() {
                let label = list
                    .row_at_index(i as i32)
                    .unwrap()
                    .child()
                    .unwrap()
                    .downcast::<gtk::Label>()
                    .unwrap();
                assert_eq!(label.text().as_str(), queue_row_text(entry));
                assert_eq!(label.tooltip_text().as_deref(), Some(entry.path.as_str()));
            }
        };
        for trial in 0..14 {
            refresh_queue_rows(&list, &before, None, selected);
            refresh_queue_rows(&reference, &before, None, selected);
            let original: Vec<_> = (0..COUNT - 1)
                .map(|i| list.row_at_index(i as i32).unwrap())
                .collect();
            let mut times = [0.; 2];
            for which in [trial % 2, 1 - trial % 2] {
                let start = Instant::now();
                if which == 0 {
                    assert!(!refresh_queue_rows(&reference, &after, None, selected));
                } else {
                    assert!(try_append_queue_rows(&list, &before, &after, selected));
                }
                times[which] = start.elapsed().as_secs_f64() * 1000.;
            }
            verify(&list, &after);
            verify(&reference, &after);
            for (index, row) in original.iter().enumerate() {
                assert_eq!(list.row_at_index(index as i32).as_ref(), Some(row));
            }
            results.push(times);
        }
        // An unexpected widget or selection must leave the old list
        // untouched before the ordinary rebuild.
        refresh_queue_rows(&list, &before, None, selected);
        let label = list
            .row_at_index(1)
            .unwrap()
            .child()
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap();
        label.set_tooltip_text(Some("wrong"));
        assert!(!try_append_queue_rows(&list, &before, &after, selected));
        assert!(list.row_at_index(511).is_none());
        assert_eq!(label.tooltip_text().as_deref(), Some("wrong"));
        refresh_queue_rows(&list, &before, None, selected);
        assert!(!try_append_queue_rows(&list, &before, &after, Some(9999)));
        assert!(!try_append_queue_rows(&list, &before, &after, None));
        assert!(list.row_at_index(511).is_none());

        // An unselected queue, as when adding from the Library before
        // playback starts, must keep its empty selection.
        let no_current = queue_fixture(COUNT - 1, usize::MAX, None);
        let no_current_after = queue_fixture(COUNT, usize::MAX, None);
        refresh_queue_rows(&list, &no_current, None, None);
        assert!(list.selected_row().is_none());
        assert!(try_append_queue_rows(
            &list,
            &no_current,
            &no_current_after,
            None
        ));
        assert!(list.selected_row().is_none());

        // Mapped real GTK row geometry and activation witness. Append at
        // the end while the user is reading a lower portion of the queue.
        refresh_queue_rows(&list, &before, None, selected);
        let scroll = gtk::ScrolledWindow::builder()
            .min_content_height(100)
            .max_content_height(180)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Always)
            .child(&list)
            .build();
        let window = gtk::Window::builder()
            .default_width(480)
            .default_height(180)
            .child(&scroll)
            .build();
        let context = gtk::glib::MainContext::default();
        let row = list.selected_row().unwrap();
        let wait = |description: &str, condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                for _ in 0..32 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                if condition() {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "append fixture timed out: {description}"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        window.present();
        let adjust = scroll.vadjustment();
        wait("map", &|| {
            window.is_mapped() && row.height() > 0 && adjust.upper() > adjust.page_size()
        });
        let clock = window.frame_clock().unwrap();
        let paints = Rc::new(Cell::new(0u64));
        let seen = paints.clone();
        let handler = clock.connect_after_paint(move |_| seen.set(seen.get() + 1));
        let bounds = row.compute_bounds(&list).unwrap();
        let target = f64::from(bounds.y() + bounds.height() / 2.) - adjust.page_size() / 2.;
        adjust.set_value(target);
        let visible = || {
            row.compute_bounds(&scroll)
                .filter(|r| r.y() >= 0. && r.y() + r.height() <= scroll.height() as f32)
        };
        let phase = paints.get();
        window.queue_draw();
        wait("scroll", &|| {
            paints.get() > phase && (adjust.value() - target).abs() <= 1. && visible().is_some()
        });
        let offset = adjust.value();
        let geometry = visible().unwrap();
        let phase = paints.get();
        let start = Instant::now();
        assert!(try_append_queue_rows(&list, &before, &after, selected));
        window.queue_draw();
        wait("append paint", &|| {
            paints.get() > phase
                && list.selected_row().as_ref() == Some(&row)
                && (adjust.value() - offset).abs() <= 1.
                && visible().is_some_and(|r| {
                    (r.y() - geometry.y()).abs() <= 1.
                        && (r.height() - geometry.height()).abs() <= 1.
                })
        });
        let mapped_ms = start.elapsed().as_secs_f64() * 1000.;
        verify(&list, &after);
        let model = Rc::new(after);
        let activated = Rc::new(Cell::new(None));
        let observer = activated.clone();
        list.connect_row_activated(move |_, row| {
            observer.set(model.get(row.index() as usize).map(|entry| entry.id));
        });
        list.emit_by_name::<()>("row-activated", &[&row]);
        assert_eq!(activated.get(), selected);
        list.emit_by_name::<()>("row-activated", &[&list.row_at_index(511).unwrap()]);
        assert_eq!(activated.get(), Some(512));
        clock.disconnect(handler);
        window.close();
        eprintln!(
            "MUSIC_QUEUE_APPEND rows=512 pairs=14 raw_ms={results:?} mapped_ms={mapped_ms:.6}"
        );
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn native_library_reuses_only_top_identical_snapshot() {
        gtk::init().expect("GTK display");
        let list = gtk::ListBox::new();
        let scroll = gtk::ScrolledWindow::builder().child(&list).build();
        let tracks: Vec<_> = (0..50)
            .map(|i| Track {
                path: format!("/fixture/{i}.wav"),
                title: format!("Track {i}"),
                artist: "Artist".into(),
                album: "Album".into(),
                duration_seconds: Some(2.),
            })
            .collect();
        assert!(!refresh_library_rows(&list, &scroll, &tracks, false));
        list.select_row(list.row_at_index(0).as_ref());
        list.set_sensitive(false);
        let original: Vec<_> = (0..50).map(|i| list.row_at_index(i).unwrap()).collect();
        assert!(refresh_library_rows(&list, &scroll, &tracks, true));
        for (i, row) in original.iter().enumerate() {
            assert_eq!(list.row_at_index(i as i32).as_ref(), Some(row));
            let label = row.child().unwrap().downcast::<gtk::Label>().unwrap();
            assert_eq!(
                label.text().as_str(),
                format!("Track {i}\nArtist  ·  Album")
            );
            assert_eq!(
                label.tooltip_text().as_deref(),
                Some(tracks[i].path.as_str())
            );
        }
        assert_eq!(list.selected_row().unwrap().index(), 0);
        assert!(!current_library_row(&list, &original[0]));
        list.set_sensitive(true);
        assert!(current_library_row(&list, &original[0]));
        list.set_sensitive(false);
        // Identical display values alone are insufficient after a commit.
        assert!(!refresh_library_rows(&list, &scroll, &tracks, false));
        assert_ne!(list.row_at_index(0).unwrap(), original[0]);
        // Removal must detach the old widget. Do not call GTK's index
        // routine on it: the underlying sequence iterator may be stale.
        assert!(original[0].parent().is_none());
        list.set_sensitive(true);
        assert!(!current_library_row(&list, &original[0]));
        assert!(current_library_row(&list, &list.row_at_index(0).unwrap()));
        // Even a live row with index zero in another list is not a row
        // of this library, and cannot activate the current track.
        let foreign_list = gtk::ListBox::new();
        foreign_list.append(&original[0]);
        assert_eq!(foreign_list.row_at_index(0).as_ref(), Some(&original[0]));
        assert!(current_library_row(&foreign_list, &original[0]));
        assert!(!current_library_row(&list, &original[0]));
        foreign_list.remove(&original[0]);
        assert!(original[0].parent().is_none());
        assert!(!current_library_row(&list, &original[0]));
        list.set_sensitive(false);
        list.select_row(list.row_at_index(17).as_ref());
        assert!(!refresh_library_rows(&list, &scroll, &tracks, true));
        list.select_row(list.row_at_index(0).as_ref());
        list.set_sensitive(true);
        assert!(!refresh_library_rows(&list, &scroll, &tracks, true));
        list.select_row(list.row_at_index(0).as_ref());
        list.set_sensitive(false);
        // Even a matching snapshot falls back if shape or path is not intact.
        list.remove(&list.row_at_index(49).unwrap());
        assert!(!refresh_library_rows(&list, &scroll, &tracks, true));
        list.select_row(list.row_at_index(0).as_ref());
        let label = list
            .row_at_index(0)
            .unwrap()
            .child()
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap();
        label.set_tooltip_text(Some("/fixture/other.wav"));
        assert!(!refresh_library_rows(&list, &scroll, &tracks, true));
        list.select_row(list.row_at_index(0).as_ref());
        assert_eq!(list.selected_row().unwrap().index(), 0);
        // A mapped list scrolled away from its beginning must take the old
        // rebuild path, not retain a different visible range.
        let search = gtk::Entry::new();
        let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
        scroll.set_vexpand(true);
        layout.append(&search);
        layout.append(&scroll);
        let window = gtk::Window::builder()
            .default_width(360)
            .default_height(180)
            .child(&layout)
            .build();
        window.present();
        search.grab_focus();
        let adjustment = scroll.vadjustment();
        let context = gtk::glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        while adjustment.upper() <= adjustment.page_size() {
            assert!(
                Instant::now() < deadline,
                "library list did not map with overflow"
            );
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        adjustment.set_value((adjustment.upper() - adjustment.page_size()) / 2.);
        assert!(adjustment.value() > adjustment.lower());
        assert!(!refresh_library_rows(&list, &scroll, &tracks, true));
        window.close();
        eprintln!(
            "MUSIC_LIBRARY_REUSE 50 stable rows; revision, selection, sensitivity, shape, path and scroll fallbacks"
        );
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn native_queue_reuses_stable_rows_and_preserves_selected_identity() {
        gtk::init().expect("GTK display");
        let list = gtk::ListBox::new();
        let reference = gtk::ListBox::new();
        let before = queue_fixture(1024, 1, None);
        let after = queue_fixture(1024, 999, Some(500));
        let selected = Some(88);
        assert!(!refresh_queue_rows(&list, &before, None, selected));
        assert!(!refresh_queue_rows(&reference, &before, None, selected));
        let original: Vec<_> = (0..1024).map(|i| list.row_at_index(i).unwrap()).collect();
        assert!(refresh_queue_rows(
            &list,
            &before,
            queue_row_updates(&before, &before),
            selected
        ));
        for (index, row) in original.iter().enumerate() {
            assert_eq!(list.row_at_index(index as i32).as_ref(), Some(row));
        }
        // Same workload and alternating order. Timing is widget mutation only,
        // not mapped-window latency, physical presentation, or a speed gate.
        let mut rebuilt = Vec::new();
        let mut reused = Vec::new();
        for trial in 0..8 {
            let (old, new) = if trial % 2 == 0 {
                (&before, &after)
            } else {
                (&after, &before)
            };
            let one = |use_reuse: bool| {
                let start = Instant::now();
                let result = if use_reuse {
                    refresh_queue_rows(&list, new, queue_row_updates(old, new), selected)
                } else {
                    refresh_queue_rows(&reference, new, None, selected)
                };
                assert_eq!(result, use_reuse);
                start.elapsed().as_secs_f64() * 1000.0
            };
            if trial % 2 == 0 {
                rebuilt.push(one(false));
                reused.push(one(true));
            } else {
                reused.push(one(true));
                rebuilt.push(one(false));
            }
            assert_eq!(list.selected_row().unwrap().index(), 87);
            assert_eq!(reference.selected_row().unwrap().index(), 87);
            for (i, entry) in new.iter().enumerate() {
                let row = list.row_at_index(i as i32).unwrap();
                assert_eq!(row, original[i]);
                let label = row.child().unwrap().downcast::<gtk::Label>().unwrap();
                let expected = reference
                    .row_at_index(i as i32)
                    .unwrap()
                    .child()
                    .unwrap()
                    .downcast::<gtk::Label>()
                    .unwrap();
                assert_eq!(label.text(), expected.text());
                let expected_text = queue_row_text(entry);
                assert_eq!(label.text().as_str(), expected_text.as_str());
                assert_eq!(label.tooltip_text().as_deref(), Some(entry.path.as_str()));
            }
        }
        eprintln!("MUSIC_QUEUE_WIDGETS rows=1024 rebuilt_ms={rebuilt:?} reused_ms={reused:?}");
        let mut reordered = queue_fixture(1024, 1, None);
        reordered.swap(0, 87);
        assert!(!refresh_queue_rows(
            &list,
            &reordered,
            queue_row_updates(&before, &reordered),
            selected
        ));
        assert_eq!(list.selected_row().unwrap().index(), 0);
        assert_ne!(list.row_at_index(0).unwrap(), original[0]);
        // A queue shape inconsistency must never silently accept an update.
        list.remove(&list.row_at_index(1023).unwrap());
        assert!(!refresh_queue_rows(
            &list,
            &reordered,
            queue_row_updates(&reordered, &reordered),
            selected
        ));
        assert!(list.row_at_index(1023).is_some());
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn native_mapped_queue_at_capacity_keeps_scroll_selection_and_activation() {
        gtk::init().expect("GTK display");
        // Library::enqueue/queue limits the real product to 512 rows.
        // This mapped widget fixture exercises the production refresh
        // function, not a database scan or physical mouse/keyboard input.
        const COUNT: usize = 512;
        const SELECTED_INDEX: i32 = 470;
        let selected_id = i64::from(SELECTED_INDEX) + 1;
        let selected = Some(selected_id);
        let before = queue_fixture(COUNT, 1, None);
        let after = queue_fixture(COUNT, COUNT - 1, Some(SELECTED_INDEX as usize));
        let list = gtk::ListBox::new();
        list.set_activate_on_single_click(false);
        let scroll = gtk::ScrolledWindow::builder()
            .min_content_height(100)
            .max_content_height(180)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Always)
            .child(&list)
            .build();
        let window = gtk::Window::builder()
            .title("Music mapped queue capacity fixture")
            .default_width(480)
            .default_height(180)
            .child(&scroll)
            .build();

        let queue_ids =
            |entries: &[QueueEntry]| entries.iter().map(|entry| entry.id).collect::<Vec<_>>();
        let entries = Rc::new(RefCell::new(queue_ids(&before)));
        let activated = Rc::new(RefCell::new(Vec::new()));
        {
            let entries = Rc::clone(&entries);
            let activated = Rc::clone(&activated);
            list.connect_row_activated(move |_, row| {
                if let Some(&id) = entries.borrow().get(row.index() as usize) {
                    activated.borrow_mut().push(id);
                }
            });
        }
        assert!(!refresh_queue_rows(&list, &before, None, selected));
        let original: Vec<_> = (0..COUNT)
            .map(|i| list.row_at_index(i as i32).unwrap())
            .collect();
        let selected_row = &original[SELECTED_INDEX as usize];
        let context = gtk::glib::MainContext::default();
        let wait = |stage: &str, condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                for _ in 0..32 {
                    if !context.pending() {
                        break;
                    }
                    context.iteration(false);
                }
                if condition() {
                    break;
                }
                assert!(Instant::now() < deadline, "GTK stage timed out: {stage}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        window.present();
        let adjustment = scroll.vadjustment();
        wait("mapped and allocated", &|| {
            window.is_mapped()
                && selected_row.height() > 0
                && adjustment.page_size() > 0.
                && adjustment.upper() > adjustment.page_size()
        });
        let clock = window.frame_clock().expect("mapped frame clock");
        let paints = Rc::new(Cell::new(0u64));
        let observed = Rc::clone(&paints);
        let paint_handler = clock.connect_after_paint(move |_| observed.set(observed.get() + 1));
        let selected_content = selected_row.compute_bounds(&list).unwrap();
        let target = f64::from(selected_content.y() + selected_content.height() / 2.)
            - adjustment.page_size() / 2.;
        adjustment.set_value(target);
        let visible_rect = || {
            let bounds = selected_row.compute_bounds(&scroll)?;
            let y = bounds.y();
            let bottom = y + bounds.height();
            (y >= 0. && bottom <= scroll.height() as f32).then_some((y, bounds.height()))
        };
        let sequence = paints.get();
        window.queue_draw();
        wait("initial lower queue viewport", &|| {
            paints.get() > sequence
                && (adjustment.value() - target).abs() <= 1.
                && visible_rect().is_some()
        });
        let initial_scroll = adjustment.value();
        let (initial_y, initial_height) = visible_rect().unwrap();
        assert!(initial_scroll > adjustment.page_size() * 10.);
        assert_eq!(list.selected_row().as_ref(), Some(selected_row));

        let mut frame_ms = Vec::new();
        for trial in 0..8 {
            let (old, new) = if trial % 2 == 0 {
                (&before, &after)
            } else {
                (&after, &before)
            };
            let sequence = paints.get();
            let start = Instant::now();
            assert!(refresh_queue_rows(
                &list,
                new,
                queue_row_updates(old, new),
                selected
            ));
            *entries.borrow_mut() = queue_ids(new);
            window.queue_draw();
            wait("stable visible selection after paint", &|| {
                paints.get() > sequence
                    && (adjustment.value() - initial_scroll).abs() <= 1.
                    && list.selected_row().as_ref() == Some(selected_row)
                    && visible_rect().is_some_and(|(y, height)| {
                        (y - initial_y).abs() <= 1. && (height - initial_height).abs() <= 1.
                    })
            });
            frame_ms.push(start.elapsed().as_secs_f64() * 1000.);
            for (i, entry) in new.iter().enumerate() {
                let row = list.row_at_index(i as i32).unwrap();
                assert_eq!(row, original[i]);
                let label = row.child().unwrap().downcast::<gtk::Label>().unwrap();
                assert_eq!(label.text().as_str(), queue_row_text(entry));
                assert_eq!(label.tooltip_text().as_deref(), Some(entry.path.as_str()));
            }
            // The actual GTK row-activated signal reaches a fixture
            // observer with the same index-to-current-entry lookup as app.rs.
            list.emit_by_name::<()>("row-activated", &[selected_row]);
            assert_eq!(activated.borrow().last().copied(), selected);
            assert_eq!(activated.borrow().len(), trial + 1);
        }

        // Order/shape changes must take the original rebuild path rather
        // than accidentally keeping stale widget/index identity.
        let mut reordered = queue_fixture(COUNT, 1, None);
        reordered.swap(0, SELECTED_INDEX as usize);
        assert!(!refresh_queue_rows(
            &list,
            &reordered,
            queue_row_updates(&before, &reordered),
            selected
        ));
        *entries.borrow_mut() = queue_ids(&reordered);
        let new_selected = list.selected_row().unwrap();
        assert_eq!(new_selected.index(), 0);
        assert_ne!(new_selected, *selected_row);
        list.emit_by_name::<()>("row-activated", &[&new_selected]);
        assert_eq!(activated.borrow().last().copied(), selected);

        let mut shortened = queue_fixture(COUNT, 1, None);
        shortened.swap(0, SELECTED_INDEX as usize);
        shortened.remove(1);
        assert!(!refresh_queue_rows(
            &list,
            &shortened,
            queue_row_updates(&reordered, &shortened),
            selected
        ));
        *entries.borrow_mut() = queue_ids(&shortened);
        assert!(list.row_at_index((COUNT - 1) as i32).is_none());
        assert_eq!(list.selected_row().unwrap().index(), 0);
        assert_eq!(activated.borrow().len(), 9);
        eprintln!(
            "MUSIC_MAPPED_QUEUE rows={COUNT} stable_paints={} scroll={initial_scroll:.1}              selected_id={} frame_ms={frame_ms:?} fallback=reorder,remove",
            frame_ms.len(),
            selected_id
        );
        clock.disconnect(paint_handler);
        window.close();
    }

    #[test]
    fn query_dispatch_retains_only_latest_generation_on_full_queue() {
        let (jobs, requests) = mpsc::sync_channel(1);
        let dispatch = QueryDispatch::new(jobs);
        dispatch.replace(QueryJob(1, "original".into()));
        assert!(dispatch.flush());
        dispatch.replace(QueryJob(2, "superseded".into()));
        assert!(dispatch.flush());
        dispatch.replace(QueryJob(3, "latest".into()));
        assert!(dispatch.flush());
        assert_eq!(requests.recv().unwrap().0, 1);
        assert!(dispatch.flush());
        let QueryJob(id, query) = requests.recv().unwrap();
        assert_eq!((id, query.as_str()), (3, "latest"));
        assert!(dispatch.flush());
        assert!(requests.try_recv().is_err());
        drop(requests);
        dispatch.replace(QueryJob(4, String::new()));
        assert!(!dispatch.flush());
        assert!(dispatch.flush());
    }

    #[test]
    fn query_dispatch_idle_coalesces_and_does_not_duplicate_periodic_flush() {
        let _serial = MAIN_CONTEXT_TEST.lock().unwrap();
        let context = gtk::glib::MainContext::default();
        let _guard = context.acquire().expect("own default main context");
        let (jobs, requests) = mpsc::sync_channel(1);
        let dispatch = Rc::new(QueryDispatch::new(jobs));
        let calls = Rc::new(Cell::new(0));
        for id in 1..=4 {
            dispatch.replace(QueryJob(id, format!("query{id}")));
            let calls = Rc::clone(&calls);
            dispatch.schedule_idle(move |dispatch| {
                calls.set(calls.get() + 1);
                assert!(dispatch.flush());
            });
        }
        assert!(requests.try_recv().is_err());
        while dispatch.idle.get() {
            context.iteration(true);
        }
        assert_eq!(calls.get(), 1);
        let QueryJob(id, query) = requests.try_recv().unwrap();
        assert_eq!((id, query.as_str()), (4, "query4"));
        dispatch.replace(QueryJob(5, String::new()));
        dispatch.schedule_idle(|dispatch| assert!(dispatch.flush()));
        assert!(dispatch.flush()); // periodic source won the race
        while dispatch.idle.get() {
            context.iteration(true);
        }
        assert_eq!(requests.try_recv().unwrap().0, 5);
        assert!(requests.try_recv().is_err());
    }

    #[test]
    #[ignore = "paired GLib main-loop dispatch timing; not a display latency gate"]
    fn query_dispatch_idle_timing() {
        let _serial = MAIN_CONTEXT_TEST.lock().unwrap();
        let context = gtk::glib::MainContext::default();
        let _guard = context.acquire().expect("own default main context");
        let mut samples = [Vec::new(), Vec::new()];
        for trial in 0..20 {
            for active in [trial % 2 != 0, trial % 2 == 0] {
                let loop_ = gtk::glib::MainLoop::new(Some(&context), false);
                let (jobs, requests) = mpsc::sync_channel(1);
                let dispatch = Rc::new(QueryDispatch::new(jobs));
                let start = Rc::new(Cell::new(None::<Instant>));
                let elapsed = Rc::new(Cell::new(None::<Duration>));
                let measure = {
                    let start = Rc::clone(&start);
                    let elapsed = Rc::clone(&elapsed);
                    Rc::new(move |dispatch: &QueryDispatch| {
                        assert!(dispatch.flush());
                        if let Ok(QueryJob(id, text)) = requests.try_recv() {
                            assert_eq!((id, text.as_str()), (7, "甲乙"));
                            assert!(
                                elapsed
                                    .replace(Some(start.get().unwrap().elapsed()))
                                    .is_none()
                            );
                        }
                    })
                };
                // Begin at a controlled phase of the existing 50 ms poll.
                // Schedule the remaining delay after the request exists, so
                // host scheduling stalls cannot deliver the poll before input.
                let phase = 5 + (trial % 5) * 10;
                start.set(Some(Instant::now()));
                dispatch.replace(QueryJob(7, "甲乙".into()));
                let end_loop = loop_.clone();
                let timer_dispatch = Rc::clone(&dispatch);
                let timer_measure = Rc::clone(&measure);
                gtk::glib::timeout_add_local_once(Duration::from_millis(50 - phase), move || {
                    timer_measure(&timer_dispatch);
                    end_loop.quit();
                });
                if active {
                    dispatch.schedule_idle(move |dispatch| measure(dispatch));
                }
                loop_.run();
                // If the host delayed the idle until after the poll, drain it
                // before the next case, checking that no duplicate is received.
                while dispatch.idle.get() {
                    context.iteration(true);
                }
                samples[usize::from(active)].push(elapsed.get().expect("exact receipt"));
            }
        }
        for (label, mut values) in ["poll", "idle"].into_iter().zip(samples) {
            values.sort_unstable();
            eprintln!(
                "{label} dispatch P50 {:?} P95 {:?}; samples {values:?}",
                values[9], values[18]
            );
        }
    }

    // Exercise the actual main-context scheduling with no display. The
    // synthetic events isolate delivery from SQL and GTK row construction.
    #[test]
    fn reply_pump_orders_replies_and_keeps_periodic_fallback_and_shutdown() {
        use gtk::glib::ControlFlow::{Break, Continue};
        let _serial = MAIN_CONTEXT_TEST.lock().unwrap();
        let context = gtk::glib::MainContext::default();
        let _owner = context.acquire().unwrap();
        let (mut notify, receiver) = futures_channel::mpsc::channel(0);
        let (send, receive) = mpsc::sync_channel(16);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let ticks = Rc::new(Cell::new(0));
        let lifetime = Rc::new(());
        let ended = Rc::downgrade(&lifetime);
        let (out, periodic) = (seen.clone(), ticks.clone());
        schedule_reply_pump(receiver, move |only_replies| {
            let _lifetime = &lifetime;
            if !only_replies {
                periodic.set(periodic.get() + 1);
            }
            for _ in 0..16 {
                let Ok(event) = receive.try_recv() else { break };
                out.borrow_mut().push(event);
                if event == 4 {
                    return Break;
                }
            }
            Continue
        });
        let run_until = |done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !done() {
                assert!(Instant::now() < deadline, "main-context delivery timeout");
                context.iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let (send, mut notify) = std::thread::spawn(move || {
            send.send(1).unwrap(); // catalog event before a query reply
            send.send(2).unwrap();
            assert!(notify.try_send(()).is_ok());
            for _ in 0..64 {
                assert!(notify.try_send(()).is_err());
            }
            (send, notify)
        })
        .join()
        .unwrap();
        run_until(&|| seen.borrow().len() == 2);
        assert_eq!(*seen.borrow(), [1, 2]);
        // No wake: the original polling path must remain live.
        send.send(3).unwrap();
        run_until(&|| seen.borrow().len() == 3);
        assert!(ticks.get() > 0);
        send.send(4).unwrap();
        let _ = notify.try_send(());
        run_until(&|| ended.upgrade().is_none());
        assert_eq!(*seen.borrow(), [1, 2, 3, 4]);
        assert!(notify.try_send(()).is_err());
    }

    #[test]
    fn reply_pump_nested_context_does_not_reenter_or_lose_pending_work() {
        use gtk::glib::ControlFlow::{Break, Continue};
        let _serial = MAIN_CONTEXT_TEST.lock().unwrap();
        let context = gtk::glib::MainContext::default();
        let _owner = context.acquire().unwrap();
        let (mut notify, receiver) = futures_channel::mpsc::channel(0);
        let count = Rc::new(Cell::new(0));
        let out = count.clone();
        let lifetime = Rc::new(());
        let ended = Rc::downgrade(&lifetime);
        let nested = context.clone();
        schedule_reply_pump(receiver, move |only_replies| {
            let _lifetime = &lifetime;
            let n = out.get() + 1;
            out.set(n);
            if n == 1 {
                assert!(!only_replies);
                notify.try_send(()).unwrap();
                // A widget callback may turn the context while the reducer
                // is borrowed. The wake must not recursively run it.
                for _ in 0..8 {
                    nested.iteration(false);
                }
                assert_eq!(out.get(), 1);
                Continue
            } else {
                assert_eq!(n, 2);
                assert!(!only_replies); // periodic fallback after skipped wake
                Break
            }
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while ended.upgrade().is_some() {
            assert!(Instant::now() < deadline);
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(count.get(), 2);
    }

    #[test]
    #[ignore = "local main-context delivery timing; no GUI or SQL timing claim"]
    fn reply_pump_delivery_timing() {
        use gtk::glib::ControlFlow::{Break, Continue};
        let _serial = MAIN_CONTEXT_TEST.lock().unwrap();
        let context = gtk::glib::MainContext::default();
        let _owner = context.acquire().unwrap();
        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..20 {
            for active in if round % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let (mut notify, receiver) = futures_channel::mpsc::channel(0);
                let (send, receive) = mpsc::sync_channel(16);
                let measured = Rc::new(Cell::new(None));
                let record = measured.clone();
                let lifetime = Rc::new(());
                let ended = Rc::downgrade(&lifetime);
                schedule_reply_pump(receiver, move |_| {
                    let _lifetime = &lifetime;
                    if let Ok((id, text, sent)) = receive.try_recv() {
                        assert_eq!((id, text), (7, "甲乙"));
                        record.set(Some(Instant::now() - sent));
                        return Break;
                    }
                    Continue
                });
                let phase = 5 + (round % 5) * 10;
                let worker = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(phase));
                    send.send((7, "甲乙", Instant::now())).unwrap();
                    if active {
                        notify.try_send(()).unwrap();
                    }
                });
                let deadline = Instant::now() + Duration::from_secs(3);
                while ended.upgrade().is_some() {
                    assert!(Instant::now() < deadline, "delivery timing timeout");
                    context.iteration(true);
                }
                worker.join().unwrap();
                samples[usize::from(active)].push(measured.get().unwrap());
            }
        }
        for (label, values) in ["poll", "wake"].into_iter().zip(&mut samples) {
            values.sort_unstable();
            eprintln!(
                "{label} reply P50 {:?} P95 {:?}; samples {values:?}",
                values[9], values[18]
            );
        }
    }

    #[test]
    fn obsolete_queued_queries_never_enter_sql_even_for_same_text_refresh() {
        for same_text in [false, true] {
            let latest = Arc::new(AtomicU64::new(0));
            let worker_latest = Arc::clone(&latest);
            let (jobs, requests) = mpsc::sync_channel(1);
            let (entered, observed) = mpsc::sync_channel(4);
            let (release, wait) = mpsc::sync_channel(0);
            let worker = std::thread::spawn(move || {
                dispatch_latest_queries(requests, &worker_latest, |id, query| {
                    entered.send((id, query.to_owned())).unwrap();
                    if id == 1 {
                        wait.recv_timeout(Duration::from_secs(2)).unwrap();
                    }
                    true
                });
            });
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(2)).unwrap(),
                (0, String::new())
            );
            latest.store(1, Ordering::Release);
            jobs.send(QueryJob(1, "A".into())).unwrap();
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(2)).unwrap(),
                (1, "A".into())
            );
            latest.store(2, Ordering::Release);
            jobs.send(QueryJob(2, "B".into())).unwrap();
            latest.store(3, Ordering::Release);
            release.send(()).unwrap();
            let text = if same_text { "B" } else { "C" };
            jobs.send(QueryJob(3, text.into())).unwrap();
            assert_eq!(
                observed.recv_timeout(Duration::from_secs(2)).unwrap(),
                (3, text.into())
            );
            drop(jobs);
            worker.join().unwrap();
            assert!(observed.try_recv().is_err());
        }
    }

    #[test]
    fn query_worker_reads_committed_rows_during_write_and_refreshes_after_publish() {
        let root =
            std::env::temp_dir().join(format!("jwm-music-query-worker-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let database = root.join("catalog.sqlite3");
        drop(Library::open(&database).unwrap());
        let mut writer = rusqlite::Connection::open(&database).unwrap();
        writer
            .execute_batch(
                "INSERT INTO roots VALUES(1,'/music');
                 INSERT INTO tracks VALUES(1,1,'/music/a.flac','a','Old song','','',NULL);",
            )
            .unwrap();
        let (jobs, requests) = mpsc::sync_channel(1);
        let (events, replies) = mpsc::sync_channel(4);
        let path = database.clone();
        let latest = Arc::new(AtomicU64::new(0));
        let worker_latest = Arc::clone(&latest);
        let (wake, receipts) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            query_worker(
                requests,
                events,
                Library::open(&path),
                &worker_latest,
                || {
                    wake.send(()).unwrap();
                },
            );
        });
        let submit = |id, text: String| {
            latest.store(id, Ordering::Release);
            jobs.send(QueryJob(id, text)).unwrap();
        };
        let result = |id| {
            receipts.recv_timeout(Duration::from_secs(2)).unwrap();
            match replies.try_recv().unwrap() {
                Event::Results(actual, tracks, _) => {
                    assert_eq!(actual, id);
                    tracks
                        .into_iter()
                        .map(|track| track.title)
                        .collect::<Vec<_>>()
                }
                _ => panic!("expected search results"),
            }
        };
        assert_eq!(result(0), ["Old song"]);
        let transaction = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        transaction
            .execute_batch(
                "UPDATE tracks SET title='New song' WHERE id=1;
                 INSERT INTO tracks VALUES(2,1,'/music/b.flac','b','Second song','','',NULL);",
            )
            .unwrap();
        submit(1, "Old song".into());
        assert_eq!(result(1), ["Old song"]);
        submit(2, "New song".into());
        assert!(result(2).is_empty());
        transaction.commit().unwrap();
        submit(3, "Old song".into());
        assert!(result(3).is_empty());
        submit(4, "New song".into());
        assert_eq!(result(4), ["New song"]);
        submit(5, "Second song".into());
        assert_eq!(result(5), ["Second song"]);
        submit(6, "x".repeat(4097));
        receipts.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            replies.try_recv().unwrap(),
            Event::QueryError(6, _)
        ));
        submit(7, "New song".into());
        assert_eq!(result(7), ["New song"]);
        drop(jobs);
        worker.join().unwrap();
        drop(writer);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn older_handover_ack_does_not_consume_new_transport_intent() {
        let pending = Cell::new(Some((9, "Paused")));
        assert_eq!(acknowledged_transport(&pending, 8), None);
        assert_eq!(pending.get(), Some((9, "Paused")));
        assert_eq!(acknowledged_transport(&pending, 9), Some("Paused"));
        assert!(pending.get().is_none());
    }
    #[test]
    fn explicit_open_is_independent_of_catalog_and_refuses_nonregular_files() {
        let root = std::env::temp_dir().join(format!("jwm-music-direct-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("unindexed.wav");
        std::fs::write(&path, b"explicit user file").unwrap();
        assert!(matches!(
            direct_open(1, path.clone()),
            Ok(Event::Audio(1, _, _, None, None, None))
        ));
        let link = root.join("link.wav");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(direct_open(2, link).is_err());
        assert!(direct_open(3, root.clone()).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
