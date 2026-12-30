use std::collections::VecDeque;
use std::io::ErrorKind;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Mode, Mpv, REQUEST_TIMEOUT, State};
use crate::player::knowledge::{Invocation, MediaAnchor, MediaTimeline};

const NS_PER_SECOND: f64 = 1_000_000_000.0;

// This optional fixture-only observation does not send IPC, change the seek
// decision, or log media paths, titles, environment values, or arbitrary IPC.
// Keep the first 16 and last 48 records; disclose gaps rather than growing
// memory or printing synchronously while the exact seek is in progress.
const TRACE_FIRST: usize = 16;
const TRACE_LAST: usize = 48;

#[derive(Clone, Copy)]
enum TraceValue {
    None,
    Null,
    Bool(bool),
    Number(f64),
    Other,
    Error,
}

struct TraceRow {
    sequence: u64,
    micros: u64,
    kind: &'static str,
    generation: u64,
    request: u64,
    reply: Option<TraceValue>,
}

impl TraceRow {
    fn json(&self) -> Value {
        let reply = match self.reply {
            None => Value::Null,
            Some(TraceValue::Null) => json!({"kind": "null"}),
            Some(TraceValue::Bool(value)) => json!({"kind": "bool", "value": value}),
            Some(TraceValue::Number(value)) => json!({"kind": "number", "value": value}),
            Some(TraceValue::Other) => json!({"kind": "other"}),
            Some(TraceValue::Error) => json!({"kind": "error"}),
            Some(TraceValue::None) => json!({"kind": "none"}),
        };
        json!({"seq": self.sequence, "us": self.micros, "kind": self.kind,
            "generation": self.generation, "request": self.request, "reply": reply})
    }
}

pub(super) struct SeekTrace {
    started: Instant,
    target_ns: u64,
    count: u64,
    first: Vec<TraceRow>,
    last: VecDeque<TraceRow>,
}

impl SeekTrace {
    pub(super) fn new(target_ns: u64) -> Self {
        Self {
            started: Instant::now(),
            target_ns,
            count: 0,
            first: Vec::with_capacity(TRACE_FIRST),
            last: VecDeque::with_capacity(TRACE_LAST),
        }
    }

    pub(super) fn command_kind(command: &Value) -> Option<&'static str> {
        match (command[0].as_str(), command[1].as_str()) {
            (Some("seek"), _) => Some("command-seek"),
            (Some("get_property"), Some("seeking")) => Some("command-seeking"),
            (Some("get_property"), Some("time-pos")) => Some("command-time-pos"),
            _ => None,
        }
    }

    fn append(
        &mut self,
        kind: &'static str,
        generation: u64,
        request: u64,
        reply: Option<TraceValue>,
    ) {
        let row = TraceRow {
            sequence: self.count,
            micros: self.started.elapsed().as_micros().min(u64::MAX as u128) as u64,
            kind,
            generation,
            request,
            reply,
        };
        self.count = self.count.saturating_add(1);
        if self.first.len() < TRACE_FIRST {
            self.first.push(row);
        } else {
            if self.last.len() == TRACE_LAST {
                self.last.pop_front();
            }
            self.last.push_back(row);
        }
    }

    pub(super) fn record(&mut self, kind: &'static str, generation: u64, request: u64) {
        self.append(kind, generation, request, None);
    }

    pub(super) fn reply(
        &mut self,
        command: &'static str,
        generation: u64,
        request: u64,
        message: &Value,
    ) {
        let kind = match command {
            "command-seek" => "reply-seek",
            "command-seeking" => "reply-seeking",
            "command-time-pos" => "reply-time-pos",
            _ => return,
        };
        let value = if message["error"] != "success" {
            TraceValue::Error
        } else if let Some(data) = message.get("data") {
            match data {
                Value::Null => TraceValue::Null,
                Value::Bool(value) => TraceValue::Bool(*value),
                Value::Number(value) => {
                    value.as_f64().map_or(TraceValue::Other, TraceValue::Number)
                }
                _ => TraceValue::Other,
            }
        } else {
            TraceValue::None
        };
        self.append(kind, generation, request, Some(value));
    }

    pub(super) fn event(&mut self, message: &Value, generation: u64, request: u64) {
        let kind = match message["event"].as_str() {
            Some("seek") => "event-seek",
            Some("playback-restart") => "event-playback-restart",
            Some("start-file") => "event-start-file",
            Some("file-loaded") => "event-file-loaded",
            Some("end-file") => "event-end-file",
            _ => return,
        };
        self.append(kind, generation, request, None);
    }

    pub(super) fn summary(&self, accepted: bool) -> Value {
        let rows: Vec<_> = self
            .first
            .iter()
            .chain(&self.last)
            .map(TraceRow::json)
            .collect();
        json!({"target_ns": self.target_ns, "accepted": accepted, "total": self.count,
            "omitted": self.count.saturating_sub(rows.len() as u64), "rows": rows})
    }
}

pub(in crate::player) fn playback(
    invocation: &Invocation,
) -> Result<Option<MediaTimeline>, String> {
    let mut mpv = open(invocation, invocation.inspect)?;
    // Arm before consuming initial load events, so a restart observed before
    // the explicit seek remains distinguishable from a later observation.
    // Events received after sending a seek are not automatically caused by it.
    if !invocation.inspect
        && std::env::var_os("JWM_TEST_KNOWLEDGE_SEEK_TRACE").as_deref()
            == Some(std::ffi::OsStr::new("1"))
        && let Some(anchor) = invocation.anchor
    {
        mpv.knowledge_seek_trace = Some(SeekTrace::new(anchor.selection().start_ns()));
    }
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
        let result =
            self.confirm_knowledge_position(invocation, loaded, start, selection.start_ns());
        if let Some(trace) = self.knowledge_seek_trace.take() {
            eprintln!("JWM_KNOWLEDGE_SEEK_TRACE {}", trace.summary(result.is_ok()));
        }
        result
    }

    fn confirm_knowledge_position(
        &mut self,
        invocation: &Invocation,
        loaded: u64,
        start: f64,
        target_ns: u64,
    ) -> Result<(), String> {
        self.command(json!(["seek", start, "absolute+exact"]))?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        while Instant::now() < deadline {
            let seeking = self.get("seeking")?.as_bool();
            let position = nanoseconds(&self.get("time-pos")?);
            self.verify_knowledge_source(invocation, loaded)?;
            if seeking == Some(false) {
                return if position == Some(target_ns) {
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

#[cfg(test)]
mod seek_trace_tests {
    use super::*;

    #[test]
    fn seek_trace_preserves_known_order_and_raw_numeric_reply_without_payloads() {
        let mut trace = SeekTrace::new(1_120_000_000);
        assert_eq!(
            SeekTrace::command_kind(&json!(["loadfile", "private title"])),
            None
        );
        trace.record("command-seek", 1, 5);
        trace.event(&json!({"event":"seek", "path":"private title"}), 1, 5);
        trace.reply("command-seek", 1, 5, &json!({"error":"success"}));
        trace.record("command-seeking", 1, 6);
        trace.event(&json!({"event":"playback-restart"}), 1, 6);
        trace.reply(
            "command-seeking",
            1,
            6,
            &json!({"error":"success","data":false}),
        );
        trace.record("command-time-pos", 1, 7);
        trace.reply(
            "command-time-pos",
            1,
            7,
            &json!({"error":"success","data":1.08}),
        );
        trace.event(
            &json!({"event":"property-change","data":"private title"}),
            1,
            7,
        );
        let result = trace.summary(false);
        let rows = result["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[1]["kind"], "event-seek");
        assert_eq!(rows[4]["kind"], "event-playback-restart");
        assert_eq!(rows[5]["reply"]["value"], false);
        assert_eq!(rows[7]["reply"]["value"], 1.08);
        assert_eq!(result["accepted"], false);
        assert!(!result.to_string().contains("private title"));
    }

    #[test]
    fn seek_trace_bounds_both_ends_and_redacts_unexpected_replies() {
        let mut trace = SeekTrace::new(1_120_000_000);
        for request in 0..100 {
            trace.reply(
                "command-time-pos",
                1,
                request,
                &json!({"error":"success","data":"private path"}),
            );
        }
        let result = trace.summary(false);
        let rows = result["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 64);
        assert_eq!(result["omitted"], 36);
        assert_eq!(rows[15]["seq"], 15);
        assert_eq!(rows[16]["seq"], 52);
        assert_eq!(rows[63]["seq"], 99);
        assert!(rows.iter().all(|row| row["reply"]["kind"] == "other"));
        assert!(!result.to_string().contains("private path"));
    }
}
