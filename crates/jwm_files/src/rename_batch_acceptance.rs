use crate::{copy_ui, row_model::FileRowModel, selection, trash_ui};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("jwm-batch-rename-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![widget.clone()];
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        found.extend(descendants(&widget));
    }
    found
}

fn until(mut ready: impl FnMut() -> bool, description: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "batch rename timed out: {description}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn widget<T: glib::object::IsA<gtk::Widget>>(parent: &impl IsA<gtk::Widget>, name: &str) -> T {
    descendants(parent.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .unwrap_or_else(|| panic!("missing batch rename control {name}"))
        .downcast::<T>()
        .unwrap_or_else(|_| panic!("unexpected widget type for {name}"))
}

fn dialog() -> Option<gtk::Dialog> {
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
        .find(|dialog| {
            dialog.is_visible() && dialog.title().as_deref() == Some("JWM Files · Batch Rename")
        })
}

fn primary_selection(window: &gtk::Window) -> gtk::MultiSelection {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find_map(|list| list.model().and_downcast::<gtk::MultiSelection>())
        .unwrap()
}

fn selected_names(selection: &gtk::MultiSelection, model: &FileRowModel) -> Vec<OsString> {
    let mut names = selection::positions(&selection.selection())
        .map(|row| model.native_name_at(row).unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn preview_rows(dialog: &gtk::Dialog) -> Vec<String> {
    let view: gtk::ListView = widget(dialog, "jwm-files-batch-rename-preview");
    let model = view.model().unwrap();
    (0..model.n_items())
        .map(|row| {
            model
                .item(row)
                .and_downcast::<gtk::StringObject>()
                .expect("batch preview rows use GtkStringList")
                .string()
                .to_string()
        })
        .collect()
}

fn configure(dialog: &gtk::Dialog) {
    for (name, value) in [
        ("prefix", "done-"),
        ("suffix", "-v2"),
        ("find", "draft"),
        ("replacement", "final"),
    ] {
        let entry: gtk::Entry = widget(dialog, &format!("jwm-files-batch-rename-{name}"));
        entry.set_text(value);
    }
}

fn confirm(dialog: &gtk::Dialog) -> gtk::Widget {
    dialog
        .widget_for_response(gtk::ResponseType::Accept)
        .unwrap()
}

fn identity(path: &Path) -> (u64, u64) {
    let metadata = fs::symlink_metadata(path).unwrap();
    (metadata.dev(), metadata.ino())
}

#[test]
#[ignore = "requires a private X11 display, XTEST and xdotool; run in its own process"]
fn native_batch_rename_previews_exact_names_and_refuses_late_conflicts() {
    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let raw_name = OsStr::from_bytes(b"draft raw%\x80");
    let raw = source.join(raw_name);
    let raw_target_name = OsStr::from_bytes(b"done-final raw%\x80-v2");
    let raw_target = source.join(raw_target_name);
    let folder = source.join("draft folder");
    let folder_target = source.join("done-final folder-v2");
    let link = source.join("draft-link");
    let link_target = source.join("done-final-link-v2");
    let lookalike = source.join("draft raw%\u{fffd}");
    fs::write(&raw, b"exact native payload").unwrap();
    fs::write(&lookalike, b"unselected lookalike").unwrap();
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("nested.txt"), b"nested payload").unwrap();
    std::os::unix::fs::symlink(raw_name, &link).unwrap();
    let original_identities = [identity(&raw), identity(&folder), identity(&link)];

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.BatchRenameAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let browser = app.active_window().unwrap();
    let selection = primary_selection(&browser);
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let originals = [
        raw_name,
        OsStr::new("draft folder"),
        OsStr::new("draft-link"),
    ];
    let select_originals = || {
        until(
            || {
                originals.iter().all(|name| {
                    (0..model.n_items())
                        .any(|row| model.native_name_at(row).as_deref() == Some(name))
                })
            },
            "all exact native source names appeared in the primary model",
        );
        selection.unselect_all();
        for name in originals {
            let row = (0..model.n_items())
                .find(|row| model.native_name_at(*row).as_deref() == Some(name))
                .unwrap();
            selection.select_item(row, false);
        }
        assert_eq!(selection.selection().size(), 3);
    };
    let open = |action: &str| {
        gtk::prelude::WidgetExt::activate_action(&browser, action, None).unwrap();
        until(
            || dialog().is_some_and(|dialog| dialog.is_mapped()),
            "the selected batch opened its native rename dialog",
        );
        dialog().unwrap()
    };
    let expected_rows = [
        (raw_name, raw_target_name),
        (
            OsStr::new("draft folder"),
            OsStr::new("done-final folder-v2"),
        ),
        (OsStr::new("draft-link"), OsStr::new("done-final-link-v2")),
    ]
    .map(|(old, new)| {
        format!(
            "{} → {}",
            trash_ui::display_path(old),
            trash_ui::display_path(new)
        )
    });
    let exact_preview = |panel: &gtk::Dialog| {
        let rows = preview_rows(panel);
        rows.len() == 3
            && expected_rows
                .iter()
                .all(|expected| rows.iter().any(|row| row.starts_with(expected)))
    };

    select_originals();
    let selected_before = selected_names(&selection, &model);
    let cancelled = open("win.rename");
    configure(&cancelled);
    until(
        || exact_preview(&cancelled) && confirm(&cancelled).is_sensitive(),
        "prefix, suffix and literal replacement produced an exact byte-preserving preview",
    );
    assert_eq!(selected_names(&selection, &model), selected_before);
    cancelled.response(gtk::ResponseType::Cancel);
    until(
        || dialog().is_none(),
        "cancelling the batch closed its dialog",
    );
    assert_eq!(selected_names(&selection, &model), selected_before);
    assert_eq!(identity(&raw), original_identities[0]);
    assert_eq!(identity(&folder), original_identities[1]);
    assert_eq!(identity(&link), original_identities[2]);
    assert!(!raw_target.exists() && !folder_target.exists() && !link_target.is_symlink());

    fs::create_dir(&folder_target).unwrap();
    fs::write(folder_target.join("sentinel"), b"preview conflict").unwrap();
    until(
        || {
            (0..model.n_items()).any(|row| {
                model.native_name_at(row).as_deref() == Some(OsStr::new("done-final folder-v2"))
            })
        },
        "the preview-conflict target entered the directory snapshot",
    );
    select_originals();
    let panel = open("win.batch-rename");
    configure(&panel);
    let summary: gtk::Label = widget(&panel, "jwm-files-batch-rename-summary");
    until(
        || {
            exact_preview(&panel)
                && !confirm(&panel).is_sensitive()
                && ["同名", "冲突", "已存在"]
                    .iter()
                    .any(|word| summary.text().contains(word))
        },
        "an existing target disabled the entire batch confirmation",
    );
    assert_eq!(fs::read(&raw).unwrap(), b"exact native payload");
    assert_eq!(
        fs::read(folder_target.join("sentinel")).unwrap(),
        b"preview conflict"
    );
    let held_collision = fixture.0.join("held-preview-collision");
    fs::rename(&folder_target, &held_collision).unwrap();
    let prefix: gtk::Entry = widget(&panel, "jwm-files-batch-rename-prefix");
    prefix.set_text("done--");
    prefix.set_text("done-");
    until(
        || exact_preview(&panel) && confirm(&panel).is_sensitive(),
        "a fresh background check enabled the now-unoccupied plan",
    );

    // Introduce the destination after Ready, then confirm before GTK can
    // process a directory watcher. The worker must still use no-replace.
    fs::create_dir(&folder_target).unwrap();
    fs::write(folder_target.join("sentinel"), b"late conflict").unwrap();
    let conflict_identity = identity(&folder_target);
    panel.response(gtk::ResponseType::Accept);
    let operation_status: gtk::Label = widget(&browser, "jwm-files-operation-status");
    until(
        || {
            let text = operation_status.text();
            text.starts_with("批量重命名")
                && text.contains("同名跳过 1")
                && raw_target.exists()
                && link_target.is_symlink()
        },
        "the worker renamed the unaffected entries and preserved a late same-name target",
    );
    assert!(!raw.exists() && !link.is_symlink());
    assert_eq!(identity(&raw_target), original_identities[0]);
    assert_eq!(identity(&folder), original_identities[1]);
    assert_eq!(identity(&link_target), original_identities[2]);
    assert_eq!(identity(&folder_target), conflict_identity);
    assert_eq!(fs::read(&raw_target).unwrap(), b"exact native payload");
    assert_eq!(fs::read(&lookalike).unwrap(), b"unselected lookalike");
    assert_eq!(
        fs::read(folder.join("nested.txt")).unwrap(),
        b"nested payload"
    );
    assert_eq!(fs::read_link(&link_target).unwrap(), Path::new(raw_name));
    assert_eq!(
        fs::read(folder_target.join("sentinel")).unwrap(),
        b"late conflict"
    );
    assert_eq!(
        fs::read(held_collision.join("sentinel")).unwrap(),
        b"preview conflict"
    );
    until(
        || {
            [raw_target_name, OsStr::new("done-final-link-v2")]
                .iter()
                .all(|name| {
                    (0..model.n_items())
                        .any(|row| model.native_name_at(row).as_deref() == Some(name))
                })
        },
        "the completed batch's renamed rows committed before Undo",
    );
    fs::write(&raw, b"occupied original name").unwrap();
    let sentinel_identity = identity(&raw);
    gtk::prelude::WidgetExt::activate_action(&browser, "win.location", None).unwrap();
    let address = descendants(browser.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    address.set_text(&crate::native_path::path_text(&fixture.0).0);
    address.emit_activate();
    let away_title = crate::browser_title(fixture.0.as_os_str());
    until(
        || browser.title().as_deref() == Some(away_title.as_str()),
        "the same window navigated away from the batch's original directory",
    );
    gtk::prelude::WidgetExt::activate_action(&browser, "win.undo-rename", None).unwrap();
    until(
        || {
            let text = operation_status.text();
            text.starts_with("批量撤销重命名")
                && text.contains("同名跳过 1")
                && link.is_symlink()
                && !link_target.is_symlink()
        },
        "batch Undo restored the available link and retained the occupied raw-name receipt",
    );
    assert_eq!(identity(&link), original_identities[2]);
    assert_eq!(fs::read_link(&link).unwrap(), Path::new(raw_name));
    assert_eq!(identity(&raw), sentinel_identity);
    assert_eq!(fs::read(&raw).unwrap(), b"occupied original name");
    assert_eq!(identity(&raw_target), original_identities[0]);
    assert_eq!(fs::read(&raw_target).unwrap(), b"exact native payload");
    assert_eq!(browser.title().as_deref(), Some(away_title.as_str()));
    let undo_sentinel = fixture.0.join("undo-occupied-sentinel");
    fs::rename(&raw, &undo_sentinel).unwrap();
    gtk::prelude::WidgetExt::activate_action(&browser, "win.undo-rename", None).unwrap();
    until(
        || {
            let text = operation_status.text();
            text.starts_with("批量撤销重命名")
                && text.contains("已撤销重命名 1")
                && text.contains("同名跳过 0")
                && raw.exists()
                && !raw_target.exists()
        },
        "explicit Undo retry restored only the retained raw-name receipt",
    );
    assert_eq!(identity(&raw), original_identities[0]);
    assert_eq!(fs::read(&raw).unwrap(), b"exact native payload");
    assert_eq!(identity(&link), original_identities[2]);
    assert_eq!(fs::read_link(&link).unwrap(), Path::new(raw_name));
    assert_eq!(identity(&undo_sentinel), sentinel_identity);
    assert_eq!(fs::read(&undo_sentinel).unwrap(), b"occupied original name");
    assert_eq!(identity(&folder), original_identities[1]);
    assert_eq!(identity(&folder_target), conflict_identity);
    assert_eq!(fs::read(&lookalike).unwrap(), b"unselected lookalike");
    assert_eq!(
        fs::read(folder.join("nested.txt")).unwrap(),
        b"nested payload"
    );
    assert_eq!(
        fs::read(folder_target.join("sentinel")).unwrap(),
        b"late conflict"
    );
    assert_eq!(
        fs::read(held_collision.join("sentinel")).unwrap(),
        b"preview conflict"
    );
    assert_eq!(browser.title().as_deref(), Some(away_title.as_str()));
    gtk::prelude::WidgetExt::activate_action(&browser, "win.undo-rename", None).unwrap();
    until(
        || {
            descendants(browser.upcast_ref()).iter().any(|widget| {
                widget
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.text() == "没有可撤销的重命名。")
            })
        },
        "a consumed batch Undo could not replay the restored items",
    );
    assert_eq!(identity(&raw), original_identities[0]);
    assert_eq!(identity(&link), original_identities[2]);
    let chain = fixture.0.join("chain");
    fs::create_dir(&chain).unwrap();
    for (name, bytes) in [
        ("a", &b"first inode"[..]),
        ("aa", &b"second inode"[..]),
        ("z", &b"independent inode"[..]),
    ] {
        fs::write(chain.join(name), bytes).unwrap();
    }
    fs::write(chain.join("aaa"), b"external target sentinel").unwrap();
    let originals = [
        identity(&chain.join("a")),
        identity(&chain.join("aa")),
        identity(&chain.join("z")),
    ];
    gtk::prelude::WidgetExt::activate_action(&browser, "win.location", None).unwrap();
    address.set_text(&crate::native_path::path_text(&chain).0);
    address.emit_activate();
    until(
        || {
            browser.title().as_deref() == Some(crate::browser_title(chain.as_os_str()).as_str())
                && model.n_items() == 4
        },
        "the chain fixture committed in the same native window",
    );
    selection.unselect_all();
    for name in ["a", "aa", "z"] {
        let row = (0..model.n_items())
            .find(|row| model.native_name_at(*row).as_deref() == Some(OsStr::new(name)))
            .unwrap();
        selection.select_item(row, false);
    }
    let chain_dialog = open("win.rename");
    let chain_prefix: gtk::Entry = widget(&chain_dialog, "jwm-files-batch-rename-prefix");
    chain_prefix.set_text("a");
    let chain_summary: gtk::Label = widget(&chain_dialog, "jwm-files-batch-rename-summary");
    until(
        || !confirm(&chain_dialog).is_sensitive() && chain_summary.text().contains("同名"),
        "an independent occupied terminal name blocked the full chain preview",
    );
    let external = fixture.0.join("held-chain-external");
    fs::rename(chain.join("aaa"), &external).unwrap();
    chain_prefix.set_text("aa");
    chain_prefix.set_text("a");
    until(
        || {
            confirm(&chain_dialog).is_sensitive()
                && ["a → aa", "aa → aaa", "z → az"].iter().all(|expected| {
                    preview_rows(&chain_dialog)
                        .iter()
                        .any(|row| row.starts_with(expected))
                })
        },
        "the safe same-selection dependency chain enabled all previewed renames",
    );
    chain_dialog.response(gtk::ResponseType::Accept);
    until(
        || {
            operation_status.text().starts_with("批量重命名")
                && operation_status.text().contains("已重命名 3")
                && (0..model.n_items())
                    .any(|row| model.native_name_at(row).as_deref() == Some(OsStr::new("aaa")))
                && !chain.join("a").exists()
        },
        "the dependent chain and independent file renamed without replacing each other",
    );
    assert_eq!(identity(&chain.join("aa")), originals[0]);
    assert_eq!(identity(&chain.join("aaa")), originals[1]);
    assert_eq!(identity(&chain.join("az")), originals[2]);
    assert_eq!(fs::read(chain.join("aa")).unwrap(), b"first inode");
    assert_eq!(fs::read(chain.join("aaa")).unwrap(), b"second inode");
    assert_eq!(fs::read(chain.join("az")).unwrap(), b"independent inode");
    let list = descendants(browser.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let list = widget.downcast::<gtk::ListView>().ok()?;
            (list.model().as_ref() == Some(selection.upcast_ref())).then_some(list)
        })
        .unwrap();
    assert!(list.grab_focus());
    let found = std::process::Command::new("xdotool")
        .args([
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files · ",
        ])
        .output()
        .unwrap();
    assert!(found.status.success());
    let ids = String::from_utf8(found.stdout).unwrap();
    assert_eq!(ids.lines().count(), 1);
    assert!(
        std::process::Command::new("xdotool")
            .args(["windowfocus", "--sync", ids.trim()])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("xdotool")
            .args(["key", "--clearmodifiers", "ctrl+z"])
            .status()
            .unwrap()
            .success()
    );
    until(
        || {
            operation_status.text().starts_with("批量撤销重命名")
                && operation_status.text().contains("已撤销重命名 3")
                && chain.join("a").exists()
                && chain.join("z").exists()
                && !chain.join("aaa").exists()
                && !chain.join("az").exists()
        },
        "real Ctrl+Z reversed the dependency order and restored all exact original names",
    );
    for (index, name) in ["a", "aa", "z"].iter().enumerate() {
        assert_eq!(identity(&chain.join(name)), originals[index]);
    }
    assert_eq!(fs::read(chain.join("a")).unwrap(), b"first inode");
    assert_eq!(fs::read(chain.join("aa")).unwrap(), b"second inode");
    assert_eq!(fs::read(chain.join("z")).unwrap(), b"independent inode");
    assert_eq!(fs::read_dir(&chain).unwrap().count(), 3);
    assert_eq!(fs::read(&external).unwrap(), b"external target sentinel");

    let numbered = fixture.0.join("numbered");
    fs::create_dir(&numbered).unwrap();
    let number_raw = OsStr::from_bytes(b"raw%\x80");
    let number_raw_target = OsStr::from_bytes(b"008-raw%\x80");
    fs::write(numbered.join("alpha"), b"numbered normal inode").unwrap();
    fs::write(numbered.join(number_raw), b"numbered raw inode").unwrap();
    fs::write(numbered.join("007-alpha"), b"numbering target sentinel").unwrap();
    let normal_identity = identity(&numbered.join("alpha"));
    let raw_identity = identity(&numbered.join(number_raw));
    let sentinel_identity = identity(&numbered.join("007-alpha"));
    gtk::prelude::WidgetExt::activate_action(&browser, "win.location", None).unwrap();
    address.set_text(&crate::native_path::path_text(&numbered).0);
    address.emit_activate();
    until(
        || {
            browser.title().as_deref() == Some(crate::browser_title(numbered.as_os_str()).as_str())
                && model.n_items() == 3
        },
        "the numbering fixture committed its visible order",
    );
    selection.unselect_all();
    // Click order is intentionally opposite to the visible filename order.
    for name in [number_raw, OsStr::new("alpha")] {
        let row = (0..model.n_items())
            .find(|row| model.native_name_at(*row).as_deref() == Some(name))
            .unwrap();
        selection.select_item(row, false);
    }
    let number_dialog = open("win.batch-rename");
    let numbering: gtk::CheckButton = widget(&number_dialog, "jwm-files-batch-rename-numbering");
    let start: gtk::SpinButton = widget(&number_dialog, "jwm-files-batch-rename-number-start");
    let digits: gtk::SpinButton = widget(&number_dialog, "jwm-files-batch-rename-number-digits");
    numbering.set_active(true);
    start.set_value(7.0);
    digits.set_value(3.0);
    let number_summary: gtk::Label = widget(&number_dialog, "jwm-files-batch-rename-summary");
    let number_preview = || {
        let rows = preview_rows(&number_dialog);
        rows.len() == 2
            && rows.iter().any(|row| row.starts_with("alpha → 007-alpha"))
            && rows
                .iter()
                .any(|row| row.starts_with(r"raw%\x80 → 008-raw%\x80"))
    };
    until(
        || {
            number_preview()
                && !confirm(&number_dialog).is_sensitive()
                && number_summary.text().contains("同名")
        },
        "an occupied generated number blocked confirmation",
    );
    assert_eq!(identity(&numbered.join("alpha")), normal_identity);
    assert_eq!(identity(&numbered.join(number_raw)), raw_identity);
    let numbered_sentinel = fixture.0.join("held-numbering-sentinel");
    fs::rename(numbered.join("007-alpha"), &numbered_sentinel).unwrap();
    start.set_value(8.0);
    start.set_value(7.0);
    until(
        || number_preview() && confirm(&number_dialog).is_sensitive(),
        "number-only preview followed visible order and kept the exact raw basename",
    );
    start.set_text("8");
    number_dialog.response(gtk::ResponseType::Accept);
    assert!(
        number_dialog.is_visible(),
        "edited spin text requires a fresh preview before acceptance"
    );
    assert_eq!(identity(&numbered.join("alpha")), normal_identity);
    assert_eq!(identity(&numbered.join(number_raw)), raw_identity);
    assert_eq!(fs::read_dir(&numbered).unwrap().count(), 2);
    start.set_value(7.0);
    until(
        || number_preview() && confirm(&number_dialog).is_sensitive(),
        "restoring the edited start value completed its own latest preview",
    );
    number_dialog.response(gtk::ResponseType::Accept);
    until(
        || {
            operation_status.text().starts_with("批量重命名")
                && operation_status.text().contains("已重命名 2")
                && !numbered.join("alpha").exists()
                && !numbered.join(number_raw).exists()
                && (0..model.n_items())
                    .any(|row| model.native_name_at(row).as_deref() == Some(number_raw_target))
        },
        "the confirmed numbering rule published both exact native names",
    );
    assert_eq!(identity(&numbered.join("007-alpha")), normal_identity);
    assert_eq!(identity(&numbered.join(number_raw_target)), raw_identity);
    assert_eq!(
        fs::read(numbered.join("007-alpha")).unwrap(),
        b"numbered normal inode"
    );
    assert_eq!(
        fs::read(numbered.join(number_raw_target)).unwrap(),
        b"numbered raw inode"
    );
    assert!(list.grab_focus());
    assert!(
        std::process::Command::new("xdotool")
            .args(["windowfocus", "--sync", ids.trim()])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("xdotool")
            .args(["key", "--clearmodifiers", "ctrl+z"])
            .status()
            .unwrap()
            .success()
    );
    until(
        || {
            operation_status.text().starts_with("批量撤销重命名")
                && operation_status.text().contains("已撤销重命名 2")
                && numbered.join("alpha").exists()
                && numbered.join(number_raw).exists()
                && !numbered.join("007-alpha").exists()
                && !numbered.join(number_raw_target).exists()
        },
        "real Ctrl+Z restored the original numbered sources",
    );
    assert_eq!(identity(&numbered.join("alpha")), normal_identity);
    assert_eq!(identity(&numbered.join(number_raw)), raw_identity);
    assert_eq!(
        fs::read(numbered.join("alpha")).unwrap(),
        b"numbered normal inode"
    );
    assert_eq!(
        fs::read(numbered.join(number_raw)).unwrap(),
        b"numbered raw inode"
    );
    assert_eq!(identity(&numbered_sentinel), sentinel_identity);
    assert_eq!(
        fs::read(&numbered_sentinel).unwrap(),
        b"numbering target sentinel"
    );
    assert_eq!(fs::read_dir(&numbered).unwrap().count(), 2);
    browser.close();
    println!(
        "GTK4 batch rename: F2 preview and Cancel preserved the exact selection, raw names and original identities"
    );
    println!(
        "GTK4 batch rename: current conflicts blocked confirmation and a late conflict preserved its target while other native entries renamed"
    );
    println!(
        "GTK4 batch rename Undo: navigation kept the original scope, conflicts stayed intact and an explicit retry restored only the retained exact inode"
    );
    println!(
        "GTK4 batch rename chain: safe selected-name dependencies preserved every inode and real Ctrl+Z restored the original names"
    );
    println!(
        "GTK4 batch numbering: visible order assigned padded names despite reverse clicks, conflicts stayed intact and real Ctrl+Z restored exact source inodes"
    );
}

#[test]
#[ignore = "requires a private X11 or native Wayland display (X11 uses xdotool); run in its own process"]
fn native_batch_rename_and_undo_locate_only_verified_names() {
    use std::collections::HashSet;
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("rename-source");
    let elsewhere = fixture.0.join("elsewhere");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("keep"), b"prior view").unwrap();
    let raw = OsStr::from_bytes(b"file-%\x80.txt");
    let folder = OsStr::from_bytes(b"folder-%\x81");
    let link = OsStr::from_bytes(b"link-%\x82");
    let renamed_raw = OsStr::from_bytes(b"done-file-%\x80.txt");
    let renamed_folder = OsStr::from_bytes(b"done-folder-%\x81");
    let renamed_link = OsStr::from_bytes(b"done-link-%\x82");
    fs::write(source.join(raw), b"exact renamed raw payload").unwrap();
    fs::create_dir(source.join(folder)).unwrap();
    fs::write(source.join(folder).join("nested"), b"exact renamed tree").unwrap();
    std::os::unix::fs::symlink("missing", source.join(link)).unwrap();
    let original_ids = [raw, folder, link].map(|name| identity(&source.join(name)));
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.RenameLocateAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let selection = primary_selection(&window);
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let directory_status: gtk::Label = widget(&window, "jwm-files-directory-status");
    let operation_status: gtk::Label = widget(&window, "jwm-files-operation-status");
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &Path, count: u32| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == count
                    && directory_status.text() != "正在读取目录…"
            },
            "exact rename locate location committed",
        )
    };
    let navigate = |path: &Path, count: u32| {
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path, count);
    };
    let selected = || {
        selected_names(&selection, &model)
            .into_iter()
            .collect::<HashSet<_>>()
    };
    let grid = || {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|w| w.is_mapped() && w.is::<gtk::GridView>())
    };
    at(&source, 3);
    selection.select_all();
    action("win.batch-rename");
    until(|| dialog().is_some(), "actual batch rename dialog opened");
    let panel = dialog().unwrap();
    let prefix: gtk::Entry = widget(&panel, "jwm-files-batch-rename-prefix");
    prefix.set_text("done-");
    until(
        || confirm(&panel).is_sensitive(),
        "raw batch prefix preview accepted",
    );
    panel.response(gtk::ResponseType::Accept);
    until(
        || {
            operation_status.text().starts_with("批量重命名")
                && [renamed_raw, renamed_folder, renamed_link]
                    .iter()
                    .all(|name| fs::symlink_metadata(source.join(name)).is_ok())
                && directory_status.text() != "正在读取目录…"
        },
        "actual batch rename completed",
    );
    for (name, id) in [renamed_raw, renamed_folder, renamed_link]
        .into_iter()
        .zip(original_ids)
    {
        assert_eq!(identity(&source.join(name)), id);
    }
    action("win.show-grid");
    until(|| grid().is_some(), "grid enabled before rename locate");
    let open_report = || {
        action("win.batch-copy-result");
        let mut report = None;
        until(
            || {
                report = app.windows().into_iter().find(|w| {
                    w.title().as_deref() == Some(crate::batch_copy_result::TITLE) && w.is_visible()
                });
                report.is_some()
            },
            "latest rename report opened",
        );
        report.unwrap()
    };
    let locate_button = |report: &gtk::Window| {
        let button: gtk::Button = widget(report, "jwm-files-batch-locate-renames");
        assert_eq!(button.label().as_deref(), Some("定位重命名结果"));
        button
    };
    let report = open_report();
    let locate = locate_button(&report);
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    until(|| locate.is_mapped(), "rename locate button mapped");
    locate.emit_clicked();
    at(&source, 3);
    let renamed = HashSet::from([
        renamed_raw.to_os_string(),
        renamed_folder.to_os_string(),
        renamed_link.to_os_string(),
    ]);
    until(
        || selected() == renamed,
        "only verified renamed native entries selected",
    );
    assert!(grid().is_some());
    // Undo publishes a new report whose identities refer to the names actually restored.
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        assert!(grid().unwrap().grab_focus());
        let xdo = |args: &[&str]| {
            let output = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let xid = xdo(&[
            "search",
            "--all",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files · /tmp/",
        ]);
        assert_eq!(xid.lines().count(), 1);
        xdo(&["windowfocus", "--sync", xid.trim()]);
        xdo(&["key", "--clearmodifiers", "ctrl+z"]);
    } else {
        action("win.undo-rename");
    }
    until(
        || {
            operation_status.text().starts_with("批量撤销重命名")
                && operation_status.text().contains("已撤销重命名 3")
                && [raw, folder, link]
                    .iter()
                    .all(|name| fs::symlink_metadata(source.join(name)).is_ok())
                && [renamed_raw, renamed_folder, renamed_link]
                    .iter()
                    .all(|name| fs::symlink_metadata(source.join(name)).is_err())
                && directory_status.text() != "正在读取目录…"
        },
        "batch undo restored exact original names",
    );
    for (name, id) in [raw, folder, link].into_iter().zip(original_ids) {
        assert_eq!(identity(&source.join(name)), id);
    }
    let report = open_report();
    let locate = locate_button(&report);
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    until(|| locate.is_mapped(), "undo result locate button mapped");
    locate.emit_clicked();
    at(&source, 3);
    let originals = HashSet::from([
        raw.to_os_string(),
        folder.to_os_string(),
        link.to_os_string(),
    ]);
    until(
        || selected() == originals,
        "latest undo report selects actual restored raw names",
    );
    assert!(grid().is_some());
    let report = open_report();
    let locate = locate_button(&report);
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    let before = selected();
    let title = window.title();
    let held = fixture.0.join("held-restored-original");
    fs::rename(source.join(raw), &held).unwrap();
    fs::write(source.join(raw), b"replacement stays").unwrap();
    until(|| locate.is_mapped(), "stale undo result button mapped");
    locate.emit_clicked();
    until(
        || directory_status.text() == "重命名结果已变化，无法定位。",
        "replaced restored rename result refused",
    );
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(window.title(), title);
    assert_eq!(model.n_items(), 1);
    assert_eq!(selected(), before);
    assert!(grid().is_some());
    assert_eq!(identity(&held), original_ids[0]);
    assert_eq!(fs::read(&held).unwrap(), b"exact renamed raw payload");
    assert_eq!(fs::read(source.join(raw)).unwrap(), b"replacement stays");
    window.close();
    println!(
        "GTK4 batch rename locate: exact verified raw names and identities after rename and Undo, grid retained, stale restored output refused without changing prior view"
    );
}
