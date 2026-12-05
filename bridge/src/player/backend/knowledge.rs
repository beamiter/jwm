use std::io::ErrorKind;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Mode, Mpv, REQUEST_TIMEOUT, State};
use crate::player::knowledge::{Invocation, MediaAnchor, MediaTimeline};

const NS_PER_SECOND: f64 = 1_000_000_000.0;

pub(in crate::player) fn playback(
    invocation: &Invocation,
) -> Result<Option<MediaTimeline>, String> {
    let mut mpv = open(invocation, invocation.inspect)?;
    let loaded = mpv.wait_for_knowledge_source()?;
    if invocation.inspect {
        return mpv
            .knowledge_tracks(invocation, loaded)
            .map(|(timeline, _)| Some(timeline));
    }
    if let Some(anchor) = invocation.anchor {
        mpv.apply_knowledge_anchor(invocation, loaded, anchor)?;
    }
    mpv.verify_knowledge_source(invocation, loaded)?;
    mpv.command(json!(["set_property", "pause", false]))?;
    mpv.play_knowledge_source(loaded)?;
    Ok(None)
}

fn open(invocation: &Invocation, headless: bool) -> Result<Mpv, String> {
    Mpv::spawn_with_input(
        Arc::new(Mutex::new(State::default())),
        Mode::Video,
        headless,
        None,
        Some(invocation),
    )
}

struct EmbeddedTracks {
    audio: Vec<u64>,
    subtitles: Vec<u64>,
}

impl EmbeddedTracks {
    fn from_decoder(value: Value) -> Result<Self, String> {
        let tracks = value.as_array().ok_or("Invalid media track list")?;
        let mut audio = Vec::new();
        let mut subtitles = Vec::new();
        for track in tracks {
            let list = match track["type"].as_str() {
                Some("audio") => &mut audio,
                Some("sub") => &mut subtitles,
                _ => continue,
            };
            if track["external"].as_bool() == Some(false) {
                list.push(track["id"].as_u64().ok_or("Invalid embedded track ID")?);
            }
        }
        Ok(Self { audio, subtitles })
    }

    fn timeline(&self, duration_ns: u64) -> Result<MediaTimeline, String> {
        let audio = u32::try_from(self.audio.len()).map_err(|error| error.to_string())?;
        let subtitles = u32::try_from(self.subtitles.len()).map_err(|error| error.to_string())?;
        MediaTimeline::new(duration_ns, audio, subtitles).ok_or("Invalid media timeline".into())
    }
}

fn nanoseconds(value: &Value) -> Option<u64> {
    let time = (value.as_f64()? * NS_PER_SECOND).round();
    if (0.0..u64::MAX as f64).contains(&time) {
        Some(time as u64)
    } else {
        None
    }
}

fn seconds(time_ns: u64) -> Result<f64, String> {
    let time = time_ns as f64 / NS_PER_SECOND;
    if nanoseconds(&json!(time)) != Some(time_ns) {
        return Err("The decoder cannot represent the saved media time exactly".into());
    }
    Ok(time)
}

impl Mpv {
    fn wait_for_knowledge_source(&mut self) -> Result<u64, String> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(message) = self.next_message().map_err(|error| error.to_string())? {
                self.event(&message);
                if self.load_refresh.generation > 1 {
                    return Err("The decoder could not load the verified media input".into());
                }
                if self.load_refresh.generation == 1 && message["event"] == "file-loaded" {
                    return self
                        .snapshot()
                        .track_id
                        .ok_or("Missing media entry ID".into());
                }
            }
        }
        Err("Timed out waiting for the verified media input".into())
    }

    fn verify_knowledge_source(&self, invocation: &Invocation, loaded: u64) -> Result<(), String> {
        let state = self.snapshot();
        if self.load_refresh.generation != 1 || !state.loaded || state.track_id != Some(loaded) {
            return Err("The verified media input changed during playback setup".into());
        }
        invocation.verify()
    }

    fn knowledge_tracks(
        &mut self,
        invocation: &Invocation,
        loaded: u64,
    ) -> Result<(MediaTimeline, EmbeddedTracks), String> {
        self.verify_knowledge_source(invocation, loaded)?;
        if self.get("seekable")?.as_bool() != Some(true) {
            return Err("The media input is not seekable".into());
        }
        let duration = nanoseconds(&self.get("duration")?).ok_or("No exact media duration")?;
        let tracks = EmbeddedTracks::from_decoder(self.get("track-list")?)?;
        self.verify_knowledge_source(invocation, loaded)?;
        Ok((tracks.timeline(duration)?, tracks))
    }

    fn restore_knowledge_track(
        &mut self,
        property: &str,
        tracks: &[u64],
        ordinal: Option<u32>,
    ) -> Result<(), String> {
        if let Some(ordinal) = ordinal {
            let id = tracks
                .get(ordinal as usize)
                .ok_or("Saved track is unavailable")?;
            self.command(json!(["set_property", property, id]))?;
            if self.get(property)?.as_u64() != Some(*id) {
                return Err("Could not restore the saved embedded track".into());
            }
        }
        Ok(())
    }

    fn apply_knowledge_anchor(
        &mut self,
        invocation: &Invocation,
        loaded: u64,
        anchor: MediaAnchor,
    ) -> Result<(), String> {
        let (timeline, tracks) = self.knowledge_tracks(invocation, loaded)?;
        if !anchor.matches_timeline(timeline) {
            return Err("The playback timeline no longer matches the saved media anchor".into());
        }
        self.restore_knowledge_track("aid", &tracks.audio, anchor.tracks().audio)?;
        self.restore_knowledge_track("sid", &tracks.subtitles, anchor.tracks().subtitles)?;
        let selection = anchor.selection();
        let start = seconds(selection.start_ns())?;
        if let Some(end_ns) = selection.end_ns() {
            self.command(json!(["set_property", "ab-loop-b", seconds(end_ns)?]))?;
            self.command(json!(["set_property", "ab-loop-a", start]))?;
            if nanoseconds(&self.get("ab-loop-a")?) != Some(selection.start_ns())
                || nanoseconds(&self.get("ab-loop-b")?) != Some(end_ns)
            {
                return Err("Could not restore the exact saved media range".into());
            }
        }
        self.verify_knowledge_source(invocation, loaded)?;
        self.command(json!(["seek", start, "absolute+exact"]))?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        while Instant::now() < deadline {
            let seeking = self.get("seeking")?.as_bool();
            let position = nanoseconds(&self.get("time-pos")?);
            self.verify_knowledge_source(invocation, loaded)?;
            if seeking == Some(false) {
                return if position == Some(selection.start_ns()) {
                    Ok(())
                } else {
                    Err("The decoder could not confirm the exact saved media position".into())
                };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("Timed out seeking to the saved media position".into())
    }

    fn play_knowledge_source(&mut self, loaded: u64) -> Result<(), String> {
        loop {
            match self.next_message() {
                Ok(Some(message)) => {
                    self.event(&message);
                    match message["event"].as_str() {
                        Some("start-file") if self.snapshot().track_id != Some(loaded) => {
                            return Err(
                                "The decoder switched away from the verified media input".into()
                            );
                        }
                        Some("end-file") if message["reason"] == "error" => {
                            return Err("Playback failed on the verified media input".into());
                        }
                        _ => {}
                    }
                }
                Ok(None) => {}
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(format!("mpv IPC failed: {error}")),
            }
            if let Some(status) = self.child.try_wait().map_err(|error| error.to_string())? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("mpv exited: {status}"))
                };
            }
        }
    }
}
