//! Play a Knowledge source through the descriptor verified by its workspace.

use super::{Engine, LocalSource, MediaSource, SourceStart, resume};
use gst::prelude::*;
use gstreamer as gst;
use gtk::prelude::*;
use jwm_content_core::FileVersion;
use jwm_knowledge::media_anchors::{MediaAnchor, MediaSelection, MediaTimeline, MediaTracks};
use std::{
    fs::File,
    os::fd::AsRawFd,
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

const ANCHOR_OPEN_DURATION: Duration = Duration::from_secs(8);

pub(super) struct PendingAnchor {
    source: u64,
    anchor: MediaAnchor,
    deadline: Instant,
    step: PrerollStep,
}

enum PrerollStep {
    Restore,
    SeekPaused,
    Verify,
}

impl PendingAnchor {
    pub(super) fn new(source: u64, anchor: MediaAnchor) -> Self {
        Self {
            source,
            anchor,
            deadline: Instant::now() + ANCHOR_OPEN_DURATION,
            step: PrerollStep::Restore,
        }
    }
}

impl Engine {
    pub(super) fn restart_verified_range_at_end(&self) -> Option<Result<(), String>> {
        if !self.inner.target_playing.load(Ordering::Relaxed)
            || self.inner.pipeline.pending_state() != gst::State::VoidPending
        {
            return None;
        }
        let (start, end) = {
            let control = self.inner.playback.lock().ok()?;
            if !control.saved_interval {
                return None;
            }
            control.a.zip(control.b)?
        };
        let source = {
            let current = self.inner.source.lock().ok()?;
            let source = current.as_ref()?;
            source.local()?.display_path_only.then_some(source.id)?
        };
        if self.clock_position() < end {
            return None;
        }
        // Some demuxers change the sequence number on SegmentDone. If the
        // verified playback clock has actually reached B, restart there even
        // when the ordinary sequence-checked repeat did not run.
        Some(
            self.verify_local_generation(source)
                .and_then(|()| self.seek_clock(start))
                .map_err(|error| self.fail_knowledge_anchor(source, error)),
        )
    }

    /// Open the exact descriptor obtained from the Knowledge media workspace.
    /// The path is for display only. Playback prerolls paused, and an explicit
    /// anchor takes precedence over ordinary playback history.
    pub fn open_verified_media(
        &self,
        input: File,
        displayed_path: &Path,
        expected_version: [u8; 56],
        anchor: Option<MediaAnchor>,
    ) -> Result<u64, String> {
        if !displayed_path.is_absolute() || anchor.is_some_and(|anchor| !anchor.is_valid()) {
            return Err("Invalid saved media request".into());
        }
        let flags = unsafe { libc::fcntl(input.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 || flags & libc::O_PATH != 0 || flags & libc::O_ACCMODE == libc::O_WRONLY {
            return Err("The verified media descriptor is not readable".into());
        }
        let metadata = input.metadata().map_err(|error| error.to_string())?;
        let version = FileVersion::from(&metadata);
        if !metadata.is_file() || version.cache_key_bytes() != expected_version {
            return Err("The verified media file has changed".into());
        }
        if let Err(error) = self.checkpoint() {
            self.notice(error);
        }
        self.inner
            .playback
            .lock()
            .map_err(|error| error.to_string())?
            .speed = 1.;
        let uri = gtk::gio::File::for_path(format!("/proc/self/fd/{}", input.as_raw_fd())).uri();
        self.start_source(
            MediaSource::Local(LocalSource {
                file: input,
                path: displayed_path.to_owned(),
                version,
                stamp: resume::stamp(&metadata),
                display_path_only: true,
            }),
            uri.as_str(),
            SourceStart::Verified(anchor),
        )?;
        self.source_generation()
            .ok_or_else(|| "The media source was closed".into())
    }

    /// The exact clock duration and embedded track inventory for a preroll.
    pub fn verified_media_timeline(&self, source: u64) -> Result<MediaTimeline, String> {
        self.verify_local_generation(source)?;
        self.timeline_capability()?;
        if !self.is_seekable() || self.external_subtitle_uri().is_some() {
            return Err("The media requires a seekable timeline with embedded tracks".into());
        }
        let duration = self
            .inner
            .pipeline
            .query_duration::<gst::ClockTime>()
            .ok_or("The media duration is unavailable")?;
        let count = |property| u32::try_from(self.inner.pipeline.property::<i32>(property));
        let audio = count("n-audio").map_err(|_| "Invalid audio track count")?;
        let subtitles = count("n-text").map_err(|_| "Invalid subtitle track count")?;
        MediaTimeline::new(duration.nseconds(), audio, subtitles)
            .ok_or_else(|| "The media duration is unavailable".into())
    }

    /// Snapshot the current A/B interval for a citation. Call from the same
    /// event loop that owns source/track controls. The version witness identifies
    /// these bytes; it does not grant scope or authorize reopening a path.
    pub fn capture_media_range(&self, generation: u64) -> Result<(MediaAnchor, [u8; 56]), String> {
        if self.knowledge_media_pending()
            || self.resuming()
            || self.step_in_progress()
            || self.subtitles_loading()
            || self.inner.pipeline.pending_state() != gst::State::VoidPending
        {
            return Err("Wait for the video to finish seeking before capturing its range".into());
        }
        let version = self.verify_local_generation_version(generation)?;
        let timeline = self.verified_media_timeline(generation)?;
        let (a, b) = {
            let state = self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?;
            (
                state.a.ok_or("Mark A and B first")?,
                state.b.ok_or("Mark A and B first")?,
            )
        };
        let audio = u32::try_from(self.selected_audio()).ok();
        if timeline.audio_tracks() > 0 && audio.is_none() {
            return Err("Select an embedded audio track before capturing the range".into());
        }
        let subtitles = self
            .selected_subtitle()
            .and_then(|index| u32::try_from(index).ok());
        // V1 anchors use None for default, not explicitly disabled. Do not
        // make a citation that promises to restore a state it cannot express.
        if timeline.subtitle_tracks() > 0 && subtitles.is_none() {
            return Err("Select an embedded subtitle track before capturing the range".into());
        }
        let anchor = MediaAnchor::capture(
            timeline,
            MediaSelection::Range {
                start_ns: a.nseconds(),
                end_ns: b.nseconds(),
            },
            MediaTracks { audio, subtitles },
        )
        .and_then(MediaAnchor::for_video)
        .ok_or("The video range or its tracks are no longer available")?;
        if self.verify_local_generation_version(generation)? != version {
            return Err("The media file changed while capturing the range".into());
        }
        Ok((anchor, version.cache_key_bytes()))
    }

    pub fn verified_media_position_ns(&self, source: u64) -> Result<u64, String> {
        self.verify_local_generation(source)?;
        self.inner
            .pipeline
            .query_position::<gst::ClockTime>()
            .map(gst::ClockTime::nseconds)
            .ok_or_else(|| "The media position is unavailable".into())
    }

    pub fn knowledge_media_pending(&self) -> bool {
        self.inner
            .knowledge_anchor
            .lock()
            .is_ok_and(|pending| pending.is_some())
    }

    fn verify_local_generation(&self, source: u64) -> Result<(), String> {
        self.verify_local_generation_version(source).map(|_| ())
    }

    fn verify_local_generation_version(&self, source: u64) -> Result<FileVersion, String> {
        let current = self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())?;
        let local = current
            .as_ref()
            .filter(|current| current.id == source)
            .and_then(|current| current.local())
            .ok_or("The media source is no longer active")?;
        let metadata = local.file.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || FileVersion::from(&metadata) != local.version {
            return Err("The verified media file has changed".into());
        }
        Ok(local.version)
    }

    pub(super) fn handle_knowledge_preroll(&self) -> Option<Result<(), String>> {
        let mut pending = self.inner.knowledge_anchor.lock().ok()?.take()?;
        if self.source_generation() != Some(pending.source) {
            return Some(Ok(()));
        }
        if self.inner.pipeline.pending_state() != gst::State::VoidPending {
            self.retain_knowledge_anchor(pending);
            return Some(Ok(()));
        }
        match self.advance_knowledge_preroll(&mut pending) {
            Ok(true) => Some(Ok(())),
            Ok(false) => {
                self.retain_knowledge_anchor(pending);
                Some(Ok(()))
            }
            Err(error) => Some(Err(self.fail_knowledge_anchor(pending.source, error))),
        }
    }

    fn advance_knowledge_preroll(&self, pending: &mut PendingAnchor) -> Result<bool, String> {
        let selection = pending.anchor.selection();
        let start = gst::ClockTime::from_nseconds(selection.start_ns());
        match pending.step {
            PrerollStep::Restore => {
                if self.restore_knowledge_tracks(pending)? {
                    // Switching tracks can hold stream locks. Release them with
                    // the muted seek, then wait for its AsyncDone before the
                    // final seek. The temporary Playing state can leave a sink
                    // advancing even after playbin reports Paused.
                    self.verify_local_generation(pending.source)?;
                    self.seek_clock(start)?;
                    pending.step = PrerollStep::SeekPaused;
                    return Ok(false);
                }
            }
            PrerollStep::SeekPaused => (),
            PrerollStep::Verify => {
                return Ok(self.verified_media_position_ns(pending.source)? == selection.start_ns());
            }
        }
        self.verify_local_generation(pending.source)?;
        match selection.end_ns() {
            Some(end) => self.set_repeat_times(start, gst::ClockTime::from_nseconds(end), true)?,
            None => self.send_seek(start, true)?,
        }
        pending.step = PrerollStep::Verify;
        Ok(false)
    }

    fn restore_knowledge_tracks(&self, pending: &PendingAnchor) -> Result<bool, String> {
        if !pending
            .anchor
            .matches_timeline(self.verified_media_timeline(pending.source)?)
        {
            return Err("The playback timeline no longer matches the saved media anchor".into());
        }
        let tracks = pending.anchor.tracks();
        let mut switched = false;
        if let Some(audio) = tracks.audio {
            let audio = i32::try_from(audio).map_err(|_| "Invalid audio track")?;
            if self.selected_audio() != audio {
                self.select_audio(audio)?;
                switched = true;
            }
        }
        if let Some(subtitle) = tracks.subtitles {
            let subtitle = i32::try_from(subtitle).map_err(|_| "Invalid subtitle track")?;
            if self.selected_subtitle() != Some(subtitle) {
                self.set_subtitle_track(Some(subtitle))?;
                switched = true;
            }
        }
        Ok(switched)
    }

    fn retain_knowledge_anchor(&self, value: PendingAnchor) {
        if self.source_generation() == Some(value.source)
            && let Ok(mut pending) = self.inner.knowledge_anchor.lock()
            && pending.is_none()
        {
            *pending = Some(value);
        }
    }

    pub(super) fn reset_knowledge_preroll(&self) -> Result<bool, String> {
        let mut pending = self
            .inner
            .knowledge_anchor
            .lock()
            .map_err(|error| error.to_string())?;
        if let Some(pending) = pending.as_mut() {
            pending.step = PrerollStep::Restore;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn expire_knowledge_anchor(&self) -> Option<String> {
        let expired = {
            let mut pending = self.inner.knowledge_anchor.lock().ok()?;
            pending.take_if(|pending| Instant::now() >= pending.deadline)
        }?;
        Some(self.fail_knowledge_anchor(
            expired.source,
            "Playback could not confirm the saved media position".into(),
        ))
    }

    pub(super) fn take_knowledge_anchor(&self) -> Option<PendingAnchor> {
        self.inner.knowledge_anchor.lock().ok()?.take()
    }

    pub(super) fn fail_knowledge_anchor(&self, source: u64, error: String) -> String {
        if self.source_generation() == Some(source) {
            let error = self.restore_failure(error);
            if let Ok(mut current) = self.inner.source.lock()
                && current.as_ref().is_some_and(|current| current.id == source)
            {
                *current = None;
            }
            if let Ok(mut frame) = self.inner.frame.lock() {
                *frame = None;
            }
            return error;
        }
        error
    }

    pub(super) fn discard_knowledge_source(&self, pending: PendingAnchor) {
        if let Ok(mut current) = self.inner.source.lock()
            && current
                .as_ref()
                .is_some_and(|current| current.id == pending.source)
        {
            *current = None;
        }
    }
}
