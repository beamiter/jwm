//! One catalog drives both the phone UI and the JWM command allowlist.
//! The client can select an ID, never supply IPC arguments or a command line.
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum NativeInput {
    Jwm { action: String },
}

#[derive(Serialize)]
pub(super) struct Group {
    title: &'static str,
    items: &'static [Shortcut],
}

#[derive(Serialize)]
pub(super) struct Shortcut {
    id: &'static str,
    label: &'static str,
    #[serde(skip)]
    command: &'static str,
    #[serde(skip)]
    args: Argument,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Argument {
    None,
    Number(i32),
    Name(&'static str),
}

const fn action(id: &'static str, label: &'static str) -> Shortcut {
    Shortcut {
        id,
        label,
        command: id,
        args: Argument::None,
    }
}

const fn step(id: &'static str, label: &'static str, command: &'static str, n: i32) -> Shortcut {
    Shortcut {
        id,
        label,
        command,
        args: Argument::Number(n),
    }
}

const fn layout(id: &'static str, label: &'static str) -> Shortcut {
    Shortcut {
        id,
        label,
        command: "setlayout",
        args: Argument::Name(id),
    }
}

const fn snap(id: &'static str, label: &'static str) -> Shortcut {
    Shortcut {
        id,
        label,
        command: "snap_window",
        args: Argument::Name(id),
    }
}

pub(super) const GROUPS: &[Group] = &[
    Group {
        title: "常用",
        items: &[
            action("app_launcher", "启动器"),
            action("window_switcher", "切窗口"),
            action("toggle_expose", "总览"),
            action("show_desktop", "桌面"),
            action("clipboard_picker", "剪贴板"),
            step("prev_tag", "上一区", "loopview", -1),
            step("next_tag", "下一区", "loopview", 1),
            action("control_center", "控制台"),
            action("notification_center", "通知"),
            action("calendar", "日历"),
        ],
    },
    Group {
        title: "窗口",
        items: &[
            step("prev_window", "上一窗", "focusstack", -1),
            step("next_window", "下一窗", "focusstack", 1),
            action("togglemaximize", "最大化"),
            action("minimize", "最小化"),
            action("restore_preview", "恢复"),
            action("togglefloating", "浮动"),
            action("zoom", "主窗"),
            action("togglesticky", "固定"),
            action("togglepip", "画中画"),
            action("togglebar", "状态栏"),
        ],
    },
    Group {
        title: "工作区",
        items: &[
            step("tag1", "1", "view", 1),
            step("tag2", "2", "view", 2),
            step("tag3", "3", "view", 4),
            step("tag4", "4", "view", 8),
            step("tag5", "5", "view", 16),
            step("tag6", "6", "view", 32),
            step("tag7", "7", "view", 64),
            step("tag8", "8", "view", 128),
            step("tag9", "9", "view", 256),
            action("toggle_tags_overview", "概览"),
        ],
    },
    Group {
        title: "布局",
        items: &[
            layout("tile", "平铺"),
            layout("grid", "网格"),
            layout("monocle", "单窗"),
            layout("float", "浮动"),
            layout("scrolling", "滚动"),
            layout("centered_master", "居中"),
            layout("three_col", "三列"),
            layout("bstack", "底栈"),
            action("lastlayout", "上次"),
            action("layout_picker", "更多"),
        ],
    },
    Group {
        title: "分屏",
        items: &[
            step("prev_monitor", "上一屏", "focusmon", -1),
            step("next_monitor", "下一屏", "focusmon", 1),
            step("send_prev", "移上屏", "tagmon", -1),
            step("send_next", "移下屏", "tagmon", 1),
            action("monitor_layout", "屏幕"),
            snap("left", "左半"),
            snap("right", "右半"),
            snap("top-left", "左上"),
            snap("top-right", "右上"),
            action("reset_layout_size", "重置"),
        ],
    },
];

fn catalog() -> impl Iterator<Item = &'static Shortcut> {
    GROUPS.iter().flat_map(|group| group.items)
}

pub(super) fn find(id: &str) -> Option<&'static Shortcut> {
    catalog().find(|s| s.id == id)
}

#[derive(Serialize)]
pub(super) struct Swipes {
    threshold: f64,
    bindings: Vec<Swipe>,
}

#[derive(Serialize)]
struct Swipe {
    fingers: u64,
    direction: &'static str,
    action: &'static str,
}

/// A phone has its own touch surface, so it only needs the configured
/// bindings, even on a desktop with no physical touchpad. Send shortcut IDs
/// only. Custom IPC names, arguments and unlisted actions stay on the host.
pub(super) fn swipes(status: &serde_json::Value) -> Option<Swipes> {
    let threshold = status["swipe_threshold"].as_f64().filter(|n| *n > 0.)?;
    let mut bindings = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for binding in status["bindings"].as_array()? {
        let Some(fingers @ 3..=5) = binding["fingers"].as_u64() else {
            continue;
        };
        let Some(direction) = ["left", "right", "up", "down"].into_iter().find(|d| {
            binding["direction"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(d))
        }) else {
            continue;
        };
        // JWM uses the first match, even if it is unavailable on the phone.
        if !seen.insert((fingers, direction)) {
            continue;
        }
        let arg = &binding["argument"];
        let Some(function) = binding["function"].as_str() else {
            continue;
        };
        let command = match function {
            "loop_view" | "loop" => "loopview",
            "focus_stack" => "focusstack",
            // The phone commits one step on lift without a held switcher.
            "window_switcher" | "switcher" if matches!(arg.as_i64(), Some(-1 | 1)) => "focusstack",
            name => name,
        };
        if let Some(item) = catalog().find(|item| {
            item.command == command
                && match item.args {
                    Argument::None => arg.is_null() || arg == 0,
                    Argument::Number(n) => arg == n,
                    Argument::Name(name) => arg == name,
                }
        }) {
            bindings.push(Swipe {
                fingers,
                direction,
                action: item.id,
            });
        }
    }
    (!bindings.is_empty()).then_some(Swipes {
        threshold,
        bindings,
    })
}

impl Shortcut {
    pub(super) fn request(&self) -> Vec<u8> {
        let mut line = serde_json::json!({"command": self.command, "args": self.args})
            .to_string()
            .into_bytes();
        line.push(b'\n');
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn swipes_preserve_binding_order_overrides_and_the_shortcut_allowlist() {
        use serde_json::json;
        let status = json!({
            "swipe_threshold": 65.5,
            "runtime": {"operational": false},
            "bindings": [
                {"fingers":3,"direction":"LEFT","function":"loopview","argument":1},
                {"fingers":3,"direction":"right","function":"spawn","argument":"private"},
                {"fingers":3,"direction":"right","function":"loopview","argument":-1},
                {"fingers":4,"direction":"up"},
                {"fingers":3,"direction":"up","function":"minimize","argument":0},
                {"fingers":4,"direction":"down","function":"show_desktop","argument":0},
                {"fingers":4,"direction":"left","function":"window_switcher","argument":-1},
                {"fingers":5,"direction":"up","function":"setlayout","argument":"grid"},
                {"fingers":2,"direction":"right","function":"loopview","argument":1},
                {"fingers":5,"direction":"down","function":"loopview","argument":2},
            ]
        });
        assert_eq!(
            serde_json::to_value(swipes(&status)).unwrap(),
            json!({
                "threshold": 65.5,
                "bindings": [
                    {"fingers":3,"direction":"left","action":"next_tag"},
                    {"fingers":3,"direction":"up","action":"minimize"},
                    {"fingers":4,"direction":"down","action":"show_desktop"},
                    {"fingers":4,"direction":"left","action":"prev_window"},
                    {"fingers":5,"direction":"up","action":"grid"}
                ]
            })
        );
        assert!(swipes(&json!({"swipe_threshold":80,"bindings":[]})).is_none());
        assert!(swipes(&json!({})).is_none());
    }

    #[test]
    fn catalog_has_unique_ids_and_only_valid_jwm_actions() {
        let mut seen = HashSet::new();
        for group in GROUPS {
            assert_eq!(group.items.len(), 10);
            for item in group.items {
                assert!(seen.insert(item.id));
                assert_eq!(find(item.id).unwrap().label, item.label);
                let cmd: jwm::ipc::IpcCommand = serde_json::from_slice(&item.request()).unwrap();
                assert!(
                    jwm::ipc::dispatch_command(&cmd.command, &cmd.args).is_ok(),
                    "{}",
                    item.id
                );
            }
        }
        let menu = serde_json::to_string(GROUPS).unwrap();
        assert!(!menu.contains("\"command\"") && !menu.contains("\"args\""));
        for id in [
            "spawn",
            "unlock",
            "restart",
            "quit",
            "killclient",
            "tag0",
            "tag10",
            "view",
            "app_launcher\n",
        ] {
            assert!(find(id).is_none());
        }
    }

    #[test]
    fn never_accept_custom_commands_or_arguments() {
        for raw in [
            r#"{"type":"jwm","action":"tag1","args":4}"#,
            r#"{"type":"jwm","command":"view"}"#,
            r#"{"type":"key","action":"app_launcher"}"#,
        ] {
            assert!(serde_json::from_str::<NativeInput>(raw).is_err());
        }
    }
}
