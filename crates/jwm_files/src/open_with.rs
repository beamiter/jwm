//! Choose an installed application for one verified native document.
use crate::{
    Activation, Browser, Shared, comparison, device_release, properties_ui, safe_document,
    selection::{self, ObservedSelection},
    trash_ui,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{FileKind, PinnedDocument};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
};

const CHANGED: &str = "所选文件或类型已变化，请重新选择。";

struct Document {
    pin: PinnedDocument,
    content_type: glib::GString,
}

fn inspect(
    target: &ObservedSelection,
    path: &Path,
    cancel: &gio::Cancellable,
) -> Result<Document, String> {
    let row = &target.rows[0];
    let pin = target
        .parent
        .pin_listed_document(&target.path, &row.name, row.identity, row.kind)
        .map_err(|_| CHANGED)?;
    let info = gio::File::for_path(path)
        .query_info(
            "standard::type,standard::content-type,access::can-execute,unix::device,unix::inode",
            gio::FileQueryInfoFlags::NONE,
            Some(cancel),
        )
        .map_err(|error| format!("无法读取文件类型：{error}"))?;
    if info.file_type() != gio::FileType::Regular
        || !properties_ui::identity_matches(&info, pin.identity())
    {
        return Err(CHANGED.into());
    }
    let Some(content_type) = info.content_type().filter(|content_type| {
        safe_document(
            path,
            Some(content_type),
            info.boolean("access::can-execute"),
        )
    }) else {
        return Err("请选择类型可识别的普通文档。".into());
    };
    Ok(Document { pin, content_type })
}

struct Request {
    state: Weak<RefCell<Browser>>,
    status: glib::WeakRef<gtk::Label>,
    target: ObservedSelection,
    path: PathBuf,
    cancel: gio::Cancellable,
}

impl Request {
    fn begin(
        state: &Shared,
        status: &gtk::Label,
        selection: &gtk::MultiSelection,
    ) -> Result<Self, String> {
        let mut browser = state.borrow_mut();
        if browser.dialog_open {
            return Err("请先完成当前对话框。".into());
        }
        let target = selection::observe(&browser, selection)?;
        let [row] = target.rows.as_slice() else {
            return Err("请选择一个文件再选择打开方式。".into());
        };
        if !matches!(row.kind, FileKind::Regular | FileKind::Symlink) {
            return Err("请选择一个普通文件或文件链接。".into());
        }
        let path = target.path.join(&row.name);
        if device_release::is_preparing(&path) {
            return Err(device_release::PREPARING.into());
        }
        if let Some(previous) = browser.activation.take() {
            previous.cancel.cancel();
        }
        let cancel = gio::Cancellable::new();
        browser.activation = Some(Activation {
            path: path.clone(),
            cancel: cancel.clone(),
        });
        browser.dialog_open = true;
        Ok(Self {
            state: Rc::downgrade(state),
            status: status.downgrade(),
            target,
            path,
            cancel,
        })
    }

    fn current(&self) -> bool {
        self.state
            .upgrade()
            .is_some_and(|state| crate::current_activation(&state, &self.cancel))
    }

    fn report(&self, text: &str) {
        if self.current()
            && let Some(status) = self.status.upgrade()
        {
            status.set_text(text);
        }
    }

    async fn inspect(&self) -> Result<Document, String> {
        let (target, path, cancel) = (self.target.clone(), self.path.clone(), self.cancel.clone());
        gio::spawn_blocking(move || inspect(&target, &path, &cancel))
            .await
            .map_err(|_| "无法核对所选文件。".to_owned())?
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if let Some(state) = self.state.upgrade() {
            let mut browser = state.borrow_mut();
            if browser
                .activation
                .as_ref()
                .is_some_and(|active| active.cancel == self.cancel)
            {
                browser.activation = None;
            }
            browser.dialog_open = false;
            browser.wake.signal();
        }
    }
}

fn launch(
    request: Request,
    initial: Document,
    application: gio::AppInfo,
    context: gdk::AppLaunchContext,
) {
    request.report("正在复核所选文件…");
    glib::spawn_future_local(async move {
        let confirmed = request.inspect().await;
        if !request.current() {
            return;
        }
        let Ok(confirmed) = confirmed else {
            request.report(CHANGED);
            return;
        };
        if confirmed.pin.identity() != initial.pin.identity()
            || confirmed.content_type != initial.content_type
        {
            request.report(CHANGED);
            return;
        }
        let uri = gio::File::for_path(&request.path).uri();
        let cancel = request.cancel.clone();
        application.launch_uris_async(&[&uri], Some(&context), Some(&cancel), move |result| {
            drop((initial, confirmed));
            match result {
                Ok(()) => request.report("已交给所选应用打开。"),
                Err(error) => request.report(&format!("无法打开文件：{error}")),
            }
        });
    });
}

fn show(parent: &gtk::ApplicationWindow, request: Request, document: Document) {
    let dialog = gtk::Dialog::builder()
        .title("JWM Files · Open With")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(520)
        .default_height(420)
        .build();
    let content = dialog.content_area();
    content.set_spacing(10);
    content.set_margin_top(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let label = gtk::Label::new(Some(&format!(
        "选择用于打开“{}”的应用",
        trash_ui::display_path(&request.target.rows[0].name),
    )));
    label.set_xalign(0.0);
    label.set_wrap(true);
    content.append(&label);
    // Use the picker widget by itself. The stock AppChooserDialog records
    // its OK choice as the last-used MIME handler.
    let chooser = gtk::AppChooserWidget::new(&document.content_type);
    chooser.set_widget_name("jwm-files-open-with-chooser");
    chooser.set_vexpand(true);
    chooser.set_show_default(true);
    chooser.set_show_fallback(true);
    chooser.set_default_text("没有可用于打开此文件的应用。");
    content.append(&chooser);
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    let confirm = dialog.add_button("打开", gtk::ResponseType::Accept);
    let usable = |app: &gio::AppInfo| app.supports_files() || app.supports_uris();
    confirm.set_sensitive(chooser.app_info().as_ref().is_some_and(usable));
    chooser.connect_application_selected({
        let confirm = confirm.downgrade();
        move |_, app| {
            if let Some(confirm) = confirm.upgrade() {
                confirm.set_sensitive(usable(app));
            }
        }
    });
    chooser.connect_application_activated({
        let dialog = dialog.downgrade();
        move |_, app| {
            if usable(app)
                && let Some(dialog) = dialog.upgrade()
            {
                dialog.response(gtk::ResponseType::Accept);
            }
        }
    });
    dialog.set_default_response(gtk::ResponseType::Accept);
    let pending = Rc::new(RefCell::new(Some((request, document))));
    dialog.connect_destroy({
        let pending = pending.clone();
        move |_| {
            pending.take();
        }
    });
    let chooser_ref = chooser.downgrade();
    dialog.connect_response(move |dialog, response| {
        let Some((request, document)) = pending.take() else {
            return;
        };
        let application = chooser_ref
            .upgrade()
            .and_then(|chooser| chooser.app_info())
            .filter(usable);
        let context = gtk::prelude::WidgetExt::display(dialog).app_launch_context();
        dialog.destroy();
        if response == gtk::ResponseType::Accept
            && request.current()
            && let Some(application) = application
        {
            launch(request, document, application, context);
        } else {
            request.report("已取消选择打开方式。");
        }
    });
    dialog.present();
    chooser.grab_focus();
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("open-with", None);
    let (parent, state, selection, status) = (
        window.downgrade(),
        Rc::downgrade(state),
        selection.downgrade(),
        status.downgrade(),
    );
    action.connect_activate(move |_, _| {
        let (Some(window), Some(state), Some(selection), Some(status)) = (
            parent.upgrade(),
            state.upgrade(),
            selection.upgrade(),
            status.upgrade(),
        ) else {
            return;
        };
        if comparison::has_focus(&window) || state.borrow().in_knowledge() {
            return;
        }
        let request = match Request::begin(&state, &status, &selection) {
            Ok(request) => request,
            Err(error) => {
                status.set_text(&error);
                return;
            }
        };
        request.report("正在检查所选文件…");
        let parent = window.downgrade();
        glib::spawn_future_local(async move {
            let document = request.inspect().await;
            if !request.current() {
                return;
            }
            match document {
                Ok(document) => {
                    if let Some(parent) = parent.upgrade() {
                        show(&parent, request, document);
                    }
                }
                Err(error) => request.report(&error),
            }
        });
    });
    window.add_action(&action);
}
