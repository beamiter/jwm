use super::*;

struct NestedJwmInput {
    tool: PathBuf,
    host_display: String,
    outer: String,
}

impl NestedJwmInput {
    fn from_fixture() -> Option<Self> {
        let tool = PathBuf::from(std::env::var_os("JWM_FILES_KEY_JWM_TOOL")?);
        let outer = std::env::var("JWM_FILES_KEY_PARENT_WINDOW").unwrap();
        let host_display = std::env::var("JWM_FILES_KEY_PARENT_DISPLAY").unwrap();
        assert!(tool.is_absolute() && tool.is_file());
        assert!(outer.parse::<u64>().is_ok());
        assert!(
            host_display
                .strip_prefix(':')
                .is_some_and(|n| n.parse::<u32>().is_ok())
        );
        assert!(
            std::env::var_os("DISPLAY").is_none(),
            "GTK fixture must use native Wayland"
        );
        let root = PathBuf::from(std::env::var_os("JWM_FILES_KEY_FIXTURE_ROOT").unwrap());
        assert!(
            root.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("jwm-files-wayland-"))
        );
        assert_eq!(
            PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()),
            root.join("runtime")
        );
        Some(Self {
            tool,
            host_display,
            outer,
        })
    }

    fn msg(&self, name: &str, args: Option<&str>) -> serde_json::Value {
        let mut cmd = std::process::Command::new("timeout");
        cmd.args(["5s"])
            .arg(&self.tool)
            .args(["msg", name, "--raw"]);
        if let Some(args) = args {
            cmd.args(["--args", args]);
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "private jwm-tool {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let r: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            r["success"].as_bool().unwrap_or(false),
            "private JWM operation failed: {r}"
        );
        r["data"].clone()
    }

    fn matching_window(
        &self,
        mut filter: impl FnMut(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let data = self.msg("get_windows", None);
        let mut rows = data.as_array().unwrap().iter().filter(|row| {
            row["pid"].as_u64() == Some(u64::from(std::process::id())) && filter(row)
        });
        let row = rows.next().expect("window from private JWM GTK test PID");
        assert!(rows.next().is_none(), "ambiguous private JWM window");
        assert_eq!(row["is_on_view"].as_bool(), Some(true));
        row.clone()
    }

    fn placed(&self, subject: &Pane, peer: &Pane) -> u64 {
        let find = |pane: &Pane| {
            let title = pane.window.title().unwrap();
            self.matching_window(|v| v["name"].as_str() == Some(title.as_str()))
        };
        let a = find(subject);
        let b = find(peer);
        let rect = |v: &serde_json::Value| ["x", "y", "w", "h"].map(|k| v[k].as_i64().unwrap());
        let (ar, br) = (rect(&a), rect(&b));
        assert!(ar[2] >= 250 && br[2] >= 250 && ar[3] >= 250 && br[3] >= 250);
        assert!(
            ar[0] + ar[2] <= br[0]
                || br[0] + br[2] <= ar[0]
                || ar[1] + ar[3] <= br[1]
                || br[1] + br[3] <= ar[1],
            "expected two non-overlapping JWM client windows, got {ar:?} and {br:?}"
        );
        let (subject, peer) = (a["id"].as_u64().unwrap(), b["id"].as_u64().unwrap());
        assert_ne!(subject, peer);
        println!(
            "files-two-window-native-jwm-placement subject={subject} peer={peer} subject_rect={ar:?} peer_rect={br:?}"
        );
        subject
    }

    fn focus(&self, id: u64) {
        self.host(&["windowfocus", "--sync", &self.outer]);
        self.msg(
            "focus_window",
            Some(&serde_json::json!({"id": id}).to_string()),
        );
        self.assert_focused(id);
    }

    fn assert_focused(&self, id: u64) {
        let row = self.matching_window(|v| v["id"].as_u64() == Some(id));
        assert_eq!(row["is_focused"].as_bool(), Some(true));
        assert_eq!(self.host(&["getwindowfocus"]).trim(), self.outer);
    }

    fn host(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("timeout")
            .args(["5s", "xdotool"])
            .args(args)
            .env("DISPLAY", &self.host_display)
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "private JWM X11 parent {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

struct SwayInput {
    socket: PathBuf,
}

impl SwayInput {
    fn private() -> Self {
        use std::os::unix::fs::FileTypeExt;
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
        assert!(
            runtime
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("jwm-wayland."))
        );
        let mut sockets = fs::read_dir(runtime).unwrap().filter_map(|entry| {
            let entry = entry.unwrap();
            let filename = entry.file_name();
            let name = filename.to_str()?;
            (name.starts_with("sway-ipc.")
                && name.ends_with(".sock")
                && entry.file_type().unwrap().is_socket())
            .then(|| entry.path())
        });
        let socket = sockets.next().expect("the private Sway IPC socket");
        assert!(sockets.next().is_none());
        Self { socket }
    }

    fn call(&self, args: &[&str]) -> serde_json::Value {
        let output = std::process::Command::new("timeout")
            .args(["5s", "swaymsg", "-r", "-s"])
            .arg(&self.socket)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "private swaymsg {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("Sway JSON")
    }

    fn node(&self, mut matches: impl FnMut(&serde_json::Value) -> bool) -> serde_json::Value {
        fn collect<'a>(
            node: &'a serde_json::Value,
            matches: &mut impl FnMut(&serde_json::Value) -> bool,
            result: &mut Vec<&'a serde_json::Value>,
        ) {
            if matches(node) {
                result.push(node);
            }
            for key in ["nodes", "floating_nodes"] {
                if let Some(children) = node[key].as_array() {
                    for child in children {
                        collect(child, matches, result);
                    }
                }
            }
        }
        let tree = self.call(&["-t", "get_tree"]);
        let mut nodes = Vec::new();
        collect(&tree, &mut matches, &mut nodes);
        assert_eq!(nodes.len(), 1, "unique current native Sway node");
        nodes[0].clone()
    }

    fn mapped(&self, pane: &Pane) -> serde_json::Value {
        let title = pane.window.title().unwrap();
        let node = self.node(|node| {
            node["shell"].as_str() == Some("xdg_shell")
                && node["name"].as_str() == Some(title.as_str())
                && node["pid"].as_u64() == Some(u64::from(std::process::id()))
        });
        assert_eq!(node["visible"].as_bool(), Some(true));
        node
    }

    fn focus(&self, id: u64) {
        let command = format!("[con_id={id}] focus");
        let result = self.call(&[&command]);
        assert!(
            result
                .as_array()
                .unwrap()
                .iter()
                .all(|x| x["success"].as_bool() == Some(true))
        );
        self.assert_focused(id);
    }

    fn assert_focused(&self, id: u64) {
        let node = self.node(|node| node["id"].as_u64() == Some(id));
        assert_eq!(
            node["focused"].as_bool(),
            Some(true),
            "target Sway surface lost focus"
        );
    }
}

fn assert_sway_placement(sway: &SwayInput, left: &Pane, right: &Pane) -> (u64, u64) {
    let nodes = [sway.mapped(left), sway.mapped(right)];
    let rect = |node: &serde_json::Value| {
        ["x", "y", "width", "height"].map(|k| node["rect"][k].as_i64().expect("Sway rect"))
    };
    let (a, b) = (rect(&nodes[0]), rect(&nodes[1]));
    assert!(a[2] > 0 && b[2] > 0 && a[3] > 0 && b[3] > 0);
    assert!(
        (a[0] + a[2] <= b[0] || b[0] + b[2] <= a[0]) && a[1] < b[1] + b[3] && b[1] < a[1] + a[3],
        "expected side-by-side Sway windows, got {a:?} and {b:?}"
    );
    let ids = nodes.map(|node| node["id"].as_u64().unwrap());
    assert_ne!(ids[0], ids[1]);
    println!(
        "files-two-window-wayland-placement subject={} peer={} subject_rect={a:?} peer_rect={b:?} shell=xdg_shell",
        ids[0], ids[1]
    );
    (ids[0], ids[1])
}

#[derive(Clone, Copy)]
struct KeyReceipt {
    at: Instant,
    provisional: bool,
    rows: u32,
    focused: bool,
}

#[test]
#[ignore = "opt-in native keyboard test: private X11 or nested Wayland and session bus"]
fn concurrent_native_keyboard() {
    let wayland = std::env::var("GDK_BACKEND").as_deref() == Ok("wayland");
    let display = std::env::var(if wayland {
        "WAYLAND_DISPLAY"
    } else {
        "DISPLAY"
    })
    .expect("private display");
    assert_eq!(
        std::env::var("JWM_FILES_TWO_WINDOW_KEY_PRIVATE_DISPLAY").as_deref(),
        Ok(display.as_str())
    );
    assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some());
    gtk::init().unwrap();
    assert_eq!(
        gtk::gdk::Display::default().unwrap().type_().name(),
        if wayland {
            "GdkWaylandDisplay"
        } else {
            "GdkX11Display"
        }
    );
    let root = Fixture::new();
    let anchors = [
        fixture(&root.0, "left-key-anchor", 1),
        fixture(&root.0, "right-key-anchor", 1),
    ];
    let targets = [
        fixture(&root.0, "left-key-large", 100_000),
        fixture(&root.0, "right-key-large", 100_000),
    ];
    let replacement = fixture(&root.0, "key-replacement", 1);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TwoWindowKeyboard")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    let left = Pane::open(&app, &anchors[0].path, &root.0);
    let right = Pane::open(&app, &anchors[1].path, &root.0);
    confirm_native_listing(&left.window, &anchors[0].path, &anchors[0].marker);
    confirm_native_listing(&right.window, &anchors[1].path, &anchors[1].marker);
    let nested = NestedJwmInput::from_fixture();
    assert!(nested.is_none() || wayland);
    let jwm_subject = nested.as_ref().map(|jwm| jwm.placed(&left, &right));
    let sway = (wayland && nested.is_none()).then(SwayInput::private);
    let sway_left = sway
        .as_ref()
        .map(|s| assert_sway_placement(s, &left, &right).0);
    let left_id = (!wayland).then(|| {
        let id = place(&left.window, 15);
        let _ = place(&right.window, 975);
        id
    });
    for (pane, target) in [(&left, &targets[0]), (&right, &targets[1])] {
        let frames = Receipt::observe(pane, target);
        pane.navigate(&target.path);
        frames.wait();
        frames.clock.disconnect(frames.handler);
    }

    let focus = || {
        if let Some(jwm) = &nested {
            jwm.focus(jwm_subject.unwrap());
        } else if let Some(sway) = &sway {
            sway.focus(sway_left.unwrap());
        } else {
            let id = left_id.as_deref().unwrap();
            xdotool(&["windowfocus", "--sync", id]);
            assert_eq!(xdotool(&["getwindowfocus"]).trim(), id);
        }
        until(|| left.window.is_active());
    };
    let reset = |pane: &Pane, anchor: &Target| {
        let frames = Receipt::observe(pane, anchor);
        pane.navigate(&anchor.path);
        frames.wait();
        frames.clock.disconnect(frames.handler);
    };

    let trial = |sample: usize, mode: &str| {
        reset(&left, &anchors[0]);
        reset(&right, &anchors[1]);
        focus();
        let selection = left
            .list
            .model()
            .and_downcast::<gtk::MultiSelection>()
            .expect("committed selection");
        assert!(selection.selection().is_empty());
        let rows = committed_rows(&left.list).unwrap();
        let received = Rc::new(Cell::<Option<KeyReceipt>>::new(None));
        let selected_at = Rc::new(Cell::<Option<Instant>>::new(None));
        let event = gtk::EventControllerKey::new();
        event.set_propagation_phase(gtk::PropagationPhase::Capture);
        event.connect_key_pressed({
            let (received, list, window) =
                (received.clone(), left.list.clone(), left.window.downgrade());
            move |_, key, _, _| {
                if key == gtk::gdk::Key::Home {
                    let window = window.upgrade().unwrap();
                    let model = list.model().unwrap();
                    let focused = window.is_active()
                        && gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| {
                            let view: &gtk::Widget = list.upcast_ref();
                            &focus == view || focus.is_ancestor(view)
                        });
                    assert!(
                        received
                            .replace(Some(KeyReceipt {
                                at: Instant::now(),
                                provisional: model.is::<gtk::NoSelection>(),
                                rows: model.n_items(),
                                focused,
                            }))
                            .is_none(),
                        "unexpected duplicate native Home"
                    );
                }
                glib::Propagation::Proceed
            }
        });
        left.window.add_controller(event.clone());
        let selected = selection.connect_selection_changed({
            let (selected_at, rows, marker) =
                (selected_at.clone(), rows.clone(), targets[0].marker.clone());
            move |selection, _, _| {
                if selection.is_selected(0)
                    && selection.selection().size() == 1
                    && rows.n_items() == 100_000
                    && rows
                        .native_name_at(0)
                        .is_some_and(|name| name == marker.as_str())
                    && selected_at.get().is_none()
                {
                    selected_at.set(Some(Instant::now()));
                }
            }
        });

        let left_frame = Receipt::observe(&left, &targets[0]);
        let right_frame = Receipt::observe(&right, &targets[1]);
        let start = left.navigate(&targets[0].path);
        let overlap = mode != "provisional-solo";
        let right_start = overlap.then(|| right.navigate(&targets[1].path));
        wait_for(Duration::from_secs(15), || left_frame.first.get().is_some());
        let (first, first_rows, first_provisional) = left_frame.first.get().unwrap();
        assert_eq!(
            (first_rows, first_provisional),
            (64, true),
            "no provisional first paint"
        );
        if mode == "committed" {
            left_frame.wait();
        }
        if mode != "no-key" {
            if let Some(jwm) = &nested {
                jwm.assert_focused(jwm_subject.unwrap());
                jwm.host(&["key", "--clearmodifiers", "--delay", "0", "Home"]);
            } else if let Some(sway) = &sway {
                sway.assert_focused(sway_left.unwrap());
                let output = std::process::Command::new("timeout")
                    .args(["5s", "wtype", "-k", "Home"])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "native Wayland Home: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            } else {
                assert_eq!(
                    xdotool(&["getwindowfocus"]).trim(),
                    left_id.as_deref().unwrap()
                );
                xdotool(&["key", "--clearmodifiers", "--delay", "0", "Home"]);
            }
            wait_for(Duration::from_secs(4), || received.get().is_some());
        }

        let mut replaced = None;
        let stale_commits = Rc::new(Cell::new(0));
        let stale_handler = (mode == "supersede").then(|| {
            rows.connect_items_changed({
                let count = stale_commits.clone();
                let marker = replacement.marker.clone();
                move |model, _, _, _| {
                    if model
                        .native_name_at(0)
                        .is_none_or(|name| name != marker.as_str())
                    {
                        count.set(count.get() + 1);
                    }
                }
            })
        });
        if mode == "supersede" {
            assert!(
                left_frame.end.get().is_none(),
                "old scan fully painted before supersession"
            );
            assert!(
                left.list.model().unwrap().is::<gtk::NoSelection>(),
                "old model committed before supersession"
            );
            let frames = Receipt::observe(&left, &replacement);
            left.navigate(&replacement.path);
            frames.wait();
            replaced = frames.end.get();
            frames.clock.disconnect(frames.handler);
        } else {
            left_frame.wait();
        }
        if overlap {
            right_frame.wait();
        }
        left_frame.clock.disconnect(left_frame.handler);
        right_frame.clock.disconnect(right_frame.handler);
        selection.disconnect(selected);
        if let Some(handler) = stale_handler {
            rows.disconnect(handler);
        }
        assert_eq!(stale_commits.get(), 0, "superseded rows committed");
        left.window.remove_controller(&event);

        let key = received.get();
        if let Some(key) = key {
            assert!(
                key.focused && key.at >= first,
                "Home received outside focused target"
            );
            assert_eq!(
                (key.provisional, key.rows),
                if mode == "committed" {
                    (false, 100_000)
                } else {
                    (true, 64)
                },
                "wrong Home delivery phase"
            );
        }
        let expected_selection = matches!(
            mode,
            "provisional-solo" | "provisional-overlap" | "committed"
        );
        let selected = selected_at.get();
        let live = left
            .list
            .model()
            .and_downcast::<gtk::MultiSelection>()
            .expect("exact committed model");
        assert_eq!(
            live.selection().size(),
            if expected_selection { 1 } else { 0 }
        );
        assert_eq!(selected.is_some(), expected_selection);
        if let Some(t) = selected {
            assert!(live.is_selected(0));
            assert!(t >= key.unwrap().at);
        }
        if mode == "supersede" {
            assert!(left_frame.end.get().is_none() && replaced.is_some());
            assert_eq!(
                committed_rows(&left.list)
                    .unwrap()
                    .native_name_at(0)
                    .as_deref(),
                Some(std::ffi::OsStr::new(&replacement.marker))
            );
        } else {
            assert_eq!(
                committed_rows(&left.list)
                    .unwrap()
                    .native_name_at(0)
                    .as_deref(),
                Some(std::ffi::OsStr::new(&targets[0].marker))
            );
        }
        assert_eq!(
            app.windows().len(),
            2,
            "Home must not open another window or preview"
        );
        let ms = |time: Option<Instant>, origin| time.map(|t| display_ms(t.duration_since(origin)));
        println!(
            "files-two-window-key sample={sample} mode={mode} first_ms={:.3} key_provisional={:?} key_rows={:?} key_focused={:?} key_from_first_ms={:?} selected_from_key_ms={:?} final_from_request_ms={:?} right_final_from_request_ms={:?} replacement_paint_ms={:?} correct_selection={expected_selection}",
            display_ms(first.duration_since(start)),
            key.map(|k| k.provisional),
            key.map(|k| k.rows),
            key.map(|k| k.focused),
            ms(key.map(|k| k.at), first),
            key.and_then(|k| ms(selected, k.at)),
            ms(left_frame.end.get(), start),
            right_start.and_then(|r| ms(right_frame.end.get(), r)),
            ms(replaced, start)
        );
    };

    println!(
        "files-two-window-key-backend {}",
        if nested.is_some() {
            "native-jwm-nested-wayland"
        } else if wayland {
            "native-sway-wayland"
        } else {
            "xvfb-x11"
        }
    );
    let pairs: usize = std::env::var("JWM_FILES_TWO_WINDOW_KEY_PAIRS")
        .map_or(8, |n| n.parse().expect("integer measured pair count"));
    assert!((8..=64).contains(&pairs));
    for sample in 0..pairs {
        let modes = if sample % 2 == 0 {
            ["provisional-solo", "provisional-overlap"]
        } else {
            ["provisional-overlap", "provisional-solo"]
        };
        for mode in modes {
            trial(sample, mode);
        }
    }
    for i in 0..4 {
        for (j, mode) in ["committed", "no-key", "supersede"].into_iter().enumerate() {
            trial(pairs + 3 * i + j, mode);
        }
    }
    println!("files-two-window-key-result pairs={pairs} focused_controls=12");
    left.window.close();
    right.window.close();
}
