use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::DirBuilderExt},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn descendants(w: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![w.clone()];
    let mut next = w.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        found.extend(descendants(&child));
    }
    found
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "selection actions timed out: {why}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn settle() {
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn menu_has(menu: &gio::MenuModel, label: &str) -> bool {
    (0..menu.n_items()).any(|i| {
        menu.item_attribute_value(i, "label", None)
            .and_then(|v| v.str().map(str::to_owned))
            .as_deref()
            == Some(label)
            || ["submenu", "section"].into_iter().any(|link| {
                menu.item_link(i, link)
                    .is_some_and(|child| menu_has(&child, label))
            })
    })
}
#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_selection_actions_preserve_exact_visible_scope_and_text_shortcuts() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-selection-actions-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    let empty = fixture.0.join("empty");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&empty).unwrap();
    let raw = OsString::from_vec(b"raw-%\x80".to_vec());
    let peer = OsString::from("raw-%�");
    let literal = OsString::from(r"raw-%\x80");
    for name in [&raw, &peer, &literal] {
        fs::write(source.join(name), b"exact").unwrap();
    }
    fs::create_dir(source.join("directory")).unwrap();
    fs::write(source.join(".hidden"), b"hidden").unwrap();
    for i in 0..170 {
        fs::write(source.join(format!("bulk-{i:03}")), b"bulk").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SelectionActionsAcceptance")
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
    let restore_action = window
        .downcast_ref::<gtk::ApplicationWindow>()
        .unwrap()
        .lookup_action("restore-selection")
        .unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let ready = || {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == "jwm-files-directory-status")
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap()
            .text()
            != "正在读取目录…"
    };
    until(
        || model.n_items() == 174 && ready(),
        "visible native source committed",
    );
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let visible = || {
        (0..model.n_items())
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<HashSet<_>>()
    };
    let selected = || {
        (0..model.n_items())
            .filter(|i| selection.is_selected(*i))
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<HashSet<_>>()
    };
    let rank = |name: &OsString| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_ref() == Some(name))
            .unwrap()
    };
    let x11 = std::env::var("GDK_BACKEND").as_deref() == Ok("x11");
    let xdo = |args: &[&str]| {
        let out = std::process::Command::new("xdotool")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let key = |key: &str| {
        let xid = xdo(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files",
        ]);
        assert_eq!(xid.lines().count(), 1);
        xdo(&["windowfocus", "--sync", xid.trim()]);
        xdo(&["key", "--clearmodifiers", key]);
    };
    let primary =
        || {
            descendants(window.upcast_ref())
                .into_iter()
                .find(|w| {
                    w.is_mapped()
                        && (w.clone().downcast::<gtk::ListView>().ok().is_some_and(|v| {
                            v.model().is_some_and(|m| m.is::<gtk::MultiSelection>())
                        }) || w.clone().downcast::<gtk::GridView>().ok().is_some_and(|v| {
                            v.model().is_some_and(|m| m.is::<gtk::MultiSelection>())
                        }))
                })
                .unwrap()
        };
    let invoke = |shortcut: &str, name: &str| {
        assert!(primary().grab_focus());
        if x11 {
            key(shortcut);
        } else {
            action(name);
        }
    };
    assert!(
        descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::MenuButton>().ok())
            .filter_map(|b| b.menu_model())
            .any(|menu| menu_has(&menu, "选择")),
        "action menu exposes selection submenu"
    );
    for mode in 0..3 {
        if mode == 1 {
            action("win.listing-details");
        }
        if mode == 2 {
            action("win.show-grid");
            until(|| primary().is::<gtk::GridView>(), "grid mapped");
        }
        selection.select_item(rank(&raw), true);
        selection.select_item(rank(&literal), false);
        let initial = selected();
        assert_eq!(initial, HashSet::from([raw.clone(), literal.clone()]));
        invoke("ctrl+i", "win.invert-selection");
        let complement = visible()
            .difference(&initial)
            .cloned()
            .collect::<HashSet<_>>();
        until(|| selected() == complement, "exact visible complement");
        assert!(selected().contains(&peer));
        invoke("ctrl+i", "win.invert-selection");
        until(
            || selected() == initial,
            "second invert restored exact raw/literal group",
        );
        invoke("ctrl+a", "win.select-all");
        until(
            || selected() == visible(),
            "all174 model rows beyond realized viewport selected",
        );
        invoke("ctrl+shift+a", "win.clear-selection");
        until(|| selected().is_empty(), "clear selection key");
        assert!(restore_action.is_enabled());
        if mode == 0 {
            action("win.show-grid");
            until(
                || primary().is::<gtk::GridView>(),
                "switch views without changing the bulk checkpoint",
            );
        }
        if x11 && mode == 0 {
            let activations = std::rc::Rc::new(std::cell::Cell::new(0));
            let restore = restore_action.downcast_ref::<gio::SimpleAction>().unwrap();
            let signal = restore.connect_activate({
                let activations = activations.clone();
                move |_, _| activations.set(activations.get() + 1)
            });
            assert!(primary().grab_focus());
            xdo(&[
                "keydown",
                "ctrl+alt+z",
                "sleep",
                "1.1",
                "keyup",
                "ctrl+alt+z",
            ]);
            settle();
            restore.disconnect(signal);
            assert_eq!(
                activations.get(),
                1,
                "holding restore toggled the selection"
            );
        } else {
            invoke("ctrl+alt+z", "win.restore-selection");
        }
        until(
            || selected() == visible(),
            "restore the cleared exact native selection",
        );
        if mode == 0 {
            action("win.show-list");
            until(
                || primary().is::<gtk::ListView>(),
                "return to list with the restored selection",
            );
        }
        invoke("ctrl+alt+z", "win.restore-selection");
        until(
            || selected().is_empty(),
            "restore toggles back to the cleared set",
        );
        if mode == 0 {
            invoke("ctrl+alt+z", "win.restore-selection");
            until(
                || selected() == visible(),
                "bulk selection restored before a manual change",
            );
            selection.select_item(rank(&raw), true);
            assert!(!restore_action.is_enabled());
            let _ =
                gtk::prelude::WidgetExt::activate_action(&window, "win.restore-selection", None);
            assert_eq!(selected(), HashSet::from([raw.clone()]));
        }
    }
    let hidden = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|w| {
            let t = w.downcast::<gtk::ToggleButton>().ok()?;
            (t.label().as_deref() == Some("隐藏项")).then_some(t)
        })
        .unwrap();
    hidden.set_active(true);
    until(
        || model.n_items() == 175 && ready(),
        "hidden snapshot committed",
    );
    selection.select_item(rank(&raw), true);
    let initial = selected();
    invoke("ctrl+i", "win.invert-selection");
    until(
        || {
            selected()
                == visible()
                    .difference(&initial)
                    .cloned()
                    .collect::<HashSet<_>>()
        },
        "hidden entry belongs to exact complement",
    );
    assert!(selected().contains(&OsString::from(".hidden")));
    hidden.set_active(false);
    until(
        || model.n_items() == 174 && ready(),
        "hidden toggle restored visible scope",
    );
    invoke("ctrl+a", "win.select-all");
    until(|| selected() == visible(), "all excludes hidden entry");
    assert!(!selected().contains(&OsString::from(".hidden")));
    if x11 {
        let before = selected();
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text("editable native text");
        assert!(entry.grab_focus());
        key("ctrl+a");
        until(
            || entry.selection_bounds() == Some((0, 20)),
            "address CtrlA remains native text selection",
        );
        key("ctrl+i");
        key("ctrl+shift+a");
        key("ctrl+alt+z");
        settle();
        assert_eq!(selected(), before);
        key("Escape");
        settle();
        action("win.find-in-folder");
        let finder = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| {
                let e = w.downcast::<gtk::SearchEntry>().ok()?;
                (e.widget_name() == "jwm-files-folder-find-input").then_some(e)
            })
            .unwrap();
        until(|| finder.is_mapped(), "finder mapped");
        finder.set_text("unmatched editable query");
        assert!(finder.grab_focus());
        key("ctrl+a");
        until(
            || finder.selection_bounds().is_some(),
            "finder CtrlA remains native",
        );
        key("ctrl+i");
        key("ctrl+shift+a");
        settle();
        assert_eq!(selected(), before);
        key("Escape");
        settle();
    }
    if x11 {
        let before = selected();
        action("win.comparison-pane");
        let mut pane = None;
        until(
            || {
                pane = descendants(window.upcast_ref())
                    .into_iter()
                    .find(|w| w.has_css_class(crate::comparison::FOCUS_CLASS) && w.is_mapped());
                pane.is_some()
            },
            "comparison pane mapped",
        );
        let refresh = descendants(&pane.unwrap())
            .into_iter()
            .find_map(|w| {
                let b = w.downcast::<gtk::Button>().ok()?;
                (b.label().as_deref() == Some("刷新")).then_some(b)
            })
            .unwrap();
        assert!(refresh.grab_focus());
        assert!(crate::comparison::has_focus(&window));
        key("ctrl+a");
        key("ctrl+i");
        key("ctrl+shift+a");
        settle();
        assert_eq!(
            selected(),
            before,
            "comparison focus cannot dispatch primary selection shortcuts"
        );
        action("win.comparison-pane");
    }
    invoke("ctrl+shift+a", "win.clear-selection");
    until(
        || selected().is_empty(),
        "empty selection before paused find",
    );
    action("win.find-in-folder");
    let finder = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-folder-find-input")
        .unwrap()
        .downcast::<gtk::SearchEntry>()
        .unwrap();
    until(|| finder.is_mapped(), "paused finder mapped");
    finder.set_text("bulk-");
    let (release, done) = crate::find_in_folder::pause_next_query();
    finder.emit_activate();
    invoke("ctrl+shift+a", "win.clear-selection");
    assert!(selected().is_empty());
    release.send(()).unwrap();
    until(|| done.try_recv().is_ok(), "paused query worker finished");
    let find_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-folder-find-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || find_status.text().contains("170"),
        "old query results remain available",
    );
    settle();
    assert!(
        selected().is_empty(),
        "late search intent cannot undo explicit clear of an already empty selection"
    );

    // Same-kind selection must use native extension bytes. Invalid UTF-8
    // suffixes remain separate from extensionless and replacement-char names.
    let native_extensions = [
        OsString::from_vec(b"first.\x80PNG".to_vec()),
        OsString::from_vec(b"second.\x80png".to_vec()),
        OsString::from_vec(b"different.\x81png".to_vec()),
    ];
    let upper = OsString::from("upper.ÉXT");
    let upper_peer = OsString::from("upper-peer.Éxt");
    let lower = OsString::from("lower.éxt");
    let extensionless = OsString::from("README");
    let lookalike = OsString::from("lookalike.�png");
    for name in
        native_extensions
            .iter()
            .chain([&upper, &upper_peer, &lower, &extensionless, &lookalike])
    {
        fs::write(source.join(name), b"native extension fixture").unwrap();
    }
    fs::create_dir(source.join(OsString::from_vec(b"folder.\x80png".to_vec()))).unwrap();
    std::os::unix::fs::symlink(
        &native_extensions[0],
        source.join(OsString::from_vec(b"link.\x80png".to_vec())),
    )
    .unwrap();
    action("win.refresh");
    until(
        || model.n_items() == 184 && ready(),
        "native extension snapshot committed",
    );
    let expected_extensions =
        HashSet::from([native_extensions[0].clone(), native_extensions[1].clone()]);
    for mode in 0..3 {
        action(if mode == 2 {
            "win.show-grid"
        } else {
            "win.show-list"
        });
        if mode == 1 {
            action("win.listing-details");
        }
        until(
            || primary().is::<gtk::GridView>() == (mode == 2),
            "native extension view mapped",
        );
        for (anchor, expected) in [
            (&native_extensions[0], expected_extensions.clone()),
            (
                &native_extensions[2],
                HashSet::from([native_extensions[2].clone()]),
            ),
            (&upper, HashSet::from([upper.clone(), upper_peer.clone()])),
            (&lower, HashSet::from([lower.clone()])),
            (&lookalike, HashSet::from([lookalike.clone()])),
        ] {
            selection.select_item(rank(anchor), true);
            invoke("ctrl+shift+m", "win.select-same-kind");
            until(
                || selected() == expected,
                "same-kind shortcut kept exact native extensions",
            );
            if expected.len() > 1 {
                invoke("ctrl+alt+z", "win.restore-selection");
                until(
                    || selected() == HashSet::from([anchor.clone()]),
                    "restore the exact anchor before same-kind expansion",
                );
                invoke("ctrl+alt+z", "win.restore-selection");
                until(|| selected() == expected, "reapply the same-kind expansion");
            }
        }
        selection.select_item(rank(&extensionless), true);
        invoke("ctrl+shift+m", "win.select-same-kind");
        until(
            || selected().len() == 174,
            "extensionless rows excluded all native and Unicode suffixes",
        );
        assert!(selected().contains(&raw));
        assert!(!selected().contains(&native_extensions[0]));
        assert!(!selected().contains(&native_extensions[2]));
    }
    if x11 {
        let primary_selection = selected();
        action("win.comparison-pane");
        let named = |name: &str| {
            descendants(window.upcast_ref())
                .into_iter()
                .find(|widget| widget.widget_name() == name && widget.is_mapped())
        };
        until(
            || named("jwm-files-comparison-list").is_some(),
            "comparison extension view mapped",
        );
        named("jwm-files-comparison-edit-path")
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap()
            .emit_clicked();
        let address = named("jwm-files-comparison-path-entry")
            .unwrap()
            .downcast::<gtk::Entry>()
            .unwrap();
        address.set_text(&crate::native_path::path_text(&source).0);
        address.emit_activate();
        let list = named("jwm-files-comparison-list")
            .unwrap()
            .downcast::<gtk::ListView>()
            .unwrap();
        let comparison = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
        let rows = comparison.model().and_downcast::<FileRowModel>().unwrap();
        until(
            || rows.n_items() == 184,
            "comparison loaded the native extension fixture",
        );
        let index = (0..rows.n_items())
            .find(|&index| rows.native_name_at(index).as_ref() == Some(&native_extensions[0]))
            .unwrap();
        comparison.select_item(index, true);
        assert!(list.grab_focus());
        key("ctrl+shift+m");
        until(
            || {
                (0..rows.n_items())
                    .filter(|&index| comparison.is_selected(index))
                    .map(|index| rows.native_name_at(index).unwrap())
                    .collect::<HashSet<_>>()
                    == expected_extensions
            },
            "comparison shortcut shares the exact native extension grouping",
        );
        assert_eq!(selected(), primary_selection);
        action("win.comparison-pane");
    }
    action("win.location");
    let entry = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|w| w.downcast::<gtk::Entry>().ok())
        .unwrap();
    entry.set_text(&crate::native_path::path_text(&empty).0);
    entry.emit_activate();
    let pending = selection.selection().copy();
    action("win.select-all");
    action("win.invert-selection");
    action("win.clear-selection");
    assert!(
        selection.selection().equals(&pending),
        "pending scan refuses selection actions"
    );
    until(
        || model.n_items() == 0 && ready(),
        "empty destination committed",
    );
    assert!(!restore_action.is_enabled());
    assert!(selected().is_empty());
    window.close();
    println!(
        "GTK4 selection actions: exact visible sets and native extensions across list/details/grid/comparison, hidden scope, native text keys and pending scan refusal"
    );
}
