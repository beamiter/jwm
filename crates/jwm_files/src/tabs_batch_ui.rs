//! Open a selected block of real folders in adjacent tabs.
use crate::{
    Activation, Shared, TabId, context_scope::Scope, device_release, finish_activation,
    navigation::Destination, request_scan, row_model::FileRowModel, selection,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, FileKind, ListedDirectory, Location};
use std::{cell::Cell, rc::Rc};

struct FolderSelection {
    scope: Scope,
    origin: TabId,
    selected: gtk::Bitset,
    epoch: u64,
    directories: Vec<ListedDirectory>,
}

impl FolderSelection {
    fn capture(
        browser: &crate::Browser,
        model: &FileRowModel,
        selection: &gtk::MultiSelection,
    ) -> Result<Self, &'static str> {
        let selected = selection.selection().copy();
        if selected.is_empty() {
            return Err("请选择一个文件夹。");
        }
        if !browser.tabs.can_open_tabs(selected.size() as usize) {
            return Err("最多可打开 16 个标签页。");
        }
        let scope = Scope::observe(browser, model).ok_or("当前目录尚未就绪。")?;
        let parent = browser.parent.as_ref().ok_or("当前目录尚未就绪。")?;
        let choose_folder = if selected.size() == 1 {
            "请选择一个文件夹。"
        } else {
            "请选择要在新标签页打开的文件夹。"
        };
        let directories = selection::positions(&selected)
            .map(|position| {
                let entry = browser
                    .entries
                    .get(position as usize)
                    .filter(|entry| entry.kind == FileKind::Directory)
                    .ok_or(choose_folder)?;
                let identity = entry.identity.ok_or("无法核对所选文件夹。")?;
                let Location::Local(path) = &entry.location;
                if device_release::is_preparing(path) {
                    return Err(device_release::PREPARING);
                }
                Ok(ListedDirectory {
                    parent: parent.clone(),
                    path: path.clone(),
                    identity,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            scope,
            origin: browser.tabs.active_id(),
            selected,
            epoch: browser.selection_epoch.get(),
            directories,
        })
    }
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    views: &gtk::Stack,
    state: &Shared,
    selection: &gtk::MultiSelection,
    model: &FileRowModel,
    address: &gtk::Entry,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("open-folder-in-tab", None);
    let (window_ref, views) = (window.downgrade(), views.downgrade());
    let (state, selection, model, address, status) = (
        state.clone(),
        selection.clone(),
        model.clone(),
        address.clone(),
        status.clone(),
    );
    let verifying = Rc::new(Cell::new(false));
    action.connect_activate(move |_, _| {
        let (Some(window), Some(views)) = (window_ref.upgrade(), views.upgrade()) else {
            return;
        };
        if !crate::primary_has_focus(&window, &views)
            || selection.model().as_ref() != Some(model.upcast_ref())
        {
            return;
        }
        let captured = FolderSelection::capture(&state.borrow(), &model, &selection);
        let FolderSelection {
            scope,
            origin,
            selected,
            epoch,
            mut directories,
        } = match captured {
            Ok(captured) => captured,
            Err(error) => {
                status.set_text(error);
                return;
            }
        };
        if directories.len() == 1 {
            let Some(directory) = directories.pop() else {
                return;
            };
            request_scan(
                &state,
                Destination::NewTab {
                    directory,
                    origin,
                    selection: selected,
                },
                &address,
                &status,
            );
            return;
        }
        if verifying.replace(true) {
            return;
        }

        let cancel = gio::Cancellable::new();
        let previous = {
            let mut browser = state.borrow_mut();
            let path = browser.path().clone();
            browser.activation.replace(Activation {
                path,
                cancel: cancel.clone(),
            })
        };
        if let Some(previous) = previous {
            previous.cancel.cancel();
        }
        status.set_text("正在核对新标签页的文件夹…");
        let worker_cancel = Cancellation::default();
        cancel.connect_cancelled({
            let worker_cancel = worker_cancel.clone();
            move |_| worker_cancel.cancel()
        });
        let worker = gio::spawn_blocking(move || {
            directories
                .iter()
                .map(|directory| directory.observe(&worker_cancel))
                .collect::<Result<Vec<_>, _>>()
        });
        let (state, selection, model, address, status, verifying) = (
            Rc::downgrade(&state),
            selection.downgrade(),
            model.downgrade(),
            address.downgrade(),
            status.downgrade(),
            verifying.clone(),
        );
        glib::spawn_future_local(async move {
            let result = worker.await;
            verifying.set(false);
            let Some(state) = state.upgrade() else { return };
            if !finish_activation(&state, &cancel) {
                return;
            }
            let (Some(selection), Some(model), Some(address), Some(status)) = (
                selection.upgrade(),
                model.upgrade(),
                address.upgrade(),
                status.upgrade(),
            ) else {
                return;
            };
            let current = {
                let browser = state.borrow();
                browser.selection_epoch.get() == epoch
                    && selected.equals(&selection.selection())
                    && Scope::observe(&browser, &model).is_some_and(|now| scope.matches(&now))
            };
            if !current {
                status.set_text("目录或选区已变化，未打开新标签页。");
                return;
            }
            let Ok(Ok(directories)) = result else {
                status.set_text("文件夹已变化或不可访问，未打开新标签页。");
                return;
            };
            let mut directories = directories.into_iter();
            let Some(first) = directories.next() else {
                return;
            };
            request_scan(
                &state,
                Destination::NewTabs {
                    first,
                    following: directories.collect(),
                    origin,
                    selection: selected,
                    selection_epoch: epoch,
                },
                &address,
                &status,
            );
        });
    });
    window.add_action(&action);
    if let Some(app) = window.application() {
        app.set_accels_for_action(
            "win.open-folder-in-tab",
            &["<Control>Return", "<Control>KP_Enter"],
        );
    }
}
