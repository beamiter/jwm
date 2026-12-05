use jwm_content_core::FileVersion;
use jwm_file_core::{Cancellation, FileIdentity};
use jwm_knowledge::{
    markdown,
    media_anchors::{MediaAnchor, MediaSelection, MediaTimeline, MediaTracks},
    media_workspace::{self, MediaCapture, ReopenedMediaExcerpt},
    store::Store,
    text_workspace,
};
use jwm_video::Engine;
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

struct Owned(PathBuf);
impl Drop for Owned {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_wave(path: &Path, samples: u32) {
    let mut output = File::create(path).unwrap();
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + samples).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8_000u32.to_le_bytes());
    bytes.extend_from_slice(&8_000u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&8u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&samples.to_le_bytes());
    bytes.resize(44 + samples as usize, 128);
    output.write_all(&bytes).unwrap();
}

fn version(file: &File) -> [u8; 56] {
    FileVersion::from(&file.metadata().unwrap()).cache_key_bytes()
}

fn until(engine: &Engine, stage: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "{stage}: position {}, duration {}, paused {}, pending {}, repeat {:?}",
        engine.position(),
        engine.duration(),
        engine.is_paused(),
        engine.knowledge_media_pending(),
        engine.repeat_markers()
    );
}

fn check_events(engine: &Engine) {
    for event in engine.events() {
        event.expect("the verified media source must decode");
    }
}

#[test]
fn knowledge_wave_prerolls_the_pinned_source_and_plays_with_exact_range_bounds() {
    let path =
        std::env::temp_dir().join(format!("jwm-video-anchor-{}", markdown::new_id().unwrap()));
    fs::create_dir(&path).unwrap();
    let fixture = Owned(path);
    let root = fixture.0.join("source");
    fs::create_dir(&root).unwrap();
    let name = Path::new("recording.wav");
    let selected = root.join(name);
    write_wave(&selected, 32_000);
    let metadata = selected.metadata().unwrap();
    let observed = FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let mut store = Store::at(&fixture.0.join("profile")).unwrap();
    let space = store.create_space("Audio timing").unwrap();
    text_workspace::attach_root(&mut store, space, &root).unwrap();
    let cancel = Cancellation::default();
    let open = media_workspace::register_expected_media(
        &mut store, space, &root, name, observed, None, &cancel,
    )
    .unwrap();
    let engine = Engine::new(true).unwrap();
    let input = open.playback_input(&store, &cancel).unwrap();
    let witness = open.playback_version_key();
    assert_eq!(version(&input), witness);
    let generation = engine
        .open_verified_media(input, open.path(), witness, None)
        .unwrap();
    let mut observed_timeline = None;
    until(&engine, "initial preroll", || {
        check_events(&engine);
        if !engine.is_paused() {
            return false;
        }
        observed_timeline = engine.verified_media_timeline(generation).ok();
        observed_timeline.is_some()
    });
    let timeline = observed_timeline.unwrap();
    assert_eq!(timeline, MediaTimeline::new(4_000_000_000, 1, 0).unwrap());
    let start = 500_000_000;
    let end = 1_000_000_000;
    let selection = MediaSelection::Range {
        start_ns: start,
        end_ns: end,
    };
    let excerpt = media_workspace::capture_selection(
        &mut store,
        space,
        &open,
        MediaCapture {
            request_id: "abcdef0123456789abcdef0123456789",
            timeline,
            selection,
            tracks: MediaTracks {
                audio: Some(0),
                subtitles: None,
            },
            comment: "Signal interval",
        },
        &cancel,
    )
    .unwrap();
    let ReopenedMediaExcerpt::Exact { source, anchor } =
        media_workspace::reopen_excerpt(&store, space, &excerpt, &cancel).unwrap()
    else {
        panic!("the WAV is unchanged")
    };
    let input = source.playback_input(&store, &cancel).unwrap();
    let failure_input = input.try_clone().unwrap();
    let stamp = source.playback_version_key();
    assert_eq!(version(&input), stamp);

    // Replace the display path after Files hands off the descriptor. Renaming
    // the containing directory preserves the original member's file version.
    fs::rename(&root, fixture.0.join("original")).unwrap();
    fs::create_dir(&root).unwrap();
    write_wave(&selected, 2_000);
    assert_eq!(version(&input), stamp);
    assert!(source.playback_input(&store, &cancel).is_err());
    let generation = engine
        .open_verified_media(input, source.path(), stamp, Some(anchor))
        .unwrap();
    assert!(engine.knowledge_media_pending());
    assert!(engine.play().is_err());
    until(&engine, "saved interval preroll", || {
        check_events(&engine);
        !engine.knowledge_media_pending() && engine.is_paused()
    });
    assert_eq!(
        engine.verified_media_position_ns(generation).unwrap(),
        start
    );
    assert_eq!(
        engine.verified_media_timeline(generation).unwrap(),
        timeline
    );
    assert_eq!(engine.repeat_markers(), (Some(0.5), Some(1.0)));
    assert_eq!(engine.selected_audio(), 0);

    engine.play().unwrap();
    let mut previous = start;
    until(&engine, "interval repeat", || {
        check_events(&engine);
        let Ok(current) = engine.verified_media_position_ns(generation) else {
            return false;
        };
        assert!(
            (start..=end).contains(&current),
            "position escaped the saved interval: {current}"
        );
        let repeated = previous > end - 80_000_000 && current < start + 80_000_000;
        previous = current;
        repeated
    });

    let point_ns = 1_250_000_000;
    let point = MediaAnchor::capture(
        timeline,
        MediaSelection::Point { at_ns: point_ns },
        MediaTracks::default(),
    )
    .unwrap();
    let point_generation = engine
        .open_verified_media(
            failure_input.try_clone().unwrap(),
            source.path(),
            stamp,
            Some(point),
        )
        .unwrap();
    until(&engine, "saved point preroll", || {
        check_events(&engine);
        !engine.knowledge_media_pending() && engine.is_paused()
    });
    assert_eq!(
        engine.verified_media_position_ns(point_generation).unwrap(),
        point_ns
    );
    assert_eq!(engine.repeat_markers(), (None, None));

    let invalid = MediaAnchor::capture(
        MediaTimeline::new(3_000_000_000, 1, 0).unwrap(),
        selection,
        MediaTracks::default(),
    )
    .unwrap();
    engine
        .open_verified_media(failure_input, source.path(), stamp, Some(invalid))
        .unwrap();
    let mut error = None;
    until(&engine, "mismatched timeline", || {
        for event in engine.events() {
            if let Err(message) = event {
                error = Some(message);
            }
        }
        error.is_some()
    });
    assert!(error.unwrap().contains("timeline no longer matches"));
    assert!(engine.source_generation().is_none());
    assert!(engine.play().is_err());
}
