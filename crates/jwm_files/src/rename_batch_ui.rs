//! Live names and a worker-side conflict check for the captured selection.
use crate::{
    Browser, MutationOutcome, MutationWork, Shared, SignalOnDrop,
    batch_copy_result::{BatchCopyReport, BatchStatus},
    comparison, copy_ui, device_release,
    navigation::PublishedEntry,
    rename_undo_ui::{self, UndoBatch},
    row_model::FileRowModel,
    selection::{self, ObservedSelection},
    transfer_progress::{Progress, Transfer},
    trash_ui::display_path,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, CopyProgress, DirectoryHandle, RenameBatchEntry, RenameBatchExecutor,
    RenameBatchItem, RenameBatchNumbering, RenameBatchOptions, RenameBatchPlan, RenameBatchPreview,
    RenameBatchRecordedItem, RenameBatchRule, RenameBatchSource, RenameCaseMode, RenameError,
    plan_rename_batch_with_options,
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    rc::{Rc, Weak},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

pub(super) const OPERATION: &str = "批量重命名";

struct Preview {
    browser: Weak<RefCell<Browser>>,
    selection: glib::WeakRef<gtk::MultiSelection>,
    selected: gtk::Bitset,
    picked: RefCell<Option<ObservedSelection>>,
    sources: Vec<RenameBatchSource>,
    fields: [gtk::Entry; 4],
    numbering: gtk::CheckButton,
    number_start: gtk::SpinButton,
    number_digits: gtk::SpinButton,
    use_regex: gtk::CheckButton,
    preserve_ext: gtk::CheckButton,
    case_mode: gtk::DropDown,
    date_prefix: gtk::CheckButton,
    date_format: gtk::DropDown,
    rule: RefCell<Option<RenameBatchOptions>>,
    rows: gtk::StringList,
    summary: gtk::Label,
    confirm: gtk::Widget,
    generation: Cell<u64>,
    check: RefCell<Option<Cancellation>>,
    ready: RefCell<Option<Arc<RenameBatchPlan>>>,
}

impl Preview {
    fn numbering(&self) -> Result<Option<RenameBatchNumbering>, &'static str> {
        if !self.numbering.is_active() {
            return Ok(None);
        }
        let start = self
            .number_start
            .text()
            .parse::<u32>()
            .map_err(|_| "起始值须为 0 到 4294967295 的整数。")?;
        let digits = self
            .number_digits
            .text()
            .parse::<usize>()
            .ok()
            .filter(|digits| (1..=10).contains(digits))
            .ok_or("位数须为 1 到 10 的整数。")?;
        // Edited text is previewed before the spin button commits on focus-out.
        Ok(Some(RenameBatchNumbering { start, digits }))
    }

    fn render(&self, plan: &RenameBatchPlan, occupied: &[OsString]) {
        let rows: Vec<_> = plan
            .entries()
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let note = match entry.status {
                    RenameBatchPreview::Ready if occupied.contains(&entry.target) => {
                        " · 同名目标已存在"
                    }
                    RenameBatchPreview::Ready if plan.dependency_for(index).is_some() => {
                        " · 同批项目将先腾空目标名"
                    }
                    RenameBatchPreview::Ready => "",
                    RenameBatchPreview::Unchanged => " · 名称未变",
                    RenameBatchPreview::InvalidName => " · 名称无效",
                    RenameBatchPreview::DuplicateTarget => " · 新名称重复",
                    RenameBatchPreview::OccupiedBySelection => " · 同批目标名会保持占用",
                    RenameBatchPreview::DependencyCycle => " · 名称变更构成循环",
                };
                let before = display_path(&entry.source.name);
                let after = display_path(&entry.target);
                format!("{before} → {after}{note}")
            })
            .collect();
        let texts: Vec<_> = rows.iter().map(String::as_str).collect();
        self.rows.splice(0, self.rows.n_items(), &texts);
    }

    fn invalidate(&self) -> u64 {
        self.ready.take();
        self.confirm.set_sensitive(false);
        if let Some(check) = self.check.take() {
            check.cancel();
        }
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        generation
    }

    fn update(self: &Rc<Self>) {
        if self.picked.borrow().is_none() {
            return;
        }
        let numbering = match self.numbering() {
            Ok(numbering) => numbering,
            Err(error) => {
                self.rule.take();
                self.invalidate();
                self.rows.splice(0, self.rows.n_items(), &[]);
                self.summary.set_text(error);
                return;
            }
        };
        let [prefix, suffix, find, replace] = self
            .fields
            .each_ref()
            .map(|field| OsString::from(field.text().as_str()));
        let case_mode = match self.case_mode.selected() {
            1 => RenameCaseMode::Lowercase,
            2 => RenameCaseMode::Uppercase,
            3 => RenameCaseMode::TitleCase,
            _ => RenameCaseMode::Unchanged,
        };
        let date_prefix = if self.date_prefix.is_active() {
            let now = glib::DateTime::now_local().ok();
            let fmt = match self.date_format.selected() {
                1 => "%Y%m%d_",
                2 => "%Y-%m_",
                _ => "%Y-%m-%d-",
            };
            now.and_then(|dt| dt.format(fmt).ok())
                .map(|s| s.to_string())
        } else {
            None
        };
        let options = RenameBatchOptions {
            base: RenameBatchRule {
                prefix,
                suffix,
                find,
                replace,
                numbering,
            },
            use_regex: self.use_regex.is_active(),
            case_mode,
            date_prefix,
            preserve_extension: self.preserve_ext.is_active(),
        };
        if self.rule.borrow().as_ref() == Some(&options) {
            return;
        }
        self.rule.replace(Some(options.clone()));
        let generation = self.invalidate();
        let plan = match plan_rename_batch_with_options(&self.sources, &options) {
            Ok(plan) => Arc::new(plan),
            Err(error) => {
                self.rows.splice(0, self.rows.n_items(), &[]);
                self.summary.set_text(&format!("重命名规则无效：{error}"));
                return;
            }
        };
        self.render(&plan, &[]);
        if !plan.can_execute() {
            self.summary.set_text(if plan.changed_count() == 0 {
                "输入规则后将预览新名称。"
            } else {
                "请修正预览中的无效名称或名称冲突。"
            });
            return;
        }
        self.summary.set_text("正在核对目标名称…");
        let preview = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(100), move || {
            if let Some(preview) = preview.upgrade()
                && preview.generation.get() == generation
            {
                preview.check_targets(generation, plan);
            }
        });
    }

    fn check_targets(self: &Rc<Self>, generation: u64, plan: Arc<RenameBatchPlan>) {
        let (path, parent) = {
            let picked = self.picked.borrow();
            let Some(picked) = picked.as_ref() else {
                return;
            };
            (picked.path.clone(), picked.parent.clone())
        };
        let cancel = Cancellation::default();
        self.check.replace(Some(cancel.clone()));
        let worker_plan = plan.clone();
        let preview = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let checked = gio::spawn_blocking(move || {
                parent.rename_batch_existing_targets(&path, &worker_plan, &cancel)
            })
            .await;
            let Some(preview) = preview.upgrade() else {
                return;
            };
            if preview.generation.get() != generation {
                return;
            }
            preview.check.take();
            match checked {
                Ok(Ok(occupied)) if occupied.is_empty() => {
                    preview.summary.set_text(&format!(
                        "{} 项将重命名，{} 项名称未变。",
                        plan.changed_count(),
                        plan.entries().len() - plan.changed_count(),
                    ));
                    preview.ready.replace(Some(plan));
                    preview.confirm.set_sensitive(true);
                }
                Ok(Ok(occupied)) => {
                    preview.render(&plan, &occupied);
                    preview
                        .summary
                        .set_text(&format!("有 {} 个同名目标，请调整规则。", occupied.len()));
                }
                Ok(Err(error)) => preview.summary.set_text(&format!("无法核对名称：{error}")),
                Err(_) => preview.summary.set_text("目标名称核对未返回结果。"),
            }
        });
    }

    fn close(&self) -> Option<ObservedSelection> {
        let picked = self.picked.take();
        if picked.is_some() {
            self.invalidate();
            if let Some(state) = self.browser.upgrade() {
                let mut browser = state.borrow_mut();
                browser.dialog_open = false;
                browser.wake.signal();
            }
        }
        picked
    }

    fn has_same_selection(&self, browser: &Browser) -> bool {
        let Some(selection) = self.selection.upgrade() else {
            return false;
        };
        selection.selection().equals(&self.selected)
            && selection
                .model()
                .and_downcast::<FileRowModel>()
                .is_some_and(|model| model.represents(&browser.entries))
    }
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    let action = gio::SimpleAction::new("batch-rename", None);
    let (window_ref, state_ref, selection, status) = (
        window.downgrade(),
        Rc::downgrade(state),
        selection.downgrade(),
        status.downgrade(),
    );
    action.connect_activate(move |_, _| {
        if let (Some(window), Some(state), Some(selection), Some(status)) = (
            window_ref.upgrade(),
            state_ref.upgrade(),
            selection.upgrade(),
            status.upgrade(),
        ) {
            show(&window, &state, &selection, &status);
        }
    });
    window.add_action(&action);
}

pub(super) fn show(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    status: &gtk::Label,
) {
    if comparison::has_focus(window) || state.borrow().in_knowledge() {
        return;
    }
    let selected = selection.selection().copy();
    if selected.size() < 2 {
        copy_ui::notice(status, "请选择至少两个项目进行批量重命名。");
        return;
    }
    let picked = {
        let mut browser = state.borrow_mut();
        if browser.mutation.is_some() || browser.dialog_open || browser.transfer_queue.has_work() {
            copy_ui::notice(status, "请等当前文件操作和传输队列完成。");
            return;
        }
        if device_release::is_preparing(browser.path()) {
            copy_ui::notice(status, device_release::PREPARING);
            return;
        }
        if !selection
            .model()
            .and_downcast::<FileRowModel>()
            .is_some_and(|model| model.represents(&browser.entries))
        {
            copy_ui::notice(status, "请等目录加载完成。");
            return;
        }
        let picked = match selection::observe(&browser, selection) {
            Ok(picked) => picked,
            Err(error) => {
                copy_ui::notice(status, &error);
                return;
            }
        };
        if let Some(activation) = browser.activation.take() {
            activation.cancel.cancel();
        }
        browser.dialog_open = true;
        picked
    };
    let sources = picked
        .rows
        .iter()
        .map(|row| RenameBatchSource {
            name: row.name.clone(),
            identity: row.identity,
            kind: row.kind,
        })
        .collect();

    let dialog = gtk::Dialog::builder()
        .title("JWM Files · Batch Rename")
        .transient_for(window)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(620)
        .default_height(400)
        .build();
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    let confirm = dialog.add_button("执行重命名", gtk::ResponseType::Accept);
    confirm.set_sensitive(false);
    let layout = dialog.content_area();
    layout.set_spacing(10);
    layout.set_margin_top(12);
    layout.set_margin_start(16);
    layout.set_margin_end(16);
    let fields = gtk::Grid::builder()
        .column_spacing(12)
        .row_spacing(6)
        .build();
    let entries = [
        ("前缀", "jwm-files-batch-rename-prefix"),
        ("后缀", "jwm-files-batch-rename-suffix"),
        ("查找", "jwm-files-batch-rename-find"),
        ("替换为", "jwm-files-batch-rename-replacement"),
    ]
    .map(|(label, name)| {
        let entry = gtk::Entry::builder().hexpand(true).max_length(255).build();
        entry.set_widget_name(name);
        let label = gtk::Label::new(Some(label));
        label.set_xalign(0.0);
        label.set_mnemonic_widget(Some(&entry));
        (label, entry)
    });
    for (row, (label, entry)) in entries.iter().enumerate() {
        fields.attach(label, 0, row as i32, 1, 1);
        fields.attach(entry, 1, row as i32, 1, 1);
    }
    entries[1].1.set_tooltip_text(Some(
        "文件和链接在最后一个扩展名前添加后缀。文件夹在名称末尾添加。",
    ));
    entries[2]
        .1
        .set_tooltip_text(Some("区分大小写，替换所有匹配的文字。"));
    let numbering = gtk::CheckButton::with_label("添加序号");
    numbering.set_widget_name("jwm-files-batch-rename-numbering");
    numbering.set_tooltip_text(Some("按当前列表顺序，在前缀后加入序号和短横线。"));
    let number_start = gtk::SpinButton::with_range(0.0, f64::from(u32::MAX), 1.0);
    number_start.set_widget_name("jwm-files-batch-rename-number-start");
    number_start.set_value(1.0);
    number_start.set_width_chars(10);
    let number_digits = gtk::SpinButton::with_range(1.0, 10.0, 1.0);
    number_digits.set_widget_name("jwm-files-batch-rename-number-digits");
    number_digits.set_value(2.0);
    number_digits.set_width_chars(2);
    for number in [&number_start, &number_digits] {
        number.set_digits(0);
        number.set_numeric(true);
        number.set_snap_to_ticks(true);
        number.set_update_policy(gtk::SpinButtonUpdatePolicy::IfValid);
        number.set_sensitive(false);
    }
    let numbers = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for (text, number) in [("起始值", &number_start), ("位数", &number_digits)] {
        let label = gtk::Label::new(Some(text));
        label.set_mnemonic_widget(Some(number));
        numbers.append(&label);
        numbers.append(number);
    }
    fields.attach(&numbering, 0, 4, 1, 1);
    fields.attach(&numbers, 1, 4, 1, 1);

    let use_regex = gtk::CheckButton::with_label("使用正则（支持 (分组) 与 $1）");
    use_regex.set_widget_name("jwm-files-batch-rename-regex");
    use_regex.set_tooltip_text(Some("支持 ^ $ . * + ? [a-z] \\d \\w \\s 与捕获组 $1..$9"));
    let preserve_ext = gtk::CheckButton::with_label("仅改主文件名（保留扩展名）");
    preserve_ext.set_widget_name("jwm-files-batch-rename-keep-ext");
    preserve_ext.set_tooltip_text(Some("查找替换和大小写转换不影响文件扩展名"));
    let match_opts = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    match_opts.append(&use_regex);
    match_opts.append(&preserve_ext);
    let match_label = gtk::Label::new(Some("匹配选项"));
    match_label.set_xalign(0.0);
    fields.attach(&match_label, 0, 5, 1, 1);
    fields.attach(&match_opts, 1, 5, 1, 1);

    let case_mode =
        gtk::DropDown::from_strings(&["大小写不变", "全部小写", "全部大写", "词首大写"]);
    case_mode.set_widget_name("jwm-files-batch-rename-case");
    let date_prefix = gtk::CheckButton::with_label("日期前缀");
    date_prefix.set_widget_name("jwm-files-batch-rename-date");
    let date_format = gtk::DropDown::from_strings(&["YYYY-MM-DD-", "YYYYMMDD_", "YYYY-MM_"]);
    date_format.set_widget_name("jwm-files-batch-rename-date-format");
    date_format.set_sensitive(false);
    let transform_opts = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    transform_opts.append(&case_mode);
    transform_opts.append(&date_prefix);
    transform_opts.append(&date_format);
    let transform_label = gtk::Label::new(Some("格式变换"));
    transform_label.set_xalign(0.0);
    fields.attach(&transform_label, 0, 6, 1, 1);
    fields.attach(&transform_opts, 1, 6, 1, 1);

    layout.append(&fields);
    let rows = gtk::StringList::new(&[]);
    let view = gtk::ListView::new(
        Some(gtk::NoSelection::new(Some(rows.clone()))),
        Some(row_factory()),
    );
    view.set_widget_name("jwm-files-batch-rename-preview");
    layout.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .min_content_height(150)
            .child(&view)
            .build(),
    );
    let summary = gtk::Label::new(None);
    summary.set_widget_name("jwm-files-batch-rename-summary");
    summary.set_xalign(0.0);
    summary.set_wrap(true);
    layout.append(&summary);
    let preview = Rc::new(Preview {
        browser: Rc::downgrade(state),
        selection: selection.downgrade(),
        selected,
        picked: RefCell::new(Some(picked)),
        sources,
        fields: entries.map(|(_, entry)| entry),
        numbering,
        number_start,
        number_digits,
        use_regex,
        preserve_ext,
        case_mode,
        date_prefix,
        date_format,
        rule: RefCell::new(None),
        rows,
        summary,
        confirm,
        generation: Cell::new(0),
        check: RefCell::new(None),
        ready: RefCell::new(None),
    });
    for field in &preview.fields {
        field.connect_changed({
            let preview = Rc::downgrade(&preview);
            move |_| {
                if let Some(preview) = preview.upgrade() {
                    preview.update();
                }
            }
        });
    }
    preview.numbering.connect_toggled({
        let preview = Rc::downgrade(&preview);
        move |numbering| {
            if let Some(preview) = preview.upgrade() {
                preview.number_start.set_sensitive(numbering.is_active());
                preview.number_digits.set_sensitive(numbering.is_active());
                preview.update();
            }
        }
    });
    for toggle in [&preview.use_regex, &preview.preserve_ext] {
        toggle.connect_toggled({
            let preview = Rc::downgrade(&preview);
            move |_| {
                if let Some(preview) = preview.upgrade() {
                    preview.update();
                }
            }
        });
    }
    preview.date_prefix.connect_toggled({
        let preview = Rc::downgrade(&preview);
        move |toggle| {
            if let Some(preview) = preview.upgrade() {
                preview.date_format.set_sensitive(toggle.is_active());
                preview.update();
            }
        }
    });
    for dropdown in [&preview.case_mode, &preview.date_format] {
        dropdown.connect_selected_notify({
            let preview = Rc::downgrade(&preview);
            move |_| {
                if let Some(preview) = preview.upgrade() {
                    preview.update();
                }
            }
        });
    }
    for number in [&preview.number_start, &preview.number_digits] {
        number.connect_changed({
            let preview = Rc::downgrade(&preview);
            move |_| {
                if let Some(preview) = preview.upgrade() {
                    preview.update();
                }
            }
        });
    }
    dialog.connect_destroy({
        let preview = Rc::downgrade(&preview);
        move |_| {
            if let Some(preview) = preview.upgrade() {
                preview.close();
            }
        }
    });
    dialog.connect_response({
        let (preview, status) = (preview.clone(), status.downgrade());
        move |dialog, response| {
            if response == gtk::ResponseType::Accept {
                if preview.numbering.is_active() {
                    preview.number_start.update();
                    preview.number_digits.update();
                }
                preview.update();
                if preview.ready.borrow().is_none() {
                    return;
                }
            }
            let plan = preview.ready.take();
            let picked = preview.close();
            dialog.destroy();
            if response == gtk::ResponseType::Accept
                && let (Some(plan), Some(picked), Some(state), Some(status)) =
                    (plan, picked, preview.browser.upgrade(), status.upgrade())
            {
                dispatch(&preview, &state, &status, picked, plan);
            }
        }
    });
    preview.update();
    dialog.present();
    preview.fields[0].grab_focus();
}

fn row_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
            let label = gtk::Label::builder()
                .xalign(0.0)
                .wrap(true)
                .selectable(true)
                .build();
            label.set_margin_top(3);
            label.set_margin_bottom(3);
            item.set_child(Some(&label));
        }
    });
    factory.connect_bind(|_, item| {
        if let Some(item) = item.downcast_ref::<gtk::ListItem>()
            && let (Some(row), Some(label)) = (
                item.item().and_downcast::<gtk::StringObject>(),
                item.child().and_downcast::<gtk::Label>(),
            )
        {
            let text = row.string();
            label.set_text(&text);
            label.remove_css_class("jwm-rename-pill-ready");
            label.remove_css_class("jwm-rename-pill-warn");
            label.remove_css_class("jwm-rename-pill-error");
            if text.contains("名称无效")
                || text.contains("重复")
                || text.contains("循环")
                || text.contains("已存在")
                || text.contains("保持占用")
            {
                label.add_css_class("jwm-rename-pill-error");
            } else if text.contains("名称未变") {
                label.add_css_class("jwm-rename-pill-warn");
            } else {
                label.add_css_class("jwm-rename-pill-ready");
            }
        }
    });
    factory
}

struct JournalExecutor<'a> {
    session: &'a jwm_file_ops::RenameBatchSession,
    parent: &'a DirectoryHandle,
    cancel: &'a Cancellation,
    progress: &'a Progress,
    notices: Vec<String>,
}

impl RenameBatchExecutor for JournalExecutor<'_> {
    fn execute(
        &mut self,
        entry: &RenameBatchEntry,
        rename: &mut dyn FnMut() -> Result<RenameBatchRecordedItem, RenameError>,
    ) -> Result<RenameBatchRecordedItem, RenameError> {
        let intent = rename_undo_ui::journal_intent(
            &self.session.directory().path,
            self.parent.identity(),
            &entry.source.name,
            entry.source.identity,
            &entry.target,
        );
        let execution = rename_undo_ui::journal_forward_in_batch(
            self.session,
            self.parent,
            intent,
            rename,
            |item| {
                use jwm_file_ops::MutationEffect;
                match item.outcome {
                    RenameBatchItem::Renamed if item.receipt.is_some() => MutationEffect::Completed,
                    RenameBatchItem::Renamed | RenameBatchItem::Failed(_) => {
                        MutationEffect::NeedsReview
                    }
                    RenameBatchItem::NotStarted => {
                        MutationEffect::Cancelled(self.progress.cancellation_origin())
                    }
                    RenameBatchItem::Unchanged
                    | RenameBatchItem::ExistingTarget
                    | RenameBatchItem::DependencyBlocked => MutationEffect::Unchanged,
                }
            },
            |item| {
                item.receipt
                    .as_ref()
                    .and_then(|receipt| rename_undo_ui::forward_observation(self.parent, receipt))
            },
        );
        match execution {
            Ok(execution) => {
                if let Some(notice) = execution.notice {
                    self.notices.push(notice);
                }
                execution.result
            }
            Err(error) => {
                // Admission failed before the closure ran. Preserve completed
                // receipts and leave all later rows explicitly unstarted.
                self.cancel.cancel();
                Err(RenameError::Io(std::io::Error::other(error)))
            }
        }
    }
}

fn dispatch(
    preview: &Preview,
    state: &Shared,
    status: &gtk::Label,
    picked: ObservedSelection,
    plan: Arc<RenameBatchPlan>,
) {
    let mut browser = state.borrow_mut();
    if browser.mutation.is_some()
        || browser.transfer_queue.has_work()
        || browser.pending.is_some()
        || browser.path() != &picked.path
        || browser
            .parent
            .as_ref()
            .is_none_or(|parent| !Arc::ptr_eq(parent, &picked.parent))
        || !preview.has_same_selection(&browser)
    {
        copy_ui::notice(status, "目录、选区或操作状态已变化，请重新预览。");
        return;
    }
    if device_release::is_preparing(&picked.path) {
        copy_ui::notice(status, device_release::PREPARING);
        return;
    }
    let directory_identity = picked.parent.identity();
    let path = picked.path.clone();
    let detail = format!("{} 个项目", plan.changed_count());
    let operations = browser.copy_operations.clone();
    let wake = browser.wake.clone();
    let transfer = Transfer::new(wake.clone(), detail.clone());
    let (cancel, progress) = (transfer.cancel.clone(), transfer.progress.clone());
    let (send, reply) = mpsc::sync_channel(1);
    let result = thread::Builder::new()
        .name("jwm-files-batch-rename".into())
        .spawn(move || {
            let _notify = SignalOnDrop(wake);
            progress.update(CopyProgress::Finalizing);
            let result = operations
                .begin_rename_batch(&picked.parent, &plan)
                .and_then(|session| {
                    let root = session.id();
                    let (items, mut notices) = {
                        let mut executor = JournalExecutor {
                            session: &session,
                            parent: &picked.parent,
                            cancel: &cancel,
                            progress: &progress,
                            notices: Vec::new(),
                        };
                        let items = picked.parent.rename_batch_recorded_with_executor(
                            &picked.path,
                            &plan,
                            &cancel,
                            &mut executor,
                        );
                        (items, executor.notices)
                    };
                    let origin = cancel
                        .check()
                        .is_err()
                        .then(|| progress.cancellation_origin());
                    match session.finish(origin) {
                        Ok(review) => {
                            let completed = review
                                .members
                                .iter()
                                .filter(|member| member.is_confirmed())
                                .count();
                            notices.push(format!(
                                "批量记录 #{} 已核实 {completed} / {} 项。",
                                root.0,
                                review.members.len()
                            ));
                            if review.root.state != jwm_file_ops::OperationState::Completed {
                                notices.push("可在文件操作记录中核对本批次的成员状态。".into());
                            }
                        }
                        Err(error) => {
                            notices.push(format!("批量记录 #{} 的完成状态待核查。{error}", root.0))
                        }
                    }
                    let items = items.map_err(|error| {
                        format!("批量重命名遇到错误。{error} {}", notices.join(" "))
                    })?;
                    Ok((items, notices, root))
                })
                .map(|(items, notices, root)| {
                    let mut receipts = Vec::with_capacity(items.len());
                    let mut rows = Vec::with_capacity(items.len());
                    for (entry, item) in plan.entries().iter().zip(items) {
                        let status = match item.outcome {
                            RenameBatchItem::Renamed => match item.receipt.as_ref() {
                                Some(receipt) => BatchStatus::PublishedRename {
                                    entry: PublishedEntry {
                                        name: entry.target.clone(),
                                        identity: receipt.item_identity(),
                                        kind: receipt.item_kind(),
                                    },
                                },
                                None => {
                                    BatchStatus::Uncertain("已执行重命名，未能核实新名称。".into())
                                }
                            },
                            RenameBatchItem::Unchanged => BatchStatus::Unchanged,
                            RenameBatchItem::ExistingTarget => BatchStatus::ExistingTarget,
                            RenameBatchItem::DependencyBlocked => {
                                BatchStatus::Failed("依赖的重命名未完成，此项未改名。".into())
                            }
                            RenameBatchItem::NotStarted => BatchStatus::NotStarted,
                            RenameBatchItem::Failed(RenameError::ParentChanged) => {
                                BatchStatus::Failed("原目录已变化。".into())
                            }
                            RenameBatchItem::Failed(RenameError::SourceChanged) => {
                                BatchStatus::Failed("原项目已变化。".into())
                            }
                            RenameBatchItem::Failed(error) => {
                                BatchStatus::Failed(error.to_string())
                            }
                        };
                        rows.push((entry.source.name.clone(), status));
                        receipts.push(item.receipt);
                    }
                    // Undo walks the actual execution order in reverse;
                    // the displayed result remains aligned to the preview.
                    let receipts = plan
                        .execution_order()
                        .iter()
                        .filter_map(|&index| {
                            receipts[index]
                                .take()
                                .map(|receipt| (plan.entries()[index].source.name.clone(), receipt))
                        })
                        .collect();
                    let mut report = BatchCopyReport::from_operations(&picked.path, "重命名", rows)
                        .with_transfer_destination(&picked.parent);
                    let undo = UndoBatch::new(&picked.path, directory_identity, receipts)
                        .map(|batch| batch.with_root(root));
                    if !notices.is_empty() {
                        report.summary.push(' ');
                        report.summary.push_str(&notices.join(" "));
                    }
                    if undo.is_some() {
                        report.summary.push_str(
                            " 在文件操作菜单选择「撤销本窗口重命名」可撤销已核实的项目。",
                        );
                    }
                    MutationOutcome::BatchRename { report, undo }
                });
            let _ = send.send(result);
        });
    match result {
        Ok(_) => {
            browser.mutation = Some(MutationWork {
                directory_identity,
                path,
                operation: OPERATION,
                reply,
                copy: Some(transfer),
            });
            copy_ui::notice(status, &format!("正在批量重命名：{detail}"));
        }
        Err(error) => copy_ui::notice(status, &format!("无法开始批量重命名：{error}")),
    }
}
