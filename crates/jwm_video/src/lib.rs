mod decoder_recovery;
mod knowledge_media;
pub mod mpris;
pub mod network;
mod queue;
pub mod resume;
pub mod screenshot;
mod subtitle_timing;
pub mod thumbnail;
use gst_video::VideoFrameExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gtk::prelude::*;
use jwm_content_core::FileVersion;
use jwm_knowledge::media_anchors::MediaAnchor;
use knowledge_media::PendingAnchor;
pub use queue::QueuedVideo;
use resume::{ResumeStore, SavedPlayback};
use std::fs::{File, OpenOptions};
use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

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

fn pitch_element() -> Result<gst::Element, String> {
    gst::ElementFactory::make("scaletempo")
        .property("stride", 10u32)
        .property("search", 3u32)
        .property("overlap", 0.2f64)
        .build()
        .map_err(|error| error.to_string())
}

// The legacy GstNvDec adapter in 1.20 can finish queued CUVID frames after
// FLUSH_STOP has reset its GstVideoDecoder segment. Prefer the separate
// stateless H.264 adapter when installed, retaining NVDEC/GLMemory playback.
fn prefer_safe_h264_decoder() {
    if let (Some(legacy), Some(stateless)) = (
        gst::ElementFactory::find("nvh264dec"),
        gst::ElementFactory::find("nvh264sldec"),
    ) && legacy
        .plugin()
        .is_some_and(|plugin| plugin.version().starts_with("1.20."))
        && decoder_recovery::may_prefer_stateless_nvdec(
            legacy.rank(),
            stateless.rank(),
            std::env::var_os("GST_PLUGIN_FEATURE_RANK").as_deref(),
        )
    {
        stateless.set_rank(legacy.rank() + 1);
    }
}

fn active_plugin_factory(
    pipeline: &gst::Element,
    parent_name: &str,
    version_prefix: &str,
) -> Option<gst::ElementFactory> {
    // The UI and MPRIS poll this on every refresh. No live element can
    // inherit an unregistered type. Check again on the next call in case
    // playbin has loaded a new decoder since the previous query.
    let parent = gtk::glib::Type::from_name(parent_name)?;
    pipeline
        .downcast_ref::<gst::Bin>()?
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|element| element.type_().parent() == Some(parent))
        .filter_map(|element| element.factory())
        .find(|factory| {
            factory
                .plugin()
                .is_some_and(|plugin| plugin.version().starts_with(version_prefix))
        })
}

// GTK's native GL sink consumes GLMemory or host memory, never CUDA memory.
// On 1.20 the NVIDIA decoder can select a CUDA pool during playbin assembly,
// then expose GL caps while old CUDA buffers escape. glupload reads them back
// and its selected Raw Data method subsequently narrows negotiation to host.
// Filter the offered query result before allocation; never relabel buffers or
// edit negotiated CAPS events, formats, decoder ranks, or software fallback.
fn native_memory_caps(caps: &gst::CapsRef) -> Option<gst::Caps> {
    if caps.is_any()
        || !caps
            .iter_with_features()
            .any(|(_, features)| features.contains("memory:CUDAMemory"))
    {
        return None;
    }
    let mut supported = gst::Caps::new_empty();
    for (structure, features) in caps.iter_with_features() {
        if !features.contains("memory:CUDAMemory") {
            supported
                .make_mut()
                .append_structure_full(structure.to_owned(), Some(features.to_owned()));
        }
    }
    Some(supported)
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

#[derive(Default)]
struct FrameLayout(Option<(gst::Caps, gst_video::VideoInfo)>);

impl FrameLayout {
    fn info(&mut self, sample: &gst::Sample) -> Result<&gst_video::VideoInfo, gst::FlowError> {
        let Some(caps) = sample.caps() else {
            self.0 = None;
            return Err(gst::FlowError::Error);
        };
        if self
            .0
            .as_ref()
            .is_none_or(|(last, _)| !gst::CapsRef::ptr_eq(last, caps))
        {
            // Do not retain a previous layout when parsing different or
            // invalid caps fails.
            self.0 = None;
            let info = gst_video::VideoInfo::from_caps(caps).map_err(|_| gst::FlowError::Error)?;
            // Retain the exact immutable GstCaps object, not a borrowed
            // address or a deep copy. Holding this reference prevents pointer
            // reuse and makes subsequent producer edits copy-on-write.
            let owned = sample.caps_owned().ok_or(gst::FlowError::Error)?;
            self.0 = Some((owned, info));
        }
        self.0
            .as_ref()
            .map(|(_, info)| info)
            .ok_or(gst::FlowError::Error)
    }
}

fn publish_frame(
    sample: &gst::Sample,
    output: &Mutex<Option<Frame>>,
    frames: &AtomicU64,
    layout: &mut FrameLayout,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    let info = layout.info(sample)?;
    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
    let mapped = gst_video::VideoFrame::from_buffer_readable(buffer.to_owned(), info)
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

// Each callback owns one independent, bounded layout cache. No cache is
// shared across appsinks or player instances.
fn mapped_frame_callbacks(
    frame: &Arc<Mutex<Option<Frame>>>,
    decoded_frames: &Arc<AtomicU64>,
) -> gst_app::AppSinkCallbacks {
    let output = Arc::clone(frame);
    let frames = Arc::clone(decoded_frames);
    let mut sample_layout = FrameLayout::default();
    gst_app::AppSinkCallbacks::builder()
        .new_sample(move |sink| {
            let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
            publish_frame(&sample, &output, &frames, &mut sample_layout)
        })
        .new_preroll({
            let output = Arc::clone(frame);
            let frames = Arc::clone(decoded_frames);
            let mut layout = FrameLayout::default();
            move |sink| {
                let sample = sink.pull_preroll().map_err(|_| gst::FlowError::Eos)?;
                publish_frame(&sample, &output, &frames, &mut layout)
            }
        })
        .build()
}

#[cfg(test)]
mod frame_publication_tests;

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

struct LocalSource {
    file: File,
    path: PathBuf,
    version: FileVersion,
    stamp: Vec<u8>,
    display_path_only: bool,
}
enum MediaSource {
    Local(LocalSource),
    Remote(String),
}
struct MprisIdentity {
    track_id: String,
    uri: String,
    title: String,
}
struct Source {
    id: u64,
    media: MediaSource,
    recent_recorded: bool,
    mpris: OnceLock<MprisIdentity>,
}
impl Source {
    fn local(&self) -> Option<&LocalSource> {
        match &self.media {
            MediaSource::Local(local) => Some(local),
            _ => None,
        }
    }
    // A Source's media and generation are immutable until replacement.
    // GIO URI escaping and object-path construction need not be repeated
    // on each 33 ms publication or live D-Bus property read. Keep this
    // cache on the Source itself, never across a reopen or a new window;
    // position, capabilities and volume remain live observations.
    fn mpris_identity(&self) -> &MprisIdentity {
        self.mpris.get_or_init(|| MprisIdentity {
            track_id: format!(
                "/org/jwm/Video/process_{}/track_{}",
                std::process::id(),
                self.id
            ),
            uri: self.uri(),
            title: self.title(),
        })
    }
    fn uri(&self) -> String {
        match &self.media {
            MediaSource::Local(local) if local.display_path_only => String::new(),
            MediaSource::Local(local) => gtk::gio::File::for_path(&local.path).uri().to_string(),
            MediaSource::Remote(uri) => uri.clone(),
        }
    }
    fn title(&self) -> String {
        match &self.media {
            MediaSource::Local(local) => local
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            MediaSource::Remote(uri) => uri.clone(),
        }
    }
}

#[derive(Clone, Copy)]
struct PlaybackControl {
    speed: f64,
    a: Option<gst::ClockTime>,
    b: Option<gst::ClockTime>,
    saved_interval: bool,
    seek_seq: Option<gst::Seqnum>,
    finished_seq: Option<gst::Seqnum>,
    segment_done: bool,
    rate_pending: bool,
}
impl Default for PlaybackControl {
    fn default() -> Self {
        Self {
            speed: 1.,
            a: None,
            b: None,
            saved_interval: false,
            seek_seq: None,
            finished_seq: None,
            segment_done: false,
            rate_pending: false,
        }
    }
}

impl PlaybackControl {
    fn finishes_track(&mut self, seq: gst::Seqnum) -> bool {
        if self.b.is_some() {
            if self.seek_seq == Some(seq) {
                self.segment_done = true;
            }
            return false;
        }
        // Briefly running a paused pipeline for a flushing seek can post
        // the preceding EOS again. It must not pause the new playback or
        // advance the queue a second time. A fresh EOS has a new sequence.
        self.finished_seq.replace(seq) != Some(seq)
    }
}

#[derive(Clone, Debug)]
pub struct SinkFrame {
    pub pts_ns: u64,
    pub stream_time_ns: u64,
    pub rate: f64,
}

#[derive(Clone, Debug)]
pub struct AvClockWitness {
    pub audio_sink: String,
    pub audio_clock: String,
    pub pipeline_clock: String,
    pub audio_clock_selected: bool,
    pub audio_position_ns: u64,
    pub video_stream_time_ns: u64,
    pub clock_time_ns: u64,
    pub base_time_ns: u64,
}

struct PendingStep {
    source: u64,
    seq: gst::Seqnum,
    deadline: Instant,
}

enum SourceStart {
    Normal(Option<SavedPlayback>),
    Verified(Option<MediaAnchor>),
}

struct EngineInner {
    pipeline: gst::Element,
    decoder_recovery: Mutex<decoder_recovery::DecoderRecovery>,
    network_policy: Arc<Mutex<Option<String>>>,
    allowed_local_sources: Arc<Mutex<Vec<String>>>,
    queue: Mutex<queue::Queue>,
    frame: Arc<Mutex<Option<Frame>>>,
    decoded_frames: Arc<AtomicU64>,
    decoder_non_gl_frames: Arc<AtomicU64>,
    decoder_memory_types: Arc<Mutex<Option<Vec<String>>>>,
    ended: AtomicBool,
    subtitle_restart: Mutex<Option<(f64, bool, i32)>>,
    subtitle_delay_ns: Arc<AtomicI64>,
    source: Mutex<Option<Source>>,
    resume: Mutex<Option<ResumeStore>>,
    resume_restart: Mutex<Option<SavedPlayback>>,
    knowledge_anchor: Mutex<Option<PendingAnchor>>,
    notices: Mutex<Vec<String>>,
    native_sink: Mutex<Option<gst::Element>>,
    gl_presentation: Arc<AtomicBool>,
    target_playing: AtomicBool,
    failed: AtomicBool,
    render_restart: Mutex<Option<(f64, bool)>>,
    playback: Mutex<PlaybackControl>,
    step: Mutex<Option<PendingStep>>,
}

impl Engine {
    pub fn new(silent: bool) -> Result<Self, String> {
        gst::init().map_err(|error| error.to_string())?;
        prefer_safe_h264_decoder();
        register_short_subtitles()?;
        let pipeline = gst::ElementFactory::make("playbin")
            .build()
            .map_err(|error| error.to_string())?;
        let frame = Arc::new(Mutex::new(None));
        let decoded_frames = Arc::new(AtomicU64::new(0));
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
            .callbacks(mapped_frame_callbacks(&frame, &decoded_frames))
            .build();
        pipeline.set_property("video-sink", &sink);
        if let Ok(tempo) = pitch_element() {
            pipeline.set_property("audio-filter", &tempo);
        }
        if silent {
            let audio = gst::ElementFactory::make("fakesink")
                .property("sync", true)
                .build()
                .map_err(|error| error.to_string())?;
            pipeline.set_property("audio-sink", &audio);
        }
        let subtitle_delay_ns = Arc::new(AtomicI64::new(0));
        subtitle_timing::install(&pipeline, subtitle_delay_ns.clone());
        let gl_presentation = Arc::new(AtomicBool::new(false));
        decoder_recovery::install_host_conversion(&pipeline, gl_presentation.clone());
        let network_policy = Arc::new(Mutex::new(None));
        let allowed_local_sources = Arc::new(Mutex::new(Vec::new()));
        network::install(
            &pipeline,
            network_policy.clone(),
            allowed_local_sources.clone(),
        );
        Ok(Self {
            inner: Arc::new(EngineInner {
                pipeline,
                decoder_recovery: Mutex::default(),
                network_policy,
                allowed_local_sources,
                queue: Mutex::new(queue::Queue::default()),
                frame,
                decoded_frames,
                decoder_non_gl_frames: Arc::new(AtomicU64::new(0)),
                decoder_memory_types: Arc::new(Mutex::new(None)),
                ended: AtomicBool::new(false),
                subtitle_restart: Mutex::new(None),
                subtitle_delay_ns,
                source: Mutex::new(None),
                resume: Mutex::new(None),
                resume_restart: Mutex::new(None),
                knowledge_anchor: Mutex::new(None),
                notices: Mutex::new(Vec::new()),
                native_sink: Mutex::new(None),
                gl_presentation,
                target_playing: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                render_restart: Mutex::new(None),
                playback: Mutex::new(PlaybackControl::default()),
                step: Mutex::new(None),
            }),
        })
    }

    /// Native GTK paintable uses shared GL textures when its GDK platform
    /// supports them. Native system-memory and mapped RGBA remain fallbacks.
    pub fn new_native(silent: bool) -> Result<Self, String> {
        Self::new_native_with_gl(silent, true)
    }

    /// A GDK GL context alone does not mean the window renderer can display
    /// every GL snapshot node. Cairo cannot draw the alpha premultiply shader
    /// used by older GTK paintable sinks. Choose the existing host-memory
    /// presentation path before opening any source in that case.
    pub fn new_native_for_renderer(
        silent: bool,
        renderer: Option<&gtk::gsk::Renderer>,
    ) -> Result<Self, String> {
        let allow_gl = renderer.is_some_and(|renderer| !renderer.is::<gtk::gsk::CairoRenderer>());
        Self::new_native_with_gl(silent, allow_gl)
    }

    fn new_native_with_gl(silent: bool, allow_gl: bool) -> Result<Self, String> {
        if !gtk::is_initialized_main_thread() {
            return Err("Native presentation requires the initialized GTK main thread".into());
        }
        let engine = Self::new(silent)?;
        if let Err(error) = engine.configure_native(allow_gl) {
            if allow_gl {
                engine.notice(format!("GL presentation unavailable · {error}"));
                if let Err(error) = engine.configure_native(false) {
                    engine.notice(format!("Native presentation unavailable · {error}"));
                }
            } else {
                engine.notice(format!("Native presentation unavailable · {error}"));
            }
        }
        engine.constrain_native_decoder_memory();
        Ok(engine)
    }

    /// Actual allocator types seen at the native decoder output, and number
    /// of non-GL buffers in the currently open source (including CUDA memory).
    pub fn decoder_memory_witness(&self) -> (Option<Vec<String>>, u64) {
        (
            self.inner
                .decoder_memory_types
                .lock()
                .ok()
                .and_then(|types| types.clone()),
            self.inner.decoder_non_gl_frames.load(Ordering::Relaxed),
        )
    }

    fn constrain_native_decoder_memory(&self) {
        let Ok(bin) = self.inner.pipeline.clone().dynamic_cast::<gst::Bin>() else {
            return;
        };
        // Share counters rather than EngineInner: a probe must never become
        // the last Engine owner and tear its pipeline down on a streaming thread.
        let gl = self.inner.gl_presentation.clone();
        let decoded = self.inner.decoded_frames.clone();
        let non_gl = self.inner.decoder_non_gl_frames.clone();
        let memory_types = self.inner.decoder_memory_types.clone();
        let attached = Mutex::new(Vec::<gtk::glib::WeakRef<gst::Pad>>::new());
        bin.connect_deep_element_added(move |_, _, element| {
            let Some(factory) = element.factory() else {
                return;
            };
            if !factory.klass().contains("Decoder") || !factory.klass().contains("Video") {
                return;
            }
            let Some(pad) = element.static_pad("src") else {
                return;
            };
            let Ok(mut pads) = attached.lock() else {
                return;
            };
            pads.retain(|weak| weak.upgrade().is_some());
            if pads
                .iter()
                .any(|weak| weak.upgrade().is_some_and(|existing| existing == pad))
            {
                return;
            }
            pads.push(pad.downgrade());
            drop(pads);
            let has_cuda = pad
                .pad_template_caps()
                .iter_with_features()
                .any(|(_, features)| features.contains("memory:CUDAMemory"));
            let decoded = decoded.clone();
            let non_gl = non_gl.clone();
            let memory_types = memory_types.clone();
            let previous = AtomicU64::new(0);
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(buffer) = info.buffer()
                    && buffer.n_memory() > 0
                {
                    let gl = (0..buffer.n_memory()).all(|index| {
                        buffer
                            .peek_memory(index)
                            .allocator()
                            .is_some_and(|allocator| {
                                allocator.memory_type().as_str().starts_with("GLMemory")
                            })
                    });
                    if !gl {
                        non_gl.fetch_add(1, Ordering::Relaxed);
                    }
                    let kind = if gl { 1 } else { 2 };
                    if previous.swap(kind, Ordering::Relaxed) != kind
                        || decoded.load(Ordering::Relaxed) == 0
                    {
                        let types = (0..buffer.n_memory())
                            .map(|index| {
                                buffer
                                    .peek_memory(index)
                                    .allocator()
                                    .map(|allocator| allocator.memory_type().to_string())
                                    .unwrap_or_else(|| "Unknown".into())
                            })
                            .collect();
                        if let Ok(mut stored) = memory_types.lock() {
                            *stored = Some(types);
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            });
            if !has_cuda {
                return;
            }
            let gl = gl.clone();
            pad.add_probe(
                gst::PadProbeType::QUERY_BOTH | gst::PadProbeType::PULL,
                move |_, info| {
                    if !gl.load(Ordering::Relaxed) {
                        return gst::PadProbeReturn::Ok;
                    }
                    if let Some(gst::PadProbeData::Query(query)) = info.data.as_mut()
                        && let gst::QueryViewMut::Caps(query) = query.view_mut()
                        && let Some(caps) = query.result()
                        && let Some(supported) = native_memory_caps(caps)
                    {
                        query.set_result(&supported);
                    }
                    gst::PadProbeReturn::Ok
                },
            );
        });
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
        let position = self.position_in_repeat(self.position());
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
        if self.reset_knowledge_preroll()? {
            self.inner.target_playing.store(false, Ordering::Relaxed);
            return self.pause_for_preroll();
        }
        *self
            .inner
            .render_restart
            .lock()
            .map_err(|error| error.to_string())? = Some((position, playing));
        self.pause_for_preroll()
    }

    pub fn open(&self, path: &Path) -> Result<(), String> {
        self.open_versioned(path, None)
    }

    fn open_versioned(&self, path: &Path, expected: Option<&[u8]>) -> Result<(), String> {
        self.open_versioned_mode(path, expected, true)
    }

    fn open_versioned_mode(
        &self,
        path: &Path,
        expected: Option<&[u8]>,
        resume: bool,
    ) -> Result<(), String> {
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
            if !resume {
                return false;
            }
            if saved.stamp == stamp {
                true
            } else {
                self.notice("Saved playback position was ignored because the video changed".into());
                false
            }
        });
        if let Some(saved) = &saved {
            self.inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?
                .speed = saved.speed;
        }
        let uri = gtk::gio::File::for_path(format!("/proc/self/fd/{}", file.as_raw_fd())).uri();
        self.start_source(
            MediaSource::Local(LocalSource {
                file,
                path,
                version,
                stamp,
                display_path_only: false,
            }),
            uri.as_str(),
            SourceStart::Normal(saved),
        )
    }

    fn start_source(
        &self,
        media: MediaSource,
        uri: &str,
        start: SourceStart,
    ) -> Result<(), String> {
        self.inner
            .pipeline
            .set_state(gst::State::Null)
            .map_err(|error| error.to_string())?;
        self.restore_decoder_preference()?;
        *self
            .inner
            .network_policy
            .lock()
            .map_err(|e| e.to_string())? = match &media {
            MediaSource::Remote(uri) => Some(uri.clone()),
            _ => None,
        };
        *self
            .inner
            .allowed_local_sources
            .lock()
            .map_err(|e| e.to_string())? = if matches!(media, MediaSource::Local(_)) {
            vec![uri.to_owned()]
        } else {
            Vec::new()
        };
        if matches!(media, MediaSource::Remote(_)) {
            self.inner.playback.lock().map_err(|e| e.to_string())?.speed = 1.;
        }
        *self.inner.frame.lock().map_err(|error| error.to_string())? = None;
        self.inner.subtitle_delay_ns.store(0, Ordering::Relaxed);
        self.inner.pipeline.set_property("text-offset", 0i64);
        self.inner.decoded_frames.store(0, Ordering::Relaxed);
        self.inner.decoder_non_gl_frames.store(0, Ordering::Relaxed);
        *self
            .inner
            .decoder_memory_types
            .lock()
            .map_err(|error| error.to_string())? = None;
        *self.inner.step.lock().map_err(|error| error.to_string())? = None;
        {
            let mut control = self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?;
            let speed = control.speed;
            *control = PlaybackControl {
                speed,
                ..Default::default()
            };
        }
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
        let id = NEXT_SOURCE.fetch_add(1, Ordering::Relaxed);
        *self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())? = Some(Source {
            id,
            media,
            recent_recorded: false,
            mpris: OnceLock::new(),
        });
        let (saved, anchor, verified) = match start {
            SourceStart::Normal(saved) => (saved, None, false),
            SourceStart::Verified(anchor) => (None, anchor, true),
        };
        *self
            .inner
            .knowledge_anchor
            .lock()
            .map_err(|error| error.to_string())? =
            anchor.map(|anchor| PendingAnchor::new(id, anchor));
        *self
            .inner
            .resume_restart
            .lock()
            .map_err(|error| error.to_string())? = saved;
        self.inner.pipeline.set_property("uri", uri);
        let resume_paused = self
            .inner
            .resume_restart
            .lock()
            .map_err(|error| error.to_string())?
            .as_ref()
            .map(|saved| saved.paused);
        if verified {
            self.inner.target_playing.store(false, Ordering::Relaxed);
            self.pause_for_preroll()
        } else if let Some(paused) = resume_paused {
            self.inner.target_playing.store(!paused, Ordering::Relaxed);
            self.pause_for_preroll()
        } else {
            self.inner.target_playing.store(true, Ordering::Relaxed);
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
        self.checkpoint_local(true, None)
    }

    /// A periodic save or background close must not repeatedly displace
    /// a newer position saved by another window. Validate the file first.
    pub fn checkpoint_if_changed(&self) -> Result<(), String> {
        self.checkpoint_local(false, None)
    }

    fn checkpoint_local(
        &self,
        force: bool,
        foreground: Option<&SavedPlayback>,
    ) -> Result<(), String> {
        let frames = self.decoded_frames();
        if self.inner.failed.load(Ordering::Relaxed)
            || self.resuming()
            || self.subtitles_loading()
            || frames == 0
            // A sink probe counts the buffer before GTK maps it. The
            // first preroll can still fail while the bus error is pending.
            || (frames == 1 && self.inner.pipeline.current_state() == gst::State::Ready)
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
        let generation = source.id;
        let Some(source) = source.local().filter(|source| !source.display_path_only) else {
            return Ok(());
        };
        let opened = source.file.metadata().map_err(|error| error.to_string())?;
        let current = std::fs::metadata(&source.path).map_err(|error| error.to_string())?;
        if FileVersion::from(&opened) != source.version
            || FileVersion::from(&current) != source.version
        {
            return Err("Video changed; its saved playback position was preserved".into());
        }
        let ended = self.inner.ended.load(Ordering::Relaxed);
        let position = if ended || self.inner.pipeline.current_state() == gst::State::Null {
            // EOS and Stop (which puts playbin in NULL) reset the bookmark.
            0.
        } else if let Some(position) = self.observed_position() {
            position
        } else {
            // A flushing seek can still be in progress when switching or
            // closing. Keep the committed position until the clock is valid.
            return Ok(());
        };
        let saved = SavedPlayback {
            path: source.path.clone(),
            stamp: source.stamp.clone(),
            position,
            paused: ended || !self.is_playing(),
            speed: self.playback_speed(),
        };
        store.checkpoint(generation, &saved, force, foreground)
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
        self.knowledge_media_pending()
            || self
                .inner
                .resume_restart
                .lock()
                .is_ok_and(|pending| pending.is_some())
            || self
                .inner
                .render_restart
                .lock()
                .is_ok_and(|pending| pending.is_some())
    }

    pub fn playback_speed(&self) -> f64 {
        self.inner
            .playback
            .lock()
            .map(|control| control.speed)
            .unwrap_or(1.)
    }

    pub fn set_playback_speed(&self, speed: f64) -> Result<(), String> {
        if !speed.is_finite() || !(0.25..=4.).contains(&speed) {
            return Err("Playback speed must be between 0.25× and 4×".into());
        }
        let previous = {
            let mut control = self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?;
            let previous = control.speed;
            control.speed = speed;
            previous
        };
        if speed == previous {
            return Ok(());
        }
        if self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())?
            .is_some()
        {
            let result = if (self.is_playing() || self.is_paused())
                && self.last_sink_frame().is_some()
                && self.inner.pipeline.pending_state() == gst::State::VoidPending
            {
                self.refresh_segment()
            } else if self.inner.target_playing.load(Ordering::Relaxed)
                || self.inner.pipeline.pending_state() != gst::State::VoidPending
            {
                self.inner
                    .playback
                    .lock()
                    .map_err(|error| error.to_string())?
                    .rate_pending = true;
                Ok(())
            } else {
                Ok(())
            };
            if let Err(error) = result {
                self.inner
                    .playback
                    .lock()
                    .map_err(|error| error.to_string())?
                    .speed = previous;
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn repeat_markers(&self) -> (Option<f64>, Option<f64>) {
        self.inner
            .playback
            .lock()
            .map(|control| {
                (
                    control.a.map(|time| time.seconds_f64()),
                    control.b.map(|time| time.seconds_f64()),
                )
            })
            .unwrap_or((None, None))
    }

    fn position_in_repeat(&self, position: f64) -> f64 {
        match self.repeat_markers() {
            (Some(a), Some(b)) if position < a || position >= b => a,
            _ => position,
        }
    }

    pub fn mark_repeat_a(&self) -> Result<(), String> {
        if self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            return Err("Open a video before marking A".into());
        }
        let active = self.repeat_markers().1.is_some();
        {
            let mut control = self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?;
            control.a = Some(self.clock_position());
            control.b = None;
            control.segment_done = false;
        }
        if active {
            self.refresh_segment()?;
        }
        Ok(())
    }

    pub fn mark_repeat_b(&self) -> Result<(), String> {
        let a = self
            .inner
            .playback
            .lock()
            .map_err(|error| error.to_string())?
            .a
            .ok_or("Set A before setting B")?;
        self.set_repeat_times(a, self.clock_position(), false)
    }

    pub fn set_ab_repeat(&self, a: f64, b: f64) -> Result<(), String> {
        if self.knowledge_media_pending() {
            return Err("Wait for the saved media position to open".into());
        }
        let a = gst::ClockTime::try_from_seconds_f64(a).map_err(|error| error.to_string())?;
        let b = gst::ClockTime::try_from_seconds_f64(b).map_err(|error| error.to_string())?;
        self.set_repeat_times(a, b, false)
    }

    fn set_repeat_times(
        &self,
        a: gst::ClockTime,
        b: gst::ClockTime,
        saved_interval: bool,
    ) -> Result<(), String> {
        if b <= a
            || self
                .inner
                .pipeline
                .query_duration::<gst::ClockTime>()
                .is_some_and(|duration| duration > gst::ClockTime::ZERO && b > duration)
        {
            return Err("B must follow A within the video".into());
        }
        let previous = {
            let mut control = self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?;
            let previous = *control;
            control.a = Some(a);
            control.b = Some(b);
            control.saved_interval = saved_interval;
            previous
        };
        // A saved interval is applied after track selection has settled.
        // Keep its final flushing seek paused at the exact citation start.
        let seek = if saved_interval {
            self.send_seek(a, true)
        } else {
            self.seek_clock(a)
        };
        if let Err(error) = seek {
            *self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())? = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn clear_ab_repeat(&self) -> Result<(), String> {
        let active = {
            let mut control = self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?;
            let active = control.b.is_some();
            control.a = None;
            control.b = None;
            control.segment_done = false;
            active
        };
        if active {
            self.refresh_segment()?;
        }
        Ok(())
    }

    pub fn step_in_progress(&self) -> bool {
        self.inner.step.lock().is_ok_and(|step| step.is_some())
    }

    /// Request one forward video buffer while preserving the paused segment.
    /// Completion is acknowledged by events(), on the application's main tick.
    pub fn step_frame(&self) -> Result<(), String> {
        self.timeline_capability()?;
        if !self.is_paused()
            || self.inner.pipeline.pending_state() != gst::State::VoidPending
            || self.inner.target_playing.load(Ordering::Relaxed)
            || self.resuming()
            || self.subtitles_loading()
        {
            return Err("Pause the video before stepping a frame".into());
        }
        if self.last_sink_frame().is_none() {
            return Err("Wait for a displayed video frame".into());
        }
        if self
            .inner
            .playback
            .lock()
            .is_ok_and(|control| control.rate_pending)
        {
            return Err("Wait for the playback speed change before stepping".into());
        }
        if self.inner.ended.load(Ordering::Relaxed) {
            return Err("The video has reached its end".into());
        }
        let source = self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())?
            .as_ref()
            .ok_or("Open a video before stepping")?
            .id;
        let seq = gst::Seqnum::next();
        {
            let mut step = self.inner.step.lock().map_err(|error| error.to_string())?;
            if step.is_some() {
                return Err("The previous frame step is still pending".into());
            }
            *step = Some(PendingStep {
                source,
                seq,
                deadline: Instant::now() + Duration::from_secs(3),
            });
        }
        let event = gst::event::Step::builder(gst::format::Buffers::from_u64(1), 1., true, false)
            .seqnum(seq)
            .build();
        if !self.inner.pipeline.send_event(event) {
            *self.inner.step.lock().map_err(|error| error.to_string())? = None;
            return Err("This playback pipeline does not support frame stepping".into());
        }
        Ok(())
    }

    /// Submit a validated source only after it has produced a video frame.
    pub fn record_recent_open(&self) {
        if let Ok(mut current) = self.inner.source.lock()
            && let Some(source) = current.as_mut()
            && !source.recent_recorded
            && let MediaSource::Local(local) = &source.media
            && !local.display_path_only
            && matches!(
                self.inner.pipeline.current_state(),
                gst::State::Playing | gst::State::Paused
            )
            && self.last_sink_frame().is_some()
        {
            source.recent_recorded = jwm_content_recent::publish(
                local.path.clone(),
                jwm_content_recent::Kind::Video,
                local.version,
            );
        }
    }

    pub fn last_sink_frame(&self) -> Option<SinkFrame> {
        let sink = self
            .inner
            .native_sink
            .lock()
            .ok()?
            .clone()
            .unwrap_or_else(|| self.inner.pipeline.property("video-sink"));
        let sample = sink.property::<Option<gst::Sample>>("last-sample")?;
        let pts = sample.buffer()?.pts()?;
        let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
        let stream_time = segment.to_stream_time(pts)?;
        Some(SinkFrame {
            pts_ns: pts.nseconds(),
            stream_time_ns: stream_time.nseconds(),
            rate: segment.rate(),
        })
    }

    /// The next input acts on the requested transport, even when preroll,
    /// a seek or a pending restore has temporarily paused the pipeline.
    pub fn playback_requested(&self) -> bool {
        self.inner.target_playing.load(Ordering::Relaxed)
            && !self.inner.ended.load(Ordering::Relaxed)
            && !self.inner.failed.load(Ordering::Relaxed)
    }

    pub fn toggle_playback(&self) -> Result<(), String> {
        if self.playback_requested() {
            self.pause()
        } else {
            self.play()
        }
    }

    pub fn play(&self) -> Result<(), String> {
        if self.knowledge_media_pending() {
            return Err("Wait for the saved media position to open".into());
        }
        if self.is_remote()
            && (self.inner.failed.load(Ordering::Relaxed)
                || self.inner.ended.load(Ordering::Relaxed)
                || (self.inner.pipeline.current_state() == gst::State::Null
                    && !self.inner.target_playing.load(Ordering::Relaxed)))
            && let Some(uri) = self.network_uri()
        {
            return self.open_url(&uri);
        }

        if self
            .inner
            .source
            .lock()
            .map_err(|error| error.to_string())?
            .is_none()
        {
            return Err("Open a video before starting playback".into());
        }
        // The first AsyncDone must still arrive in Paused so events() can
        // restore the requested timeline before allowing playback to run.
        if self.update_pending_restore(|_, playing| *playing = true)? {
            self.inner.target_playing.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let control = *self
            .inner
            .playback
            .lock()
            .map_err(|error| error.to_string())?;
        if control.segment_done
            && let (Some(a), Some(b)) = (control.a, control.b)
            && (self.clock_position() < a || self.clock_position() >= b)
        {
            self.seek_clock(a)?;
        }
        if control.speed != 1. && !self.is_playing() && !self.is_paused() {
            *self
                .inner
                .render_restart
                .lock()
                .map_err(|error| error.to_string())? = Some((0., true));
            self.pause_for_preroll()?;
            self.inner.target_playing.store(true, Ordering::Relaxed);
            return Ok(());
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

    /// Stop streaming before the owning GTK window and application are torn down.
    /// Save playback state first: unlike Stop, shutdown does not reset its position.
    pub fn shutdown(&self) -> Result<(), String> {
        self.inner.target_playing.store(false, Ordering::Relaxed);
        self.inner
            .pipeline
            .set_state(gst::State::Null)
            .map(|_| ())
            .map_err(|error| error.to_string())?;
        if let Some(pending) = self.take_knowledge_anchor() {
            self.discard_knowledge_source(pending);
        }
        if let Ok(mut source) = self.inner.source.lock()
            && source
                .as_ref()
                .and_then(Source::local)
                .is_some_and(|local| local.display_path_only)
        {
            *source = None;
        }
        Ok(())
    }

    pub fn stop(&self) -> Result<(), String> {
        if self.is_remote() {
            self.inner.decoded_frames.store(0, Ordering::Relaxed);
        }

        *self.inner.step.lock().map_err(|error| error.to_string())? = None;
        self.inner.target_playing.store(false, Ordering::Relaxed);
        self.inner
            .pipeline
            .set_state(gst::State::Null)
            .map_err(|error| error.to_string())?;
        if let Some(pending) = self.take_knowledge_anchor() {
            self.discard_knowledge_source(pending);
        }
        {
            let mut control = self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?;
            let speed = control.speed;
            *control = PlaybackControl {
                speed,
                ..Default::default()
            };
        }
        *self
            .inner
            .render_restart
            .lock()
            .map_err(|error| error.to_string())? = None;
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
        let was_playing = self.inner.target_playing.swap(false, Ordering::Relaxed);
        self.update_pending_restore(|_, playing| *playing = false)?;
        self.pause_for_preroll()?;
        // A rapid Play/Pause can land on the very same timestamp. That
        // action still takes precedence over an older window's bookmark.
        if was_playing
            && let Ok(mut resume) = self.inner.resume.lock()
            && let Some(store) = resume.as_mut()
        {
            store.new_pause();
        }
        Ok(())
    }

    // A renderer restart can overlap a saved position or subtitle reload.
    // Keep newer input on every outstanding restore for this source.
    fn update_pending_restore(&self, update: impl Fn(&mut f64, &mut bool)) -> Result<bool, String> {
        let mut pending = false;
        if let Some((position, playing)) = self
            .inner
            .render_restart
            .lock()
            .map_err(|error| error.to_string())?
            .as_mut()
        {
            update(position, playing);
            pending = true;
        }
        if let Some(saved) = self
            .inner
            .resume_restart
            .lock()
            .map_err(|error| error.to_string())?
            .as_mut()
        {
            let mut playing = !saved.paused;
            update(&mut saved.position, &mut playing);
            saved.paused = !playing;
            pending = true;
        }
        if let Some((position, playing, _)) = self
            .inner
            .subtitle_restart
            .lock()
            .map_err(|error| error.to_string())?
            .as_mut()
        {
            update(position, playing);
            pending = true;
        }
        Ok(pending)
    }

    fn pause_for_preroll(&self) -> Result<(), String> {
        self.inner
            .pipeline
            .set_state(gst::State::Paused)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub fn timeline_capability(&self) -> Result<(), String> {
        if self.is_remote() && !self.is_seekable() {
            return Err("This network stream is not seekable".into());
        }

        if let Some(factory) = active_plugin_factory(&self.inner.pipeline, "GstNvDec", "1.20.") {
            return Err(format!(
                "Timeline controls require stateless or software decoding with {} 1.20; reopen with software decoding",
                factory.name()
            ));
        }
        Ok(())
    }

    pub fn seek(&self, seconds: f64) -> Result<(), String> {
        let position = self.seek_target(seconds)?;
        if self.resuming() || self.subtitles_loading() {
            self.timeline_capability()?;
            if self.update_pending_restore(|target, _| *target = seconds)? {
                return Ok(());
            }
        }
        self.seek_clock(position)
    }

    fn seek_target(&self, seconds: f64) -> Result<gst::ClockTime, String> {
        if self.knowledge_media_pending() {
            return Err("Wait for the saved media position to open".into());
        }
        if !seconds.is_finite() || seconds < 0. {
            return Err("Invalid seek position".into());
        }
        gst::ClockTime::try_from_seconds_f64(seconds).map_err(|error| error.to_string())
    }

    fn refresh_segment(&self) -> Result<(), String> {
        // Reapplying speed or track controls is not a new user position.
        // The restore seek will apply them at its own target.
        if !self.knowledge_media_pending() && (self.resuming() || self.subtitles_loading()) {
            return self.timeline_capability();
        }
        self.seek(self.position_in_repeat(self.position()))
    }

    fn seek_clock(&self, position: gst::ClockTime) -> Result<(), String> {
        self.timeline_capability()?;
        // A paused playbin with recently switched audio/text selectors can
        // hold stream locks needed by a flushing seek (GStreamer 1.20).
        // Advance the pipeline silently while releasing those selectors,
        // then restore the user's paused and mute state before returning.
        let paused = self.is_paused();
        let playing = self.inner.target_playing.load(Ordering::Relaxed);
        let muted = self.inner.pipeline.property::<bool>("mute");
        if paused {
            self.inner.pipeline.set_property("mute", true);
            if let Err(error) = self.inner.pipeline.set_state(gst::State::Playing) {
                self.inner.pipeline.set_property("mute", muted);
                return Err(error.to_string());
            }
        }
        let result = self.send_seek(position, true);
        if paused {
            let restored = if playing {
                self.inner
                    .pipeline
                    .set_state(gst::State::Playing)
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            } else {
                self.pause_for_preroll()
            };
            self.inner.pipeline.set_property("mute", muted);
            restored?;
        }
        result.map_err(|error| error.to_string())?;
        self.inner.ended.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn send_seek(&self, position: gst::ClockTime, flushing: bool) -> Result<(), String> {
        let control = {
            let mut control = self
                .inner
                .playback
                .lock()
                .map_err(|error| error.to_string())?;
            if flushing
                && let (Some(a), Some(b)) = (control.a, control.b)
                && (position < a || position >= b)
            {
                control.a = None;
                control.b = None;
            }
            *control
        };
        let mut flags = gst::SeekFlags::ACCURATE;
        if flushing {
            flags |= gst::SeekFlags::FLUSH;
        }
        let stop = control.b;
        if stop.is_some() {
            flags |= gst::SeekFlags::SEGMENT;
        }
        let seq = gst::Seqnum::next();
        let event = gst::event::Seek::builder(
            control.speed,
            flags,
            gst::SeekType::Set,
            position,
            gst::SeekType::Set,
            stop,
        )
        .seqnum(seq)
        .build();
        if !subtitle_timing::send_seek(self, event, flushing) {
            return Err("Playback seek was rejected".into());
        }
        let mut control = self
            .inner
            .playback
            .lock()
            .map_err(|error| error.to_string())?;
        if flushing {
            *self.inner.step.lock().map_err(|error| error.to_string())? = None;
        }
        control.seek_seq = Some(seq);
        control.segment_done = false;
        control.rate_pending = false;
        Ok(())
    }

    fn tracks_into(&self, count_property: &str, tags_signal: &str, labels: &mut Vec<String>) {
        let count = self.inner.pipeline.property::<i32>(count_property).max(0);
        labels.resize_with(count as usize, String::new);
        for (index, label) in labels.iter_mut().enumerate() {
            let tags = self
                .inner
                .pipeline
                .emit_by_name::<Option<gst::TagList>>(tags_signal, &[&(index as i32)]);
            let title = tags
                .as_ref()
                .and_then(|tags| tags.get::<gst::tags::Title>());
            let language = tags
                .as_ref()
                .and_then(|tags| tags.get::<gst::tags::LanguageCode>());
            write_track_label(
                label,
                index,
                title.as_ref().map(|tag| tag.get()),
                language.as_ref().map(|tag| tag.get()),
            );
        }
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

    /// Select an explicit native audio device/sink before starting a source.
    pub fn set_audio_output(&self, sink: &gst::Element) -> Result<(), String> {
        if self.inner.pipeline.current_state() != gst::State::Null
            || self.inner.pipeline.pending_state() != gst::State::VoidPending
        {
            return Err("Stop playback before changing the audio output".into());
        }
        self.inner.pipeline.set_property("audio-sink", sink);
        Ok(())
    }

    pub fn set_pitch_preservation(&self, enabled: bool) -> Result<(), String> {
        if self.inner.pipeline.current_state() != gst::State::Null {
            return Err("Stop playback before changing pitch preservation".into());
        }
        if enabled {
            let filter = pitch_element()?;
            self.inner.pipeline.set_property("audio-filter", &filter);
        } else {
            self.inner
                .pipeline
                .set_property("audio-filter", None::<gst::Element>);
        }
        Ok(())
    }

    pub fn pitch_filter(&self) -> Option<String> {
        self.inner
            .pipeline
            .property::<Option<gst::Element>>("audio-filter")
            .and_then(|filter| filter.factory())
            .map(|factory| factory.name().to_string())
    }

    /// Observed audio/video sink positions and the native output clock.
    /// This is a scheduling witness, not physical display/acoustic capture.
    fn audio_output_element(&self) -> Option<gst::Element> {
        let configured = self
            .inner
            .pipeline
            .property::<Option<gst::Element>>("audio-sink");
        if let Some(audio) = configured {
            if let Ok(bin) = audio.clone().dynamic_cast::<gst::Bin>() {
                bin.iterate_recurse().into_iter().flatten().find(|element| {
                    element
                        .factory()
                        .is_some_and(|factory| factory.klass().contains("Sink/Audio"))
                })
            } else {
                Some(audio)
            }
        } else {
            self.inner
                .pipeline
                .clone()
                .dynamic_cast::<gst::Bin>()
                .ok()?
                .iterate_recurse()
                .into_iter()
                .flatten()
                .find(|element| {
                    element
                        .factory()
                        .is_some_and(|factory| factory.klass().contains("Sink/Audio"))
                })
        }
    }

    pub fn audio_clock_anchor(&self) -> Option<(gst::Clock, gst::ClockTime)> {
        let audio = self.audio_output_element()?;
        let clock = audio.provide_clock()?;
        if self.inner.pipeline.clock().as_ref() != Some(&clock) {
            return None;
        }
        Some((clock, self.inner.pipeline.base_time()?))
    }

    pub fn av_clock_witness(&self) -> Option<AvClockWitness> {
        let audio = self.audio_output_element()?;
        let audio_clock = audio.provide_clock()?;
        let pipeline_clock = self.inner.pipeline.clock()?;
        let audio_position = audio.query_position::<gst::ClockTime>()?;
        let video = self.last_sink_frame()?;
        Some(AvClockWitness {
            audio_sink: audio.factory()?.name().to_string(),
            audio_clock: audio_clock.name().to_string(),
            pipeline_clock: pipeline_clock.name().to_string(),
            audio_clock_selected: audio_clock == pipeline_clock,
            audio_position_ns: audio_position.nseconds(),
            video_stream_time_ns: video.stream_time_ns,
            clock_time_ns: audio_clock.time().nseconds(),
            base_time_ns: self.inner.pipeline.base_time()?.nseconds(),
        })
    }

    pub fn audio_tracks(&self) -> Vec<String> {
        let mut labels = Vec::new();
        self.audio_tracks_into(&mut labels);
        labels
    }
    pub fn subtitle_tracks(&self) -> Vec<String> {
        let mut labels = Vec::new();
        self.subtitle_tracks_into(&mut labels);
        labels
    }
    pub fn audio_tracks_into(&self, labels: &mut Vec<String>) {
        self.tracks_into("n-audio", "get-audio-tags", labels);
    }
    pub fn subtitle_tracks_into(&self, labels: &mut Vec<String>) {
        self.tracks_into("n-text", "get-text-tags", labels);
    }
    pub fn selected_audio(&self) -> i32 {
        self.inner.pipeline.property("current-audio")
    }

    pub fn select_audio(&self, index: i32) -> Result<(), String> {
        self.timeline_capability()?;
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

    /// Signed media-time delay in seconds: positive displays subtitles later.
    pub fn subtitle_delay(&self) -> f64 {
        self.inner.subtitle_delay_ns.load(Ordering::Relaxed) as f64 / 1e9
    }

    pub fn set_subtitle_delay(&self, seconds: f64) -> Result<(), String> {
        if !seconds.is_finite() || seconds.abs() > 60. {
            return Err("Subtitle delay must be between −60 and +60 seconds".into());
        }
        self.timeline_capability()?;
        if self.resuming()
            || self.subtitles_loading()
            || self.step_in_progress()
            || self.inner.pipeline.pending_state() != gst::State::VoidPending
            || !(self.is_paused() || self.is_playing())
            || self.last_sink_frame().is_none()
        {
            return Err("Wait for a displayed video before adjusting subtitle delay".into());
        }
        if self.selected_subtitle().is_some() {
            let available = self
                .inner
                .pipeline
                .clone()
                .dynamic_cast::<gst::Bin>()
                .ok()
                .is_some_and(|bin| {
                    bin.iterate_recurse().into_iter().flatten().any(|element| {
                        !element.is::<gst::Bin>() && element.static_pad("text_sink").is_some()
                    })
                });
            if !available {
                return Err("Subtitle timing is unavailable for this renderer".into());
            }
        }
        let previous = self
            .inner
            .subtitle_delay_ns
            .swap((seconds * 1e9).round() as i64, Ordering::Relaxed);
        if let Err(error) = self.refresh_segment() {
            self.inner
                .subtitle_delay_ns
                .store(previous, Ordering::Relaxed);
            return Err(error);
        }
        Ok(())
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
        self.set_subtitle_track(index)?;
        if self.is_paused() {
            self.refresh_segment()?;
        }
        Ok(())
    }

    fn set_subtitle_track(&self, index: Option<i32>) -> Result<(), String> {
        self.timeline_capability()?;
        if let Some(index) = index {
            if !(0..self.inner.pipeline.property::<i32>("n-text")).contains(&index) {
                return Err("Subtitle track is no longer available".into());
            }
            self.inner.pipeline.set_property("current-text", index);
        }
        self.enable_subtitles(index.is_some())
    }

    pub fn load_subtitle(&self, path: &Path) -> Result<(), String> {
        if self.is_remote() {
            return Err("External subtitle files are available for local videos".into());
        }

        self.timeline_capability()?;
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
        let restore = (
            self.position_in_repeat(self.position()),
            self.is_playing(),
            self.selected_audio(),
        );
        self.inner
            .pipeline
            .set_state(gst::State::Ready)
            .map_err(|error| error.to_string())?;
        // A subtitle source rebuild also changes playbin's video conversion chain.
        // Recreate our native wrapper instead of reusing glsinkbin's negotiated
        // upload/conversion state from the previous chain.
        if self
            .inner
            .native_sink
            .lock()
            .is_ok_and(|sink| sink.is_some())
        {
            self.configure_native(self.inner.gl_presentation.load(Ordering::Relaxed))?;
        }
        let uri = gtk::gio::File::for_path(path).uri();
        {
            let mut allowed = self
                .inner
                .allowed_local_sources
                .lock()
                .map_err(|e| e.to_string())?;
            allowed.truncate(1);
            allowed.push(uri.to_string());
        }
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
        self.clock_position().seconds_f64()
    }

    /// A flushing seek can briefly leave the position unknown. A timeline
    /// for the same source should keep its thumb until a reading arrives.
    pub fn observed_position(&self) -> Option<f64> {
        self.query_clock_position().map(|time| time.seconds_f64())
    }

    fn clock_position(&self) -> gst::ClockTime {
        self.query_clock_position().unwrap_or(gst::ClockTime::ZERO)
    }

    fn query_clock_position(&self) -> Option<gst::ClockTime> {
        self.inner.pipeline.query_position::<gst::ClockTime>()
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
    fn restore_seek(&self, position: f64) -> Result<(), String> {
        if position == 0. && self.playback_speed() == 1. && self.timeline_capability().is_err() {
            return Ok(());
        }
        self.seek_clock(self.seek_target(position)?)
    }

    fn restore_failure(&self, error: String) -> String {
        if let Ok(mut step) = self.inner.step.lock() {
            *step = None;
        }
        if let Ok(mut control) = self.inner.playback.lock() {
            if let Some(frame) = self.last_sink_frame() {
                control.speed = frame.rate;
            }
            control.a = None;
            control.b = None;
            control.rate_pending = false;
        }
        self.inner.failed.store(true, Ordering::Relaxed);
        self.inner.target_playing.store(false, Ordering::Relaxed);
        let _ = self.inner.pipeline.set_state(gst::State::Null);
        if let Ok(mut pending) = self.inner.render_restart.lock() {
            *pending = None;
        }
        if let Ok(mut pending) = self.inner.resume_restart.lock() {
            *pending = None;
        }
        if let Ok(mut pending) = self.inner.subtitle_restart.lock() {
            *pending = None;
        }
        error
    }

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
        events.extend(
            bus.iter()
                .take(128)
                .filter_map(|message| match message.view() {
                    gst::MessageView::Error(error) => {
                        if self.inner.gl_presentation.load(Ordering::Relaxed) && !self.is_remote() {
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
                        match self.retry_first_frame(&error.error()) {
                            Ok(Some(decoder)) => return Some(Err(format!(
                                "Switched to software decoding because {decoder} could not display the first frame."
                            ))),
                            Ok(None) => (),
                            Err(fallback) => self.notice(fallback),
                        }
                        if let Ok(mut step) = self.inner.step.lock() {
                            *step = None;
                        }
                        if self.is_remote() {
                            self.inner.decoded_frames.store(0, Ordering::Relaxed);
                        }
                        self.inner.failed.store(true, Ordering::Relaxed);
                        self.inner.target_playing.store(false, Ordering::Relaxed);
                        let _ = self.inner.pipeline.set_state(gst::State::Null);
                        if let Some(pending) = self.take_knowledge_anchor() {
                            self.discard_knowledge_source(pending);
                        }
                        if let Ok(mut pending) = self.inner.render_restart.lock() {
                            *pending = None;
                        }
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
                        if let Some(result) = self.handle_knowledge_preroll() {
                            return result.err().map(Err);
                        }
                        let render = self
                            .inner
                            .render_restart
                            .lock()
                            .ok()
                            .and_then(|mut pending| pending.take());
                        if let Some((position, playing)) = render
                            && let Err(error) = self
                                .restore_seek(position)
                                .and_then(|()| if playing { self.play() } else { Ok(()) })
                        {
                            return Some(Err(self.restore_failure(error)));
                        }
                        let resume = self
                            .inner
                            .resume_restart
                            .lock()
                            .ok()
                            .and_then(|mut pending| pending.take());
                        if let Some(resume) = resume
                            && let Err(error) = self
                                .restore_seek(resume.position)
                                .and_then(|()| if resume.paused { Ok(()) } else { self.play() })
                        {
                            return Some(Err(self.restore_failure(error)));
                        }
                        let restore = self
                            .inner
                            .subtitle_restart
                            .lock()
                            .ok()
                            .and_then(|mut pending| pending.take());
                        if let Some((position, playing, audio)) = restore
                            && let Err(error) = self
                                .restore_seek(position)
                                .and_then(|()| {
                                    if audio >= 0 {
                                        self.select_audio(audio)
                                    } else {
                                        Ok(())
                                    }
                                })
                                .and_then(|()| if playing { self.play() } else { Ok(()) })
                        {
                            return Some(Err(self.restore_failure(error)));
                        }
                        None
                    }
                    gst::MessageView::StepDone(done) => {
                        let source = self
                            .inner
                            .source
                            .lock()
                            .ok()
                            .and_then(|source| source.as_ref().map(|source| source.id));
                        if let Ok(mut step) = self.inner.step.lock()
                            && step.as_ref().is_some_and(|pending| {
                                Some(pending.source) == source
                                    && pending.seq == message.seqnum()
                                    && done.get().0.format() == gst::Format::Buffers
                            })
                        {
                            *step = None;
                            if done.get().5 {
                                self.inner.ended.store(true, Ordering::Relaxed);
                            }
                        }
                        None
                    }
                    gst::MessageView::SegmentDone(_) => {
                        if let Ok(mut control) = self.inner.playback.lock()
                            && control.b.is_some()
                            && control.seek_seq == Some(message.seqnum())
                        {
                            control.segment_done = true;
                        }
                        None
                    }
                    gst::MessageView::Eos(_) => {
                        if let Ok(mut control) = self.inner.playback.lock()
                            && !control.finishes_track(message.seqnum())
                        {
                            return None;
                        }
                        self.inner.ended.store(true, Ordering::Relaxed);
                        Some(Ok(()))
                    }
                    _ => None,
                }),
        );
        if let Some(error) = self.expire_knowledge_anchor() {
            events.push(Err(error));
        }
        if events.iter().any(Result::is_ok)
            && self.inner.target_playing.load(Ordering::Relaxed)
            && !self.is_remote()
            && self.has_queued_paths()
        {
            match self.play_next() {
                Ok(true) => events.retain(Result::is_err),
                Ok(false) => (),
                Err(error) => {
                    let _ = self.pause();
                    events.retain(Result::is_err);
                    events.push(Err(error));
                }
            }
        }
        if let Ok(mut step) = self.inner.step.lock()
            && step
                .as_ref()
                .is_some_and(|pending| Instant::now() > pending.deadline)
        {
            *step = None;
            events.push(Err("The decoder did not complete the frame step".into()));
        }
        let apply_rate = self
            .inner
            .playback
            .lock()
            .is_ok_and(|control| control.rate_pending)
            && (self.is_playing() || self.is_paused())
            && self.inner.pipeline.pending_state() == gst::State::VoidPending;
        if apply_rate
            && let Some(observed) = self.last_sink_frame()
            && let Err(error) = self.refresh_segment()
        {
            if let Ok(mut control) = self.inner.playback.lock() {
                control.rate_pending = false;
                control.speed = observed.rate;
            }
            events.push(Err(error));
        }
        let repeat = self.inner.playback.lock().ok().and_then(|control| {
            if control.segment_done
                && control.b.is_some()
                && self.inner.target_playing.load(Ordering::Relaxed)
            {
                control.a
            } else {
                None
            }
        });
        if let Some(a) = repeat
            && let Err(error) = self.send_seek(a, false)
        {
            let _ = self.clear_ab_repeat();
            events.push(Err(error));
        } else if repeat.is_none()
            && let Some(Err(error)) = self.restart_verified_range_at_end()
        {
            events.push(Err(error));
        }
        events
    }
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

// The live track snapshot is still read from playbin on every refresh. Reuse
// only the storage, never cached tags or source identity.
fn write_track_label(
    label: &mut String,
    index: usize,
    title: Option<&str>,
    language: Option<&str>,
) {
    use std::fmt::Write as _;
    label.clear();
    match title {
        Some(title) => label.push_str(title),
        None => write!(label, "Track {}", index + 1).expect("writing to String cannot fail"),
    }
    if let Some(language) = language {
        label.push_str(" · ");
        label.push_str(language);
    }
}

#[cfg(test)]
mod tests {
    use super::{gst, native_memory_caps, short_srt};

    #[test]
    fn mpris_identity_is_scoped_to_source_and_preserves_uri_policy() {
        use std::os::unix::ffi::OsStringExt;
        use std::path::PathBuf;
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        let metadata = file.metadata().unwrap();
        let make_local = |id, path, display_path_only| super::Source {
            id,
            media: super::MediaSource::Local(super::LocalSource {
                file: file.try_clone().unwrap(),
                path,
                version: super::FileVersion::from(&metadata),
                stamp: super::resume::stamp(&metadata),
                display_path_only,
            }),
            recent_recorded: false,
            mpris: std::sync::OnceLock::new(),
        };
        let paths = [
            PathBuf::from("/tmp/中文 #? video.mp4"),
            PathBuf::from(std::ffi::OsString::from_vec(
                b"/tmp/raw-\xff video.mp4".to_vec(),
            )),
        ];
        for path in paths {
            let local = make_local(7, path.clone(), false);
            let verified = make_local(8, path.clone(), true);
            let reopened = make_local(9, path, false);
            for source in [&local, &verified, &reopened] {
                let identity = source.mpris_identity();
                assert!(std::ptr::eq(identity, source.mpris_identity()));
                assert_eq!(identity.uri, source.uri());
                assert_eq!(identity.title, source.title());
                assert_eq!(
                    identity.track_id,
                    format!(
                        "/org/jwm/Video/process_{}/track_{}",
                        std::process::id(),
                        source.id
                    )
                );
            }
            assert!(verified.mpris_identity().uri.is_empty());
            assert_ne!(
                local.mpris_identity().track_id,
                reopened.mpris_identity().track_id
            );
            assert_eq!(local.mpris_identity().uri, reopened.mpris_identity().uri);
        }
        let remote_uri = "https://example.invalid/video%20name?x=a%23b";
        let remote = super::Source {
            id: 10,
            media: super::MediaSource::Remote(remote_uri.into()),
            recent_recorded: false,
            mpris: std::sync::OnceLock::new(),
        };
        assert_eq!(remote.mpris_identity().uri, remote_uri);
        assert_eq!(remote.mpris_identity().title, remote_uri);
        assert_eq!(
            remote.mpris_identity().track_id,
            format!("/org/jwm/Video/process_{}/track_10", std::process::id())
        );
    }

    #[test]
    fn timeline_checks_the_live_plugin_version_and_direct_parent() {
        use gst::prelude::*;
        gst::init().unwrap();
        let outer = gst::Bin::new();
        let nested = gst::Bin::new();
        outer.add(&nested).unwrap();
        let element = gst::ElementFactory::make("identity").build().unwrap();
        let factory = element.factory().unwrap();
        let version = factory.plugin().unwrap().version();
        let parent = element.type_().parent().unwrap();
        let active =
            |name, version| super::active_plugin_factory(outer.upcast_ref(), name, version);
        assert!(active(parent.name(), &version).is_none());
        nested.add(&element).unwrap();
        assert!(active("JwmUnregisteredDecoder", &version).is_none());
        assert!(active(element.type_().name(), &version).is_none());
        assert!(active(parent.name(), "wrong-version").is_none());
        assert_eq!(active(parent.name(), &version), Some(factory));
        nested.remove(&element).unwrap();
        assert!(active(parent.name(), &version).is_none());
    }

    #[test]
    fn repeated_end_does_not_finish_a_new_seek_or_a_repeat_segment() {
        gst::init().unwrap();
        let mut control = super::PlaybackControl::default();
        let first = gst::Seqnum::next();
        let replay = gst::Seqnum::next();
        assert!(control.finishes_track(first));
        control.seek_seq = Some(replay);
        assert!(!control.finishes_track(first));
        assert!(control.finishes_track(replay));
        assert!(!control.finishes_track(replay));
        control.b = Some(gst::ClockTime::SECOND);
        let segment = gst::Seqnum::next();
        control.seek_seq = Some(segment);
        assert!(!control.finishes_track(replay));
        assert!(!control.segment_done);
        assert!(!control.finishes_track(segment));
        assert!(control.segment_done);
        assert!(super::PlaybackControl::default().finishes_track(first));
    }

    #[test]
    fn refreshed_track_labels_match_original_format_across_changes() {
        let values = [
            None,
            Some(""),
            Some("中文"),
            Some(" · "),
            Some("a\n\0b"),
            Some("İΣ"),
            Some("English"),
            Some("❤️"),
        ];
        let mut label = String::new();
        for index in [0, 1, 9, 99, 999, i32::MAX as usize] {
            for title in values {
                for language in values {
                    let name = title
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Track {}", index + 1));
                    let expected = language
                        .map_or_else(|| name.clone(), |language| format!("{name} · {language}"));
                    super::write_track_label(&mut label, index, title, language);
                    assert_eq!(label, expected);
                }
            }
        }
        super::write_track_label(&mut label, 0, Some("a sufficiently long label"), Some("en"));
        let allocation = label.as_ptr();
        super::write_track_label(&mut label, 0, Some("a sufficiently long label"), Some("en"));
        assert_eq!(label.as_ptr(), allocation);
    }

    #[test]
    fn native_caps_exclude_cuda_without_changing_supported_memory_or_formats() {
        gst::init().unwrap();
        let offered:gst::Caps="video/x-raw(memory:CUDAMemory),format=NV12,width=320,height=180; video/x-raw(memory:GLMemory,meta:GstVideoOverlayComposition),format=NV12,width=320,height=180,texture-target=2D; video/x-raw,format=I420,width=160,height=90".parse().unwrap();
        let expected:gst::Caps="video/x-raw(memory:GLMemory,meta:GstVideoOverlayComposition),format=NV12,width=320,height=180,texture-target=2D; video/x-raw,format=I420,width=160,height=90".parse().unwrap();
        let supported = native_memory_caps(&offered).unwrap();
        assert_eq!(supported, expected);
        assert!(native_memory_caps(&supported).is_none());
        assert!(native_memory_caps(&gst::Caps::new_any()).is_none());
        assert!(native_memory_caps(&gst::Caps::new_empty()).is_none());
    }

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
        publish_frame(
            &sample,
            &output,
            &AtomicU64::new(0),
            &mut FrameLayout::default(),
        )
        .unwrap();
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
