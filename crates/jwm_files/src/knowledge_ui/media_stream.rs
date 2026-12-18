//! GTK media-stream adapter with actual GStreamer segment-rate playback.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video::{self as gst_video, VideoFrameExt};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*, subclass::prelude::*};
use std::{
    cell::{Cell, RefCell},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

struct Frame {
    timing: Option<(i64, i64)>,
    width: i32,
    height: i32,
    stride: usize,
    rgba: Vec<u8>,
}
struct Backend {
    pipeline: gst::Element,
    bus: gst::Bus,
    frames: Arc<Mutex<Option<Frame>>>,
}

mod imp {
    use super::*;

    pub struct Stream {
        pub(super) backend: RefCell<Option<Backend>>,
        pub(super) texture: RefCell<Option<gdk::Texture>>,
        pub(super) timer: RefCell<Option<glib::SourceId>>,
        pub(super) rate: Cell<f64>,
        pub(super) pending_rate: Cell<bool>,
        pub(super) frame_timing: Cell<Option<(i64, i64)>>,
    }
    impl Default for Stream {
        fn default() -> Self {
            Self {
                backend: RefCell::default(),
                texture: RefCell::default(),
                timer: RefCell::default(),
                rate: Cell::new(1.0),
                pending_rate: Cell::default(),
                frame_timing: Cell::new(None),
            }
        }
    }
    #[glib::object_subclass]
    impl ObjectSubclass for Stream {
        const NAME: &'static str = "JwmKnowledgeMediaStream";
        type Type = super::Stream;
        type ParentType = gtk::MediaStream;
        type Interfaces = (gdk::Paintable,);
    }
    impl ObjectImpl for Stream {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: OnceLock<Vec<glib::ParamSpec>> = OnceLock::new();
            PROPERTIES.get_or_init(|| {
                vec![
                    glib::ParamSpecDouble::builder("playback-rate")
                        .minimum(0.5)
                        .maximum(2.0)
                        .default_value(1.0)
                        .read_only()
                        .build(),
                ]
            })
        }
        fn property(&self, _: usize, _: &glib::ParamSpec) -> glib::Value {
            self.rate.get().to_value()
        }
        fn dispose(&self) {
            self.obj().clear();
        }
    }
    impl MediaStreamImpl for Stream {
        fn play(&self) -> bool {
            let Some(backend) = self.backend.borrow().as_ref().map(|b| b.pipeline.clone()) else {
                return false;
            };
            backend.set_state(gst::State::Playing).is_ok()
        }
        fn pause(&self) {
            if let Some(backend) = self.backend.borrow().as_ref() {
                let _ = backend.pipeline.set_state(gst::State::Paused);
            }
        }
        fn seek(&self, timestamp: i64) {
            if self.obj().seek_segment(timestamp).is_err() {
                self.obj().seek_failed();
            }
        }
        fn update_audio(&self, muted: bool, volume: f64) {
            if let Some(backend) = self.backend.borrow().as_ref() {
                backend.pipeline.set_property("mute", muted);
                backend.pipeline.set_property("volume", volume);
            }
        }
        fn realize(&self, _: gdk::Surface) {}
        fn unrealize(&self, _: gdk::Surface) {}
    }
    impl PaintableImpl for Stream {
        fn current_image(&self) -> gdk::Paintable {
            self.texture
                .borrow()
                .as_ref()
                .map(|texture| texture.clone().upcast())
                .unwrap_or_else(|| gdk::Paintable::new_empty(0, 0))
        }
        fn flags(&self) -> gdk::PaintableFlags {
            gdk::PaintableFlags::empty()
        }
        fn intrinsic_width(&self) -> i32 {
            self.texture
                .borrow()
                .as_ref()
                .map_or(0, gdk::Texture::width)
        }
        fn intrinsic_height(&self) -> i32 {
            self.texture
                .borrow()
                .as_ref()
                .map_or(0, gdk::Texture::height)
        }
        fn intrinsic_aspect_ratio(&self) -> f64 {
            let texture = self.texture.borrow();
            texture.as_ref().map_or(0.0, |texture| {
                f64::from(texture.width()) / f64::from(texture.height())
            })
        }
        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            if let Some(texture) = self.texture.borrow().as_ref() {
                texture.snapshot(snapshot, width, height);
            }
        }
    }
}

glib::wrapper! {
    pub struct Stream(ObjectSubclass<imp::Stream>) @extends gtk::MediaStream, @implements gdk::Paintable;
}

impl Stream {
    pub(crate) fn for_uri(uri: &str) -> Result<Self, String> {
        Self::for_bounded_uri(uri, 1920, 1080, 4)
    }

    pub(crate) fn for_thumbnail_uri(uri: &str) -> Result<Self, String> {
        Self::for_bounded_uri(uri, 320, 240, 1)
    }

    fn for_bounded_uri(
        uri: &str,
        width: i32,
        height: i32,
        decoder_threads: i32,
    ) -> Result<Self, String> {
        gst::init().map_err(|error| error.to_string())?;
        let stream: Self = glib::Object::new();
        let pipeline = gst::ElementFactory::make("playbin")
            .property("uri", uri)
            .property("buffer-size", 512 * 1024i32)
            .property("buffer-duration", 2_000_000_000i64)
            .build()
            .map_err(|error| error.to_string())?;
        // Libav can allocate a full-resolution frame per worker even for
        // a paused poster. Bound that pool before the downstream resize.
        if let Some(bin) = pipeline.downcast_ref::<gst::Bin>() {
            bin.connect_deep_element_added(move |_, _, element| {
                if element
                    .factory()
                    .is_some_and(|factory| factory.name().starts_with("avdec_"))
                    && element.find_property("max-threads").is_some()
                {
                    element.set_property("max-threads", decoder_threads);
                }
            });
        }
        let frames = Arc::new(Mutex::new(None));
        let output = frames.clone();
        let preroll = frames.clone();
        let sink = gst_app::AppSink::builder()
            .caps(
                &gst::Caps::builder("video/x-raw")
                    .field("format", "RGBA")
                    .field("width", gst::IntRange::<i32>::new(1, width))
                    .field("height", gst::IntRange::<i32>::new(1, height))
                    .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                    .build(),
            )
            .max_buffers(1)
            .drop(true)
            .sync(true)
            .callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        publish(
                            &sink.pull_sample().map_err(|_| gst::FlowError::Eos)?,
                            &output,
                        )
                    })
                    .new_preroll(move |sink| {
                        publish(
                            &sink.pull_preroll().map_err(|_| gst::FlowError::Eos)?,
                            &preroll,
                        )
                    })
                    .build(),
            )
            .build();
        pipeline.set_property("video-sink", &sink);
        // scaletempo keeps voices at their original pitch during rate changes.
        if let Ok(pitch) = gst::ElementFactory::make("scaletempo").build() {
            pipeline.set_property("audio-filter", &pitch);
        }
        let bus = pipeline.bus().ok_or("Media pipeline has no message bus")?;
        stream.imp().backend.replace(Some(Backend {
            pipeline,
            bus,
            frames,
        }));
        let weak = stream.downgrade();
        let timer = glib::timeout_add_local(Duration::from_millis(25), move || {
            let Some(stream) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            stream.poll();
            glib::ControlFlow::Continue
        });
        stream.imp().timer.replace(Some(timer));
        // Preroll provides a real poster frame and seek/duration before Play.
        if let Some(backend) = stream.imp().backend.borrow().as_ref() {
            backend
                .pipeline
                .set_state(gst::State::Paused)
                .map_err(|error| error.to_string())?;
        }
        Ok(stream)
    }

    pub(crate) fn set_rate(&self, rate: f64) -> Result<(), String> {
        if ![0.5, 1.0, 1.5, 2.0].contains(&rate) {
            return Err("请选择 0.5、1、1.5 或 2 倍速。".into());
        }
        if rate == self.imp().rate.get() {
            return Ok(());
        }
        let before = self.imp().rate.replace(rate);
        if self.is_prepared() {
            if let Err(error) = self.seek_segment(self.timestamp()) {
                self.imp().rate.set(before);
                return Err(error);
            }
        } else {
            self.imp().pending_rate.set(true);
        }
        self.notify("playback-rate");
        Ok(())
    }

    pub(crate) fn rate(&self) -> f64 {
        self.imp().rate.get()
    }

    fn seek_segment(&self, timestamp: i64) -> Result<(), String> {
        let backend = self.imp().backend.borrow();
        let backend = backend.as_ref().ok_or("媒体已关闭。")?;
        backend
            .pipeline
            .seek(
                self.imp().rate.get(),
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::SeekType::Set,
                gst::ClockTime::from_useconds(timestamp.max(0) as u64),
                gst::SeekType::None,
                gst::ClockTime::NONE,
            )
            .map_err(|_| "此媒体无法调整播放速度或位置。".to_owned())
    }

    fn poll(&self) {
        let Some((pipeline, bus, frames)) = self
            .imp()
            .backend
            .borrow()
            .as_ref()
            .map(|b| (b.pipeline.clone(), b.bus.clone(), b.frames.clone()))
        else {
            return;
        };
        for message in bus.iter() {
            match message.view() {
                gst::MessageView::Error(error) => {
                    self.set_error(glib::Error::new(
                        gio::IOErrorEnum::Failed,
                        &error.error().to_string(),
                    ));
                    let _ = pipeline.set_state(gst::State::Paused);
                    return;
                }
                gst::MessageView::Eos(_) => {
                    if self.is_loop() {
                        let _ = self.seek_segment(0);
                    } else {
                        self.pause();
                        self.ended();
                    }
                }
                gst::MessageView::AsyncDone(_) => {
                    self.prepare(&pipeline);
                    if self.is_prepared()
                        && let Some(position) = pipeline.query_position::<gst::ClockTime>()
                    {
                        self.update(position.useconds() as i64);
                    }
                    if self.is_seeking() {
                        self.seek_success();
                    }
                }
                gst::MessageView::DurationChanged(_) => self.prepare(&pipeline),
                _ => {}
            }
        }
        if let Some(frame) = frames.lock().ok().and_then(|mut frame| frame.take()) {
            let resized = self.imp().texture.borrow().as_ref().is_none_or(|texture| {
                texture.width() != frame.width || texture.height() != frame.height
            });
            let texture = gdk::MemoryTexture::new(
                frame.width,
                frame.height,
                gdk::MemoryFormat::R8g8b8a8,
                &glib::Bytes::from_owned(frame.rgba),
                frame.stride,
            );
            self.imp().texture.replace(Some(texture.upcast()));
            self.imp().frame_timing.set(frame.timing);
            if resized {
                self.invalidate_size();
            }
            self.invalidate_contents();
        }
        if self.is_prepared()
            && let Some(position) = pipeline.query_position::<gst::ClockTime>()
        {
            self.update(position.useconds() as i64);
        }
    }

    fn prepare(&self, pipeline: &gst::Element) {
        let duration = pipeline
            .query_duration::<gst::ClockTime>()
            .map_or(0, |duration| duration.useconds() as i64);
        if !self.is_prepared() && duration > 0 {
            let mut seek = gst::query::Seeking::new(gst::Format::Time);
            let seekable = pipeline.query(&mut seek) && seek.result().0;
            self.prepared(
                pipeline.property::<i32>("n-audio") > 0,
                pipeline.property::<i32>("n-video") > 0,
                seekable,
                duration,
            );
        }
        if self.is_prepared()
            && self.imp().pending_rate.replace(false)
            && let Err(error) = self.seek_segment(self.timestamp())
        {
            self.set_error(glib::Error::new(gio::IOErrorEnum::Failed, &error));
        }
    }

    /// Actual displayed sample PTS mapped to stream time and caps nominal interval.
    /// A nominal caps rate does not guarantee constant-frame-rate source timestamps.
    pub(in crate::knowledge_ui) fn displayed_frame_timing(&self) -> Option<(i64, i64)> {
        self.imp().frame_timing.get()
    }
    pub(crate) fn clear(&self) {
        if let Some(timer) = self.imp().timer.take() {
            timer.remove();
        }
        if let Some(backend) = self.imp().backend.take() {
            let _ = backend.pipeline.set_state(gst::State::Null);
        }
        if self.is_prepared() {
            self.unprepared();
        }
        self.imp().texture.take();
        self.imp().frame_timing.set(None);
        self.invalidate_contents();
    }
}

fn publish(
    sample: &gst::Sample,
    output: &Mutex<Option<Frame>>,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    let info = gst_video::VideoInfo::from_caps(sample.caps().ok_or(gst::FlowError::Error)?)
        .map_err(|_| gst::FlowError::Error)?;
    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
    let frame = gst_video::VideoFrame::from_buffer_readable(buffer.to_owned(), &info)
        .map_err(|_| gst::FlowError::Error)?;
    let stride = usize::try_from(frame.plane_stride()[0]).map_err(|_| gst::FlowError::Error)?;
    let bytes = frame.plane_data(0).map_err(|_| gst::FlowError::Error)?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(gst::FlowError::Error);
    }
    let fps = info.fps();
    let timing = buffer.pts().and_then(|pts| {
        // Container edit lists can offset raw buffer PTS (e.g. H264 B frames).
        // Seek positions use stream time, so map the displayed sample through
        // its actual segment rather than adding the raw timestamp offset.
        let pts = sample
            .segment()?
            .downcast_ref::<gst::ClockTime>()?
            .to_stream_time(pts)?;
        if fps.numer() <= 0 || fps.denom() <= 0 {
            return None;
        }
        let interval = (1_000_000i64.checked_mul(i64::from(fps.denom()))?) / i64::from(fps.numer());
        (interval > 0).then_some((i64::try_from(pts.useconds()).ok()?, interval))
    });
    *output.lock().map_err(|_| gst::FlowError::Error)? = Some(Frame {
        timing,
        width: info.width() as i32,
        height: info.height() as i32,
        stride,
        rgba: bytes.to_vec(),
    });
    Ok(gst::FlowSuccess::Ok)
}

pub(crate) fn set_rate(stream: &gtk::MediaStream, rate: f64) -> Result<(), String> {
    stream
        .downcast_ref::<Stream>()
        .ok_or("当前媒体后端不支持倍速。")?
        .set_rate(rate)
}

/// GtkVideo's central play glyph is an image. Route clicks on the picture
/// through the pane's existing button, leaving its embedded controls alone.
pub(super) fn bind_video_click(video: &gtk::Video, play: &gtk::Button) {
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed(|gesture, _, x, y| {
        let target = gesture
            .widget()
            .and_then(|video| video.pick(x, y, gtk::PickFlags::DEFAULT));
        let on_picture = target.is_some_and(|widget| {
            !widget.is::<gtk::MediaControls>()
                && widget.ancestor(gtk::MediaControls::static_type()).is_none()
        });
        gesture.set_state(if on_picture {
            gtk::EventSequenceState::Claimed
        } else {
            gtk::EventSequenceState::Denied
        });
    });
    let play = play.downgrade();
    click.connect_released(move |_, count, _, _| {
        if count == 1
            && let Some(play) = play.upgrade().filter(|b| b.is_sensitive())
        {
            play.emit_clicked();
        }
    });
    video.add_controller(click);
}

pub(in crate::knowledge_ui) fn rate_selector(name: &str) -> gtk::ComboBoxText {
    let choice = gtk::ComboBoxText::new();
    choice.set_widget_name(name);
    crate::browser_chrome::accessible_text(&choice, "播放速度", None);
    for (value, label) in [("0.5", "0.5×"), ("1", "1×"), ("1.5", "1.5×"), ("2", "2×")] {
        choice.append(Some(value), label);
    }
    choice.set_active_id(Some("1"));
    choice
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Instant};

    #[test]
    #[ignore = "requires GTK native display, GStreamer, and FFmpeg"]
    fn native_rate_changes_media_clock_and_preserves_seek_and_frames() {
        gtk::init().unwrap();
        let folder = std::env::temp_dir().join(format!("jwm-media-rate-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("clock.mp4");
        let output = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=blue:s=96x64:r=25",
                "-t",
                "12",
                "-an",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stream = Stream::for_uri(gio::File::for_path(&file).uri().as_str()).unwrap();
        let window = gtk::Window::builder()
            .default_width(400)
            .default_height(300)
            .build();
        let video = gtk::Video::builder()
            .media_stream(&stream)
            .autoplay(false)
            .build();
        window.set_child(Some(&video));
        window.present();
        fn until(test: impl Fn() -> bool) {
            let end = Instant::now() + Duration::from_secs(15);
            while Instant::now() < end {
                while glib::MainContext::default().pending() {
                    glib::MainContext::default().iteration(false);
                }
                if test() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            panic!("media rate state did not settle");
        }
        until(|| {
            assert!(stream.error().is_none(), "{:?}", stream.error());
            stream.is_prepared()
        });
        assert!(!stream.is_playing());
        assert!(stream.has_video());
        assert!(stream.is_seekable());
        let mut measured = Vec::new();
        for rate in [0.5, 1.0, 1.5, 2.0] {
            stream.pause();
            stream.set_rate(rate).unwrap();
            stream.seek(1_000_000);
            until(|| !stream.is_seeking() && stream.timestamp().abs_diff(1_000_000) < 100_000);
            stream.play();
            until(|| stream.timestamp() > 1_100_000);
            let start = Instant::now();
            let position = stream.timestamp();
            until(|| start.elapsed() > Duration::from_millis(700));
            let actual = (stream.timestamp() - position) as f64
                / 1_000_000.0
                / start.elapsed().as_secs_f64();
            measured.push((rate, actual));
            assert!(
                (actual - rate).abs() < 0.20,
                "requested {rate}, measured {actual}; {measured:?}"
            );
        }
        stream.pause();
        assert_eq!(
            (stream.intrinsic_width(), stream.intrinsic_height()),
            (96, 64)
        );
        video.set_media_stream(None::<&gtk::MediaStream>);
        stream.clear();
        assert!(!stream.is_prepared());
        window.close();
        fs::remove_dir_all(folder).unwrap();
        println!("Measured media-clock rates: {measured:?}");
    }
}
