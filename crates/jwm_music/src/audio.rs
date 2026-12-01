//! Audio engine with no GTK dependency. Owns the currently opened source file.
use crate::gapless::{PreparedGapless, QueueToken};
use gst::prelude::*;
use gstreamer as gst;
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
pub struct Metadata {
    pub title: String,
    pub artist: String,
    pub album: String,
}
#[derive(Default)]
struct GaplessState {
    serial: u64,
    current: Option<QueueToken>,
    prepared: Option<PreparedGapless>,
    pending: Option<(u64, PreparedGapless)>,
    allow: bool,
    awaiting_commit: bool,
    duration: Duration,
    position: Duration,
}
pub struct Handover {
    pub from: QueueToken,
    pub target: i64,
    pub path: PathBuf,
}
#[derive(Clone, Copy)]
struct DeferredSeek {
    seconds: f64,
    state: &'static str,
    requested: bool,
    started: Instant,
}
pub struct Engine {
    pipeline: gst::Element,
    source: RefCell<Option<File>>,
    metadata: RefCell<Metadata>,
    finished: Cell<bool>,
    gapless: Arc<Mutex<GaplessState>>,
    gapless_ready: Arc<Condvar>,
    group: Cell<Option<gst::GroupId>>,
    handover: RefCell<Option<Handover>>,
    deferred: Cell<Option<DeferredSeek>>,
}
impl Engine {
    pub fn new(silent: bool) -> Result<Self, String> {
        gst::init().map_err(|e| e.to_string())?;
        let pipeline = gst::ElementFactory::make("playbin")
            .build()
            .map_err(|e| e.to_string())?;
        let video = gst::ElementFactory::make("fakesink")
            .build()
            .map_err(|e| e.to_string())?;
        pipeline.set_property("video-sink", video);
        if silent {
            let audio = gst::ElementFactory::make("fakesink")
                .property("sync", true)
                .build()
                .map_err(|e| e.to_string())?;
            pipeline.set_property("audio-sink", audio);
        }
        let gapless = Arc::new(Mutex::new(GaplessState::default()));
        let gapless_ready = Arc::new(Condvar::new());
        let callback_ready = Arc::clone(&gapless_ready);
        let callback_state = Arc::clone(&gapless);
        pipeline.connect("about-to-finish", false, move |values| {
            let (serial, mut prepared) = {
                let mut state = callback_state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                // A following decoder can finish while the previous StreamStart
                // is still reaching the app. Give its bounded commit/prefetch
                // dispatch a chance while already decoded audio is buffered.
                let waiting_for_stream = if state.pending.is_some() {
                    state.duration.saturating_sub(state.position)
                } else {
                    Duration::ZERO
                };
                let deadline = Instant::now()
                    + (waiting_for_stream + Duration::from_millis(200)).min(Duration::from_secs(5));
                let serial = state.serial;
                while state.allow
                    && state.serial == serial
                    && (state.pending.is_some() || state.awaiting_commit)
                {
                    let now = Instant::now();
                    if now >= deadline {
                        return None;
                    }
                    let (next, timeout) = callback_ready
                        .wait_timeout(state, deadline - now)
                        .unwrap_or_else(|error| error.into_inner());
                    state = next;
                    if timeout.timed_out() {
                        return None;
                    }
                }
                if !state.allow || state.serial != serial {
                    return None;
                }
                let prepared = state.prepared.take()?;
                if state.current != Some(prepared.from) {
                    return None;
                }
                (state.serial, prepared)
            };
            if prepared.revalidate().is_err() {
                return None;
            }
            let mut state = callback_state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if state.serial != serial || !state.allow || state.current != Some(prepared.from) {
                return None;
            }
            let uri = format!("file:///proc/self/fd/{}", prepared.file.as_raw_fd());
            state.pending = Some((serial, prepared));
            if let Ok(pipeline) = values[0].get::<gst::Element>() {
                pipeline.set_property("uri", uri);
            }
            None
        });
        Ok(Self {
            pipeline,
            gapless,
            gapless_ready,
            group: Cell::new(None),
            handover: RefCell::new(None),
            deferred: Cell::new(None),
            source: RefCell::new(None),
            metadata: RefCell::new(Metadata::default()),
            finished: Cell::new(false),
        })
    }
    pub fn open(&self, file: File) -> Result<(), String> {
        self.open_in_state(file, "Playing")
    }
    pub fn open_in_state(&self, file: File, state: &str) -> Result<(), String> {
        self.open_indexed(file, state, None, None)
    }
    pub fn open_indexed(
        &self,
        file: File,
        state: &str,
        token: Option<QueueToken>,
        prepared: Option<PreparedGapless>,
    ) -> Result<(), String> {
        let target = match state {
            "Playing" => gst::State::Playing,
            "Paused" => gst::State::Paused,
            "Stopped" => gst::State::Null,
            _ => return Err("Invalid playback state".into()),
        };
        self.invalidate_prepared();
        self.reset_to_null()?;
        {
            let mut gapless = self
                .gapless
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            gapless.pending = None;
            gapless.awaiting_commit = false;
            gapless.current = token;
            gapless.duration = prepared
                .as_ref()
                .map(|candidate| candidate.source_duration)
                .unwrap_or(Duration::ZERO);
            gapless.position = Duration::ZERO;
            gapless.prepared =
                prepared.filter(|candidate| Some(candidate.from) == token && state == "Playing");
            gapless.allow = state == "Playing";
        }
        self.group.set(None);
        self.handover.borrow_mut().take();
        self.deferred.set(None);
        self.pipeline
            .set_property("uri", format!("file:///proc/self/fd/{}", file.as_raw_fd()));
        *self.source.borrow_mut() = Some(file);
        *self.metadata.borrow_mut() = Metadata::default();
        self.finished.set(false);
        self.pipeline
            .set_state(target)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    fn reset_to_null(&self) -> Result<(), String> {
        if self.pipeline.current_state() != gst::State::Null {
            // READY first drains playbin's preloaded stream group before the
            // final NULL unref. Await the real state rather than a timer sleep.
            let _ = self.pipeline.set_state(gst::State::Ready);
            let _ = self.pipeline.state(gst::ClockTime::from_seconds(1));
        }
        self.pipeline
            .set_state(gst::State::Null)
            .map_err(|error| error.to_string())?;
        let (result, state, pending) = self.pipeline.state(gst::ClockTime::from_seconds(1));
        result.map_err(|error| error.to_string())?;
        if state != gst::State::Null || pending != gst::State::VoidPending {
            return Err("Audio pipeline did not finish teardown".into());
        }
        Ok(())
    }
    fn invalidate_prepared(&self) {
        let mut state = self
            .gapless
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.serial = state.serial.wrapping_add(1);
        state.allow = false;
        state.prepared = None;
        self.gapless_ready.notify_all();
    }
    pub fn bind_queue(&self, token: QueueToken, prepared: Option<PreparedGapless>) {
        let playing = self.playing();
        let mut state = self
            .gapless
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.current = Some(token);
        state.prepared = prepared.filter(|candidate| candidate.from == token);
        state.allow = playing;
        state.awaiting_commit = false;
        self.gapless_ready.notify_all();
    }
    pub fn prepared_pair(&self) -> Option<(i64, i64)> {
        let state = self
            .gapless
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state
            .prepared
            .as_ref()
            .or_else(|| state.pending.as_ref().map(|(_, candidate)| candidate))
            .map(|candidate| (candidate.from.id, candidate.target))
    }
    pub fn take_handover(&self) -> Option<Handover> {
        self.handover.borrow_mut().take()
    }
    /// Queue edits/seek revoke speculative reads. Reload only if playbin has
    /// already accepted a pending URI, retaining the old source and position.
    pub fn disarm_gapless(&self) -> Result<(), String> {
        let (pending, token) = {
            let state = self
                .gapless
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (state.pending.is_some(), state.current)
        };
        if pending {
            let position = self.position();
            let transport = if self.pipeline.pending_state() == gst::State::Playing {
                "Playing"
            } else {
                self.status()
            };
            let file = self
                .source
                .borrow()
                .as_ref()
                .ok_or("No current source")?
                .try_clone()
                .map_err(|error| error.to_string())?;
            self.open_indexed(
                file,
                if transport == "Stopped" {
                    "Stopped"
                } else {
                    "Paused"
                },
                token,
                None,
            )?;
            if transport != "Stopped" {
                self.deferred.set(Some(DeferredSeek {
                    seconds: position,
                    state: transport,
                    requested: false,
                    started: Instant::now(),
                }));
            }
        } else {
            self.invalidate_prepared();
        }
        Ok(())
    }
    pub fn play(&self) -> Result<(), String> {
        if let Some(mut seek) = self.deferred.get() {
            seek.state = "Playing";
            self.deferred.set(Some(seek));
            return Ok(());
        }
        if self.source.borrow().is_none() {
            return Err("Choose an indexed track to play".into());
        }
        {
            let mut state = self
                .gapless
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.allow = true;
        }
        if self.pipeline.current_state() == gst::State::Null
            && let Some(file) = self.source.borrow().as_ref()
        {
            self.pipeline
                .set_property("uri", format!("file:///proc/self/fd/{}", file.as_raw_fd()));
        }
        self.pipeline
            .set_state(gst::State::Playing)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn pause(&self) -> Result<(), String> {
        if let Some(mut seek) = self.deferred.get() {
            seek.state = "Paused";
            self.deferred.set(Some(seek));
        }
        self.gapless
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .allow = false;
        self.gapless_ready.notify_all();
        self.pipeline
            .set_state(gst::State::Paused)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn stop(&self) {
        self.finished.set(false);
        self.invalidate_prepared();
        if self.reset_to_null().is_err() {
            return;
        }
        let mut state = self
            .gapless
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.pending = None;
        state.current = None;
        state.awaiting_commit = false;
        self.group.set(None);
        self.handover.borrow_mut().take();
        self.deferred.set(None);
    }
    pub fn take_finished(&self) -> bool {
        self.finished.replace(false)
    }
    /// Duplicate the currently active pinned source without path lookup or I/O.
    pub fn duplicate_source(&self) -> Result<Option<File>, String> {
        self.source
            .borrow()
            .as_ref()
            .map(File::try_clone)
            .transpose()
            .map_err(|error| error.to_string())
    }
    pub fn metadata(&self) -> Metadata {
        self.metadata.borrow().clone()
    }
    pub fn settled(&self) -> bool {
        self.pipeline.pending_state() == gst::State::VoidPending
    }
    pub fn can_play(&self) -> bool {
        self.source.borrow().is_some()
    }
    pub fn status(&self) -> &'static str {
        match self.pipeline.current_state() {
            gst::State::Playing => "Playing",
            gst::State::Paused => "Paused",
            _ => "Stopped",
        }
    }
    pub fn can_seek(&self) -> bool {
        let mut query = gst::query::Seeking::new(gst::Format::Time);
        self.pipeline.query(&mut query) && query.result().0
    }
    pub fn current_volume(&self) -> f64 {
        self.pipeline.property("volume")
    }
    pub fn playing(&self) -> bool {
        self.pipeline.current_state() == gst::State::Playing
    }
    pub fn position(&self) -> f64 {
        let position = self
            .pipeline
            .query_position::<gst::ClockTime>()
            .map(|time| time.seconds_f64())
            .unwrap_or(0.);
        self.gapless
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .position = Duration::from_secs_f64(position);
        position
    }
    pub fn duration(&self) -> f64 {
        self.pipeline
            .query_duration::<gst::ClockTime>()
            .map(|time| time.seconds_f64())
            .unwrap_or(0.)
    }
    pub fn seek(&self, seconds: f64) -> Result<(), String> {
        if !seconds.is_finite() || seconds < 0. || seconds > self.duration() {
            return Err("Invalid audio position".into());
        }
        let pending = self
            .gapless
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .is_some();
        if pending {
            let transport = self.status();
            self.disarm_gapless()?;
            self.deferred.set(Some(DeferredSeek {
                seconds,
                state: transport,
                requested: false,
                started: Instant::now(),
            }));
            return Ok(());
        }
        self.invalidate_prepared();
        self.pipeline
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_seconds_f64(seconds),
            )
            .map_err(|e| e.to_string())
    }
    pub fn volume(&self, value: f64) {
        self.pipeline.set_property("volume", value.clamp(0., 1.));
    }
    pub fn poll(&self) -> Option<String> {
        if let Some(mut seek) = self.deferred.get() {
            if seek.started.elapsed() > Duration::from_secs(3) {
                self.stop();
                return Some("Cancelled handover could not restore its source position".into());
            }
            if !seek.requested && self.can_seek() {
                if self
                    .pipeline
                    .seek_simple(
                        gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                        gst::ClockTime::from_seconds_f64(seek.seconds),
                    )
                    .is_err()
                {
                    self.stop();
                    return Some("Unable to restore position after cancelling handover".into());
                }
                seek.requested = true;
                self.deferred.set(Some(seek));
            } else if seek.requested && (self.position() - seek.seconds).abs() < 0.1 {
                self.deferred.set(None);
                if seek.state == "Playing" {
                    let _ = self.play();
                }
            }
        }
        let bus = self.pipeline.bus()?;
        for _ in 0..16 {
            let Some(message) = bus.pop() else {
                break;
            };
            match message.view() {
                gst::MessageView::StreamStart(start) => {
                    let group = start.group_id();
                    let previous = self.group.replace(group);
                    if previous.is_some() && group.is_some() && group != previous {
                        let pending = {
                            let mut state = self
                                .gapless
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            let pending = state.pending.take();
                            if pending
                                .as_ref()
                                .is_some_and(|(serial, _)| *serial == state.serial)
                            {
                                state.current = None;
                                state.duration = pending.as_ref().unwrap().1.target_duration;
                                state.position = Duration::ZERO;
                                state.awaiting_commit = true;
                                self.gapless_ready.notify_all();
                                pending
                            } else {
                                None
                            }
                        };
                        if let Some((_, prepared)) = pending {
                            *self.handover.borrow_mut() = Some(Handover {
                                from: prepared.from,
                                target: prepared.target,
                                path: prepared.path.clone(),
                            });
                            *self.source.borrow_mut() = Some(prepared.file);
                            *self.metadata.borrow_mut() = Metadata::default();
                            return None;
                        }
                    }
                }
                gst::MessageView::Tag(tags) => {
                    let tags = tags.tags();
                    let mut metadata = self.metadata.borrow_mut();
                    if let Some(title) = tags.get::<gst::tags::Title>() {
                        metadata.title = title.get().chars().take(4096).collect();
                    }
                    if let Some(artist) = tags.get::<gst::tags::Artist>() {
                        metadata.artist = artist.get().chars().take(4096).collect();
                    }
                    if let Some(album) = tags.get::<gst::tags::Album>() {
                        metadata.album = album.get().chars().take(4096).collect();
                    }
                }
                gst::MessageView::Error(error) => {
                    let text = error.error().to_string();
                    self.stop();
                    return Some(text);
                }
                gst::MessageView::Eos(_) => {
                    self.stop();
                    self.finished.set(true);
                    return Some("Playback finished".into());
                }
                _ => (),
            }
        }
        None
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_audio_decode_pause_seek_and_stop() {
        let root = std::env::temp_dir().join(format!("jwm-music-audio-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("track.wav");
        assert!(
            std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=duration=3"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let engine = Engine::new(true).unwrap();
        engine.open(File::open(&path).unwrap()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while engine.position() < 0.05 {
            assert!(engine.poll().is_none());
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        engine.pause().unwrap();
        engine.seek(1.).unwrap();
        engine.play().unwrap();
        engine.stop();
        assert!(!engine.playing());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod gapless_tests {
    use super::*;
    use crate::{Library, gapless::WaveSpec};
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    pub(super) fn wave(path: &Path, value: i16, frames: u32, rate: u32) {
        wave_channels(path, value, frames, rate, 1);
    }
    fn wave_channels(path: &Path, value: i16, frames: u32, rate: u32, channels: u16) {
        let bytes = frames * 2 * u32::from(channels);
        let align = channels * 2;
        let mut output = Vec::new();
        output.extend_from_slice(b"RIFF");
        output.extend_from_slice(&(36 + bytes).to_le_bytes());
        output.extend_from_slice(b"WAVEfmt ");
        output.extend_from_slice(&16u32.to_le_bytes());
        output.extend_from_slice(&1u16.to_le_bytes());
        output.extend_from_slice(&channels.to_le_bytes());
        output.extend_from_slice(&rate.to_le_bytes());
        output.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        output.extend_from_slice(&align.to_le_bytes());
        output.extend_from_slice(&16u16.to_le_bytes());
        output.extend_from_slice(b"data");
        output.extend_from_slice(&bytes.to_le_bytes());
        let mut seed = u32::from(value as u16);
        for _ in 0..frames {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let sample = (seed >> 16) as i16 / 4;
            for _ in 0..channels {
                output.extend_from_slice(&sample.to_le_bytes());
            }
        }
        std::fs::write(path, output).unwrap();
    }
    #[derive(Default)]
    struct Captured {
        buffers: Vec<(u64, u64, Vec<u8>, u64)>,
    }
    fn capture(engine: &Engine, channels: u16, rate: u32) -> Arc<Mutex<Captured>> {
        let captured = Arc::new(Mutex::new(Captured::default()));
        let sink = gst::ElementFactory::make("appsink")
            .property("emit-signals", true)
            .property("sync", true)
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("format", "S16LE")
                    .field("rate", rate as i32)
                    .field("channels", i32::from(channels))
                    .field("layout", "interleaved")
                    .build(),
            )
            .build()
            .unwrap();
        let output = Arc::clone(&captured);
        sink.connect("new-sample", false, move |values| {
            let sink = values[0].get::<gst::Element>().unwrap();
            let sample = sink
                .emit_by_name::<Option<gst::Sample>>("pull-sample", &[])
                .unwrap();
            let buffer = sample.buffer().unwrap();
            let segment = sample
                .segment()
                .unwrap()
                .downcast_ref::<gst::ClockTime>()
                .unwrap();
            let start = segment
                .to_running_time(buffer.pts().unwrap())
                .unwrap()
                .nseconds();
            let bytes = buffer.map_readable().unwrap().as_slice().to_vec();
            let duration = buffer
                .duration()
                .map(|duration| duration.nseconds())
                .unwrap_or(
                    bytes.len() as u64 / (2 * u64::from(channels)) * 1_000_000_000
                        / u64::from(rate),
                );
            output.lock().unwrap().buffers.push((
                start,
                start + duration,
                bytes,
                sink.current_running_time().unwrap().nseconds(),
            ));
            Some(gst::FlowReturn::Ok.to_value())
        });
        engine.pipeline.set_property("audio-sink", sink);
        captured
    }
    #[test]
    fn compatible_queue_has_exact_samples_and_continuous_running_time() {
        continuity_witness(2, 1, 44100);
    }
    #[test]
    fn compatible_three_source_queue_retains_continuity_with_ui_dispatch_delay() {
        continuity_witness(3, 1, 44100);
    }
    #[test]
    fn compatible_stereo_queue_retains_exact_frames() {
        continuity_witness(2, 2, 44100);
    }
    #[test]
    fn compatible_rate_boundaries_retain_continuous_sink_frames() {
        for rate in [8000, 48000, 96000, 192000] {
            continuity_witness(2, 1, rate);
        }
    }
    fn continuity_witness(tracks: usize, channels: u16, rate: u32) {
        let root = std::env::temp_dir().join(format!(
            "jwm-gapless-witness-{tracks}-{channels}-{rate}-{}",
            std::process::id()
        ));
        let music = root.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let paths: Vec<_> = (0..tracks)
            .map(|index| music.join(format!("{index}.wav")))
            .collect();
        for (index, path) in paths.iter().enumerate() {
            wave_channels(path, (index as i16 + 1) * 1000, rate / 2, rate, channels);
        }
        let mut library = Library::open(&root.join("library.sqlite3")).unwrap();
        library.add_root(&music).unwrap();
        library.scan(&music, &AtomicBool::new(false)).unwrap();
        let ids: Vec<_> = paths
            .iter()
            .map(|path| library.enqueue(path).unwrap())
            .collect();
        let source = library.open_queued_session(Some(ids[0])).unwrap();
        let from = QueueToken {
            id: source.id,
            epoch: source.session_epoch,
        };
        let prepared = library
            .prepare_gapless(from)
            .unwrap()
            .expect("compatible PCM sources");
        let mut expected_fd = prepared.file.as_raw_fd();
        assert_eq!(
            WaveSpec::read(&prepared.file).unwrap().frames,
            u64::from(rate) / 2
        );
        let engine = Engine::new(true).unwrap();
        let captured = capture(&engine, channels, rate);
        engine
            .open_indexed(source.file, "Playing", Some(from), Some(prepared))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut handovers = 0;
        loop {
            if let Some(message) = engine.poll() {
                assert_eq!(message, "Playback finished");
            }
            if let Some(handover) = engine.take_handover() {
                assert_eq!(handover.target, ids[handovers + 1]);
                assert_eq!(
                    engine.source.borrow().as_ref().unwrap().as_raw_fd(),
                    expected_fd
                );
                if tracks > 2 {
                    std::thread::sleep(Duration::from_millis(50));
                }
                let epoch = library
                    .commit_gapless(handover.from, handover.target)
                    .unwrap();
                let token = QueueToken {
                    id: handover.target,
                    epoch,
                };
                let next = library.prepare_gapless(token).unwrap();
                if let Some(next) = &next {
                    expected_fd = next.file.as_raw_fd();
                }
                engine.bind_queue(token, next);
                handovers += 1;
            }
            if engine.take_finished() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "gapless decoder failed to finish"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            handovers,
            tracks - 1,
            "each compatible transition must use StreamStart rather than another open"
        );
        let captured = captured.lock().unwrap();
        let bytes: Vec<_> = captured
            .buffers
            .iter()
            .flat_map(|(_, _, bytes, _)| bytes.iter().copied())
            .collect();
        let samples: Vec<_> = bytes
            .chunks_exact(2)
            .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
            .collect();
        let samples_per_track = (rate as usize / 2) * usize::from(channels);
        assert_eq!(bytes.len(), samples_per_track * tracks * 2);
        assert_eq!(
            samples.len(),
            samples_per_track * tracks,
            "no inserted, duplicated or dropped PCM frames"
        );
        let expected: Vec<i16> = paths
            .iter()
            .flat_map(|path| {
                let file = File::open(path).unwrap();
                let spec = WaveSpec::read(&file).unwrap();
                let bytes = std::fs::read(path).unwrap();
                bytes[spec.data_offset as usize
                    ..spec.data_offset as usize + spec.frames as usize * usize::from(channels) * 2]
                    .chunks_exact(2)
                    .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(expected.len(), samples.len());
        assert!(
            samples
                .iter()
                .zip(&expected)
                .all(|(actual, expected)| (i32::from(*actual) - i32::from(*expected)).abs() <= 2),
            "decoded nonrepeating PCM sequence changed across a boundary"
        );
        let max_gap = captured
            .buffers
            .windows(2)
            .map(|pair| pair[1].0.abs_diff(pair[0].1))
            .max()
            .unwrap_or(0);
        assert!(
            max_gap <= 1_000_000_000 / u64::from(rate),
            "discontinuous sink running-time {max_gap}ns"
        );
        let duration = tracks as u64 * 500_000_000;
        assert!(captured.buffers.first().unwrap().0 <= 1_000_000_000 / u64::from(rate));
        assert!(
            captured.buffers.last().unwrap().1.abs_diff(duration)
                <= 1_000_000_000 / u64::from(rate)
        );
        let max_lateness = captured
            .buffers
            .iter()
            .map(|(start, _, _, delivery)| delivery.saturating_sub(*start))
            .max()
            .unwrap_or(0);
        assert!(
            max_lateness < 25_000_000,
            "sink buffers arrived late by {max_lateness}ns"
        );
        println!(
            "GAPLESS_WITNESS {}",
            serde_json::json!({"format":"PCM16LE","channels":channels,"rate":rate,"tracks":tracks,"handovers":handovers,"compared_source_samples":true,"frames":samples.len()/usize::from(channels),"max_running_time_gap_ns":max_gap,"max_buffer_lateness_ns":max_lateness,"duration_ns":captured.buffers.last().unwrap().1})
        );
        drop(captured);
        drop(engine);
        drop(library);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod gapless_guard_tests {
    use super::gapless_tests::wave;
    use super::*;
    use crate::Library;
    use std::sync::atomic::AtomicBool;
    struct Fixture {
        root: PathBuf,
        library: Library,
        first: PathBuf,
        second: PathBuf,
        first_id: i64,
        second_id: i64,
    }
    impl Fixture {
        fn new(name: &str, rate: u32) -> Self {
            let root =
                std::env::temp_dir().join(format!("jwm-gapless-{name}-{}", std::process::id()));
            let music = root.join("music");
            std::fs::create_dir_all(&music).unwrap();
            let first = music.join("first.wav");
            let second = music.join("second.wav");
            wave(&first, 1000, 44100, 44100);
            wave(&second, 2000, rate, rate);
            let mut library = Library::open(&root.join("library.sqlite3")).unwrap();
            library.add_root(&music).unwrap();
            library.scan(&music, &AtomicBool::new(false)).unwrap();
            let first_id = library.enqueue(&first).unwrap();
            let second_id = library.enqueue(&second).unwrap();
            Self {
                root,
                library,
                first,
                second,
                first_id,
                second_id,
            }
        }
        fn token_and_candidate(&mut self) -> (File, QueueToken, PreparedGapless) {
            let source = self
                .library
                .open_queued_session(Some(self.first_id))
                .unwrap();
            let token = QueueToken {
                id: source.id,
                epoch: source.session_epoch,
            };
            let candidate = self.library.prepare_gapless(token).unwrap().unwrap();
            (source.file, token, candidate)
        }
    }
    fn finish_without_handover(engine: &Engine) {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            if let Some(message) = engine.poll() {
                assert_eq!(message, "Playback finished");
            }
            assert!(engine.take_handover().is_none());
            if engine.take_finished() {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    #[test]
    fn replaced_prefetched_source_is_not_consumed() {
        let mut fixture = Fixture::new("replacement", 44100);
        let (file, token, candidate) = fixture.token_and_candidate();
        let replacement = fixture.root.join("replacement.wav");
        wave(&replacement, 3000, 44100, 44100);
        std::fs::rename(replacement, &fixture.second).unwrap();
        let engine = Engine::new(true).unwrap();
        engine
            .open_indexed(file, "Playing", Some(token), Some(candidate))
            .unwrap();
        finish_without_handover(&engine);
        assert!(
            fixture
                .library
                .open_queued(Some(fixture.second_id))
                .is_err()
        );
        assert!(fixture.library.queue().unwrap()[0].current);
        drop(engine);
        drop(fixture.library);
        std::fs::remove_dir_all(fixture.root).unwrap();
    }
    #[test]
    fn changed_epoch_invalidates_prefetched_automatic_navigation() {
        let mut fixture = Fixture::new("epoch", 44100);
        let (file, token, candidate) = fixture.token_and_candidate();
        fixture.library.open_queued(Some(fixture.first_id)).unwrap();
        let engine = Engine::new(true).unwrap();
        engine
            .open_indexed(file, "Playing", Some(token), Some(candidate))
            .unwrap();
        finish_without_handover(&engine);
        assert!(fixture.library.queue().unwrap()[0].current);
        assert!(fixture.library.open_next_queued_session(token).is_err());
        drop(engine);
        drop(fixture.library);
        std::fs::remove_dir_all(fixture.root).unwrap();
    }
    #[test]
    fn stop_cancels_prepared_uri_without_advancing_cursor() {
        let mut fixture = Fixture::new("cancel", 44100);
        let (file, token, candidate) = fixture.token_and_candidate();
        let engine = Engine::new(true).unwrap();
        engine
            .open_indexed(file, "Playing", Some(token), Some(candidate))
            .unwrap();
        engine.stop();
        assert!(engine.take_handover().is_none());
        assert!(engine.prepared_pair().is_none());
        assert!(fixture.library.queue().unwrap()[0].current);
        drop(engine);
        drop(fixture.library);
        std::fs::remove_dir_all(fixture.root).unwrap();
    }
    #[test]
    fn busy_writer_falls_back_without_blocking_stream_handover_callback() {
        let mut fixture = Fixture::new("busy", 44100);
        let (file, token, candidate) = fixture.token_and_candidate();
        let writer = rusqlite::Connection::open(fixture.root.join("library.sqlite3")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let engine = Engine::new(true).unwrap();
        let start = Instant::now();
        engine
            .open_indexed(file, "Playing", Some(token), Some(candidate))
            .unwrap();
        finish_without_handover(&engine);
        assert!(start.elapsed() < Duration::from_secs(3));
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(fixture.library.queue().unwrap()[0].current);
        drop(writer);
        drop(engine);
        drop(fixture.library);
        std::fs::remove_dir_all(fixture.root).unwrap();
    }
    #[test]
    fn seek_revokes_an_inflight_uri_and_restores_the_current_source() {
        let mut fixture = Fixture::new("seek", 44100);
        let (file, token, candidate) = fixture.token_and_candidate();
        let engine = Engine::new(true).unwrap();
        engine
            .open_indexed(file, "Playing", Some(token), Some(candidate))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while !engine.playing() || engine.gapless.lock().unwrap().pending.is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        engine.seek(0.1).unwrap();
        while engine.position() < 0.2 {
            assert!(engine.poll().is_none());
            assert!(engine.take_handover().is_none());
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(engine.prepared_pair().is_none());
        assert!(fixture.library.queue().unwrap()[0].current);
        engine.stop();
        drop(engine);
        drop(fixture.library);
        std::fs::remove_dir_all(fixture.root).unwrap();
    }
    #[test]
    fn stop_then_late_commit_binding_does_not_promote_on_restart_stream_start() {
        let mut fixture = Fixture::new("stop-restart", 44100);
        let third = fixture.first.parent().unwrap().join("third.wav");
        wave(&third, 3000, 44100, 44100);
        fixture
            .library
            .scan(fixture.first.parent().unwrap(), &AtomicBool::new(false))
            .unwrap();
        let third_id = fixture.library.enqueue(&third).unwrap();
        let (file, token, candidate) = fixture.token_and_candidate();
        let engine = Engine::new(true).unwrap();
        engine
            .open_indexed(file, "Playing", Some(token), Some(candidate))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        let handover = loop {
            assert!(engine.poll().is_none());
            if let Some(handover) = engine.take_handover() {
                break handover;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        };
        let epoch = fixture
            .library
            .commit_gapless(handover.from, handover.target)
            .unwrap();
        engine.stop();
        let token = QueueToken {
            id: handover.target,
            epoch,
        };
        let next = fixture.library.prepare_gapless(token).unwrap();
        engine.bind_queue(token, next);
        engine.play().unwrap();
        let resumed = Instant::now();
        while resumed.elapsed() < Duration::from_millis(200) {
            assert!(engine.poll().is_none());
            assert!(
                engine.take_handover().is_none(),
                "restart StreamStart is not a queue transition"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let final_handover = loop {
            assert!(engine.poll().is_none());
            if let Some(handover) = engine.take_handover() {
                break handover;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(final_handover.target, third_id);
        engine.stop();
        drop(engine);
        drop(fixture.library);
        std::fs::remove_dir_all(fixture.root).unwrap();
    }
    #[test]
    fn repeated_pending_uri_cancel_and_seek_teardown_remains_clean() {
        let mut fixture = Fixture::new("teardown", 44100);
        let engine = Engine::new(true).unwrap();
        for cycle in 0..64 {
            let (file, token, candidate) = fixture.token_and_candidate();
            engine
                .open_indexed(file, "Playing", Some(token), Some(candidate))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !engine.playing() || engine.gapless.lock().unwrap().pending.is_none() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            if cycle % 2 == 0 {
                engine.stop();
            } else {
                engine.seek(0.1).unwrap();
                while engine.position() < 0.12 {
                    assert!(engine.poll().is_none());
                    assert!(engine.take_handover().is_none());
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(2));
                }
                engine.stop();
            }
            assert!(engine.take_handover().is_none());
            assert!(fixture.library.queue().unwrap()[0].current);
        }
        drop(engine);
        drop(fixture.library);
        std::fs::remove_dir_all(fixture.root).unwrap();
    }
    #[test]
    fn incompatible_caps_use_ordinary_eos_navigation() {
        let mut fixture = Fixture::new("fallback", 48000);
        let source = fixture
            .library
            .open_queued_session(Some(fixture.first_id))
            .unwrap();
        let token = QueueToken {
            id: source.id,
            epoch: source.session_epoch,
        };
        assert!(fixture.library.prepare_gapless(token).unwrap().is_none());
        let engine = Engine::new(true).unwrap();
        engine
            .open_indexed(source.file, "Playing", Some(token), None)
            .unwrap();
        finish_without_handover(&engine);
        let second = fixture
            .library
            .open_next_queued_session(token)
            .unwrap()
            .unwrap();
        engine.open(second.file).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while engine.position() < 0.05 {
            assert!(engine.poll().is_none());
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        engine.stop();
        assert!(fixture.first.exists());
        drop(engine);
        drop(fixture.library);
        std::fs::remove_dir_all(fixture.root).unwrap();
    }
}
