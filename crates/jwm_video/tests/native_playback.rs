use gtk::prelude::*;
use jwm_video::Engine;
use std::process::Command;
use std::time::{Duration, Instant};

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        while gtk::glib::MainContext::default().pending() {
            gtk::glib::MainContext::default().iteration(false);
        }
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("native playback did not reach the expected state");
}

fn until_eos(engine: &Engine) {
    until(|| {
        let events = engine.events();
        assert!(
            events.iter().all(Result::is_ok),
            "playback failed: {events:?}"
        );
        !events.is_empty()
    });
}

fn check_transport_during_resume(state: &std::path::Path) {
    use jwm_video::resume::ResumeStore;
    let saved = ResumeStore::open(state)
        .unwrap()
        .load(None)
        .unwrap()
        .unwrap();
    assert!(saved.paused && (saved.position - 1.1).abs() < 0.1);
    let scratch = state.join("during-resume");
    let open = || {
        ResumeStore::open(&scratch).unwrap().save(&saved).unwrap();
        let engine = Engine::new(true).unwrap();
        engine.set_software_decoding(true).unwrap();
        engine.enable_resume(&scratch).unwrap();
        engine.resume_last().unwrap();
        // Leave AsyncDone for the next UI tick. The source is already
        // visible to controls before its saved position is restored.
        until(|| engine.is_paused() && engine.decoded_frames() > 0);
        assert!(engine.resuming());
        engine
    };
    let drain = |engine: &Engine| {
        for result in engine.events() {
            result.expect("early transport should not disrupt resume");
        }
        !engine.resuming()
    };
    let engine = open();
    engine.play().unwrap();
    until(|| drain(&engine) && engine.is_playing() && engine.position() >= 1.);
    engine.checkpoint().unwrap();
    let current = engine.playback_history().unwrap().remove(0);
    assert!(!current.paused && current.position >= 1.);
    engine.seek(2.6).unwrap();
    until_eos(&engine);
    engine.checkpoint().unwrap();
    let finished = engine.playback_history().unwrap().remove(0);
    assert!(finished.paused && finished.position == 0.);
    engine.shutdown().unwrap();

    let engine = open();
    let source = engine.source_generation().unwrap();
    engine.seek(2.).unwrap();
    engine.seek_for_source(source, 0.4).unwrap();
    assert!(engine.seek(f64::NAN).is_err());
    engine.set_playback_speed(1.5).unwrap();
    engine.play().unwrap();
    assert!(engine.playback_requested());
    engine.toggle_playback().unwrap();
    assert!(!engine.playback_requested());
    engine.toggle_playback().unwrap();
    assert!(engine.playback_requested());
    engine.pause().unwrap();
    assert!(!engine.playback_requested());
    until(|| drain(&engine) && engine.is_paused() && (engine.position() - 0.4).abs() < 0.1);
    engine.checkpoint().unwrap();
    let current = engine.playback_history().unwrap().remove(0);
    assert!(current.paused && (current.position - 0.4).abs() < 0.1);
    assert_eq!(current.speed, 1.5);
    let mut confirmed = current.position;
    for (index, target) in [2.1, 0.7, 1.9, 0., 1.3].into_iter().enumerate() {
        let frames = engine.decoded_frames();
        engine.seek(target).unwrap();
        // An immediate close or periodic save may run before the new
        // preroll arrives. Only the previous or the new position is valid.
        if index % 2 == 0 {
            engine.checkpoint().unwrap();
        } else {
            engine.checkpoint_if_changed().unwrap();
        }
        let interim = engine.playback_history().unwrap().remove(0);
        assert!(
            (interim.position - confirmed).abs() < 0.1 || (interim.position - target).abs() < 0.1,
            "seek {confirmed} -> {target} saved {}",
            interim.position
        );
        until(|| {
            drain(&engine)
                && engine.is_paused()
                && engine.decoded_frames() > frames
                && engine
                    .observed_position()
                    .is_some_and(|p| (p - target).abs() < 0.1)
        });
        engine.checkpoint_if_changed().unwrap();
        let saved = engine.playback_history().unwrap().remove(0);
        assert!(saved.paused && (saved.position - target).abs() < 0.1);
        confirmed = saved.position;
    }
    engine.stop().unwrap();
    let stopped = engine.playback_history().unwrap().remove(0);
    assert!(stopped.paused && stopped.position == 0.);
    engine.shutdown().unwrap();

    let engine = open();
    let previous = engine.source_generation().unwrap();
    engine.seek(2.).unwrap();
    engine.enqueue(std::slice::from_ref(&saved.path)).unwrap();
    assert!(engine.play_next().unwrap());
    assert_ne!(engine.source_generation(), Some(previous));
    assert!(engine.seek_for_source(previous, 2.5).is_err());
    until(|| drain(&engine) && engine.is_playing() && engine.decoded_frames() > 0);
    assert!(
        engine.position() < 0.7,
        "a new queue occurrence starts fresh"
    );
    engine.shutdown().unwrap();
    println!("RESTORE_TRANSPORT saved playback, newer paused seek and duplicate queue handover");
}

#[test]
#[ignore = "requires X11/Wayland, ffmpeg, GStreamer H.264/AAC plugins"]
fn video_frames_pause_seek_eos_and_bad_file() {
    gtk::init().unwrap();
    let path = std::env::temp_dir().join(format!("jwm-video-native-{}.mp4", std::process::id()));
    let generated = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x90:rate=15",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(generated.success());
    let engine = Engine::new(true).unwrap();
    let picture = gtk::Picture::new();
    let window = gtk::Window::builder()
        .title("JWM Video native acceptance")
        .default_width(320)
        .default_height(180)
        .child(&picture)
        .build();
    window.present();
    engine.open(&path).unwrap();
    until(|| engine.decoded_frames() >= 3 && engine.duration() > 2.);
    let texture = engine
        .texture()
        .expect("decoded frame must become GTK texture");
    assert_eq!((texture.width(), texture.height()), (160, 90));
    picture.set_paintable(Some(&texture));
    engine.pause().unwrap();
    until(|| engine.is_paused());
    let paused = engine.position();
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        (engine.position() - paused).abs() < 0.05,
        "pause stops the playback clock"
    );
    assert!(engine.seek(f64::NAN).is_err());
    engine.seek(1.5).unwrap();
    until(|| (engine.position() - 1.5).abs() < 0.15);
    engine.play().unwrap();
    until_eos(&engine);
    assert!(engine.decoded_frames() >= 10);
    // GTK pauses a finished video before the next Play command.
    engine.pause().unwrap();
    until(|| engine.is_paused());
    engine.play().unwrap();
    until(|| {
        assert!(
            engine.events().is_empty(),
            "replay received the previous EOS"
        );
        (0.15..0.7).contains(&engine.position()) && engine.is_playing()
    });
    let subtitle = path.with_extension("srt");
    std::fs::write(
        &subtitle,
        b"1\n00:00:00,000 --> 00:00:02,800\nJWM native subtitle\n\n",
    )
    .unwrap();
    let multi = path.with_extension("mkv");
    let muxed = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(&path)
        .args(["-f", "lavfi", "-i", "sine=frequency=880", "-i"])
        .arg(&subtitle)
        .args([
            "-t",
            "3",
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-map",
            "1:a",
            "-map",
            "2:s",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-c:s",
            "srt",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=fra",
        ])
        .arg(&multi)
        .status()
        .unwrap();
    assert!(muxed.success());
    engine.open(&multi).unwrap();
    until(|| engine.audio_tracks().len() == 2 && engine.subtitle_tracks().len() == 1);
    engine.pause().unwrap();
    until(|| engine.is_paused());
    engine.select_audio(1).unwrap();
    assert_eq!(engine.selected_audio(), 1);
    assert!(engine.audio_tracks()[1].contains("fr"));
    // The timer's reusable vectors must replace stale rows, preserve the
    // same live tag text, and keep storage on unchanged refreshes.
    let mut refreshed_audio = vec!["old audio".to_owned(); 5];
    let mut refreshed_subtitles = vec!["old caption".to_owned(); 5];
    engine.audio_tracks_into(&mut refreshed_audio);
    engine.subtitle_tracks_into(&mut refreshed_subtitles);
    assert_eq!(refreshed_audio, engine.audio_tracks());
    assert_eq!(refreshed_subtitles, engine.subtitle_tracks());
    assert_eq!(refreshed_audio.len(), 2);
    assert_eq!(refreshed_subtitles.len(), 1);
    let audio_storage: Vec<_> = refreshed_audio
        .iter()
        .map(|label| label.as_str().as_ptr())
        .collect();
    let subtitle_storage: Vec<_> = refreshed_subtitles
        .iter()
        .map(|label| label.as_str().as_ptr())
        .collect();
    for _ in 0..32 {
        engine.audio_tracks_into(&mut refreshed_audio);
        engine.subtitle_tracks_into(&mut refreshed_subtitles);
        assert_eq!(refreshed_audio, engine.audio_tracks());
        assert_eq!(refreshed_subtitles, engine.subtitle_tracks());
        assert!(
            refreshed_audio
                .iter()
                .map(|label| label.as_str().as_ptr())
                .eq(audio_storage.iter().copied())
        );
        assert!(
            refreshed_subtitles
                .iter()
                .map(|label| label.as_str().as_ptr())
                .eq(subtitle_storage.iter().copied())
        );
    }
    eprintln!("VIDEO_TRACK_REFRESH 32 live tagged snapshots retain labels and allocations");
    assert!(engine.select_audio(2).is_err());
    engine.select_subtitle(None).unwrap();
    assert_eq!(engine.selected_subtitle(), None);
    engine.select_subtitle(Some(0)).unwrap();
    assert_eq!(engine.selected_subtitle(), Some(0));
    assert!(engine.select_subtitle(Some(1)).is_err());
    engine.seek(0.8).unwrap();
    until(|| (engine.position() - 0.8).abs() < 0.1 && engine.is_paused());
    let saved_position = engine.position();
    engine.load_subtitle(&subtitle).unwrap();
    until(|| {
        for event in engine.events() {
            event.expect("external subtitle must load");
        }
        !engine.subtitles_loading()
            && engine.external_subtitle_uri().is_some()
            && !engine.subtitle_tracks().is_empty()
            && engine.is_paused()
            && (engine.position() - saved_position).abs() < 0.15
    });
    assert_eq!(
        engine.selected_audio(),
        1,
        "external subtitles preserve audio selection"
    );
    engine.audio_tracks_into(&mut refreshed_audio);
    engine.subtitle_tracks_into(&mut refreshed_subtitles);
    assert_eq!(refreshed_audio, engine.audio_tracks());
    assert_eq!(refreshed_subtitles, engine.subtitle_tracks());
    assert!(!refreshed_subtitles.is_empty());
    let capture = |enabled: bool| {
        engine.select_subtitle(enabled.then_some(0)).unwrap();
        let _ = engine.texture();
        engine.seek(1.).unwrap();
        let mut pixels = None;
        until(|| {
            for event in engine.events() {
                event.expect("subtitle rendering must complete");
            }
            if let Some(texture) = engine.texture() {
                let stride = texture.width() as usize * 4;
                let mut data = vec![0; stride * texture.height() as usize];
                texture.download(&mut data, stride);
                pixels = Some(data);
            }
            pixels.is_some() && (engine.position() - 1.).abs() < 0.15
        });
        pixels.unwrap()
    };
    let plain = capture(false);
    assert!(
        plain == capture(false),
        "same-position frames must be deterministic"
    );
    let captioned = capture(true);
    assert!(
        plain != captioned,
        "external subtitles must change decoded display pixels"
    );
    engine.seek(1.).unwrap();
    until(|| {
        for event in engine.events() {
            event.expect("subtitle seek must complete");
        }
        (engine.position() - 1.).abs() < 0.15 && engine.texture().is_some()
    });
    engine.play().unwrap();
    until(|| engine.is_playing());
    let playing_position = engine.position();
    engine.load_subtitle(&subtitle).unwrap();
    until(|| {
        for event in engine.events() {
            event.expect("playing subtitle reload must complete");
        }
        !engine.subtitles_loading()
            && engine.is_playing()
            && engine.position() >= playing_position - 0.15
    });
    assert_eq!(engine.selected_audio(), 1);
    engine.load_subtitle(&subtitle).unwrap();
    until(|| engine.is_paused());
    assert!(engine.subtitles_loading());
    engine.seek(0.4).unwrap();
    engine.pause().unwrap();
    until(|| {
        for event in engine.events() {
            event.expect("newer seek during subtitle reload");
        }
        !engine.subtitles_loading() && engine.is_paused() && (engine.position() - 0.4).abs() < 0.1
    });
    assert_eq!(engine.selected_audio(), 1);
    let invalid_subtitle = path.with_extension("bad.srt");
    std::fs::write(&invalid_subtitle, b"invalid subtitles").unwrap();
    engine.load_subtitle(&invalid_subtitle).unwrap();
    let mut subtitle_error = false;
    until(|| {
        subtitle_error |= engine.events().into_iter().any(|event| event.is_err());
        subtitle_error
    });
    std::fs::remove_file(invalid_subtitle).unwrap();
    std::fs::remove_file(multi).unwrap();
    std::fs::remove_file(subtitle).unwrap();
    // Separate engine lifetimes exercise the same store-backed entry used
    // by GTK, including namespace replacement while an FD is pinned.
    let state = std::env::temp_dir().join(format!("jwm-video-resume-{}", std::process::id()));
    let first = Engine::new(true).unwrap();
    first.enable_resume(&state).unwrap();
    first.set_software_decoding(true).unwrap();
    first.open(&path).unwrap();
    until(|| first.decoded_frames() >= 2);
    // Reuse the same allocations for another source with fewer tracks.
    until(|| first.audio_tracks().len() == 1 && first.subtitle_tracks().is_empty());
    first.audio_tracks_into(&mut refreshed_audio);
    first.subtitle_tracks_into(&mut refreshed_subtitles);
    assert_eq!(refreshed_audio, first.audio_tracks());
    assert_eq!(refreshed_audio.len(), 1);
    assert!(refreshed_subtitles.is_empty());
    first.pause().unwrap();
    until(|| first.is_paused());
    first.seek(1.1).unwrap();
    until(|| first.is_paused() && (first.position() - 1.1).abs() < 0.1);
    first.checkpoint().unwrap();
    let capabilities = first.capabilities();
    assert!(capabilities.software_only);
    assert!(!capabilities.active_video_decoders.is_empty());
    assert!(
        capabilities
            .negotiated_video_caps
            .as_ref()
            .is_some_and(|caps| caps.contains("RGBA"))
    );
    assert!(
        capabilities
            .active_video_decoders
            .iter()
            .all(|(_, class)| !class.contains("Hardware"))
    );
    drop(first);
    check_transport_during_resume(&state);
    let subprocess = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "resume_subprocess_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("JWM_VIDEO_RESUME_STATE", &state)
        .status()
        .unwrap();
    assert!(
        subprocess.success(),
        "saved position must resume in a separate process"
    );
    let reopened = Engine::new(true).unwrap();
    reopened.enable_resume(&state).unwrap();
    reopened.resume_last().unwrap();
    until(|| {
        for event in reopened.events() {
            event.expect("same-version resume must work");
        }
        !reopened.resuming() && reopened.is_paused() && (reopened.position() - 1.1).abs() < 0.1
    });
    assert!(reopened.texture().is_some());
    reopened.play().unwrap();
    until(|| reopened.is_playing() && reopened.position() >= 1.2);
    let playing_resume = reopened.position();
    reopened.checkpoint().unwrap();
    let subprocess = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "resume_subprocess_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("JWM_VIDEO_RESUME_STATE", &state)
        .env("JWM_VIDEO_RESUME_PLAYING", "1")
        .env("JWM_VIDEO_RESUME_POSITION", playing_resume.to_string())
        .status()
        .unwrap();
    assert!(
        subprocess.success(),
        "playing state must resume in a separate process"
    );
    reopened.pause().unwrap();
    until(|| reopened.is_paused());
    reopened.checkpoint_if_changed().unwrap();
    let replacement = path.with_extension("replacement.mp4");
    std::fs::write(&replacement, b"replacement is not the selected video").unwrap();
    std::fs::rename(replacement, &path).unwrap();
    assert!(reopened.checkpoint().is_err());
    assert!(reopened.checkpoint_if_changed().is_err());
    let before = reopened.decoded_frames();
    reopened.seek(1.8).unwrap();
    until(|| reopened.decoded_frames() > before && (reopened.position() - 1.8).abs() < 0.1);
    assert!(
        reopened.texture().is_some(),
        "decoder must retain its originally opened inode"
    );
    let rejected = Engine::new(true).unwrap();
    rejected.enable_resume(&state).unwrap();
    assert!(
        rejected.resume_last().is_err(),
        "last-video action refuses replacements"
    );
    drop(reopened);
    drop(rejected);
    // The previous fixture still exists inside the first engine's pinned FD;
    // generate another valid local file to verify explicit fresh opening.
    let generated = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=blue:size=160x90:rate=15",
            "-t",
            "3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(generated.success());
    let fresh = Engine::new(true).unwrap();
    fresh.enable_resume(&state).unwrap();
    fresh.open(&path).unwrap();
    assert!(!fresh.resuming(), "explicit replacement open starts fresh");
    until(|| fresh.decoded_frames() >= 2);
    assert!(fresh.position() < 0.7);
    assert!(
        fresh.events().iter().any(Result::is_err),
        "ignored saved position is visible"
    );
    drop(fresh);
    std::fs::remove_dir_all(state).unwrap();
    let bad = path.with_extension("bad.mp4");
    std::fs::write(&bad, b"invalid video data").unwrap();
    engine.open(&bad).unwrap();
    let mut error = false;
    until(|| {
        error |= engine.events().into_iter().any(|event| event.is_err());
        error
    });
    window.close();
    drop(engine);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(bad).unwrap();
}

#[test]
#[ignore = "subprocess companion for native playback resume"]
fn resume_subprocess_helper() {
    let Some(directory) = std::env::var_os("JWM_VIDEO_RESUME_STATE") else {
        return;
    };
    gtk::init().unwrap();
    let engine = Engine::new(true).unwrap();
    engine
        .enable_resume(std::path::Path::new(&directory))
        .unwrap();
    engine.resume_last().unwrap();
    let playing = std::env::var_os("JWM_VIDEO_RESUME_PLAYING").is_some();
    let position = std::env::var("JWM_VIDEO_RESUME_POSITION")
        .ok()
        .map(|value| value.parse::<f64>().unwrap())
        .unwrap_or(1.1);
    until(|| {
        for event in engine.events() {
            event.expect("process restart resume must work");
        }
        !engine.resuming()
            && (if playing {
                engine.is_playing()
            } else {
                engine.is_paused()
            })
            && (engine.position() - position).abs() < 0.3
    });
    assert!(engine.texture().is_some());
}
