//! Native Files, clipboard and decoder acceptance for a local WAV citation.

use super::*;
use jwm_knowledge::{
    media_anchors::{MediaAnchor, MediaSelection, MediaTimeline, MediaTracks},
    store::MediaExcerpt,
};
use std::{
    collections::BTreeSet,
    fs,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn find<T: IsA<gtk::Widget> + Clone + 'static>(
    widget: &gtk::Widget,
    predicate: &impl Fn(&T) -> bool,
) -> Option<T> {
    if let Ok(widget) = widget.clone().downcast::<T>()
        && predicate(&widget)
    {
        return Some(widget);
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        if let Some(found) = find(&widget, predicate) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn named<T: IsA<gtk::Widget> + Clone + 'static>(window: &gtk::Window, name: &str) -> T {
    find(window.upcast_ref(), &|widget: &T| {
        widget.widget_name() == name
    })
    .unwrap_or_else(|| panic!("missing widget {name}"))
}

fn pump() {
    for _ in 0..16 {
        if !glib::MainContext::default().iteration(false) {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(4));
}

fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "media acceptance timed out: {reason}"
        );
        pump();
    }
}

fn wav() -> Vec<u8> {
    const SAMPLE_RATE: u32 = 8_000;
    const PCM_BYTES: u32 = 12 * SAMPLE_RATE * 2;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend((36 + PCM_BYTES).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes()); // PCM
    bytes.extend(1_u16.to_le_bytes()); // mono
    bytes.extend(SAMPLE_RATE.to_le_bytes());
    bytes.extend((SAMPLE_RATE * 2).to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(PCM_BYTES.to_le_bytes());
    bytes.resize(44 + PCM_BYTES as usize, 0);
    bytes
}

fn children(pid: u32) -> BTreeSet<u32> {
    let mut children = BTreeSet::new();
    let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return children;
    };
    for thread in tasks.flatten() {
        if let Ok(list) = fs::read_to_string(thread.path().join("children")) {
            children.extend(
                list.split_ascii_whitespace()
                    .filter_map(|id| id.parse::<u32>().ok()),
            );
        }
    }
    children
}

fn executable(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

fn is_decoder(pid: u32) -> bool {
    executable(pid).is_some_and(|path| path.file_name() == Some(OsStr::new("mpv")))
}

fn signal_known(pid: u32, still_owned: impl FnOnce() -> bool) {
    // Pin the process before rechecking ownership, so PID reuse cannot redirect
    // cleanup to another process.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if still_owned() {
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                libc::SIGTERM,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
    }
}

struct Playback {
    executable: PathBuf,
    source: PathBuf,
}

impl Playback {
    fn command(&self, pid: u32) -> Option<Vec<u8>> {
        if executable(pid).as_ref() != Some(&self.executable) {
            return None;
        }
        let command = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let mut parts = command.strip_suffix(&[0])?.split(|byte| *byte == 0);
        let mut args = parts.clone();
        if args.nth(1)? != b"--knowledge-media"
            || parts.next_back()? != self.source.as_os_str().as_bytes()
        {
            return None;
        }
        Some(command)
    }

    fn processes(&self) -> impl Iterator<Item = (u32, Vec<u8>)> + '_ {
        children(std::process::id())
            .into_iter()
            .filter_map(|pid| self.command(pid).map(|command| (pid, command)))
    }

    fn stop(&self) {
        for (owner, _) in self.processes() {
            let mut found = false;
            for pid in children(owner).into_iter().filter(|pid| is_decoder(*pid)) {
                found = true;
                signal_known(pid, || {
                    self.command(owner).is_some()
                        && children(owner).contains(&pid)
                        && is_decoder(pid)
                });
            }
            if !found {
                signal_known(owner, || {
                    children(std::process::id()).contains(&owner) && self.command(owner).is_some()
                });
            }
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
#[ignore = "requires a native display, isolated XDG data, and the real jwm-player and mpv on PATH"]
fn native_media_knowledge_captures_wav_range_and_reopens_a_verified_citation() {
    const START: u64 = 1_250_000_000;
    const END: u64 = 7_750_000_000;
    const COMMENT: &str = "Reviewed audio interval";
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Scratch(data.join(format!("jwm-media-acceptance-{nonce}")));
    let source = fixture.0.join("recordings");
    fs::create_dir_all(&source).unwrap();
    let audio = source.join("Interview.wav");
    let wave = wav();
    fs::write(&audio, &wave).unwrap();
    let playback = Playback {
        executable: glib::find_program_in_path("jwm-player")
            .expect("put the compiled jwm-player bridge on PATH")
            .canonicalize()
            .unwrap(),
        source: audio.clone(),
    };

    let mut store = Store::from_environment().unwrap();
    let owner = store.create_space("B Audio evidence").unwrap();
    text_workspace::attach_root(&mut store, owner, &source).unwrap();
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.MediaAnchorAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let copy_buffer = crate::copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &source, &[], &copy_buffer);
    let window = app.active_window().unwrap();
    let file_selection = find(window.upcast_ref(), &|list: &gtk::ListView| {
        list.model()
            .and_downcast::<gtk::MultiSelection>()
            .is_some_and(|selection| {
                selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()
                    .is_some()
            })
    })
    .unwrap()
    .model()
    .and_downcast::<gtk::MultiSelection>()
    .unwrap();
    let title = crate::browser_title(source.as_os_str());
    until(
        || file_selection.n_items() == 1 && window.title().as_deref() == Some(title.as_str()),
        "WAV listed in Files",
    );
    assert!(file_selection.select_item(0, true));

    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge-add-file", None).unwrap();
    let add: gtk::Button = named(&window, "jwm-knowledge-add");
    until(
        || add.is_mapped() && add.is_sensitive(),
        "WAV can be collected",
    );
    add.emit_clicked();
    let page: gtk::Box = named(&window, "jwm-knowledge-media");
    let play: gtk::Button = named(&window, "jwm-knowledge-media-play");
    let start: gtk::Entry = named(&window, "jwm-knowledge-media-start");
    let end: gtk::Entry = named(&window, "jwm-knowledge-media-end");
    let save: gtk::Button = named(&window, "jwm-knowledge-capture");
    let status: gtk::Label = named(&window, "jwm-knowledge-status");
    until(
        || page.is_mapped() && play.is_sensitive() && start.is_sensitive(),
        "the real bridge confirms the WAV timeline",
    );
    assert!(
        find(page.upcast_ref(), &|label: &gtk::Label| label.text()
            == "时长 12 秒")
        .is_some()
    );
    start.set_text("1.250000000");
    end.set_text("13");
    assert!(
        !save.is_sensitive(),
        "cannot save outside the inspected WAV duration"
    );
    end.set_text("7.750000000");
    until(
        || save.is_sensitive(),
        "typed range lies inside the measured duration",
    );
    let comment = find(window.upcast_ref(), &|entry: &gtk::Entry| {
        entry.placeholder_text().as_deref() == Some("摘录评论（可选）")
    })
    .unwrap();
    comment.set_text(COMMENT);
    save.emit_clicked();

    let excerpts: gtk::ListBox = named(&window, "jwm-knowledge-excerpts");
    until(
        || excerpts.row_at_index(0).is_some(),
        "saved media range appeared",
    );
    let store = Store::from_environment().unwrap();
    let [document]: [Document; 1] = store.documents(owner, None).unwrap().try_into().unwrap();
    let [excerpt]: [MediaExcerpt; 1] = store
        .media_excerpts(owner, &document.id)
        .unwrap()
        .try_into()
        .unwrap();
    let selection = MediaSelection::Range {
        start_ns: START,
        end_ns: END,
    };
    let expected = MediaAnchor::capture(
        MediaTimeline::new(12_000_000_000, 1, 0).unwrap(),
        selection,
        MediaTracks::default(),
    )
    .unwrap();
    assert_eq!(excerpt.anchor, expected);
    assert_eq!(excerpt.comment, COMMENT);
    assert_eq!(
        store
            .version(excerpt.version)
            .unwrap()
            .unwrap()
            .captured_path,
        audio
    );
    let unrelated = store.create_space("A Unrelated default").unwrap();
    assert!(store.documents(unrelated, None).unwrap().is_empty());
    drop(store);

    excerpts.select_row(excerpts.row_at_index(0).as_ref());
    let copy: gtk::Button = named(&window, "jwm-knowledge-copy-excerpt-source");
    until(|| copy.is_sensitive(), "media citation can be copied");
    let clipboard = window.clipboard();
    clipboard.set_text("");
    copy.emit_clicked();
    until(|| copy.is_sensitive(), "media citation copied");
    let text = Rc::new(RefCell::new(None));
    let read = text.clone();
    clipboard.read_text_async(None::<&gio::Cancellable>, move |value| {
        read.replace(Some(value.unwrap().unwrap().to_string()));
    });
    until(|| text.borrow().is_some(), "native clipboard readback");
    let citation = text.take().unwrap();
    assert!(citation.contains(COMMENT));
    assert!(citation.contains("Interview.wav"));
    assert!(citation.contains("1.25–7.75 秒"));
    let links = jwm_markdown::references::links(&citation);
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].kind, jwm_markdown::references::Kind::Excerpt);
    assert_eq!(links[0].id, excerpt.id);
    let uri = jwm_markdown::references::excerpt_uri(links[0].id).unwrap();

    let follow = || {
        let existing = app.windows();
        crate::launch_directory(&fixture.0, ["--open-anchor".into(), uri.clone().into()])
            .unwrap()
            .open(&app, &fixture.0, &[], &copy_buffer);
        app.windows()
            .into_iter()
            .find(|candidate| !existing.contains(candidate))
            .unwrap()
    };
    let linked = follow();
    let linked_status: gtk::Label = named(&linked, "jwm-knowledge-status");
    let linked_play: gtk::Button = named(&linked, "jwm-knowledge-media-play");
    let linked_start: gtk::Entry = named(&linked, "jwm-knowledge-media-start");
    let linked_end: gtk::Entry = named(&linked, "jwm-knowledge-media-end");
    let spaces: gtk::ComboBoxText = named(&linked, "jwm-knowledge-spaces");
    let mut decoder = None;
    until(
        || {
            decoder = playback.processes().find_map(|(pid, command)| {
                let decoder = children(pid).into_iter().find(|pid| is_decoder(*pid))?;
                let args: Vec<_> = command.split(|byte| *byte == 0).collect();
                let anchor: MediaAnchor = serde_json::from_slice(args[4]).unwrap();
                assert_eq!(anchor, expected);
                Some(decoder)
            });
            linked_status.text() == "已启动媒体播放器。" && decoder.is_some()
        },
        "citation starts the real mpv decoder with the captured anchor",
    );
    assert_eq!(spaces.active_text().as_deref(), Some("B Audio evidence"));
    assert_eq!(linked_start.text(), "1.25");
    assert_eq!(linked_end.text(), "7.75");
    assert!(linked_play.is_mapped());
    let alive_until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < alive_until {
        pump();
        assert_eq!(linked_status.text(), "已启动媒体播放器。");
        assert!(is_decoder(decoder.unwrap()));
    }
    linked.destroy();
    playback.stop();
    until(
        || playback.processes().next().is_none(),
        "test playback stopped",
    );

    // Keep the original inode alive while reusing its name with identical bytes.
    fs::rename(&audio, fixture.0.join("retained.wav")).unwrap();
    fs::write(&audio, &wave).unwrap();
    play.emit_clicked();
    until(
        || {
            assert!(playback.processes().next().is_none());
            status.text() == "来源已被替换。"
        },
        "the displayed revision cannot play a replacement",
    );

    let refused = follow();
    let refused_status: gtk::Label = named(&refused, "jwm-knowledge-status");
    let refused_play: gtk::Button = named(&refused, "jwm-knowledge-media-play");
    until(
        || {
            assert!(playback.processes().next().is_none());
            refused_status.text() == "来源已被替换。"
        },
        "the URI refuses playback of the same-name replacement",
    );
    assert!(!refused_play.is_sensitive());
    let store = Store::from_environment().unwrap();
    assert_eq!(
        store.media_excerpts(owner, &document.id).unwrap(),
        [excerpt]
    );
    for window in app.windows() {
        window.destroy();
    }
}
