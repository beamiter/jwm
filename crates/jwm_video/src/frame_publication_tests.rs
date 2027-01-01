//! Owned native GStreamer samples and an exact copy of the previous publisher.
//! The benchmark times only the mapped-frame publisher, not decoder, GTK or display.
use super::*;

struct StopPipeline<'a>(&'a gst::Pipeline);
impl Drop for StopPipeline<'_> {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn publish_before(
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

fn fixture(description: &str, path: Option<&Path>, count: usize) -> Vec<gst::Sample> {
    let pipeline = gst::parse::launch(description)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    if let Some(path) = path {
        pipeline
            .by_name("source")
            .unwrap()
            .set_property("location", path.to_str().unwrap());
    }
    let _stop = StopPipeline(&pipeline);
    let sink = pipeline
        .by_name("sink")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let result = (0..count)
        .map(|_| {
            sink.try_pull_sample(gst::ClockTime::from_seconds(5))
                .expect("owned fixture decoded sample")
        })
        .collect::<Vec<_>>();
    pipeline.set_state(gst::State::Null).unwrap();
    result
}
fn pixels(frame: &Frame) -> (i32, i32, usize, &[u8]) {
    (
        frame.width,
        frame.height,
        frame.stride,
        frame.pixels.as_ref(),
    )
}
fn validate(samples: &[gst::Sample]) {
    let old = Mutex::new(None);
    let new = Mutex::new(None);
    let old_count = AtomicU64::new(0);
    let new_count = AtomicU64::new(0);
    let mut layout = FrameLayout::default();
    for sample in samples {
        publish_before(sample, &old, &old_count).unwrap();
        publish_frame(sample, &new, &new_count, &mut layout).unwrap();
        assert!(gst::CapsRef::ptr_eq(
            &layout.0.as_ref().unwrap().0,
            sample.caps().unwrap()
        ));
        let (a, b) = (old.lock().unwrap(), new.lock().unwrap());
        let (a, b) = (a.as_ref().unwrap(), b.as_ref().unwrap());
        assert_eq!(pixels(a), pixels(b));
        if sample.buffer().unwrap().n_memory() == 1 {
            assert_eq!(a.pixels.as_ref().as_ptr(), b.pixels.as_ref().as_ptr());
        }
    }
    assert_eq!(old_count.load(Ordering::Relaxed), samples.len() as u64);
    assert_eq!(new_count.load(Ordering::Relaxed), samples.len() as u64);
}
fn synthetic(caps: &gst::Caps, stride: Option<i32>) -> gst::Sample {
    let info = gst_video::VideoInfo::from_caps(caps).unwrap();
    let stride = stride.unwrap_or(info.stride()[0]);
    let size = (stride as usize) * (info.height() as usize);
    let data = (0..size).map(|i| i as u8).collect::<Vec<_>>();
    let mut buffer = gst::Buffer::from_mut_slice(data);
    gst_video::VideoMeta::add_full(
        buffer.get_mut().unwrap(),
        gst_video::VideoFrameFlags::empty(),
        gst_video::VideoFormat::Rgba,
        info.width(),
        info.height(),
        &[0],
        &[stride],
    )
    .unwrap();
    gst::Sample::builder().buffer(&buffer).caps(caps).build()
}
#[test]
fn frame_layout_exact_caps_and_publication_callbacks() {
    gst::init().unwrap();
    let caps = gst_video::VideoInfo::builder(gst_video::VideoFormat::Rgba, 2, 2)
        .build()
        .unwrap()
        .to_caps()
        .unwrap();
    let a = synthetic(&caps, None);
    let b = synthetic(&caps, Some(12));
    let new_caps = caps.copy();
    let c = synthetic(&new_caps, Some(16));
    let mut changed = caps.clone();
    changed.make_mut().set("width", 4i32);
    let d = synthetic(&changed, None);
    assert!(!gst::CapsRef::ptr_eq(&caps, &changed));
    assert!(!gst::CapsRef::ptr_eq(&caps, &new_caps));
    assert_eq!(caps, new_caps);
    validate(&[a.clone(), b, c, d, a.clone()]);
    let baseline = Mutex::new(None);
    let output = Mutex::new(None);
    let frames1 = AtomicU64::new(0);
    let frames2 = AtomicU64::new(0);
    let mut layout = FrameLayout::default();
    let valid = [
        a.clone(),
        gst::Sample::builder()
            .buffer(&gst::Buffer::with_size(1).unwrap())
            .caps(&caps)
            .build(),
        gst::Sample::builder()
            .buffer(&gst::Buffer::with_size(16).unwrap())
            .build(),
        gst::Sample::builder()
            .caps(
                &"audio/x-raw,format=S16LE,rate=48000,channels=2"
                    .parse::<gst::Caps>()
                    .unwrap(),
            )
            .build(),
        a,
    ];
    for (idx, sample) in valid.iter().enumerate() {
        let old = publish_before(sample, &baseline, &frames1);
        let new = publish_frame(sample, &output, &frames2, &mut layout);
        assert_eq!(old, new);
        assert_eq!(old.is_ok(), idx == 0 || idx == 4);
        if matches!(idx, 2 | 3) {
            assert!(
                layout.0.is_none(),
                "invalid/missing caps must retire cached layout"
            );
        }
        let baseline_frame = baseline.lock().unwrap();
        let current_frame = output.lock().unwrap();
        assert_eq!(
            pixels(baseline_frame.as_ref().unwrap()),
            pixels(current_frame.as_ref().unwrap())
        );
        assert_eq!(
            frames1.load(Ordering::Relaxed),
            frames2.load(Ordering::Relaxed)
        );
    }
    // Use the exact callback constructor installed in Engine::new.
    let frame = Arc::new(Mutex::new(None));
    let decoded_frames = Arc::new(AtomicU64::new(0));
    let callbacks = mapped_frame_callbacks(&frame, &decoded_frames);
    let description = "videotestsrc num-buffers=12 pattern=red ! video/x-raw,format=RGBA,width=160,height=90,framerate=30/1 ! appsink name=sink sync=false max-buffers=1 drop=true";
    let pipeline = gst::parse::launch(description)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let _stop = StopPipeline(&pipeline);
    let sink = pipeline
        .by_name("sink")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    sink.set_callbacks(callbacks);
    pipeline.set_state(gst::State::Playing).unwrap();
    let msg = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(10),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .unwrap();
    assert_eq!(msg.type_(), gst::MessageType::Eos);
    pipeline.set_state(gst::State::Null).unwrap();
    assert_eq!(decoded_frames.load(Ordering::Relaxed), 13);
    let expected = fixture("videotestsrc num-buffers=1 pattern=red ! video/x-raw,format=RGBA,width=160,height=90,framerate=30/1 ! appsink name=sink sync=false", None, 1).pop().unwrap();
    let reference = Mutex::new(None);
    publish_before(&expected, &reference, &AtomicU64::new(0)).unwrap();
    assert_eq!(
        pixels(frame.lock().unwrap().as_ref().unwrap()),
        pixels(reference.lock().unwrap().as_ref().unwrap())
    );
    println!("VIDEO_FRAME_LAYOUT_CONTROLS exact_caps=1 cow=1 padded=1 invalid=3 callbacks=13");
}
fn cpu_us() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the current-thread clock writes only this live timespec.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) },
        0
    );
    ts.tv_sec as f64 * 1e6 + ts.tv_nsec as f64 / 1e3
}
fn benchmark(name: &str, samples: &[gst::Sample], changing: bool) {
    validate(samples);
    let mut layout = FrameLayout::default();
    let before = Mutex::new(None);
    let after = Mutex::new(None);
    let before_count = AtomicU64::new(0);
    let after_count = AtomicU64::new(0);
    let first = samples[0].caps().unwrap();
    let matches = samples
        .iter()
        .filter(|s| gst::CapsRef::ptr_eq(first, s.caps().unwrap()))
        .count();
    assert!(
        changing || matches == samples.len(),
        "stable caps fixture not admitted"
    );
    println!(
        "VIDEO_FRAME_LAYOUT_FIXTURE {name},samples={},same_first={matches},size={}",
        samples.len(),
        samples[0].buffer().unwrap().size()
    );
    let witnesses = samples
        .iter()
        .map(|s| {
            publish_before(s, &before, &before_count).unwrap();
            let v = before.lock().unwrap();
            let f = v.as_ref().unwrap();
            (
                f.width,
                f.height,
                f.stride,
                f.pixels.as_ref().len(),
                f.pixels.as_ref()[0],
                f.pixels.as_ref()[f.pixels.as_ref().len() - 1],
            )
        })
        .collect::<Vec<_>>();
    let samples_per_run = 512;
    let before_start = before_count.load(Ordering::Relaxed);
    let after_start = after_count.load(Ordering::Relaxed);
    for pair in 0..40 {
        let aa = pair % 4 == 3;
        let arms = if aa {
            [false, false]
        } else {
            [pair % 2 != 0, pair % 2 == 0]
        };
        for (slot, proposed) in arms.into_iter().enumerate() {
            let start = Instant::now();
            let cpu = cpu_us();
            for i in 0..samples_per_run {
                let idx = i % samples.len();
                let sample = std::hint::black_box(&samples[idx]);
                let output = if proposed {
                    publish_frame(sample, &after, &after_count, &mut layout).unwrap();
                    &after
                } else {
                    publish_before(sample, &before, &before_count).unwrap();
                    &before
                };
                let lock = output.lock().unwrap();
                let f = lock.as_ref().unwrap();
                let bytes = f.pixels.as_ref();
                assert_eq!(
                    (
                        f.width,
                        f.height,
                        f.stride,
                        bytes.len(),
                        bytes[0],
                        bytes[bytes.len() - 1]
                    ),
                    witnesses[idx]
                );
                std::hint::black_box(f);
            }
            let elapsed = (start.elapsed().as_secs_f64() * 1e6) / (samples_per_run as f64);
            let cpu = (cpu_us() - cpu) / (samples_per_run as f64);
            println!(
                "VIDEO_FRAME_LAYOUT_PAIR {name},{pair},{aa},{slot},{proposed},{elapsed:.6},{cpu:.6}"
            );
        }
    }
    assert_eq!(
        before_count.load(Ordering::Relaxed) - before_start,
        50 * samples_per_run as u64
    );
    assert_eq!(
        after_count.load(Ordering::Relaxed) - after_start,
        30 * samples_per_run as u64
    );
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("jwm-video-frame-layout-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[test]
#[ignore = "paired real GStreamer decoded and raw-frame publication benchmark"]
fn benchmark_exact_mapped_frame_publication() {
    gst::init().unwrap();
    let owned = Fixture::new();
    let mut fixtures = Vec::new();
    for (codec, encoder) in [("vp8", "libvpx"), ("vp9", "libvpx-vp9")] {
        let path = owned.0.join(format!("{codec}.webm"));
        assert!(
            std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=1280x720:rate=25",
                    "-t",
                    "1",
                    "-c:v",
                    encoder,
                    "-g",
                    "25",
                    "-deadline",
                    "realtime",
                    "-cpu-used",
                    "8",
                    "-threads",
                    "2",
                    "-b:v",
                    "2M",
                    "-an"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let desc = format!(
            "filesrc name=source ! matroskademux ! {codec}dec ! videoconvert ! video/x-raw,format=RGBA ! appsink name=sink sync=false"
        );
        fixtures.push((
            format!("decoded-{codec}-720"),
            fixture(&desc, Some(&path), 4),
        ));
    }
    for (width, height) in [(160, 90), (3840, 2160)] {
        let desc = format!(
            "videotestsrc num-buffers=4 pattern=smpte ! video/x-raw,format=RGBA,width={width},height={height},framerate=60/1 ! appsink name=sink sync=false"
        );
        fixtures.push((format!("raw-{width}x{height}"), fixture(&desc, None, 4)));
    }
    for (name, samples) in &fixtures {
        benchmark(name, samples, false);
    }
    let mixed = fixtures
        .iter()
        .flat_map(|(_, samples)| samples.clone())
        .collect::<Vec<_>>();
    benchmark("changing-caps", &mixed, true);
    let alternating = (0..4)
        .flat_map(|i| fixtures.iter().map(move |(_, samples)| samples[i].clone()))
        .collect::<Vec<_>>();
    // Each adjacent sample in this lane has a distinct caps object.
    for pair in alternating.windows(2) {
        assert!(!gst::CapsRef::ptr_eq(
            pair[0].caps().unwrap(),
            pair[1].caps().unwrap()
        ));
    }
    benchmark("alternating-caps", &alternating, true);
}
