use crate::{copy_ui, row_model};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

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
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "device release timed out: {description}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn command(program: &str, arguments: &[&std::ffi::OsStr]) -> std::process::Output {
    Command::new(program).args(arguments).output().unwrap()
}

fn mounted_source(path: &Path) -> Option<String> {
    let result = Command::new("findmnt")
        .args(["-rn", "-M"])
        .arg(path)
        .args(["-o", "SOURCE"])
        .output()
        .unwrap();
    result
        .status
        .success()
        .then(|| String::from_utf8(result.stdout).unwrap().trim().into())
}

fn primary_selection(window: &gtk::Window) -> gtk::MultiSelection {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find_map(|list| list.model().and_downcast::<gtk::MultiSelection>())
        .unwrap()
}

fn committed(window: &gtk::Window, path: &Path, marker: &str) -> bool {
    if !window.is_mapped()
        || window.title().as_deref() != Some(crate::browser_title(path.as_os_str()).as_str())
    {
        return false;
    }
    descendants(window.upcast_ref()).into_iter().any(|widget| {
        let Ok(list) = widget.downcast::<gtk::ListView>() else {
            return false;
        };
        let Some(selection) = list.model().and_downcast::<gtk::MultiSelection>() else {
            return false;
        };
        let Some(model) = selection.model().and_downcast::<row_model::FileRowModel>() else {
            return false;
        };
        (0..model.n_items())
            .any(|index| model.native_name_at(index).as_deref() == Some(marker.as_ref()))
    })
}

#[test]
#[ignore = "requires private X11 and the guarded disposable ext4 device-release harness"]
fn open_browser_windows_release_the_exact_mount_before_unmount() {
    let fixture = PathBuf::from(std::env::var_os("JWM_FILE_DEVICE_RELEASE_FIXTURE").unwrap());
    assert_eq!(fixture.parent(), Some(Path::new("/tmp")));
    assert!(
        fixture
            .file_name()
            .unwrap()
            .as_encoded_bytes()
            .starts_with(b"jwm-files-device-release.")
    );
    let volume = fixture.join("volume");
    let image = fixture.join("device.ext4");
    let device = mounted_source(&volume).expect("the dedicated fixture volume is mounted");
    assert!(device.strip_prefix("/dev/loop").is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    }));
    let result = Command::new("sudo")
        .args([
            "-n",
            "losetup",
            "--list",
            "--noheadings",
            "--output",
            "BACK-FILE",
        ])
        .arg(&device)
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        image.to_str().unwrap()
    );

    let home = fixture.join("home");
    let unrelated = fixture.join("unrelated");
    let first_path = volume.join("source-a");
    let aliased = volume.join("source-b");
    let rename_path = volume.join("rename-history");
    let second_path = fixture.join("source-b-link");
    for directory in [&home, &unrelated, &first_path, &aliased, &rename_path] {
        fs::create_dir(directory).unwrap();
    }
    symlink(&aliased, &second_path).unwrap();
    assert_ne!(
        fs::metadata(&volume).unwrap().dev(),
        fs::metadata(&home).unwrap().dev()
    );
    fs::write(home.join("home-marker"), b"home").unwrap();
    fs::write(unrelated.join("keep.txt"), b"unrelated contents").unwrap();
    fs::write(first_path.join("one.txt"), b"first volume contents").unwrap();
    fs::write(second_path.join("two.txt"), b"second volume contents").unwrap();
    fs::write(rename_path.join("a.txt"), b"first rename history").unwrap();
    fs::write(rename_path.join("b.txt"), b"second rename history").unwrap();
    let trash = volume.join(format!(".Trash-{}", fs::metadata(&volume).unwrap().uid()));
    for directory in [trash.clone(), trash.join("files"), trash.join("info")] {
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
    }
    for item in 0..=jwm_file_core::HOME_TRASH_INSPECT_LIMIT {
        fs::File::create(trash.join("files").join(format!("item-{item}"))).unwrap();
    }

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DeviceReleaseAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    let open = |path: &Path| {
        let previous = app.windows();
        crate::open_window(&app, path, &home, &[], &buffer);
        app.windows()
            .into_iter()
            .find(|window| !previous.contains(window))
            .unwrap()
    };
    let first = open(&first_path);
    let second = open(&second_path);
    let other = open(&unrelated);
    let renamed = open(&rename_path);
    until(
        || {
            committed(&first, &first_path, "one.txt")
                && committed(&second, &second_path, "two.txt")
                && committed(&other, &unrelated, "keep.txt")
                && committed(&renamed, &rename_path, "a.txt")
        },
        "three exact directories committed in independent browser windows",
    );

    // Prove this process really holds the mounted filesystem before release.
    let refused = command(
        "sudo",
        &[
            "-n".as_ref(),
            "umount".as_ref(),
            "--".as_ref(),
            volume.as_os_str(),
        ],
    );
    assert!(
        !refused.status.success(),
        "the mounted browser contexts must initially hold the volume"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("busy"),
        "ordinary unmount failed for an unexpected reason: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(mounted_source(&volume).as_deref(), Some(device.as_str()));

    gtk::prelude::WidgetExt::activate_action(&first, "win.new-folder", None).unwrap();
    let modal = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|widget| {
                let dialog = widget.downcast::<gtk::Dialog>().ok()?;
                (dialog.is_visible() && dialog.title().as_deref() == Some("JWM Files · New Folder"))
                    .then_some(dialog)
            })
    };
    until(
        || modal().is_some_and(|dialog| dialog.is_mapped()),
        "editing dialog blocks detaching its source",
    );
    let refusal = glib::MainContext::default().block_on(crate::device_release::prepare(
        volume.clone(),
        gio::Cancellable::new(),
    ));
    assert!(
        refusal.is_err(),
        "an active editing dialog must keep its volume attached"
    );
    assert!(committed(&first, &first_path, "one.txt"));
    modal().unwrap().response(gtk::ResponseType::Cancel);
    until(|| modal().is_none(), "cancelled editing dialog has closed");

    let cancelled = gio::Cancellable::new();
    cancelled.cancel();
    assert!(
        glib::MainContext::default()
            .block_on(crate::device_release::prepare(volume.clone(), cancelled))
            .is_err()
    );
    assert!(committed(&other, &unrelated, "keep.txt"));

    primary_selection(&renamed).select_all();
    gtk::prelude::WidgetExt::activate_action(&renamed, "win.rename", None).unwrap();
    let rename_dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
            .find(|dialog| {
                dialog.is_mapped() && dialog.title().as_deref() == Some("JWM Files · Batch Rename")
            })
    };
    until(
        || rename_dialog().is_some(),
        "the mount's two files opened batch rename",
    );
    let rename_dialog = rename_dialog().unwrap();
    let prefix = descendants(rename_dialog.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let entry = widget.downcast::<gtk::Entry>().ok()?;
            (entry.widget_name() == "jwm-files-batch-rename-prefix").then_some(entry)
        })
        .unwrap();
    prefix.set_text("renamed-");
    until(
        || {
            rename_dialog
                .widget_for_response(gtk::ResponseType::Accept)
                .is_some_and(|button| button.is_sensitive())
        },
        "the mount's batch rename passed its target check",
    );
    rename_dialog.response(gtk::ResponseType::Accept);
    let renamed_paths = [
        rename_path.join("renamed-a.txt"),
        rename_path.join("renamed-b.txt"),
    ];
    until(
        || {
            renamed_paths.iter().all(|path| path.exists())
                && committed(&renamed, &rename_path, "renamed-a.txt")
        },
        "the grouped rename completed on the disposable mount",
    );
    gtk::prelude::WidgetExt::activate_action(&renamed, "win.location", None).unwrap();
    let address = descendants(renamed.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    address.set_text(&crate::native_path::path_text(&unrelated).0);
    address.emit_activate();
    until(
        || committed(&renamed, &unrelated, "keep.txt"),
        "the renamed window left the mount while retaining its Undo history",
    );
    let pinned = |path: &Path| {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .any(|target| target == path)
    };
    assert!(
        renamed_paths.iter().all(|path| pinned(path)),
        "the grouped Undo history must retain both exact renamed inodes"
    );

    primary_selection(&first).select_item(0, true);
    gtk::prelude::WidgetExt::activate_action(&first, "win.copy-file", None).unwrap();
    assert!(copy_ui::clipboard_source_paths(&buffer).contains(&first_path));

    gtk::prelude::WidgetExt::activate_action(&first, "win.volume-trash", None).unwrap();
    let panel = |title: &str| {
        app.windows()
            .into_iter()
            .find(|window| window.is_mapped() && window.title().as_deref() == Some(title))
    };
    until(
        || {
            panel(crate::trash_ui::VOLUME_TITLE).is_some_and(|window| {
                descendants(window.upcast_ref()).into_iter().any(|widget| {
                    widget.downcast::<gtk::Button>().is_ok_and(|button| {
                        button.label().as_deref() == Some("下一批") && button.is_sensitive()
                    })
                })
            })
        },
        "the volume Trash kept an idle next-page cursor",
    );
    gtk::prelude::WidgetExt::activate_action(&first, "win.search-subdirectories", None).unwrap();
    let search_title = "JWM Files · 查找子目录文件名";
    until(
        || {
            panel(search_title).is_some_and(|window| {
                descendants(window.upcast_ref()).into_iter().any(|widget| {
                    widget.downcast::<gtk::Label>().is_ok_and(|label| {
                        label.widget_name() == "jwm-files-index-status"
                            && label.text().starts_with("目录已读取")
                    })
                })
            })
        },
        "idle recursive search retains its selected root",
    );
    let lease = glib::MainContext::default()
        .block_on(crate::device_release::prepare(
            volume.clone(),
            gio::Cancellable::new(),
        ))
        .expect("the app released all browser-owned contexts on the selected volume");
    until(
        || committed(&first, &home, "home-marker") && committed(&second, &home, "home-marker"),
        "affected windows returned to the registered home directory",
    );
    assert!(panel(crate::trash_ui::VOLUME_TITLE).is_none());
    assert!(panel(search_title).is_none());
    assert!(copy_ui::clipboard_source_paths(&buffer).is_empty());
    assert!(crate::device_release::is_preparing(&second_path));
    assert!(committed(&other, &unrelated, "keep.txt"));
    assert!(committed(&renamed, &unrelated, "keep.txt"));
    assert!(
        renamed_paths.iter().all(|path| !pinned(path)),
        "device preparation must release grouped rename pins after navigation"
    );
    assert!(first.is_mapped() && second.is_mapped() && other.is_mapped());

    assert_eq!(mounted_source(&volume).as_deref(), Some(device.as_str()));
    let unmounted = command(
        "sudo",
        &[
            "-n".as_ref(),
            "umount".as_ref(),
            "--".as_ref(),
            volume.as_os_str(),
        ],
    );
    assert!(
        unmounted.status.success(),
        "ordinary unmount must succeed after releasing app-owned contexts: {}",
        String::from_utf8_lossy(&unmounted.stderr)
    );
    assert!(mounted_source(&volume).is_none());
    drop(lease);
    assert!(!crate::device_release::is_preparing(&second_path));
    assert!(committed(&other, &unrelated, "keep.txt"));
    assert_eq!(
        fs::read(unrelated.join("keep.txt")).unwrap(),
        b"unrelated contents"
    );
    first.close();
    second.close();
    other.close();
    renamed.close();
    println!(
        "GTK4 device release: native and symlink windows, clipboard, Trash, search and grouped rename history released the mount"
    );
}
