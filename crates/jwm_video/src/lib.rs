pub mod mpris;
pub mod resume;
use gst_video::VideoFrameExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gtk::prelude::*;
use jwm_content_core::FileVersion;
use resume::{ResumeStore, SavedPlayback};
use std::fs::{File, OpenOptions};
use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

// GStreamer 1.20's subtitle typefinder asks for more bytes than a valid
// single-cue SRT may contain. Keep decoding in subparse, and identify only
// short files with an explicit SRT index and complete timestamp pair.
fn short_srt(data: &[u8]) -> bool {
    fn timestamp(value: &str) -> bool {
        let value = value.trim().as_bytes();
        value.len() == 12
            && value[2] == b':'
            && value[5] == b':'
            && value[8] == b','
            && value
                .iter()
                .enumerate()
                .all(|(index, byte)| matches!(index, 2 | 5 | 8) || byte.is_ascii_digit())
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return false;
    };
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    let Some(index) = lines.next() else {
        return false;
    };
    if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let Some((start, end)) = lines.next().and_then(|line| line.split_once("-->")) else {
        return false;
    };
    timestamp(start) && timestamp(end) && lines.next().is_some_and(|line| !line.is_empty())
}

fn register_short_subtitles() -> Result<(), String> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| {
            let caps = gst::Caps::builder("application/x-subtitle").build();
            gst::TypeFind::register(
                None,
                "jwm-short-srt",
                gst::Rank::MARGINAL,
                Some("srt"),
                Some(&caps.clone()),
                move |finder| {
                    let recognized = finder
                        .length()
                        .filter(|length| *length < 128)
                        .and_then(|length| finder.peek(0, length as u32))
                        .is_some_and(short_srt);
                    if recognized {
                        finder.suggest(gst::TypeFindProbability::Likely, &caps);
                    }
                },
            )
            .map_err(|error| error.to_string())
        })
        .clone()
}

struct Frame {
    width: i32,
    height: i32,
    stride: usize,
    pixels: FramePixels,
}

// Keep the mapped decoder buffer alive until GTK releases its GBytes.
// This avoids an application-side full-frame RGBA allocation and memcpy.
struct FramePixels(gst_video::VideoFrame<gst_video::video_frame::Readable>);
impl AsRef<[u8]> for FramePixels {
    fn as_ref(&self) -> &[u8] {
        self.0
            .plane_data(0)
            .expect("RGBA plane was validated before publication")
    }
}

fn publish_frame(
    sample: &gst::Sample,
    output: &Mutex<Option<Frame>>,
    frames: &AtomicU64,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    let caps = sample.caps().ok_or(gst::FlowError::Error)?;
    let info = gst_video::VideoInfo::from_caps(caps).map_err(|_| gst::FlowError::Error)?;
    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
    let mapped = gst_video::VideoFrame::from_buffer_readable(buffer.to_owned(), &info)
        .map_err(|_| gst::FlowError::Error)?;
    let stride = usize::try_from(mapped.plane_stride()[0]).map_err(|_| gst::FlowError::Error)?;
    let pixels = mapped.plane_data(0).map_err(|_| gst::FlowError::Error)?;
    if pixels.len() > 64 * 1024 * 1024 {
        return Err(gst::FlowError::Error);
    }
    *output.lock().map_err(|_| gst::FlowError::Error)? = Some(Frame {
        width: info.width() as i32,
        height: info.height() as i32,
        stride,
        pixels: FramePixels(mapped),
    });
    frames.fetch_add(1, Ordering::Relaxed);
    Ok(gst::FlowSuccess::Ok)
}

/// GStreamer owns decoding and audio independently of GTK frame presentation.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
}

#[derive(Debug)]
pub struct PlaybackCapabilities {
    pub active_video_decoders: Vec<(String, String)>,
    pub active_video_decoder_caps: Vec<(String, String)>,
    pub registered_hardware_decoders: Vec<String>,
    pub negotiated_video_caps: Option<String>,
    pub software_only: bool,
}

static NEXT_SOURCE: AtomicU64 = AtomicU64::new(1);

struct Source {
    id: u64,
    file: File,
    path: PathBuf,
    version: FileVersion,
    stamp: Vec<u8>,
}

struct EngineInner {
    pipeline: gst::Element,
    frame: Arc<Mutex<Option<Frame>>>,
    decoded_frames: Arc<AtomicU64>,
    ended: AtomicBool,
    subtitle_restart: Mutex<Option<(f64, bool, i32)>>,
    source: Mutex<Option<Source>>,
    resume: Mutex<Option<ResumeStore>>,
    resume_restart: Mutex<Option<SavedPlayback>>,
    notices: Mutex<Vec<String>>,
    native_sink: Mutex<Option<gst::Element>>,
    gl_presentation: AtomicBool,
    target_playing: AtomicBool,
    failed: AtomicBool,
    render_restart: Mutex<Option<(f64, bool)>>,
}

impl Engine {
    pub fn new(silent: bool) -> Result<Self, String> {
        gst::init().map_err(|error| error.to_string())?;
        register_short_subtitles()?;
        let pipeline = gst::ElementFactory::make("playbin")
            .build()
            .map_err(|error| error.to_string())?;
        let frame = Arc::new(Mutex::new(None));
        let decoded_frames = Arc::new(AtomicU64::new(0));
        let output = Arc::clone(&frame);
        let frames = Arc::clone(&decoded_frames);
        // Bound both queued decoded frames and the dimensions negotiated by
        // videoscale. GTK receives only the newest frame, without a backlog.
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .field("width", gst::IntRange::<i32>::new(1, 3840))
            .field("height", gst::IntRange::<i32>::new(1, 2160))
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .build();
        let sink = gst_app::AppSink::builder()
            .caps(&caps)
            .max_buffers(1)
            .drop(true)
            .sync(true)
            .callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        publish_frame(&sample, &output, &frames)
                    })
                    .new_preroll({
                        let output = Arc::clone(&frame);
                        let frames = Arc::clone(&decoded_frames);
                        move |sink| {
                            let sample = sink.pull_preroll().map_err(|_| gst::FlowError::Eos)?;
                            publish_frame(&sample, &output, &frames)
                        }
                    })
                    .build(),
            )
            .build();
        pipeline.set_property("video-sink", &sink);
        if silent {
            let audio = gst::ElementFactory::make("fakesink")
                .property("sync", true)
                .build()
                .map_err(|error| error.to_string())?;
            pipeline.set_property("audio-sink", &audio);
        }
        Ok(Self {
            inner: Arc::new(EngineInner {
                pipeline,
                frame,
                decoded_frames,
                ended: AtomicBool::new(false),
                subtitle_restart: Mutex::new(None),
                source: Mutex::new(None),
                resume: Mutex::new(None),
                resume_restart: Mutex::new(None),
                notices: Mutex::new(Vec::new()),
                native_sink: Mutex::new(None),
                gl_presentation: AtomicBool::new(false),
                target_playing: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                render_restart: Mutex::new(None),
            }),
        })
    }

    /// Native GTK paintable uses shared GL textures when its GDK platform
    /// supports them. Native system-memory and mapped RGBA remain fallbacks.
    pub fn new_native(silent: bool) -> Result<Self, String> {
        if !gtk::is_initialized_main_thread() {
            return Err("Native presentation requires the initialized GTK main thread".into());
        }
        let engine = Self::new(silent)?;
        if let Err(error) = engine.configure_native(true) {
            engine.notice(format!("GL presentation unavailable · {error}"));
            if let Err(error) = engine.configure_native(false) {
                engine.notice(format!("Native presentation unavailable · {error}"));
            }
        }
        Ok(engine)
    }

    fn configure_native(&self, allow_gl: bool) -> Result<(), String> {
        static PLUGIN: OnceLock<Result<(), String>> = OnceLock::new();
        PLUGIN
            .get_or_init(|| gstgtk4::plugin_register_static().map_err(|error| error.to_string()))
            .clone()?;
        let sink = gst::ElementFactory::make("gtk4paintablesink")
            .build()
            .map_err(|error| error.to_string())?;
        sink.set_property("qos", true);
        sink.set_property("max-lateness", 20_000_000i64);
        let paintable = sink.property::<gtk::gdk::Paintable>("paintable");
        let has_gl = allow_gl
            && paintable
                .property::<Option<gtk::gdk::GLContext>>("gl-context")
                .is_some();
        let host_format = if cfg!(target_endian = "little") {
            "BGRA"
        } else {
            "ARGB"
        };
        let mut caps = gst::Caps::builder("video/x-raw")
            .field("format", if has_gl { "RGBA" } else { host_format })
            .field("width", gst::IntRange::<i32>::new(1, 3840))
            .field("height", gst::IntRange::<i32>::new(1, 2160))
            .build();
        if has_gl {
            caps.make_mut()
                .set_features(0, Some(gst::CapsFeatures::new(["memory:GLMemory"])));
        }
        let mut overlay_caps = caps.clone();
        let mut features = overlay_caps
            .features(0)
            .ok_or("Missing video memory features")?
            .to_owned();
        features.add(gst_video::CAPS_FEATURE_META_GST_VIDEO_OVERLAY_COMPOSITION);
        overlay_caps.make_mut().set_features(0, Some(features));
        overlay_caps.make_mut().append(caps);
        caps = overlay_caps;
        let filter = gst::ElementFactory::make("capsfilter")
            .property("caps", &caps)
            .build()
            .map_err(|error| error.to_string())?;
        let wrapper = gst::Bin::new();
        wrapper
            .add_many([&filter, &sink])
            .map_err(|error| error.to_string())?;
        filter.link(&sink).map_err(|error| error.to_string())?;
        wrapper
            .add_pad(
                &gst::GhostPad::with_target(
                    &filter.static_pad("sink").ok_or("Missing filter pad")?,
                )
                .map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
        let output = if has_gl {
            gst::ElementFactory::make("glsinkbin")
                .property("sink", &wrapper)
                .build()
                .map_err(|error| error.to_string())?
        } else {
            wrapper.upcast()
        };
        if let Some(pad) = sink.static_pad("sink") {
            let frames = Arc::clone(&self.inner.decoded_frames);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                frames.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        }
        self.inner.pipeline.set_property("video-sink", &output);
        *self
            .inner
            .native_sink
            .lock()
            .map_err(|error| error.to_string())? = Some(sink);
        self.inner.gl_presentation.store(has_gl, Ordering::Relaxed);
        Ok(())
    }

    pub fn paintable(&self) -> Option<gtk::gdk::Paintable> {
        if !gtk::is_initialized_main_thread() {
            return None;
        }
        self.inner
            .native_sink
            .lock()
            .ok()?
            .as_ref()
            .map(|sink| sink.property("paintable"))
    }

    pub fn presentation_description(&self) -> String {
        match self.native_caps() {
            Some(caps)
                if caps
                    .features(0)
                    .is_some_and(|features| features.contains("memory:GLMemory")) =>
            {
                "GTK shared GLMemory textures".into()
            }
            Some(_) => "GTK retained system-memory frames".into(),
            None if self.paintable().is_some() => {
                "GTK native paintable awaiting negotiation".into()
            }
            None => "Retained mapped RGBA buffer (no application frame memcpy)".into(),
        }
    }

    pub fn presentation_policy(&self) -> Option<(bool, i64)> {
        self.inner
            .native_sink
            .lock()
            .ok()?
            .as_ref()
            .map(|sink| (sink.property("qos"), sink.property("max-lateness")))
    }

    pub fn presentation_qos(&self) -> Option<(u64, u64)> {
        let stats = self.sink_stats()?;
        Some((
            stats.get::<u64>("rendered").ok()?,
            stats.get::<u64>("dropped").ok()?,
        ))
    }

    pub fn sink_stats(&self) -> Option<gst::Structure> {
        self.inner
            .native_sink
            .lock()
            .ok()?
            .as_ref()
            .map(|sink| sink.property("stats"))
    }

    pub fn native_caps(&self) -> Option<gst::Caps> {
        self.inner
            .native_sink
            .lock()
            .ok()?
            .as_ref()?
            .static_pad("sink")?
            .current_caps()
    }

    pub fn use_system_memory_presentation(&self) -> Result<(), String> {
        let position = self.position();
        let playing = self.inner.target_playing.load(Ordering::Relaxed);
        self.inner
            .pipeline
            .set_state(gst::State::Null)
            .map_err(|error| error.to_string())?;
        self.configure_native(false)?;
        if self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            return Ok(());
        }
        *self
            .inner
            .render_restart
            .lock()
            .map_err(|error| error.to_string())? = Some((position, playing));
        self.pause()
    }

    pub fn open(&self, path: &Path) -> Result<(), String> {
        self.open_versioned(path, None)
    }

    fn open_versioned(&self, path: &Path, expected: Option<&[u8]>) -> Result<(), String> {
        let path = path.canonicalize().map_err(|error| error.to_string())?;
        let selected = std::fs::metadata(&path).map_err(|error| error.to_string())?;
        if !selected.is_file() {
            return Err("Choose a regular local video file".into());
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|error| error.to_string())?;
        let opened = file.metadata().map_err(|error| error.to_string())?;
        let version = FileVersion::from(&opened);
        if !opened.is_file() || version != FileVersion::from(&selected) {
            return Err("Video changed while opening".into());
        }
        if let Err(error) = self.checkpoint() {
            self.notice(error);
        }
        let stamp = resume::stamp(&opened);
        if expected.is_some_and(|expected| expected != stamp) {
            return Err(
                "Saved video changed; open it explicitly to start from the beginning".into(),
            );
        }
        let saved = self
            .inner
            .resume
            .lock()
            .map_err(|error| error.to_string())?
            .as_ref()
            .map(|store| store.load(Some(&path)))
            .transpose();
        let saved = match saved {
            Ok(saved) => saved.flatten(),
            Err(error) => {
                self.notice(error);
                None
            }
        };
        let saved = saved.filter(|saved| {
            if saved.stamp == stamp {
                true
            } else {
                self.notice("Saved playback position was ignored because the video changed".into());
                false
            }
        });
        self.inner
            .pipeline
            .set_state(gst::State::Null)
            .map_err(|error| error.to_string())?;
        *self.inner.frame.lock().map_err(|error| error.to_string())? = None;
        self.inner.decoded_frames.store(0, Ordering::Relaxed);
        self.inner.failed.store(false, Ordering::Relaxed);
        self.inner.ended.store(false, Ordering::Relaxed);
        *self
            .inner
            .subtitle_restart
            .lock()
            .map_err(|error| error.to_string())? = None;
        *self
            .inner
            .render_restart
            .lock()
            .map_err(|error| error.to_string())? = None;
        self.inner.pipeline.set_property("suburi", None::<&str>);
        let uri = gtk::gio::File::for_path(format!("/proc/self/fd/{}", file.as_raw_fd())).uri();
        *self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())? = Some(Source {
            id: NEXT_SOURCE.fetch_add(1, Ordering::Relaxed),
            file,
            path,
            version,
            stamp,
        });
        *self
            .inner
            .resume_restart
            .lock()
            .map_err(|error| error.to_string())? = saved;
        self.inner.pipeline.set_property("uri", uri.as_str());
        if self
            .inner
            .resume_restart
            .lock()
            .map_err(|error| error.to_string())?
            .is_some()
        {
            self.pause()
        } else {
            self.play()
        }
    }

    fn notice(&self, error: String) {
        if let Ok(mut notices) = self.inner.notices.lock()
            && notices.len() < 8
        {
            notices.push(error);
        }
    }

    pub fn enable_resume(&self, directory: &Path) -> Result<(), String> {
        *self
            .inner
            .resume
            .lock()
            .map_err(|error| error.to_string())? = Some(ResumeStore::open(directory)?);
        Ok(())
    }

    pub fn checkpoint(&self) -> Result<(), String> {
        if self.inner.failed.load(Ordering::Relaxed)
            || self.resuming()
            || self.subtitles_loading()
            || self.decoded_frames() == 0
        {
            return Ok(());
        }
        let mut store = self
            .inner
            .resume
            .lock()
            .map_err(|error| error.to_string())?;
        let Some(store) = store.as_mut() else {
            return Ok(());
        };
        let source = self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())?;
        let Some(source) = source.as_ref() else {
            return Ok(());
        };
        let opened = source.file.metadata().map_err(|error| error.to_string())?;
        let current = std::fs::metadata(&source.path).map_err(|error| error.to_string())?;
        if FileVersion::from(&opened) != source.version
            || FileVersion::from(&current) != source.version
        {
            return Err("Video changed; its saved playback position was preserved".into());
        }
        let position = if self.inner.ended.load(Ordering::Relaxed) {
            0.
        } else {
            self.position()
        };
        store.save(&SavedPlayback {
            path: source.path.clone(),
            stamp: source.stamp.clone(),
            position,
            paused: !self.is_playing() || self.inner.ended.load(Ordering::Relaxed),
        })
    }

    pub fn resume_last(&self) -> Result<(), String> {
        let saved = self
            .inner
            .resume
            .lock()
            .map_err(|error| error.to_string())?
            .as_ref()
            .ok_or("Playback history is unavailable")?
            .load(None)?
            .ok_or("No saved video")?;
        let current = std::fs::metadata(&saved.path).map_err(|error| error.to_string())?;
        if !current.is_file() || resume::stamp(&current) != saved.stamp {
            return Err(
                "Saved video changed; open it explicitly to start from the beginning".into(),
            );
        }
        self.open_versioned(&saved.path, Some(&saved.stamp))
    }

    pub fn resuming(&self) -> bool {
        self.inner
            .resume_restart
            .lock()
            .is_ok_and(|pending| pending.is_some())
            || self
                .inner
                .render_restart
                .lock()
                .is_ok_and(|pending| pending.is_some())
    }

    pub fn play(&self) -> Result<(), String> {
        if self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            return Err("Open a video before starting playback".into());
        }
        if self.inner.ended.load(Ordering::Relaxed) {
            self.seek(0.)?;
        }
        self.inner.failed.store(false, Ordering::Relaxed);
        self.inner.target_playing.store(true, Ordering::Relaxed);
        self.inner
            .pipeline
            .set_state(gst::State::Playing)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub fn stop(&self) -> Result<(), String> {
        self.inner.target_playing.store(false, Ordering::Relaxed);
        self.inner
            .pipeline
            .set_state(gst::State::Null)
            .map_err(|error| error.to_string())?;
        self.inner.ended.store(false, Ordering::Relaxed);
        *self.inner.frame.lock().map_err(|error| error.to_string())? = None;
        *self
            .inner
            .resume_restart
            .lock()
            .map_err(|error| error.to_string())? = None;
        *self
            .inner
            .subtitle_restart
            .lock()
            .map_err(|error| error.to_string())? = None;
        if let Err(error) = self.checkpoint() {
            self.notice(error);
        }
        Ok(())
    }

    pub fn pause(&self) -> Result<(), String> {
        self.inner.target_playing.store(false, Ordering::Relaxed);
        self.inner
            .pipeline
            .set_state(gst::State::Paused)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub fn seek(&self, seconds: f64) -> Result<(), String> {
        if !seconds.is_finite() || seconds < 0. {
            return Err("Invalid seek position".into());
        }
        let position =
            gst::ClockTime::try_from_seconds_f64(seconds).map_err(|error| error.to_string())?;
        // A paused playbin with recently switched audio/text selectors can
        // hold stream locks needed by a flushing seek (GStreamer 1.20).
        // Advance the pipeline silently while releasing those selectors,
        // then restore the user's paused and mute state before returning.
        let paused = self.is_paused();
        let muted = self.inner.pipeline.property::<bool>("mute");
        if paused {
            self.inner.pipeline.set_property("mute", true);
            if let Err(error) = self.inner.pipeline.set_state(gst::State::Playing) {
                self.inner.pipeline.set_property("mute", muted);
                return Err(error.to_string());
            }
        }
        let result = self
            .inner
            .pipeline
            .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, position);
        if paused {
            let restored = self.pause();
            self.inner.pipeline.set_property("mute", muted);
            restored?;
        }
        result.map_err(|error| error.to_string())?;
        self.inner.ended.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn tracks(&self, kind: &str) -> Vec<String> {
        let count = self.inner.pipeline.property::<i32>(&format!("n-{kind}"));
        (0..count)
            .map(|index| {
                let tags = self
                    .inner
                    .pipeline
                    .emit_by_name::<Option<gst::TagList>>(&format!("get-{kind}-tags"), &[&index]);
                let title = tags
                    .as_ref()
                    .and_then(|tags| tags.get::<gst::tags::Title>())
                    .map(|tag| tag.get().to_owned());
                let language = tags
                    .as_ref()
                    .and_then(|tags| tags.get::<gst::tags::LanguageCode>())
                    .map(|tag| tag.get().to_owned());
                let name = title.unwrap_or_else(|| format!("Track {}", index + 1));
                language.map_or_else(|| name.clone(), |language| format!("{name} · {language}"))
            })
            .collect()
    }

    pub fn set_software_decoding(&self, enabled: bool) -> Result<(), String> {
        let value = self.inner.pipeline.property_value("flags");
        let class =
            gtk::glib::FlagsClass::with_type(value.type_()).ok_or("Missing playback flags")?;
        let value = if enabled {
            class.set_by_nick(value, "force-sw-decoders")
        } else {
            class.unset_by_nick(value, "force-sw-decoders")
        }
        .map_err(|_| "Software decoder preference is unavailable".to_owned())?;
        self.inner.pipeline.set_property_from_value("flags", &value);
        Ok(())
    }

    pub fn capabilities(&self) -> PlaybackCapabilities {
        let mut active_video_decoders = Vec::new();
        let mut active_video_decoder_caps = Vec::new();
        if let Ok(bin) = self.inner.pipeline.clone().dynamic_cast::<gst::Bin>() {
            for element in bin.iterate_recurse().into_iter().flatten() {
                if let Some(factory) = element.factory()
                    && factory.klass().contains("Decoder")
                    && factory.klass().contains("Video")
                    && matches!(
                        element.current_state(),
                        gst::State::Paused | gst::State::Playing
                    )
                    && let Some(caps) = element.static_pad("src").and_then(|pad| pad.current_caps())
                {
                    active_video_decoder_caps.push((factory.name().to_string(), caps.to_string()));
                    active_video_decoders
                        .push((factory.name().to_string(), factory.klass().to_owned()));
                }
            }
        }
        let mut registered_hardware_decoders: Vec<_> = gst::ElementFactory::factories_with_type(
            gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_VIDEO,
            gst::Rank::NONE,
        )
        .iter()
        .filter(|factory| factory.klass().split('/').any(|part| part == "Hardware"))
        .map(|factory| factory.name().to_string())
        .collect();
        registered_hardware_decoders.sort();
        let sink = self.inner.pipeline.property::<gst::Element>("video-sink");
        let negotiated_video_caps = self
            .native_caps()
            .or_else(|| sink.static_pad("sink").and_then(|pad| pad.current_caps()))
            .map(|caps| caps.to_string());
        let flags = self.inner.pipeline.property_value("flags");
        let software_only = gtk::glib::FlagsClass::with_type(flags.type_())
            .is_some_and(|class| class.is_set_by_nick(&flags, "force-sw-decoders"));
        PlaybackCapabilities {
            active_video_decoders,
            active_video_decoder_caps,
            registered_hardware_decoders,
            negotiated_video_caps,
            software_only,
        }
    }

    pub fn audio_tracks(&self) -> Vec<String> {
        self.tracks("audio")
    }
    pub fn subtitle_tracks(&self) -> Vec<String> {
        self.tracks("text")
    }
    pub fn selected_audio(&self) -> i32 {
        self.inner.pipeline.property("current-audio")
    }

    pub fn select_audio(&self, index: i32) -> Result<(), String> {
        if !(0..self.inner.pipeline.property::<i32>("n-audio")).contains(&index) {
            return Err("Audio track is no longer available".into());
        }
        self.inner.pipeline.set_property("current-audio", index);
        Ok(())
    }

    fn enable_subtitles(&self, enabled: bool) -> Result<(), String> {
        let value = self.inner.pipeline.property_value("flags");
        let class =
            gtk::glib::FlagsClass::with_type(value.type_()).ok_or("Missing playback flags")?;
        let value = if enabled {
            class.set_by_nick(value, "text")
        } else {
            class.unset_by_nick(value, "text")
        }
        .map_err(|_| "Missing subtitle flag".to_owned())?;
        self.inner.pipeline.set_property_from_value("flags", &value);
        Ok(())
    }

    pub fn subtitles_loading(&self) -> bool {
        self.inner
            .subtitle_restart
            .lock()
            .is_ok_and(|pending| pending.is_some())
    }

    pub fn external_subtitle_uri(&self) -> Option<String> {
        self.inner.pipeline.property("current-suburi")
    }

    pub fn selected_subtitle(&self) -> Option<i32> {
        let value = self.inner.pipeline.property_value("flags");
        let class = gtk::glib::FlagsClass::with_type(value.type_())?;
        if !class.is_set_by_nick(&value, "text") {
            return None;
        }
        let index = self.inner.pipeline.property::<i32>("current-text");
        (index >= 0).then_some(index)
    }

    pub fn select_subtitle(&self, index: Option<i32>) -> Result<(), String> {
        if let Some(index) = index {
            if !(0..self.inner.pipeline.property::<i32>("n-text")).contains(&index) {
                return Err("Subtitle track is no longer available".into());
            }
            self.inner.pipeline.set_property("current-text", index);
        }
        self.enable_subtitles(index.is_some())?;
        if self.is_paused() {
            self.seek(self.position())?;
        }
        Ok(())
    }

    pub fn load_subtitle(&self, path: &Path) -> Result<(), String> {
        let path = path.canonicalize().map_err(|error| error.to_string())?;
        if !path.is_file() {
            return Err("Choose a regular local subtitle file".into());
        }
        if !matches!(
            self.inner.pipeline.current_state(),
            gst::State::Paused | gst::State::Playing
        ) {
            return Err("Open a video before loading subtitles".into());
        }
        let restore = (self.position(), self.is_playing(), self.selected_audio());
        self.inner
            .pipeline
            .set_state(gst::State::Ready)
            .map_err(|error| error.to_string())?;
        let uri = gtk::gio::File::for_path(path).uri();
        self.inner.pipeline.set_property("suburi", uri.as_str());
        self.inner.pipeline.set_property("current-text", -1i32);
        self.enable_subtitles(true)?;
        *self
            .inner
            .subtitle_restart
            .lock()
            .map_err(|error| error.to_string())? = Some(restore);
        self.inner
            .pipeline
            .set_state(gst::State::Paused)
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub fn position(&self) -> f64 {
        self.inner
            .pipeline
            .query_position::<gst::ClockTime>()
            .map_or(0., |time| time.seconds_f64())
    }

    pub fn duration(&self) -> f64 {
        self.inner
            .pipeline
            .query_duration::<gst::ClockTime>()
            .map_or(0., |time| time.seconds_f64())
    }

    pub fn is_playing(&self) -> bool {
        self.inner.pipeline.current_state() == gst::State::Playing
    }
    pub fn is_paused(&self) -> bool {
        self.inner.pipeline.current_state() == gst::State::Paused
    }
    pub fn decoded_frames(&self) -> u64 {
        self.inner.decoded_frames.load(Ordering::Relaxed)
    }

    pub fn texture(&self) -> Option<gtk::gdk::MemoryTexture> {
        let frame = self.inner.frame.lock().ok()?.take()?;
        Some(gtk::gdk::MemoryTexture::new(
            frame.width,
            frame.height,
            gtk::gdk::MemoryFormat::R8g8b8a8,
            &gtk::glib::Bytes::from_owned(frame.pixels),
            frame.stride,
        ))
    }

    /// Drain bus messages on the GTK thread. Errors and EOS are observable.
    pub fn events(&self) -> Vec<Result<(), String>> {
        let Some(bus) = self.inner.pipeline.bus() else {
            return Vec::new();
        };
        let mut events: Vec<_> = self
            .inner
            .notices
            .lock()
            .map(|mut notices| notices.drain(..).map(Err).collect())
            .unwrap_or_default();
        events.extend(bus.iter().filter_map(|message| match message.view() {
            gst::MessageView::Error(error) => {
                if self.inner.gl_presentation.load(Ordering::Relaxed) {
                    match self.use_system_memory_presentation() {
                        Ok(()) => {
                            return Some(Err(format!(
                                "GL presentation failed; retrying system memory · {}",
                                error.error()
                            )));
                        }
                        Err(fallback) => self.notice(fallback),
                    }
                }
                self.inner.failed.store(true, Ordering::Relaxed);
                self.inner.target_playing.store(false, Ordering::Relaxed);
                let _ = self.inner.pipeline.set_state(gst::State::Null);
                if let Ok(mut pending) = self.inner.resume_restart.lock() {
                    *pending = None;
                }
                if let Ok(mut pending) = self.inner.subtitle_restart.lock() {
                    *pending = None;
                }
                Some(Err(error.error().to_string()))
            }
            gst::MessageView::Warning(warning) if self.subtitles_loading() => {
                Some(Err(warning.error().to_string()))
            }
            gst::MessageView::AsyncDone(_) => {
                if self.inner.pipeline.current_state() != gst::State::Paused {
                    return None;
                }
                let render = self
                    .inner
                    .render_restart
                    .lock()
                    .ok()
                    .and_then(|mut pending| pending.take());
                if let Some((position, playing)) = render
                    && let Err(error) = self
                        .seek(position)
                        .and_then(|()| if playing { self.play() } else { Ok(()) })
                {
                    return Some(Err(error));
                }
                let resume = self
                    .inner
                    .resume_restart
                    .lock()
                    .ok()
                    .and_then(|mut pending| pending.take());
                if let Some(resume) = resume
                    && let Err(error) = self
                        .seek(resume.position)
                        .and_then(|()| if resume.paused { Ok(()) } else { self.play() })
                {
                    return Some(Err(error));
                }
                let restore = self
                    .inner
                    .subtitle_restart
                    .lock()
                    .ok()
                    .and_then(|mut pending| pending.take());
                if let Some((position, playing, audio)) = restore
                    && let Err(error) = self
                        .seek(position)
                        .and_then(|()| {
                            if audio >= 0 {
                                self.select_audio(audio)
                            } else {
                                Ok(())
                            }
                        })
                        .and_then(|()| if playing { self.play() } else { Ok(()) })
                {
                    return Some(Err(error));
                }
                None
            }
            gst::MessageView::Eos(_) => {
                self.inner.ended.store(true, Ordering::Relaxed);
                Some(Ok(()))
            }
            _ => None,
        }));
        events
    }
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::short_srt;

    #[test]
    fn mapped_frame_retains_original_pixels_after_sample_release() {
        use super::*;
        gst::init().unwrap();
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Rgba, 2, 2)
            .build()
            .unwrap();
        let buffer = gst::Buffer::from_mut_slice(vec![37u8; 16]);
        let allocation = buffer.map_readable().unwrap().as_ptr() as usize;
        let sample = gst::Sample::builder()
            .buffer(&buffer)
            .caps(&info.to_caps().unwrap())
            .build();
        let output = Mutex::new(None);
        publish_frame(&sample, &output, &AtomicU64::new(0)).unwrap();
        let frame = output.lock().unwrap().take().unwrap();
        assert_eq!(
            frame.pixels.as_ref().as_ptr() as usize,
            allocation,
            "publication must retain the mapped allocation"
        );
        drop(sample);
        drop(buffer);
        let bytes = gtk::glib::Bytes::from_owned(frame.pixels);
        assert_eq!(bytes.as_ref(), &[37u8; 16]);
    }

    #[test]
    fn short_subtitle_detection_requires_a_complete_srt_header() {
        assert!(short_srt(
            b"1\n00:00:00,000 --> 00:00:03,000\nShort subtitle\n"
        ));
        assert!(short_srt(b"2\r\n00:00:01,000 --> 00:00:02,000\r\nText\r\n"));
        assert!(!short_srt(b"1\nnot a timestamp --> also invalid\nText\n"));
        assert!(!short_srt(b"1\n00:00:00,000 --> 00:00:03,000\n"));
        assert!(!short_srt(&[0xff, 0x00]));
    }
}
