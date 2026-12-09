#![cfg(all(target_os = "linux", feature = "media-reader"))]

//! Disposable seed for native Notes -> Files -> Video. This supplies a known
//! anchor rather than pretending to exercise the Video -> Notes capture UI.
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use jwm_file_core::{Cancellation, FileIdentity};
use jwm_knowledge::{
    markdown,
    media_anchors::{MediaAnchor, MediaSelection, MediaTimeline, MediaTracks},
    media_workspace::{self, PlaybackRangeCapture, ReopenedMediaExcerpt},
    store::{SavedExcerpt, Store},
    text_workspace,
};

#[test]
#[ignore = "native round-trip harness provides a new private database and verified synthetic video"]
fn seed_native_video_notes_round_trip() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("fixture XDG_DATA_HOME"));
    let input = PathBuf::from(std::env::var_os("JWM_VIDEO_TEST_FIXTURE").expect("synthetic MKV"));
    assert!(data.is_absolute() && !data.exists());
    let fixtures = std::env::temp_dir().canonicalize().unwrap();
    assert!(
        data.parent()
            .unwrap()
            .canonicalize()
            .unwrap()
            .starts_with(&fixtures)
    );
    let input = input.canonicalize().unwrap();
    assert!(input.starts_with(&fixtures) && input.is_file());
    fs::create_dir(&data).unwrap();
    let root = data.join("notebook");
    fs::create_dir(&root).unwrap();
    let filename = "片段 [A-B].mkv";
    let original = root.join(filename);
    fs::copy(&input, &original).unwrap();

    let mut store = Store::from_environment().unwrap();
    store.create_space("A Other space").unwrap();
    let space_name = "B Video citation workspace";
    let space = store.create_space(space_name).unwrap();
    text_workspace::attach_root(&mut store, space, &root).unwrap();
    let cancel = Cancellation::default();
    let metadata = fs::metadata(&original).unwrap();
    let source = media_workspace::register_expected_media(
        &mut store,
        space,
        &root,
        Path::new(filename),
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        None,
        &cancel,
    )
    .unwrap();
    let start = 1_200_000_000;
    let end = 2_200_000_000;
    let tracks = MediaTracks {
        audio: Some(1),
        subtitles: Some(1),
    };
    let anchor = MediaAnchor::capture(
        MediaTimeline::new(4_000_000_000, 2, 2).unwrap(),
        MediaSelection::Range {
            start_ns: start,
            end_ns: end,
        },
        tracks,
    )
    .and_then(MediaAnchor::for_video)
    .unwrap();
    let witness = source.playback_version_key();
    let capture = || PlaybackRangeCapture {
        request_id: "dd6688112233445566778899aabbccdd",
        source_version: witness,
        anchor,
        comment: "Selected tracks, original source",
    };
    let saved =
        media_workspace::capture_playback_range(&mut store, space, &source, capture(), &cancel)
            .unwrap();
    let duplicate =
        media_workspace::capture_playback_range(&mut store, space, &source, capture(), &cancel)
            .unwrap();
    assert_eq!(duplicate, saved);
    assert_eq!(
        store.media_excerpts(space, source.document_id()).unwrap(),
        std::slice::from_ref(&saved)
    );
    let filename = "Video research note.md";
    let root_entry = store.roots(space).unwrap().pop().unwrap();
    let note_id = store
        .create_markdown_note(space, &root_entry, filename, None, &cancel)
        .unwrap();
    let note = root.join(filename);
    let initial_note = fs::read_to_string(&note).unwrap();
    assert_eq!(
        markdown::document_id(&initial_note).unwrap().as_deref(),
        Some(note_id.as_str())
    );
    let opened = text_workspace::open_text(&mut store, space, &note_id, &cancel).unwrap();
    let launch = text_workspace::prepare_notes_launch(&store, &opened, &cancel).unwrap();
    assert_eq!(launch.file, note);
    assert_eq!(launch.root, root);
    drop(store);

    let store = Store::from_environment().unwrap();
    let located = store.locate_excerpt(&saved.id).unwrap().unwrap();
    assert_eq!(located.space, space);
    assert_eq!(located.path, original);
    assert_eq!(located.excerpt, SavedExcerpt::Media(saved.clone()));
    let ReopenedMediaExcerpt::Exact {
        source: reopened,
        anchor: observed,
    } = media_workspace::reopen_excerpt(&store, space, &saved, &cancel).unwrap()
    else {
        panic!("fresh citation resolved to a different source");
    };
    assert_eq!(observed, anchor);
    assert!(observed.plays_in_video());
    let pinned = reopened.playback_input(&store, &cancel).unwrap();
    let pinned = pinned.metadata().unwrap();
    assert_eq!(
        (pinned.dev(), pinned.ino()),
        (metadata.dev(), metadata.ino())
    );
    let uri = jwm_markdown::references::excerpt_uri(&saved.id).unwrap();
    let receipt = serde_json::json!({
        "space": space_name, "root": root, "source": original, "source_document": located.document,
        "source_size": metadata.len(), "source_device": metadata.dev(), "source_inode": metadata.ino(),
        "note": note, "note_id": note_id, "note_initial": initial_note, "excerpt_uri": uri,
        "start_ns": start, "end_ns": end, "audio_ordinal": 1, "subtitle_ordinal": 1,
        "expected_subtitle": "SAVED TRACK TWO",
    });
    fs::write(
        data.join("video-editor-fixture.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();
}

#[test]
fn legacy_json_preserves_its_player_and_only_video_ranges_can_opt_in() {
    let json = r#"{"version":1,"timeline":{"duration_ns":4,"audio_tracks":2,"subtitle_tracks":2},"selection":{"range":{"start_ns":1,"end_ns":2}},"tracks":{"audio":1,"subtitles":1}}"#;
    let legacy: MediaAnchor = serde_json::from_str(json).unwrap();
    assert!(!legacy.plays_in_video());
    assert_eq!(serde_json::to_string(&legacy).unwrap(), json);
    let video = legacy.for_video().unwrap();
    assert!(video.plays_in_video());
    assert_eq!(
        serde_json::from_str::<MediaAnchor>(&serde_json::to_string(&video).unwrap()).unwrap(),
        video
    );
    assert_eq!(video.tracks(), legacy.tracks());
    assert_eq!(video.selection(), legacy.selection());
    assert!(
        MediaAnchor::capture(
            legacy.timeline(),
            MediaSelection::Point { at_ns: 1 },
            legacy.tracks()
        )
        .unwrap()
        .for_video()
        .is_none()
    );
}
