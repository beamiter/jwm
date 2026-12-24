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
    // Only the composed GUI lane gets an additional registered source.
    // No Picture excerpt is seeded; Notes must create it through live capture.
    let mixed = std::env::var_os("JWM_TEST_MIXED_PICTURE_CITATION").as_deref()
        == Some(std::ffi::OsStr::new("1"));
    #[cfg(not(feature = "image-reader"))]
    assert!(!mixed, "mixed citation requires image-reader");
    #[cfg(feature = "image-reader")]
    let picture = mixed.then(|| {
        use jwm_knowledge::image_workspace::{self, CollectImage, PreviewSize};
        let filename = "不对称图片.jpg";
        let path = root.join(filename);
        fs::write(
            &path,
            include_bytes!("../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg"),
        )
        .unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let image = image_workspace::register_expected_image(
            &mut store,
            space,
            &root,
            Path::new(filename),
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            CollectImage {
                collection: None,
                size: PreviewSize::Original,
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(image.frame().dimensions(), (32, 64));
        assert!(
            store
                .image_excerpts(space, image.document_id())
                .unwrap()
                .is_empty()
        );
        let version = jwm_content_core::FileVersion::from(&metadata).cache_key_bytes();
        serde_json::json!({
            "path": path, "document": image.document_id(),
            "source_version": version.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
            "frame": {"width":32,"height":64},
            "region": {"left":9,"top":17,"right":26,"bottom":49},
        })
    });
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
    #[cfg(feature = "image-reader")]
    let receipt = {
        let mut receipt = receipt;
        if let Some(picture) = picture {
            receipt["picture"] = picture;
        }
        receipt
    };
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

#[cfg(feature = "image-reader")]
#[test]
#[ignore = "requires the independently verified multitrack video fixture"]
fn mixed_picture_video_citations_are_independent_after_reopen() {
    use jwm_knowledge::{
        anchors::SourceUnavailable,
        image_anchors::{ImageFrame, ImageRegion, ImageSelection},
        image_workspace::{
            self, CollectImage, ImageAnchorUnavailable, ImageResolution, PictureDraft,
            PreparedPictureNote, PreviewSize,
        },
    };
    use jwm_markdown::references::{self, ExcerptDraftEdit};

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn identity(path: &Path) -> FileIdentity {
        let metadata = fs::metadata(path).unwrap();
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
    let input = PathBuf::from(std::env::var_os("JWM_VIDEO_TEST_FIXTURE").expect("synthetic MKV"))
        .canonicalize()
        .unwrap();
    assert!(input.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    let jpeg =
        include_bytes!("../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg");
    const VIDEO_ID: &str = "cc6688112233445566778899aabbccdd";
    const PICTURE_ID: &str = "ee6688112233445566778899aabbccdd";
    let anchor = MediaAnchor::capture(
        MediaTimeline::new(4_000_000_000, 2, 2).unwrap(),
        MediaSelection::Range {
            start_ns: 1_200_000_000,
            end_ns: 2_200_000_000,
        },
        MediaTracks {
            audio: Some(1),
            subtitles: Some(1),
        },
    )
    .and_then(MediaAnchor::for_video)
    .unwrap();
    let selection = ImageSelection::Region(ImageRegion::new(4, 8, 12, 16).unwrap());
    let frame = ImageFrame::new(32, 64).unwrap();
    let cancel = Cancellation::default();
    for replace_picture in [false, true] {
        let path = std::env::temp_dir().join(format!("jwm-mixed-{}", markdown::new_id().unwrap()));
        fs::create_dir(&path).unwrap();
        let fixture = Fixture(path);
        let root = fixture.0.join("source");
        fs::create_dir(&root).unwrap();
        let profile = fixture.0.join("profile");
        let movie = root.join("evidence.mkv");
        let picture = root.join("evidence.jpg");
        fs::copy(&input, &movie).unwrap();
        fs::write(&picture, jpeg).unwrap();
        let mut store = Store::at(&profile).unwrap();
        let space = store.create_space("Mixed citations").unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        let media = media_workspace::register_expected_media(
            &mut store,
            space,
            &root,
            Path::new("evidence.mkv"),
            identity(&movie),
            None,
            &cancel,
        )
        .unwrap();
        let image = image_workspace::register_expected_image(
            &mut store,
            space,
            &root,
            Path::new("evidence.jpg"),
            identity(&picture),
            CollectImage {
                collection: None,
                size: PreviewSize::Original,
            },
            &cancel,
        )
        .unwrap();
        let video = media_workspace::capture_playback_range(
            &mut store,
            space,
            &media,
            PlaybackRangeCapture {
                request_id: VIDEO_ID,
                source_version: media.playback_version_key(),
                anchor,
                comment: "Non-default tracks",
            },
            &cancel,
        )
        .unwrap();
        let root_entry = store.roots(space).unwrap().pop().unwrap();
        let note_id = store
            .create_markdown_note(space, &root_entry, "Study.md", None, &cancel)
            .unwrap();
        let note = root.join("Study.md");
        let mut draft = fs::read_to_string(&note).unwrap();
        draft.push_str("\nVideo: ");
        let cursor = draft.len();
        let ExcerptDraftEdit::Insert { at, text } =
            references::plan_excerpt_draft_edit(&draft, cursor, cursor, VIDEO_ID).unwrap()
        else {
            panic!("expected video citation");
        };
        draft.insert_str(at, &text);
        draft.push_str("\nPicture: ");
        let cursor = draft.len();
        let view = PictureDraft {
            text: &draft,
            cursor,
            anchor: cursor,
        };
        let request =
            PreparedPictureNote::prepare(&store, &picture, view, PICTURE_ID, &cancel).unwrap();
        let version = request.source_version_key();
        assert_eq!(
            version,
            jwm_content_core::FileVersion::from(&fs::metadata(&picture).unwrap()).cache_key_bytes()
        );
        let ExcerptDraftEdit::Insert { at, text } = request
            .commit(&mut store, view, version, frame, selection, &cancel)
            .unwrap()
        else {
            panic!("expected picture citation");
        };
        draft.insert_str(at, &text);
        fs::write(&note, &draft).unwrap();
        drop(store);
        let mut store = Store::at(&profile).unwrap();
        let opened = text_workspace::open_text(&mut store, space, &note_id, &cancel).unwrap();
        assert_eq!(
            text_workspace::prepare_notes_launch(&store, &opened, &cancel)
                .unwrap()
                .file,
            note
        );
        let saved = fs::read_to_string(&note).unwrap();
        assert_eq!(saved, draft);
        let links = references::links(&saved);
        assert_eq!(
            links.iter().map(|link| link.id).collect::<Vec<_>>(),
            [VIDEO_ID, PICTURE_ID]
        );
        let movie_link = store.locate_excerpt(links[0].id).unwrap().unwrap();
        let picture_link = store.locate_excerpt(links[1].id).unwrap().unwrap();
        assert_eq!((movie_link.space, picture_link.space), (space, space));
        assert_eq!(
            (movie_link.path, picture_link.path),
            (movie.clone(), picture.clone())
        );
        assert_eq!(movie_link.excerpt, SavedExcerpt::Media(video.clone()));
        let SavedExcerpt::Image(region) = picture_link.excerpt else {
            panic!("wrong citation kind");
        };
        assert_eq!(region.version, image.version());
        assert_eq!(region.anchor.selection(), selection);
        let assert_video = |store: &Store| {
            let ReopenedMediaExcerpt::Exact {
                source,
                anchor: observed,
            } = media_workspace::reopen_excerpt(store, space, &video, &cancel).unwrap()
            else {
                panic!("unchanged video must reopen exactly");
            };
            assert_eq!(observed, anchor);
            let file = source.playback_input(store, &cancel).unwrap();
            let meta = file.metadata().unwrap();
            assert_eq!(
                FileIdentity {
                    device: meta.dev(),
                    inode: meta.ino()
                },
                identity(&movie)
            );
        };
        let assert_picture = |store: &Store| {
            let reopened = image_workspace::reopen_excerpt(
                store,
                space,
                &region,
                PreviewSize::Original,
                &cancel,
            )
            .unwrap();
            assert_eq!(reopened.resolution, ImageResolution::Exact(selection));
            let source = reopened.source.unwrap();
            assert_eq!(source.frame(), frame);
            assert_eq!(source.raster().rgba, image.raster().rgba);
            assert!(source.raster().rgba[(12 * 32 + 8) * 4 + 2] > 240);
        };
        assert_video(&store);
        assert_picture(&store);
        // Keep the original inode alive while replacing the selected path
        // with identical bytes. The unaffected citation must still open.
        if replace_picture {
            fs::rename(&picture, fixture.0.join("held.jpg")).unwrap();
            fs::write(&picture, jpeg).unwrap();
            let reopened = image_workspace::reopen_excerpt(
                &store,
                space,
                &region,
                PreviewSize::Original,
                &cancel,
            )
            .unwrap();
            assert_eq!(
                reopened.resolution,
                ImageResolution::Unavailable(ImageAnchorUnavailable::Source(
                    SourceUnavailable::Replaced
                ))
            );
            assert!(reopened.source.is_none());
            assert_video(&store);
        } else {
            fs::rename(&movie, fixture.0.join("held.mkv")).unwrap();
            fs::copy(&input, &movie).unwrap();
            assert!(matches!(
                media_workspace::reopen_excerpt(&store, space, &video, &cancel).unwrap(),
                ReopenedMediaExcerpt::Unavailable(SourceUnavailable::Replaced)
            ));
            assert_picture(&store);
        }
        assert_eq!(fs::read_to_string(&note).unwrap(), saved);
    }
}
