use gst::prelude::*;
use gstreamer as gst;
use gtk::prelude::*;
use jwm_video::Engine;
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone)]
struct Chunk {
    system_ns: u64,
    pcm: Vec<[f32; 2]>,
}
fn pump(engine: &Engine) {
    for _ in 0..8 {
        if !gtk::glib::MainContext::default().pending() {
            break;
        }
        gtk::glib::MainContext::default().iteration(false);
    }
    for event in engine.events() {
        event.expect("AV fixture must play");
    }
}
fn wait(engine: &Engine, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(12);
    while Instant::now() < end {
        pump(engine);
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("AV fixture timeout position {}", engine.position());
}
fn frame_id(engine: &Engine, window: &gtk::Window) -> Option<(u32, bool)> {
    let p = engine.paintable()?;
    if p.intrinsic_width() != 320 {
        return None;
    }
    let s = gtk::Snapshot::new();
    p.snapshot(&s, 320., 180.);
    let t = window.renderer()?.render_texture(
        &s.to_node()?,
        Some(&gtk::graphene::Rect::new(0., 0., 320., 180.)),
    );
    let mut b = vec![0; 320 * 180 * 4];
    t.download(&mut b, 320 * 4);
    let mut id = 0;
    for bit in 0..10 {
        let rgb = &b[(45 * 320 + 16 + bit * 32) * 4..][..3];
        if rgb.iter().all(|v| *v > 200) {
            id |= 1 << bit;
        } else if !rgb.iter().all(|v| *v < 40) {
            return None;
        }
    }
    let bottom = &b[(135 * 320 + 160) * 4..][..3];
    Some((id, bottom.iter().all(|value| *value > 200)))
}
fn fixture(root: &std::path::Path) -> std::path::PathBuf {
    let audio = root.join("sync.wav");
    let mut pcm = Vec::with_capacity(12 * 48000 * 4);
    for sample in 0..12 * 48000 {
        let time = sample as f64 / 48000.;
        let tone = (0.02 * 32767. * (std::f64::consts::TAU * 440. * time).sin()) as i16;
        let pulse = if (time % 0.5) < 0.01 && time >= 0.5 {
            (0.02 * 32767. * (std::f64::consts::TAU * 1600. * time).sin()) as i16
        } else {
            0
        };
        pcm.extend(tone.to_le_bytes());
        pcm.extend(pulse.to_le_bytes());
    }
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + pcm.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(48000u32.to_le_bytes());
    wav.extend((48000u32 * 4).to_le_bytes());
    wav.extend(4u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend((pcm.len() as u32).to_le_bytes());
    wav.extend(pcm);
    std::fs::write(&audio, wav).unwrap();
    let path = root.join("sync.mkv");
    let mut encoder = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            "320x180",
            "-framerate",
            "60",
            "-i",
            "pipe:0",
            "-i",
        ])
        .arg(&audio)
        .args([
            "-t",
            "12",
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-crf",
            "12",
            "-g",
            "60",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let input = encoder.stdin.as_mut().unwrap();
        for index in 0..720u32 {
            let mut frame = vec![0; 320 * 180 * 3];
            for y in 0..90 {
                for x in 0..320 {
                    let p = (y * 320 + x) * 3;
                    frame[p..p + 3].fill(if index & (1 << (x / 32)) != 0 { 255 } else { 0 });
                }
            }
            if index >= 30 && index % 30 < 3 {
                frame[90 * 320 * 3..].fill(255);
            }
            input.write_all(&frame).unwrap();
        }
    }
    drop(encoder.stdin.take());
    assert!(encoder.wait().unwrap().success());
    path
}
fn frequency(chunks: &[Chunk]) -> f64 {
    let pcm: Vec<f32> = chunks
        .iter()
        .flat_map(|c| c.pcm.iter().map(|sample| sample[0]))
        .collect();
    let crossings = pcm
        .windows(2)
        .filter(|pair| pair[0] <= 0. && pair[1] > 0.)
        .count();
    crossings as f64 / (pcm.len() as f64 / 48000.)
}

// Keep startup delays separate from late position queries that can
// briefly stop advancing while the sink clock continues to run.
fn clock_tail_summary(samples: &[(u64, f64)]) -> String {
    let Some(&(_, first)) = samples.first() else {
        return "no clock samples".into();
    };
    let (min, max) = samples.iter().fold((first, first), |(min, max), &(_, ms)| {
        (min.min(ms), max.max(ms))
    });
    let repeats = samples
        .windows(2)
        .filter(|pair| pair[0].0 == pair[1].0)
        .count();
    format!(
        "samples={}, position minus clock {min:.3}..{max:.3}ms, repeated positions={repeats}",
        samples.len()
    )
}

#[test]
fn clock_tail_reports_signed_bounds_and_consecutive_repeats() {
    assert_eq!(clock_tail_summary(&[]), "no clock samples");
    assert_eq!(
        clock_tail_summary(&[(0, -5.)]),
        "samples=1, position minus clock -5.000..-5.000ms, repeated positions=0"
    );
    assert_eq!(
        clock_tail_summary(&[(0, 2.), (0, -5.), (0, -10.), (1, 0.), (0, 1.)]),
        "samples=5, position minus clock -10.000..2.000ms, repeated positions=2"
    );
}

#[test]
#[ignore = "requires private PulseAudio ALSA sink and owned native display"]
fn measured_pitch_and_native_audio_video_clock_witness() {
    gtk::init().unwrap();
    gst::init().unwrap();
    let expected = std::env::var("JWM_VIDEO_EXPECT_DECODER").unwrap();
    gst::ElementFactory::find(&expected)
        .unwrap()
        .set_rank(gst::Rank::PRIMARY + 1000);
    let server = std::env::var("JWM_VIDEO_PULSE_SERVER").expect("owned audio server required");
    let device = std::env::var("JWM_VIDEO_PULSE_DEVICE").unwrap();
    let monitor = std::env::var("JWM_VIDEO_PULSE_MONITOR").unwrap();
    let root = std::env::temp_dir().join(format!("jwm-video-av-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let path = fixture(&root);
    let engine = Engine::new_native(false).unwrap();
    if std::env::var("JWM_VIDEO_PRESENTATION").as_deref() == Ok("system") {
        engine.use_system_memory_presentation().unwrap();
    }
    let sink = gst::ElementFactory::make("pulsesink")
        .property("server", &server)
        .property("device", &device)
        .property("buffer-time", 20_000i64)
        .property("latency-time", 5_000i64)
        .build()
        .unwrap();
    engine.set_audio_output(&sink).unwrap();
    if std::env::var_os("JWM_VIDEO_PITCH_BYPASS").is_some() {
        engine.set_pitch_preservation(false).unwrap();
    }
    let picture = gtk::Picture::for_paintable(&engine.paintable().unwrap());
    let window = gtk::Window::builder()
        .title("Owned AV clock and pitch witness")
        .default_width(320)
        .default_height(180)
        .child(&picture)
        .build();
    window.present();
    engine.open(&path).unwrap();
    wait(&engine, || {
        engine.is_playing() && engine.audio_clock_anchor().is_some()
    });
    let mut reports = Vec::new();
    for rate in [0.5, 1., 2.] {
        engine.pause().unwrap();
        wait(&engine, || engine.is_paused());
        engine.set_playback_speed(rate).unwrap();
        engine.seek(0.).unwrap();
        engine.play().unwrap();
        wait(&engine, || {
            engine.is_playing()
                && engine
                    .last_sink_frame()
                    .is_some_and(|sample| sample.rate == rate)
        });
        let capture = gst::Pipeline::new();
        let source = gst::ElementFactory::make("pulsesrc")
            .property("server", &server)
            .property("device", &monitor)
            .property("provide-clock", false)
            .property("buffer-time", 20_000i64)
            .property("latency-time", 5_000i64)
            .build()
            .unwrap();
        let convert = gst::ElementFactory::make("audioconvert").build().unwrap();
        let filter = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("format", "F32LE")
                    .field("channels", 2i32)
                    .field("rate", 48000i32)
                    .field("layout", "interleaved")
                    .build(),
            )
            .build()
            .unwrap();
        let chunks = Arc::new(Mutex::new(Vec::<Chunk>::new()));
        let received = chunks.clone();
        let capture_weak = capture.downgrade();
        let appsink = gstreamer_app::AppSink::builder()
            .sync(false)
            .max_buffers(4)
            .drop(true)
            .callbacks(
                gstreamer_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let b = sample.buffer().ok_or(gst::FlowError::Error)?;
                        let map = b.map_readable().map_err(|_| gst::FlowError::Error)?;
                        let pcm = map
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .map(|bytes| {
                                [
                                    f32::from_le_bytes(bytes[..4].try_into().unwrap()),
                                    f32::from_le_bytes(bytes[4..8].try_into().unwrap()),
                                ]
                            })
                            .collect();
                        let mut out = received.lock().unwrap();
                        if out.len() < 1000 {
                            out.push(Chunk {
                                system_ns: capture_weak
                                    .upgrade()
                                    .and_then(|capture| capture.base_time())
                                    .map_or(0, |base| base.nseconds())
                                    + b.pts().map_or(0, |pts| pts.nseconds()),
                                pcm,
                            });
                        }
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            )
            .build();
        capture
            .add_many([&source, &convert, &filter, appsink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([&source, &convert, &filter, appsink.upcast_ref()]).unwrap();
        capture.set_state(gst::State::Playing).unwrap();
        let warm = Instant::now();
        let mut stable = None;
        let mut longest_stable = Duration::ZERO;
        let mut clock_samples = 0;
        let mut startup_max_clock_error_ms = 0f64;
        let startup_window = Duration::from_secs(4);
        let tail_start = startup_window - Duration::from_millis(500);
        let mut tail = Vec::with_capacity(250);
        loop {
            let elapsed = warm.elapsed();
            if elapsed >= startup_window {
                break;
            }
            pump(&engine);
            if let Some(witness) = engine.av_clock_witness()
                && witness.clock_time_ns >= witness.base_time_ns
            {
                clock_samples += 1;
                let running = (witness.clock_time_ns - witness.base_time_ns) as f64 / 1e9;
                let offset = (witness.audio_position_ns as f64 / 1e9 / rate - running) * 1000.;
                let error = offset.abs();
                startup_max_clock_error_ms = startup_max_clock_error_ms.max(error);
                if error <= 5.
                    && running > 0.1
                    && witness.audio_position_ns as f64 / 1e9 > rate * 0.1
                {
                    let elapsed = stable.get_or_insert_with(Instant::now).elapsed();
                    longest_stable = longest_stable.max(elapsed);
                    if elapsed > Duration::from_millis(250) {
                        break;
                    }
                } else {
                    stable = None;
                }
                if elapsed >= tail_start {
                    tail.push((witness.audio_position_ns, offset));
                }
            } else {
                stable = None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let warmup_seconds = warm.elapsed().as_secs_f64();
        if stable.is_none_or(|since| since.elapsed() < Duration::from_millis(250)) {
            capture.set_state(gst::State::Null).unwrap();
            panic!(
                "native output clock did not settle at {rate}× after {warmup_seconds:.3}s \
                 ({clock_samples} samples), longest interval within 5ms {longest_stable:?}, \
                 peak startup error {startup_max_clock_error_ms:.3}ms, final 500ms ({})",
                clock_tail_summary(&tail),
            );
        }
        chunks.lock().unwrap().clear();
        let began = Instant::now();
        let mut witnesses = Vec::new();
        let mut skews = Vec::new();
        let mut last = Instant::now();
        while began.elapsed() < Duration::from_millis(2400) {
            pump(&engine);
            // At 2x the coded 60fps source advances every 8.33ms. Observe
            // actual GTK pixels frequently enough to bound each flash edge,
            // rather than letting a 16ms poll dominate the A/V uncertainty.
            if last.elapsed() > Duration::from_millis(2) {
                let observed_system_ns = gst::SystemClock::obtain().time().nseconds();
                if let (Some(w), Some((id, flash))) =
                    (engine.av_clock_witness(), frame_id(&engine, &window))
                {
                    let pixel_time = id as f64 / 60.;
                    let delta = (w.audio_position_ns as f64 / 1e9 - pixel_time) * 1000.;
                    skews.push(delta.abs());
                    witnesses.push(serde_json::json!({"observed_system_ns":observed_system_ns,"rendered_system_ns":gst::SystemClock::obtain().time().nseconds(),"flash":flash,"coded_video_frame":id,"coded_video_seconds":pixel_time,"audio_media_seconds":w.audio_position_ns as f64/1e9,"video_sink_seconds":w.video_stream_time_ns as f64/1e9,"skew_ms":delta,"audio_sink_factory":w.audio_sink,"audio_clock":w.audio_clock,"pipeline_clock":w.pipeline_clock,"audio_clock_selected":w.audio_clock_selected,"clock_ns":w.clock_time_ns,"base_time_ns":w.base_time_ns}));
                }
                last = Instant::now();
            }
            std::thread::sleep(Duration::from_micros(250));
        }
        let recorded = chunks.lock().unwrap().clone();
        capture.set_state(gst::State::Null).unwrap();
        assert!(
            witnesses.len() >= 2,
            "cannot measure A/V rate at {rate}× with {} paired clock and video marker observations, \
             {} decoded frames, {} monitor chunks, {}",
            witnesses.len(),
            engine.decoded_frames(),
            recorded.len(),
            engine.presentation_description(),
        );
        let hz = frequency(&recorded);
        let samples: usize = recorded.iter().map(|chunk| chunk.pcm.len()).sum();
        let mut pulses = Vec::new();
        let mut last_pulse = 0.;
        let first = &witnesses[0];
        let last = witnesses.last().unwrap();
        let running =
            |w: &serde_json::Value| w["observed_system_ns"].as_u64().unwrap() as f64 / 1e9;
        let observed_rate = (last["audio_media_seconds"].as_f64().unwrap()
            - first["audio_media_seconds"].as_f64().unwrap())
            / (running(last) - running(first));
        let mut pulse_phase_errors = Vec::new();
        let mut content_witnesses = Vec::new();
        for chunk in &recorded {
            for (index, sample) in chunk.pcm.iter().enumerate() {
                if sample[1].abs() > 0.005 {
                    let moment = chunk.system_ns as f64 / 1e9 + index as f64 / 48000.;
                    let closest = witnesses
                        .iter()
                        .min_by(|a, b| {
                            (running(a) - moment)
                                .abs()
                                .total_cmp(&(running(b) - moment).abs())
                        })
                        .unwrap();
                    let media = closest["audio_media_seconds"].as_f64().unwrap()
                        + (moment - running(closest)) * observed_rate;
                    if media - last_pulse > 0.1 {
                        pulses.push(media);
                        last_pulse = media;
                        pulse_phase_errors
                            .push((media - (media / 0.5).round() * 0.5) * 1000. / observed_rate);

                        let target = (media / 0.5).round() as u64 * 30;
                        let before = witnesses
                            .iter()
                            .rev()
                            .find(|w| w["coded_video_frame"].as_u64().unwrap() < target);
                        let after = witnesses
                            .iter()
                            .find(|w| w["coded_video_frame"].as_u64().unwrap() >= target);
                        if let (Some(before), Some(after)) = (before, after) {
                            let lower = (before["observed_system_ns"].as_u64().unwrap() as f64
                                / 1e9
                                - moment)
                                * 1000.;
                            let upper = (after["rendered_system_ns"].as_u64().unwrap() as f64
                                / 1e9
                                - moment)
                                * 1000.;
                            content_witnesses.push(serde_json::json!({"pulse_frame":target,"audio_monitor_system_seconds":moment,"before_video_frame":before["coded_video_frame"],"after_video_frame":after["coded_video_frame"],"flash_verified":after["flash"],"render_minus_audio_interval_ms":[lower,upper],"observation_interval_ms":upper-lower,"absolute_bound_ms":lower.abs().max(upper.abs())}));
                        }
                    }
                }
            }
        }
        skews.sort_by(f64::total_cmp);
        let p95 = skews
            .get((skews.len() * 95).div_ceil(100).saturating_sub(1))
            .copied();
        let right_peak = recorded
            .iter()
            .flat_map(|chunk| chunk.pcm.iter().map(|sample| sample[1].abs()))
            .fold(0f32, f32::max);
        let now = engine.av_clock_witness().unwrap();
        reports.push(serde_json::json!({"rate":rate,"processed_hz":hz,"warmup_seconds":warmup_seconds,"startup_clock_position_error_max_ms":startup_max_clock_error_ms,"right_peak":right_peak,"monitor_first_system_ns":recorded.first().map(|chunk|chunk.system_ns),"monitor_last_system_ns":recorded.last().map(|chunk|chunk.system_ns),"running_now_ns":now.clock_time_ns.saturating_sub(now.base_time_ns),"observed_audio_rate":observed_rate,"pulse_wall_phase_errors_ms":pulse_phase_errors,"content_witnesses":content_witnesses,"recorded_samples":samples,"av_source_time_skew_p95_ms":p95,"av_source_time_skew_max_ms":skews.last(),"av_clock_wall_skew_max_ms":skews.last().map(|value|value/rate),"pulse_media_times":pulses,"witnesses":witnesses}));
        println!(
            "RATE={rate} HZ={hz} SKEW_P95={p95:?} MAX={:?}",
            skews.last()
        );
    }
    // The owning harness verifies the backend. A sink monitor by itself
    // does not establish that a physical ALSA device was opened.
    let report = serde_json::json!({"pitch_filter":engine.pitch_filter(),"decoder":engine.capabilities().active_video_decoders,"sink_caps":engine.native_caps().map(|caps|caps.to_string()),"rates":reports,"physical_display_verified":false,"physical_acoustic_sync_verified":false,"audio_output":"owned PulseAudio sink monitor after sink-rate handling"});
    if let Some(path) = std::env::var_os("JWM_VIDEO_AV_REPORT") {
        std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    println!(
        "AV_REPORT {}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    for rate in report["rates"].as_array().unwrap() {
        assert!(
            (rate["processed_hz"].as_f64().unwrap()
                - if std::env::var_os("JWM_VIDEO_PITCH_BYPASS").is_some() {
                    440. * rate["rate"].as_f64().unwrap()
                } else {
                    440.
                })
            .abs()
                < 3.,
            "post-sink PCM frequency does not match the pitch calibration target"
        );
        assert!(
            rate["recorded_samples"].as_u64().unwrap() >= 48000,
            "must measure at least one second of post-sink PCM"
        );
        assert!(
            rate["observed_audio_rate"]
                .as_f64()
                .is_some_and(|observed| (observed - rate["rate"].as_f64().unwrap()).abs() < 0.02),
            "native audio clock must advance at the measured media rate"
        );
        assert!(
            rate["av_clock_wall_skew_max_ms"].as_f64().unwrap() <= 40.,
            "steady native sink clock/GSK frame skew exceeds40ms"
        );
        assert!(rate["witnesses"].as_array().unwrap().len() > 50);
        let content = rate["content_witnesses"].as_array().unwrap();
        assert!(
            content.len() >= 2,
            "must observe multiple real audio pulse / video frame marker pairs"
        );
        assert!(
            content
                .iter()
                .all(|witness| witness["flash_verified"] == true),
            "pulse pairing must include actual rendered flash pixels"
        );
        assert!(
            content
                .iter()
                .all(|witness| witness["absolute_bound_ms"].as_f64().unwrap() <= 40.),
            "native rendered/audio-monitor alignment exceeds40ms"
        );

        assert!(
            rate["witnesses"]
                .as_array()
                .unwrap()
                .iter()
                .all(|w| w["audio_clock_selected"] == true
                    && w["audio_sink_factory"] == "pulsesink"
                    && w["audio_clock"] == "GstPulseSinkClock"),
            "witness must use the actual native PulseAudio sink clock"
        );
    }
    window.close();
    drop(engine);
    std::fs::remove_dir_all(root).unwrap();
}
