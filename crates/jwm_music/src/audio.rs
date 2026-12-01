//! Audio engine with no GTK dependency. Owns the currently opened source file.
use gst::prelude::*;
use gstreamer as gst;
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::os::fd::AsRawFd;

#[derive(Clone, Default)]
pub struct Metadata {
    pub title: String,
    pub artist: String,
    pub album: String,
}
pub struct Engine {
    pipeline: gst::Element,
    source: RefCell<Option<File>>,
    metadata: RefCell<Metadata>,
    finished: Cell<bool>,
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
        Ok(Self {
            pipeline,
            source: RefCell::new(None),
            metadata: RefCell::new(Metadata::default()),
            finished: Cell::new(false),
        })
    }
    pub fn open(&self, file: File) -> Result<(), String> {
        self.open_in_state(file, "Playing")
    }
    pub fn open_in_state(&self, file: File, state: &str) -> Result<(), String> {
        let target = match state {
            "Playing" => gst::State::Playing,
            "Paused" => gst::State::Paused,
            "Stopped" => gst::State::Null,
            _ => return Err("Invalid playback state".into()),
        };
        self.pipeline
            .set_state(gst::State::Null)
            .map_err(|e| e.to_string())?;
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
    pub fn play(&self) -> Result<(), String> {
        if self.source.borrow().is_none() {
            return Err("Choose an indexed track to play".into());
        }
        self.pipeline
            .set_state(gst::State::Playing)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn pause(&self) -> Result<(), String> {
        self.pipeline
            .set_state(gst::State::Paused)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    pub fn stop(&self) {
        self.finished.set(false);
        let _ = self.pipeline.set_state(gst::State::Null);
    }
    pub fn take_finished(&self) -> bool {
        self.finished.replace(false)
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
        self.pipeline
            .query_position::<gst::ClockTime>()
            .map(|time| time.seconds_f64())
            .unwrap_or(0.)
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
        let bus = self.pipeline.bus()?;
        for _ in 0..16 {
            let Some(message) = bus.pop() else {
                break;
            };
            match message.view() {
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
