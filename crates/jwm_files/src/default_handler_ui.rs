//! The settings dialog is a client of the standalone, journal-owning helper.
use gtk4 as gtk;
use gtk4::{gio, glib, prelude::*};
use serde::Deserialize;
use std::{cell::RefCell, env, process::Command, rc::Rc};

const TITLE: &str = "默认文件管理器";
const DESKTOP_ID: &str = "org.jwm.Files.desktop";

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    Disabled,
    Enabled,
    UserModified,
    Interrupted,
    Unverified,
}

#[derive(Deserialize)]
struct Report {
    state: State,
    scope_file: String,
    #[serde(deserialize_with = "Option::deserialize")]
    effective_default: Option<String>,
    #[serde(default)]
    session_default: bool,
    #[serde(default)]
    session_policy: Option<String>,
    #[serde(default)]
    managed_by: Option<String>,
    query_error: Option<String>,
    pending_action: Option<String>,
    transaction: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Action {
    Inspect,
    Enable(String),
    Release(String),
    Recover(String),
}

impl Report {
    fn choice(&self) -> (&str, Option<(Action, &'static str)>) {
        let managed = |verb: fn(String) -> Action, label| {
            self.transaction.clone().map(|id| (verb(id), label))
        };
        match self.state {
            State::Disabled if self.query_error.is_some() => {
                ("尚未托管。读取当前处理器后可以启用。", None)
            }
            State::Disabled if self.session_policy.as_deref() == Some("disabled") => (
                "已关闭 JWM 会话自动关联；重启、重新登录或升级后仍保留此选择。主动启用会重新选择 Files，并为本账号配置按需文件定位服务和通用目录关联。",
                Some((
                    Action::Enable(self.effective_default.clone().unwrap_or_default()),
                    "重新启用默认文件管理器",
                )),
            ),
            State::Disabled if self.session_default => (
                "JWM 会话已将 Files 设为本地目录默认应用。请安装同版本辅助程序，以查看完整事务并持久关闭自动关联。",
                None,
            ),
            State::Disabled if self.effective_default.as_deref() == Some(DESKTOP_ID) => {
                ("桌面已选择 JWM Files。此选择由桌面设置管理。", None)
            }
            State::Disabled => (
                "启用后，此桌面会优先用 JWM Files 打开本地文件夹。本账户中的应用也可按需启动 Files 来定位文件。通用关联可能影响本账户内未指定默认值的其他桌面。",
                Some((
                    Action::Enable(self.effective_default.clone().unwrap_or_default()),
                    "设为默认文件管理器",
                )),
            ),
            State::Enabled if self.managed_by.as_deref() == Some("session") => (
                "JWM 会话已将 Files 设为本地目录默认应用。撤销会恢复原目录偏好并持久关闭自动关联；重启、重新登录或升级后不会再次接管。",
                managed(Action::Release, "撤销并关闭自动关联"),
            ),
            State::Enabled => (
                "已启用。撤销会释放所记录的目录偏好和文件定位服务设置，并持久关闭会话自动关联；重启、重新登录或升级后不会再次接管。",
                managed(Action::Release, "撤销并关闭自动关联"),
            ),
            State::UserModified => (
                "托管后的设置或实际处理器已变化。撤销会保留后来选择的处理器，并持久关闭会话自动关联。",
                managed(Action::Release, "撤销并关闭自动关联"),
            ),
            State::Unverified => (
                "已记录设置。暂时无法验证当前处理器，仍可撤销并持久关闭会话自动关联。",
                managed(Action::Release, "撤销并关闭自动关联"),
            ),
            State::Interrupted => match self.pending_action.as_deref() {
                Some("enable") => (
                    "上次启用中断。可以撤回未完成的启用。",
                    managed(Action::Recover, "恢复原设置"),
                ),
                Some("disable") => (
                    "上次撤销中断。自动关联保持关闭，可以继续释放所记录的设置并恢复目录偏好。",
                    managed(Action::Recover, "继续撤销"),
                ),
                Some("uninstall") => (
                    "上次卸载清理中断。可以继续清理本账户各桌面的 JWM 目录关联。",
                    managed(Action::Recover, "继续卸载清理"),
                ),
                _ => ("无法识别待恢复的操作。请检查事务日志。", None),
            },
        }
    }
}

fn invoke(action: Action) -> Result<Report, String> {
    // Drop empty and relative entries for the helper and the tools it invokes.
    let dirs: Vec<_> = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|path| path.is_absolute())
        .collect();
    if dirs.is_empty() {
        return Err("桌面会话的 PATH 中没有绝对目录。".into());
    }
    let mut command = Command::new("jwm-files-default");
    command.env("PATH", env::join_paths(dirs).map_err(|e| e.to_string())?);
    match action {
        Action::Inspect => command.arg("status"),
        Action::Enable(previous) => command
            .arg("enable")
            .arg(format!("--expect-default={previous}")),
        Action::Release(id) => command
            .arg("disable")
            .arg(format!("--expect-transaction={id}")),
        Action::Recover(id) => command
            .arg("recover")
            .arg(format!("--expect-transaction={id}")),
    };
    let output = command.arg("--json").output().map_err(|e| {
        format!("无法运行 jwm-files-default。请将同版本的辅助程序安装到桌面会话的 PATH。\n{e}")
    })?;
    if !output.status.success() {
        #[derive(Deserialize)]
        struct Failure {
            error: String,
        }
        return Err(serde_json::from_slice::<Failure>(&output.stdout)
            .map(|f| f.error)
            .unwrap_or_else(|_| {
                format!(
                    "{}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            }));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("无法读取辅助程序返回的设置状态：{e}"))
}

const REFRESH: gtk::ResponseType = gtk::ResponseType::Other(1);

#[derive(Clone)]
struct Controls {
    dialog: glib::WeakRef<gtk::Dialog>,
    text: gtk::Label,
    refresh: gtk::Widget,
    apply: gtk::Button,
    next: Rc<RefCell<Option<Action>>>,
}

impl Controls {
    fn run(&self, action: Action) {
        self.next.take();
        self.refresh.set_sensitive(false);
        self.apply.set_visible(false);
        self.text.set_text("正在读取或更新目录偏好…");
        let hold = match action {
            Action::Inspect => None,
            _ => self
                .dialog
                .upgrade()
                .and_then(|d| d.application())
                .map(|app| app.hold()),
        };
        let panel = self.clone();
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result = gio::spawn_blocking(move || invoke(action)).await;
            if !panel.dialog.upgrade().is_some_and(|d| d.is_visible()) {
                return;
            }
            panel.refresh.set_sensitive(true);
            match result.unwrap_or_else(|_| Err("无法完成目录偏好操作。".into())) {
                Ok(report) => panel.display(report),
                Err(error) => panel
                    .text
                    .set_text(&format!("操作未能确认。请刷新以查看当前设置。\n{error}")),
            }
        });
    }

    fn display(&self, report: Report) {
        let (message, choice) = report.choice();
        let handler = if report.query_error.is_some() {
            "未知"
        } else {
            report.effective_default.as_deref().unwrap_or("无")
        };
        let error = report
            .query_error
            .as_ref()
            .map(|e| format!("\nGIO：{e}"))
            .unwrap_or_default();
        self.text.set_text(&format!(
            "当前 GIO 处理器：{handler}\n配置文件：{}\n\n{message}{error}",
            report.scope_file
        ));
        if let Some((action, label)) = choice {
            self.apply.set_label(label);
            self.next.replace(Some(action));
            self.apply.set_visible(true);
        }
    }
}

fn show(parent: &gtk::ApplicationWindow) -> gtk::Dialog {
    let dialog = gtk::Dialog::builder()
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .title(TITLE)
        .default_width(520)
        .build();
    dialog.set_application(parent.application().as_ref());
    let text = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(16)
        .margin_end(16)
        .build();
    dialog.content_area().append(&text);
    dialog.add_button("关闭", gtk::ResponseType::Close);
    dialog.set_default_response(gtk::ResponseType::Close);
    let controls = Controls {
        dialog: dialog.downgrade(),
        text,
        refresh: dialog.add_button("刷新", REFRESH),
        apply: dialog
            .add_button("应用", gtk::ResponseType::Apply)
            .downcast()
            .expect("GtkDialog action button"),
        next: Rc::new(RefCell::new(None)),
    };
    dialog.present();
    controls.run(Action::Inspect);
    dialog.connect_response(move |dialog, response| match response {
        gtk::ResponseType::Apply => {
            // Take before starting the worker so repeated clicks cannot resubmit.
            let choice = controls.next.take();
            if let Some(action) = choice {
                controls.run(action);
            }
        }
        REFRESH if controls.refresh.is_sensitive() => controls.run(Action::Inspect),
        REFRESH => {}
        _ => dialog.destroy(),
    });
    dialog
}

pub(super) fn install(window: &gtk::ApplicationWindow) {
    let open = gio::SimpleAction::new("folder-default", None);
    let parent = window.downgrade();
    let current = glib::WeakRef::<gtk::Dialog>::new();
    open.connect_activate(move |_, _| {
        if let Some(dialog) = current.upgrade().filter(|d| d.is_visible()) {
            dialog.present();
        } else if let Some(parent) = parent.upgrade() {
            current.set(Some(&show(&parent)));
        }
    });
    window.add_action(&open);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        time::{Duration, Instant},
    };

    #[test]
    fn settings_actions_require_a_recognized_report_and_reviewed_transaction() {
        let mut report: Report = serde_json::from_str(
            r#"{"state":"disabled","effective_default":null,"scope_file":"/cfg/mimeapps.list"}"#,
        )
        .unwrap();
        assert_eq!(report.choice().1.unwrap().0, Action::Enable(String::new()));
        report.query_error = Some("unavailable".into());
        assert!(report.choice().1.is_none());
        report.query_error = None;
        report.effective_default = Some(DESKTOP_ID.into());
        assert!(report.choice().1.is_none());
        report.session_default = true;
        // An older helper cannot provide a reviewed aggregate release token.
        assert!(report.choice().1.is_none());
        report.state = State::Unverified;
        assert!(report.choice().1.is_none());
        report.transaction = Some("reviewed".into());
        assert_eq!(
            report.choice().1.unwrap().0,
            Action::Release("reviewed".into())
        );
        report.state = State::Interrupted;
        assert!(report.choice().1.is_none());
        report.pending_action = Some("uninstall".into());
        assert_eq!(
            report.choice().1.unwrap().0,
            Action::Recover("reviewed".into())
        );
        for malformed in [
            r#"{"state":"disabled","scope_file":"/cfg"}"#,
            r#"{"state":"new","effective_default":null,"scope_file":"/cfg"}"#,
        ] {
            assert!(serde_json::from_str::<Report>(malformed).is_err());
        }
    }

    #[test]
    fn automatic_and_combined_defaults_offer_guarded_persistent_release() {
        for owner in ["session", "explicit", "both"] {
            for state in ["enabled", "user-modified", "unverified"] {
                let mut report: Report = serde_json::from_value(serde_json::json!({
                    "state": state,
                    "effective_default": DESKTOP_ID,
                    "scope_file": "/cfg/jwm-mimeapps.list",
                    "session_default": true,
                    "session_policy": "automatic",
                    "managed_by": owner,
                    "transaction": "both-journals-and-policy"
                }))
                .unwrap();
                assert_eq!(
                    report.choice().1.unwrap().0,
                    Action::Release("both-journals-and-policy".into())
                );
                report.transaction = None;
                assert!(report.choice().1.is_none());
            }
        }
        let report: Report = serde_json::from_value(serde_json::json!({
            "state": "interrupted",
            "effective_default": null,
            "scope_file": "/cfg/jwm-mimeapps.list",
            "session_policy": "disabled",
            "pending_action": "disable",
            "transaction": "compound-release"
        }))
        .unwrap();
        assert_eq!(
            report.choice().1.unwrap().0,
            Action::Recover("compound-release".into())
        );
    }

    #[test]
    fn persistent_off_can_be_explicitly_reenabled_with_the_displayed_handler() {
        for handler in [None, Some("org.example.Other.desktop"), Some(DESKTOP_ID)] {
            let mut report: Report = serde_json::from_value(serde_json::json!({
                "state": "disabled",
                "effective_default": handler,
                "scope_file": "/cfg/jwm-mimeapps.list",
                "session_policy": "disabled"
            }))
            .unwrap();
            assert_eq!(
                report.choice().1.unwrap().0,
                Action::Enable(handler.unwrap_or_default().into())
            );
            report.query_error = Some("unavailable".into());
            assert!(report.choice().1.is_none());
        }
    }

    #[test]
    #[ignore = "requires the private XDG, D-Bus and Xvfb fixture in test-default-handler.py --gtk-dialog"]
    fn folder_default_dialog_round_trip() {
        let root =
            PathBuf::from(env::var_os("JWM_FILE_DEFAULT_UI_TEST_ROOT").expect("private fixture"));
        assert!(root.is_absolute());
        for (var, child) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_CONFIG_DIRS", "system-config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_DATA_DIRS", "system-data"),
            ("XDG_STATE_HOME", "state"),
        ] {
            assert_eq!(env::var_os(var).map(PathBuf::from), Some(root.join(child)));
        }
        let inherited = root.join("system-config/mimeapps.list");
        let original = fs::read(&inherited).unwrap();
        let journal = root.join("state/jwm-files/default-handler-v1/state.json");
        let automatic = root.join("state/jwm-files/jwm-session-default-v1/state.json");
        let previous = "org.jwm.TestPreviousFolder.desktop";
        let later = "org.jwm.TestLaterFolder.desktop";
        let session_start = || {
            let output = Command::new("jwm-files-default")
                .args(["enable-jwm-session", "--json"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice::<Report>(&output.stdout).unwrap()
        };
        assert_eq!(session_start().managed_by.as_deref(), Some("session"));
        assert!(automatic.is_file());
        assert!(!journal.exists());
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.TestFolderDefaultUI")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let window = gtk::ApplicationWindow::builder().application(&app).build();
        install(&window);
        window.present();
        let open = || {
            gtk::prelude::WidgetExt::activate_action(&window, "win.folder-default", None).unwrap();
            app.windows()
                .into_iter()
                .find_map(|w| w.downcast::<gtk::Dialog>().ok())
                .unwrap()
        };
        fn wait(dialog: &gtk::Dialog, expected: &str) {
            let detail = dialog
                .content_area()
                .last_child()
                .unwrap()
                .downcast::<gtk::Label>()
                .unwrap();
            let limit = Instant::now() + Duration::from_secs(15);
            while !detail.text().contains(expected) {
                assert!(
                    Instant::now() < limit,
                    "wanted {expected}, saw {}",
                    detail.text()
                );
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let click = |dialog: &gtk::Dialog, response| {
            let button = dialog
                .widget_for_response(response)
                .unwrap()
                .downcast::<gtk::Button>()
                .unwrap();
            assert!(button.is_visible() && button.is_sensitive());
            button.emit_clicked();
        };
        let dialog = open();
        wait(&dialog, DESKTOP_ID);
        click(&dialog, gtk::ResponseType::Apply);
        wait(&dialog, previous);
        assert!(!automatic.exists());
        assert_eq!(
            invoke(Action::Inspect).unwrap().session_policy.as_deref(),
            Some("disabled")
        );
        // WM restart/login invokes the helper in a new process. It must not
        // undo the automatic-only release made in this dialog.
        assert_eq!(session_start().effective_default.as_deref(), Some(previous));
        assert!(!automatic.exists());
        assert_eq!(open(), dialog);
        click(&dialog, gtk::ResponseType::Close);
        assert!(!journal.exists());
        let dialog = open();
        wait(&dialog, previous);
        fs::write(
            &inherited,
            format!("[Default Applications]\ninode/directory={later};\n"),
        )
        .unwrap();
        click(&dialog, gtk::ResponseType::Apply);
        wait(&dialog, "refresh status");
        assert!(!journal.exists());
        assert!(!root.join("config/jwm-mimeapps.list").exists());
        fs::write(&inherited, original).unwrap();
        click(&dialog, REFRESH);
        wait(&dialog, previous);
        click(&dialog, gtk::ResponseType::Apply);
        wait(&dialog, DESKTOP_ID);
        assert!(journal.is_file());
        assert_eq!(
            invoke(Action::Inspect).unwrap().session_policy.as_deref(),
            Some("automatic")
        );
        click(&dialog, gtk::ResponseType::Apply);
        wait(&dialog, previous);
        assert!(!journal.exists());
        assert_eq!(session_start().effective_default.as_deref(), Some(previous));
        dialog.close();
        window.close();
    }
}
