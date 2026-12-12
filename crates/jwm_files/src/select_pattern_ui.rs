//! Select files in the current listing by wildcard (Ctrl+M).
#[cfg(test)]
mod bench;
mod patterns;
#[cfg(test)]
mod tests;

use self::patterns::{Matches, Patterns};
use crate::{Shared, browser_chrome, context_scope::Scope, copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, FileEntry};
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc};

const TITLE: &str = "JWM Files · 按通配符选择";

const PROMPT: &str = "输入通配符以预览匹配数量";

struct Request {
    text: glib::GString,
    case_sensitive: bool,
    cancel: Cancellation,
    result: Option<Matches>,
    queued_epoch: Option<u64>,
}

impl Drop for Request {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct Panel {
    scope: Scope,
    path: PathBuf,
    browser: Shared,
    dialog: glib::WeakRef<gtk::Window>,
    selection: gtk::MultiSelection,
    status: gtk::Label,
    entry: gtk::Entry,
    case_check: gtk::CheckButton,
    mode: gtk::DropDown,
    info: gtk::Label,
    apply: gtk::Button,
    request: RefCell<Option<Request>>,
}

impl Panel {
    fn snapshot(&self) -> Option<(Arc<Vec<FileEntry>>, u64)> {
        let model = self.selection.model()?.downcast::<FileRowModel>().ok()?;
        let browser = self.browser.try_borrow().ok()?;
        if browser.path() != &self.path
            || browser.remote_pending.is_some()
            || browser.tabs.active().remote.is_some()
            || !self.scope.matches(&Scope::observe(&browser, &model)?)
        {
            return None;
        }
        Some((browser.entries.clone(), browser.selection_epoch.get()))
    }

    fn expire(&self) {
        self.request.take();
        self.apply.set_sensitive(false);
        self.info.set_text("目录已变化，请重新打开通配符选择。");
    }

    fn refresh(self: &Rc<Self>) {
        self.request.take();
        self.apply.set_sensitive(false);
        let text = self.entry.text();
        let case_sensitive = self.case_check.is_active();
        let Some(patterns) = Patterns::compile(&text, case_sensitive) else {
            self.info.set_text(PROMPT);
            return;
        };
        let Some((entries, _)) = self.snapshot() else {
            self.expire();
            return;
        };
        let cancel = Cancellation::default();
        self.request.replace(Some(Request {
            text,
            case_sensitive,
            cancel: cancel.clone(),
            result: None,
            queued_epoch: None,
        }));
        self.info.set_text("正在匹配…");
        self.apply.set_sensitive(true);
        let weak = Rc::downgrade(self);
        let worker_cancel = cancel.clone();
        let worker = gio::spawn_blocking(move || patterns.scan(&entries, &worker_cancel));
        glib::spawn_future_local(async move {
            let result = worker.await;
            let Some(panel) = weak.upgrade().filter(|_| cancel.check().is_ok()) else {
                return;
            };
            let Some((entries, epoch)) = panel.snapshot() else {
                panel.expire();
                return;
            };
            let Ok(Ok(matches)) = result else {
                panel.request.take();
                panel.apply.set_sensitive(false);
                panel.info.set_text("未收到匹配结果，请重新输入。");
                return;
            };
            let count = matches.count;
            let queued = {
                let mut request = panel.request.borrow_mut();
                let Some(request) = request.as_mut() else {
                    return;
                };
                request.result = Some(matches);
                request.queued_epoch.take()
            };
            if queued == Some(epoch) {
                panel.submit();
            } else {
                let note = if queued.is_some() {
                    " · 选区已变化，请重新应用"
                } else {
                    ""
                };
                panel
                    .info
                    .set_text(&format!("匹配 {count} / {} 项{note}", entries.len()));
                panel.apply.set_sensitive(true);
            }
        });
    }

    fn submit(&self) {
        let Some(dialog) = self.dialog.upgrade().filter(|d| d.is_visible()) else {
            return;
        };
        let Some((_, epoch)) = self.snapshot() else {
            self.expire();
            return;
        };
        let matched = {
            let mut slot = self.request.borrow_mut();
            let Some(request) = slot.as_mut() else { return };
            if request.text != self.entry.text()
                || request.case_sensitive != self.case_check.is_active()
            {
                return;
            }
            if request.result.is_none() {
                request.queued_epoch = Some(epoch);
            }
            request.result.take()
        };
        let Some(matched) = matched else {
            self.apply.set_sensitive(false);
            self.info.set_text("正在匹配，完成后应用选区…");
            return;
        };
        self.request.take();
        let bits = gtk::Bitset::new_empty();
        for (start, end) in matched.runs {
            bits.add_range_closed(start, end);
        }
        let current = self.selection.selection();
        let (target, verb, count) = match self.mode.selected() {
            1 => {
                let next = current.copy();
                next.union(&bits);
                let added = next.size() - current.size();
                (next, "已追加选中", added)
            }
            2 => {
                let next = current.copy();
                next.subtract(&bits);
                let removed = current.size() - next.size();
                (next, "已取消选中", removed)
            }
            _ => (bits, "已按通配符选中", u64::from(matched.count)),
        };
        self.selection.set_selection(
            &target,
            &gtk::Bitset::new_range(0, self.selection.n_items()),
        );
        copy_ui::notice(&self.status, &format!("{verb} {count} 项。"));
        dialog.close();
    }

    fn bind(self: &Rc<Self>, dialog: &gtk::Window) {
        let weak = Rc::downgrade(self);
        self.entry.connect_changed(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.case_check.connect_toggled(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.mode.connect_selected_notify(move |_| {
            if let Some(panel) = weak.upgrade() {
                let queued = panel
                    .request
                    .borrow_mut()
                    .as_mut()
                    .and_then(|r| r.queued_epoch.take());
                if queued.is_some() {
                    panel.info.set_text("正在匹配…");
                    panel.apply.set_sensitive(true);
                }
            }
        });
        let weak = Rc::downgrade(self);
        let submit = move || {
            if let Some(panel) = weak.upgrade() {
                panel.submit();
            }
        };
        self.entry.connect_activate({
            let submit = submit.clone();
            move |_| submit()
        });
        self.apply.connect_clicked(move |_| submit());
        let panel = self.clone();
        dialog.connect_hide(move |_| {
            panel.request.take();
        });
    }
}

fn show(
    parent: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) -> Option<gtk::Window> {
    let model = selection.model()?.downcast::<FileRowModel>().ok()?;
    let (scope, path) = {
        let browser = state.try_borrow().ok()?;
        if browser.remote_pending.is_some() || browser.tabs.active().remote.is_some() {
            return None;
        }
        (Scope::observe(&browser, &model)?, browser.path().clone())
    };
    let dialog = gtk::Window::builder()
        .title(TITLE)
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(480)
        .resizable(false)
        .build();
    dialog.set_application(parent.application().as_ref());
    browser_chrome::style(&dialog);
    dialog.set_widget_name("jwm-files-select-pattern-dialog");

    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.set_margin_start(16);
    root.set_margin_end(16);
    root.set_margin_top(14);
    root.set_margin_bottom(14);

    let entry = gtk::Entry::builder()
        .placeholder_text("输入通配符，如 *.png, *.jpg 或 test_??.rs")
        .hexpand(true)
        .build();
    entry.set_widget_name("jwm-files-select-pattern-entry");
    root.append(&entry);

    let presets = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (label, pat) in [
        ("图片", "*.png, *.jpg, *.jpeg, *.webp"),
        ("代码", "*.rs, *.py, *.ts, *.js"),
        ("文档", "*.md, *.pdf, *.txt, *.csv"),
        ("归档", "*.zip, *.tar*, *.gz, *.7z"),
        ("隐藏项", ".*"),
    ] {
        let btn = gtk::Button::with_label(label);
        btn.add_css_class("flat");
        btn.add_css_class("jwm-filter-chip");
        let e = entry.clone();
        btn.connect_clicked(move |_| {
            e.set_text(pat);
            e.set_position(-1);
        });
        presets.append(&btn);
    }
    root.append(&presets);

    let opts = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let mode_drop = gtk::DropDown::from_strings(&["替换当前选区", "追加到选区", "从选区移除"]);
    mode_drop.set_widget_name("jwm-files-select-pattern-mode");
    let case_check = gtk::CheckButton::with_label("区分大小写");
    case_check.set_widget_name("jwm-files-select-pattern-case");
    opts.append(&mode_drop);
    opts.append(&case_check);
    root.append(&opts);

    let match_info = gtk::Label::new(Some(PROMPT));
    match_info.set_widget_name("jwm-files-select-pattern-count");
    match_info.add_css_class("dim-label");
    match_info.set_xalign(0.0);
    root.append(&match_info);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel_btn = gtk::Button::with_label("取消");
    let apply_btn = gtk::Button::with_label("应用选区");
    apply_btn.set_widget_name("jwm-files-select-pattern-apply");
    apply_btn.add_css_class("suggested-action");
    apply_btn.set_sensitive(false);
    actions.append(&cancel_btn);
    actions.append(&apply_btn);
    root.append(&actions);

    dialog.set_child(Some(&root));

    let panel = Rc::new(Panel {
        scope,
        path,
        browser: state.clone(),
        dialog: dialog.downgrade(),
        selection: selection.clone(),
        status: status.clone(),
        entry,
        case_check,
        mode: mode_drop,
        info: match_info,
        apply: apply_btn,
        request: RefCell::default(),
    });
    panel.bind(&dialog);
    cancel_btn.connect_clicked({
        let dialog = dialog.downgrade();
        move |_| {
            if let Some(d) = dialog.upgrade() {
                d.close();
            }
        }
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let dialog = dialog.downgrade();
        move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(d) = dialog.upgrade()
            {
                d.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);

    dialog.present();
    panel.entry.grab_focus();
    Some(dialog)
}

pub(super) fn install(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("select-by-pattern", None);
    let (weak_win, state, selection, status) = (
        window.downgrade(),
        state.clone(),
        selection.clone(),
        status.clone(),
    );
    let active = Rc::new(glib::WeakRef::<gtk::Window>::new());
    // The dialog is non-modal. A changed listing must not inherit its selection intent.
    selection.connect_items_changed({
        let active = active.clone();
        move |_, _, _, _| {
            if let Some(panel) = active.upgrade().filter(|panel| panel.is_visible()) {
                panel.close();
            }
        }
    });
    action.connect_activate(move |_, _| {
        if state.borrow().in_knowledge() || state.borrow().tabs.active().remote.is_some() {
            return;
        }
        if let Some(panel) = active.upgrade()
            && panel.is_visible()
        {
            panel.present();
            return;
        }
        if let Some(win) = weak_win.upgrade() {
            if let Some(panel) = show(&win, &state, &selection, &status) {
                active.set(Some(&panel));
            } else {
                copy_ui::notice(&status, "请等目录加载完成，再按通配符选择。");
            }
        }
    });
    window.add_action(&action);
    app.set_accels_for_action("win.select-by-pattern", &["<Control>m"]);
}
