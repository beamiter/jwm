//! Explicit save and restore for Files windows and their open tabs.
use crate::{
    Browser, Shared, WINDOW_LIMIT, browser_window_count, copy_ui, open_window_with_tabs,
    saved_session::{SavedTabs, decode_workspace, encode_workspace},
    tabs::Tabs,
};
use gtk4::{gio, glib, prelude::*};
use jwm_file_core::{
    open_files_state_root, read_files_tab_state, read_files_workspace_state, write_files_tab_state,
    write_files_workspace_state,
};
use std::{
    cell::{Cell, RefCell},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
};

struct WindowState {
    window: glib::WeakRef<gtk4::ApplicationWindow>,
    browser: Weak<RefCell<Browser>>,
}

thread_local! {
    static BUSY: Cell<bool> = const { Cell::new(false) };
    static WINDOWS: RefCell<Vec<WindowState>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy)]
enum Scope {
    Window,
    Workspace,
}

enum Snapshot {
    Window(SavedTabs),
    Workspace(Vec<SavedTabs>),
}

fn ready_tabs(state: &Shared) -> Option<SavedTabs> {
    let browser = state.borrow();
    (!browser.dialog_open
        && browser.pending.is_none()
        && browser.remote_pending.is_none()
        && (browser.parent.is_some() || browser.tabs.active().remote.is_some()))
    .then(|| browser.tabs.snapshot())
}

fn workspace_tabs(
    app: &gtk4::Application,
    active: &gtk4::ApplicationWindow,
) -> Option<Vec<SavedTabs>> {
    let mut windows = app.windows();
    if let Some(index) = windows
        .iter()
        .position(|window| window == active.upcast_ref::<gtk4::Window>())
    {
        let active = windows.remove(index);
        // Present the window that initiated the save last on restore.
        windows.push(active);
    }
    WINDOWS.with_borrow(|registered| {
        windows
            .into_iter()
            .filter_map(|window| {
                registered.iter().find_map(|entry| {
                    let registered_window = entry.window.upgrade()?;
                    (registered_window.upcast_ref::<gtk4::Window>() == &window)
                        .then(|| entry.browser.upgrade())
                        .flatten()
                })
            })
            .map(|state| ready_tabs(&state))
            .collect::<Option<Vec<_>>>()
            .filter(|tabs| !tabs.is_empty())
    })
}

fn record_io(
    scope: Scope,
    snapshot: Option<Snapshot>,
    real_home: Option<&Path>,
    state_home: Option<&Path>,
) -> io::Result<Option<Vec<SavedTabs>>> {
    let root = open_files_state_root(real_home, state_home, snapshot.is_some())?;
    match snapshot {
        Some(Snapshot::Window(tabs)) => {
            write_files_tab_state(&root, &tabs.encode()?)?;
            Ok(None)
        }
        Some(Snapshot::Workspace(windows)) => {
            write_files_workspace_state(&root, &encode_workspace(&windows)?)?;
            Ok(None)
        }
        None => match scope {
            Scope::Window => Ok(Some(vec![SavedTabs::decode(&read_files_tab_state(
                &root,
            )?)?])),
            Scope::Workspace => Ok(Some(decode_workspace(&read_files_workspace_state(&root)?)?)),
        },
    }
}

fn open_saved(
    app: &gtk4::Application,
    saved: Vec<SavedTabs>,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &copy_ui::CopyBuffer,
) -> Result<(), &'static str> {
    if browser_window_count(app) + saved.len() > WINDOW_LIMIT {
        return Err("没有足够的空余窗口可恢复。请关闭一些文件窗口后重试。");
    }
    let tabs = saved
        .into_iter()
        .map(Tabs::from_saved)
        .collect::<Option<Vec<_>>>()
        .ok_or("保存的标签页无效，无法恢复。")?;
    for tabs in tabs {
        open_window_with_tabs(app, tabs, home, special, copy_buffer, None);
    }
    Ok(())
}

fn run_io(
    app: &gtk4::Application,
    scope: Scope,
    snapshot: Option<Snapshot>,
    complete: impl FnOnce(io::Result<Option<Vec<SavedTabs>>>) + 'static,
) {
    BUSY.with(|flag| flag.set(true));
    let hold = app.hold();
    let real_home = std::env::var_os("HOME").map(PathBuf::from);
    let state_home = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || {
            record_io(scope, snapshot, real_home.as_deref(), state_home.as_deref())
        })
        .await
        .unwrap_or_else(|_| Err(io::Error::other("保存或恢复操作未返回结果。")));
        BUSY.with(|flag| flag.set(false));
        complete(result);
        drop(hold);
    });
}

pub(super) fn restore_workspace(
    app: &gtk4::Application,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &copy_ui::CopyBuffer,
    complete: impl FnOnce(Result<(), String>) + 'static,
) {
    if BUSY.with(Cell::get) {
        glib::idle_add_local_once(move || {
            complete(Err("另一个保存或恢复操作尚未结束。".into()));
        });
        return;
    }
    let target = app.clone();
    let (home, special, copy_buffer) = (home.to_path_buf(), special.to_vec(), copy_buffer.clone());
    run_io(app, Scope::Workspace, None, move |result| {
        let result = match result {
            Ok(Some(windows)) => {
                open_saved(&target, windows, &home, &special, &copy_buffer).map_err(str::to_owned)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err("没有可恢复的已保存窗口。".into())
            }
            Err(error) => Err(format!("无法恢复标签页：{error}")),
            Ok(None) => Err("没有可恢复的已保存窗口。".into()),
        };
        complete(result);
    });
}

pub(super) fn install(
    app: &gtk4::Application,
    window: &gtk4::ApplicationWindow,
    state: &Shared,
    status: &gtk4::Label,
    home: &Path,
    special: &[(glib::UserDirectory, Option<PathBuf>)],
    copy_buffer: &copy_ui::CopyBuffer,
) {
    WINDOWS.with_borrow_mut(|windows| {
        windows.retain(|entry| {
            entry
                .window
                .upgrade()
                .is_some_and(|window| window.application().is_some())
        });
        windows.push(WindowState {
            window: window.downgrade(),
            browser: Rc::downgrade(state),
        });
    });
    for (name, keys, save, scope) in [
        ("save-tabs", &["<Control><Alt>s"][..], true, Scope::Window),
        ("restore-tabs", &["<Control><Alt>r"], false, Scope::Window),
        ("save-workspace", &[], true, Scope::Workspace),
        ("restore-workspace", &[], false, Scope::Workspace),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let weak_window = window.downgrade();
        let weak_status = status.downgrade();
        let weak_state = Rc::downgrade(state);
        let (home, special, copy_buffer) =
            (home.to_path_buf(), special.to_vec(), copy_buffer.clone());
        action.connect_activate(move |_, _| {
            let Some((window, status)) = weak_window.upgrade().zip(weak_status.upgrade()) else {
                return;
            };
            let Some(app) = window.application() else {
                return;
            };
            if BUSY.with(Cell::get) {
                status.set_text("另一个保存或恢复操作尚未结束。");
                return;
            }
            let Some(state) = weak_state.upgrade() else {
                return;
            };
            let snapshot = if save {
                let Some(snapshot) = (match scope {
                    Scope::Window => ready_tabs(&state).map(Snapshot::Window),
                    Scope::Workspace => workspace_tabs(&app, &window).map(Snapshot::Workspace),
                }) else {
                    status.set_text(match scope {
                        Scope::Window => "目录尚未就绪，暂不能保存标签页。",
                        Scope::Workspace => "有窗口的目录尚未就绪，暂不能保存。",
                    });
                    return;
                };
                Some(snapshot)
            } else {
                if state.borrow().dialog_open {
                    return;
                }
                if browser_window_count(&app) >= WINDOW_LIMIT {
                    status.set_text("窗口已达上限，无法恢复标签页。");
                    return;
                }
                None
            };
            let (weak_window, weak_status) = (weak_window.clone(), weak_status.clone());
            let (home, special, copy_buffer) = (home.clone(), special.clone(), copy_buffer.clone());
            run_io(&app, scope, snapshot, move |result| {
                let Some((window, status)) = weak_window.upgrade().zip(weak_status.upgrade())
                else {
                    return;
                };
                match result {
                    Ok(None) => status.set_text(match scope {
                        Scope::Window => "已保存此窗口的标签页。",
                        Scope::Workspace => "已保存所有文件窗口的标签页。",
                    }),
                    Ok(Some(saved)) => {
                        let Some(app) = window.application() else {
                            return;
                        };
                        if let Err(message) = open_saved(&app, saved, &home, &special, &copy_buffer)
                        {
                            status.set_text(message);
                        }
                    }
                    Err(error) if save => status.set_text(&format!("未确认保存标签页：{error}")),
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        status.set_text(match scope {
                            Scope::Window => "没有可恢复的已保存标签页。",
                            Scope::Workspace => "没有可恢复的已保存窗口。",
                        })
                    }
                    Err(error) => status.set_text(&format!("无法恢复标签页：{error}")),
                }
            });
        });
        window.add_action(&action);
        if !keys.is_empty() {
            app.set_accels_for_action(&format!("win.{name}"), keys);
        }
    }
}
