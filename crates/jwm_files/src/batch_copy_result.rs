//! Presentation for a completed worker response, never for a lost worker.
use crate::{
    Shared,
    copy_ui::notice,
    navigation::{Destination, LocateKind, PublishedEntry},
};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::gio;
use jwm_file_core::{CopyBatchItem, DirectoryHandle, FileKind, ObservedDirectory};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    rc::Rc,
};

pub(super) struct BatchCopyReport {
    destination: PathBuf,
    observed_destination: Option<ObservedDirectory>,
    copies: Vec<PublishedEntry>,
    moves: Vec<PublishedEntry>,
    renames: Vec<PublishedEntry>,
    restores: Vec<PublishedEntry>,
    pub(super) summary: String,
    pub(super) details: String,
    pub(super) has_publication: bool,
}

pub(super) type OpenDestination = Rc<dyn Fn(Destination) -> bool>;

pub(super) enum BatchStatus {
    Published,
    PublishedWithStaging(PathBuf),
    PublishedMove {
        entry: PublishedEntry,
        staging_remains: Option<PathBuf>,
    },
    PublishedRename {
        entry: PublishedEntry,
    },
    PublishedRestore {
        entry: PublishedEntry,
    },
    PublishedCopy {
        copy: PublishedEntry,
        staging_remains: Option<PathBuf>,
    },
    PublishedAsSibling {
        copy: PublishedEntry,
        staging_remains: Option<PathBuf>,
    },
    Unchanged,
    ExistingTarget,
    Cancelled,
    Failed(String),
    Uncertain(String),
    NotStarted,
}

impl BatchCopyReport {
    /// Capture the directory used by the transfer on its worker.
    pub(super) fn with_transfer_destination(self, target: &DirectoryHandle) -> Self {
        let destination = ObservedDirectory::capture(self.destination.clone(), target);
        self.with_observed_destination(destination)
    }

    pub(super) fn with_observed_destination(mut self, destination: ObservedDirectory) -> Self {
        self.observed_destination = Some(destination);
        self
    }

    pub(super) fn from_items(target: &Path, items: Vec<(OsString, CopyBatchItem)>) -> Self {
        Self::from_operations(
            target,
            "复制",
            items.into_iter().map(|(name, item)| {
                let result = match item {
                    CopyBatchItem::Published(receipt) => BatchStatus::PublishedCopy {
                        copy: PublishedEntry {
                            name: name.clone(),
                            identity: receipt.identity,
                            kind: FileKind::Regular,
                        },
                        staging_remains: None,
                    },
                    CopyBatchItem::ExistingTarget => BatchStatus::ExistingTarget,
                    CopyBatchItem::CancelledBeforePublication => BatchStatus::Cancelled,
                    CopyBatchItem::Failed(error) => {
                        BatchStatus::Failed(crate::copy_ui::copy_error_message(error))
                    }
                    CopyBatchItem::NotStarted => BatchStatus::NotStarted,
                };
                (name, result)
            }),
        )
    }

    pub(super) fn from_operations(
        target: &Path,
        operation: &str,
        items: impl IntoIterator<Item = (OsString, BatchStatus)>,
    ) -> Self {
        let (
            mut published,
            mut existing,
            mut cancelled,
            mut failed,
            mut not_started,
            mut uncertain,
            mut unchanged,
            mut staging,
        ) = (0, 0, 0, 0, 0, 0, 0, 0);
        let mut copies = Vec::new();
        let mut moves = Vec::new();
        let mut renames = Vec::new();
        let mut restores = Vec::new();
        let details = items
            .into_iter()
            .map(|(name, status)| {
                let result = match status {
                    BatchStatus::PublishedRename { entry } => {
                        published += 1;
                        renames.push(entry);
                        format!("已{operation}")
                    }
                    BatchStatus::PublishedRestore { entry } => {
                        published += 1;
                        restores.push(entry);
                        format!("已{operation}")
                    }
                    BatchStatus::Published => {
                        published += 1;
                        format!("已{operation}")
                    }
                    BatchStatus::PublishedWithStaging(path) => {
                        published += 1;
                        staging += 1;
                        format!("已{operation}。{}", staging_notice(&path))
                    }
                    BatchStatus::PublishedCopy {
                        copy,
                        staging_remains,
                    } => {
                        published += 1;
                        copies.push(copy);
                        let mut detail = format!("已{operation}");
                        if let Some(path) = staging_remains {
                            staging += 1;
                            detail.push_str(&format!("。{}", staging_notice(&path)));
                        }
                        detail
                    }
                    BatchStatus::PublishedMove {
                        entry,
                        staging_remains,
                    } => {
                        published += 1;
                        moves.push(entry);
                        let mut detail = format!("已{operation}");
                        if let Some(path) = staging_remains {
                            staging += 1;
                            detail.push_str(&format!("。{}", staging_notice(&path)));
                        }
                        detail
                    }
                    BatchStatus::PublishedAsSibling {
                        copy,
                        staging_remains,
                    } => {
                        published += 1;
                        let destination = target.join(&copy.name);
                        copies.push(copy);
                        let mut detail = format!(
                            "已{operation} → {}",
                            crate::trash_ui::display_path(destination.as_os_str())
                        );
                        if let Some(path) = staging_remains {
                            staging += 1;
                            detail.push_str(&format!("。{}", staging_notice(&path)));
                        }
                        detail
                    }
                    BatchStatus::Unchanged => {
                        unchanged += 1;
                        "名称未变".into()
                    }
                    BatchStatus::ExistingTarget => {
                        existing += 1;
                        "目标同名，未覆盖".into()
                    }
                    BatchStatus::Cancelled => {
                        cancelled += 1;
                        "已取消，此项未写入".into()
                    }
                    BatchStatus::Failed(error) => {
                        failed += 1;
                        error
                    }
                    BatchStatus::Uncertain(detail) => {
                        uncertain += 1;
                        detail
                    }
                    BatchStatus::NotStarted => {
                        not_started += 1;
                        "未开始".into()
                    }
                };
                format!(
                    "{}：{result}",
                    crate::trash_ui::display_path(name.as_os_str())
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut summary = format!(
            "批量{operation}：已{operation} {published}，同名跳过 {existing}，已取消 {cancelled}，失败 {failed}，未开始 {not_started}"
        );
        if uncertain != 0 {
            summary.push_str(&format!("，需核对 {uncertain}"));
        }
        if unchanged != 0 {
            summary.push_str(&format!("，名称未变 {unchanged}"));
        }
        if staging != 0 {
            summary.push_str(&format!("，暂存目录待核对 {staging}"));
        }
        summary.push('。');
        Self {
            destination: target.to_path_buf(),
            observed_destination: None,
            copies,
            moves,
            renames,
            restores,
            summary,
            details,
            has_publication: published != 0 || uncertain != 0,
        }
    }
}

pub(super) fn staging_notice(path: &Path) -> String {
    format!(
        "请核对目标侧暂存目录 {}。",
        crate::trash_ui::display_path(path.as_os_str())
    )
}

pub(super) const TITLE: &str = "JWM Files · 批量操作结果";

const PANEL_NAME: &str = "jwm-files-batch-result-window";

pub(super) fn show(
    window: &gtk::ApplicationWindow,
    report: &BatchCopyReport,
    open: &OpenDestination,
) {
    let Some(application) = window.application() else {
        return;
    };
    for previous in application.windows() {
        if previous.widget_name() == PANEL_NAME
            && previous.transient_for().as_ref() == Some(window.upcast_ref::<gtk::Window>())
        {
            previous.close();
        }
    }
    let panel = gtk::Window::builder()
        .application(&application)
        .transient_for(window)
        .destroy_with_parent(true)
        .title(TITLE)
        .default_width(620)
        .default_height(350)
        .build();
    let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
    column.set_margin_start(16);
    column.set_margin_end(16);
    column.set_margin_top(12);
    column.set_margin_bottom(12);
    let destination = gtk::Label::new(Some(&format!(
        "目标：{}",
        crate::trash_ui::display_path(report.destination.as_os_str())
    )));
    destination.set_widget_name("jwm-files-batch-target");
    destination.set_xalign(0.0);
    destination.set_wrap(true);
    destination.set_selectable(true);
    column.append(&destination);
    let summary = gtk::Label::new(Some(&report.summary));
    summary.set_xalign(0.0);
    summary.set_wrap(true);
    column.append(&summary);
    let details = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .build();
    details.set_widget_name("jwm-files-batch-report");
    details.buffer().set_text(&report.details);
    column.append(
        &gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&details)
            .build(),
    );
    let location_status = gtk::Label::new(None);
    location_status.set_widget_name("jwm-files-batch-location-status");
    location_status.set_xalign(0.0);
    location_status.set_wrap(true);
    location_status.set_visible(false);
    column.append(&location_status);
    let feedback: crate::navigation::LocationFeedback = {
        let (panel, status) = (panel.downgrade(), location_status.downgrade());
        Rc::new(move |result| {
            let Some(panel) = panel.upgrade().filter(|panel| panel.is_visible()) else {
                return;
            };
            match result {
                Ok(()) => panel.close(),
                Err(message) => {
                    if let Some(status) = status.upgrade() {
                        status.set_text(message);
                        status.set_visible(true);
                    }
                }
            }
        })
    };
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    if let Some(destination) = &report.observed_destination {
        let button = gtk::Button::with_label("打开目标文件夹");
        button.set_widget_name("jwm-files-batch-open-destination");
        let (destination_to_open, open_destination, panel_ref) =
            (destination.clone(), open.clone(), panel.downgrade());
        button.connect_clicked(move |_| {
            if let Some(panel) = panel_ref.upgrade().filter(|panel| panel.is_visible())
                && open_destination(Destination::Observed(destination_to_open.clone()))
            {
                panel.close();
            }
        });
        buttons.append(&button);
        for (entries, kind, label, name) in [
            (
                &report.copies,
                LocateKind::Copies,
                "定位副本",
                "jwm-files-batch-locate-copies",
            ),
            (
                &report.moves,
                LocateKind::Moves,
                "定位已移动项目",
                "jwm-files-batch-locate-moved",
            ),
            (
                &report.renames,
                LocateKind::Renames,
                "定位重命名结果",
                "jwm-files-batch-locate-renames",
            ),
            (
                &report.restores,
                LocateKind::Restores,
                "定位已恢复项目",
                "jwm-files-batch-locate-restored",
            ),
        ] {
            if entries.is_empty() {
                continue;
            }
            let locate = gtk::Button::with_label(label);
            locate.set_widget_name(name);
            let (directory, entries, open, panel, feedback, status) = (
                destination.clone(),
                entries.clone(),
                open.clone(),
                panel.downgrade(),
                feedback.clone(),
                location_status.downgrade(),
            );
            locate.connect_clicked(move |_| {
                if panel.upgrade().is_some_and(|panel| panel.is_mapped()) {
                    submit_location(&open, &directory, entries.clone(), kind, &feedback, &status);
                }
            });
            buttons.append(&locate);
        }
        let groups = [
            (&report.copies, LocateKind::Copies),
            (&report.moves, LocateKind::Moves),
            (&report.renames, LocateKind::Renames),
            (&report.restores, LocateKind::Restores),
        ];
        if groups.iter().any(|(entries, _)| entries.len() > 1) {
            let witnesses: Vec<_> = groups
                .into_iter()
                .flat_map(|(entries, kind)| entries.iter().cloned().map(move |entry| (kind, entry)))
                .collect();
            let button = gtk::MenuButton::builder().label("定位单项").build();
            button.set_widget_name("jwm-files-batch-locate-one");
            let popup = gtk::Popover::new();
            let list = gtk::ListBox::new();
            list.set_widget_name("jwm-files-batch-locate-one-list");
            list.set_selection_mode(gtk::SelectionMode::None);
            list.set_activate_on_single_click(true);
            for (_, entry) in &witnesses {
                let text = crate::trash_ui::display_path(entry.name.as_os_str());
                let label = gtk::Label::new(Some(&text));
                label.set_xalign(0.0);
                label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                label.set_max_width_chars(48);
                label.set_tooltip_text(Some(&crate::trash_ui::display_path(
                    destination.path.join(&entry.name).as_os_str(),
                )));
                label.set_margin_start(10);
                label.set_margin_end(10);
                label.set_margin_top(6);
                label.set_margin_bottom(6);
                list.append(&label);
            }
            let scroll = gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .min_content_width(260)
                .max_content_height(320)
                .propagate_natural_height(true)
                .child(&list)
                .build();
            popup.set_child(Some(&scroll));
            button.set_popover(Some(&popup));
            let (directory, open, panel, popup, feedback, status) = (
                destination.clone(),
                open.clone(),
                panel.downgrade(),
                popup.downgrade(),
                feedback.clone(),
                location_status.downgrade(),
            );
            list.connect_row_activated(move |list, row| {
                let (Some(panel), Some(popup)) = (panel.upgrade(), popup.upgrade()) else {
                    return;
                };
                if !panel.is_mapped()
                    || !popup.is_mapped()
                    || row.parent().as_ref() != Some(list.upcast_ref())
                {
                    return;
                }
                let Ok(index) = usize::try_from(row.index()) else {
                    return;
                };
                let Some((kind, entry)) = witnesses.get(index) else {
                    return;
                };
                popup.popdown();
                submit_location(
                    &open,
                    &directory,
                    vec![entry.clone()],
                    *kind,
                    &feedback,
                    &status,
                );
            });
            buttons.append(&button);
        }
    }
    let close = gtk::Button::with_label("关闭");
    let panel_ref = panel.downgrade();
    close.connect_clicked(move |_| {
        if let Some(panel) = panel_ref.upgrade() {
            panel.close();
        }
    });
    buttons.append(&close);
    column.append(&buttons);
    panel.set_child(Some(&column));
    panel.set_widget_name(PANEL_NAME);
    panel.present();
}

fn submit_location(
    open: &OpenDestination,
    directory: &ObservedDirectory,
    entries: Vec<PublishedEntry>,
    kind: LocateKind,
    feedback: &crate::navigation::LocationFeedback,
    status: &gtk4::glib::WeakRef<gtk::Label>,
) {
    if let Some(status) = status.upgrade() {
        status.set_text("");
        status.set_visible(false);
    }
    let accepted = open(Destination::ObservedOutputs {
        directory: directory.clone(),
        entries,
        kind,
        feedback: Some(feedback.clone()),
    });
    if !accepted
        && let Some(status) = status.upgrade()
        && status.text().is_empty()
    {
        status.set_text("当前无法定位，请稍后重试。");
        status.set_visible(true);
    }
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    status: &gtk::Label,
    open: OpenDestination,
) {
    let action = gio::SimpleAction::new("batch-copy-result", None);
    let (window_ref, status_ref) = (window.downgrade(), status.downgrade());
    let state_ref = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        let (Some(window), Some(state), Some(status)) = (
            window_ref.upgrade(),
            state_ref.upgrade(),
            status_ref.upgrade(),
        ) else {
            return;
        };
        let report = {
            let state = state.borrow();
            if state.dialog_open {
                return;
            }
            state.last_copy_batch.clone()
        };
        let Some(report) = report else {
            notice(&status, "当前窗口没有可查看的批量操作结果。");
            return;
        };
        show(&window, &report, &open);
    });
    window.add_action(&action);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::{CopyReceipt, FileIdentity, FileKind};
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn sibling_results_keep_source_and_exact_target_with_staging_notice() {
        let source = OsString::from_vec(b"source-\x80\n".to_vec());
        let chosen = OsString::from_vec(b"source-\x80\n (copy 2)".to_vec());
        let residue = PathBuf::from(OsString::from_vec(b"/target/stage-\x81".to_vec()));
        let report = BatchCopyReport::from_operations(
            Path::new("/target"),
            "创建副本",
            [
                (
                    source,
                    BatchStatus::PublishedAsSibling {
                        copy: PublishedEntry {
                            name: chosen.clone(),
                            identity: FileIdentity {
                                device: 1,
                                inode: 2,
                            },
                            kind: FileKind::Regular,
                        },
                        staging_remains: Some(residue),
                    },
                ),
                (
                    r"literal-\x80".into(),
                    BatchStatus::PublishedAsSibling {
                        copy: PublishedEntry {
                            name: r"literal-\x80 (copy)".into(),
                            identity: FileIdentity {
                                device: 1,
                                inode: 3,
                            },
                            kind: FileKind::Symlink,
                        },
                        staging_remains: None,
                    },
                ),
                ("cancel".into(), BatchStatus::Cancelled),
                ("later".into(), BatchStatus::NotStarted),
            ],
        );
        assert!(report.has_publication);
        assert_eq!(report.copies.len(), 2);
        assert_eq!(report.copies[0].name, chosen);
        assert_eq!(
            report.copies[0].identity,
            FileIdentity {
                device: 1,
                inode: 2
            }
        );
        assert_eq!(report.copies[1].kind, FileKind::Symlink);
        assert_eq!(
            report.summary,
            "批量创建副本：已创建副本 2，同名跳过 0，已取消 1，失败 0，未开始 1，暂存目录待核对 1。"
        );
        let lines: Vec<_> = report.details.lines().collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            r"source-\x80\n：已创建副本 → /target/source-\x80\n (copy 2)。请核对目标侧暂存目录 /target/stage-\x81。"
        );
        assert_eq!(
            lines[1],
            r"literal-\\x80：已创建副本 → /target/literal-\\x80 (copy)"
        );
    }

    #[test]
    fn mixed_result_reports_cancel_without_negating_published_items() {
        let report = BatchCopyReport::from_items(
            Path::new("/fixture"),
            vec![
                (
                    "文档".into(),
                    CopyBatchItem::Published(CopyReceipt {
                        bytes: 5,
                        identity: FileIdentity {
                            device: 2,
                            inode: 4,
                        },
                    }),
                ),
                ("同名".into(), CopyBatchItem::ExistingTarget),
                (
                    OsString::from_vec(b"raw%\x80".to_vec()),
                    CopyBatchItem::CancelledBeforePublication,
                ),
                ("第四项".into(), CopyBatchItem::NotStarted),
            ],
        );
        assert!(report.has_publication);
        assert_eq!(report.copies.len(), 1);
        assert_eq!(report.copies[0].name, "文档");
        assert_eq!(
            report.copies[0].identity,
            FileIdentity {
                device: 2,
                inode: 4
            }
        );
        assert_eq!(report.copies[0].kind, FileKind::Regular);
        assert_eq!(
            report.summary,
            "批量复制：已复制 1，同名跳过 1，已取消 1，失败 0，未开始 1。"
        );
        let lines = report.details.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "文档：已复制");
        assert_eq!(lines[1], "同名：目标同名，未覆盖");
        assert_eq!(lines[2], "raw%\\x80：已取消，此项未写入");
        assert_eq!(lines[3], "第四项：未开始");
    }

    #[test]
    fn ordinary_copy_witnesses_keep_existing_text_and_native_destination_names() {
        let name = OsString::from_vec(b"folder-\x80".to_vec());
        let staging = PathBuf::from("/target/staging");
        let report = BatchCopyReport::from_operations(
            Path::new("/target"),
            "复制",
            [
                (
                    "/source/folder".into(),
                    BatchStatus::PublishedCopy {
                        copy: PublishedEntry {
                            name: name.clone(),
                            identity: FileIdentity {
                                device: 5,
                                inode: 7,
                            },
                            kind: FileKind::Directory,
                        },
                        staging_remains: Some(staging),
                    },
                ),
                (
                    "link".into(),
                    BatchStatus::PublishedCopy {
                        copy: PublishedEntry {
                            name: "link".into(),
                            identity: FileIdentity {
                                device: 5,
                                inode: 8,
                            },
                            kind: FileKind::Symlink,
                        },
                        staging_remains: None,
                    },
                ),
                ("old".into(), BatchStatus::Published),
            ],
        );
        assert_eq!(report.copies.len(), 2);
        assert_eq!(report.copies[0].name, name);
        assert_eq!(
            report.copies[0].identity,
            FileIdentity {
                device: 5,
                inode: 7
            }
        );
        assert_eq!(report.copies[0].kind, FileKind::Directory);
        assert_eq!(report.copies[1].kind, FileKind::Symlink);
        assert_eq!(
            report.details,
            "/source/folder：已复制。请核对目标侧暂存目录 /target/staging。\nlink：已复制\nold：已复制"
        );
        assert_eq!(
            report.summary,
            "批量复制：已复制 3，同名跳过 0，已取消 0，失败 0，未开始 0，暂存目录待核对 1。"
        );
    }

    #[test]
    fn verified_moves_keep_their_own_witnesses_without_promoting_uncertain_results() {
        let name = OsString::from_vec(b"moved-\x80".to_vec());
        let report = BatchCopyReport::from_operations(
            Path::new("/target"),
            "移动",
            [
                (
                    "source".into(),
                    BatchStatus::PublishedMove {
                        entry: PublishedEntry {
                            name: name.clone(),
                            identity: FileIdentity {
                                device: 9,
                                inode: 10,
                            },
                            kind: FileKind::Directory,
                        },
                        staging_remains: Some("/target/staging".into()),
                    },
                ),
                (
                    "uncertain".into(),
                    BatchStatus::Uncertain("请检查两处。".into()),
                ),
                ("legacy".into(), BatchStatus::Published),
                ("conflict".into(), BatchStatus::ExistingTarget),
                ("later".into(), BatchStatus::NotStarted),
            ],
        );
        assert!(report.copies.is_empty());
        assert_eq!(report.moves.len(), 1);
        assert_eq!(report.moves[0].name, name);
        assert_eq!(
            report.moves[0].identity,
            FileIdentity {
                device: 9,
                inode: 10
            }
        );
        assert_eq!(report.moves[0].kind, FileKind::Directory);
        assert_eq!(
            report.details,
            "source：已移动。请核对目标侧暂存目录 /target/staging。\nuncertain：请检查两处。\nlegacy：已移动\nconflict：目标同名，未覆盖\nlater：未开始"
        );
        assert_eq!(
            report.summary,
            "批量移动：已移动 2，同名跳过 1，已取消 0，失败 0，未开始 1，需核对 1，暂存目录待核对 1。"
        );
    }

    #[test]
    fn rename_results_keep_exact_output_witnesses_and_exclude_unverified_names() {
        for operation in ["重命名", "撤销重命名"] {
            let output = OsString::from_vec(b"renamed-\x80".to_vec());
            let report = BatchCopyReport::from_operations(
                Path::new("/target"),
                operation,
                [
                    (
                        "original".into(),
                        BatchStatus::PublishedRename {
                            entry: PublishedEntry {
                                name: output.clone(),
                                identity: FileIdentity {
                                    device: 3,
                                    inode: 6,
                                },
                                kind: FileKind::Symlink,
                            },
                        },
                    ),
                    ("unchanged".into(), BatchStatus::Unchanged),
                    (
                        "uncertain".into(),
                        BatchStatus::Uncertain("请核对当前名称。".into()),
                    ),
                    ("conflict".into(), BatchStatus::ExistingTarget),
                ],
            );
            assert!(report.copies.is_empty());
            assert!(report.moves.is_empty());
            assert_eq!(report.renames.len(), 1);
            assert_eq!(report.renames[0].name, output);
            assert_eq!(
                report.renames[0].identity,
                FileIdentity {
                    device: 3,
                    inode: 6
                }
            );
            assert_eq!(report.renames[0].kind, FileKind::Symlink);
            assert_eq!(
                report.details,
                format!(
                    "original：已{operation}\nunchanged：名称未变\nuncertain：请核对当前名称。\nconflict：目标同名，未覆盖"
                )
            );
            assert_eq!(
                report.summary,
                format!(
                    "批量{operation}：已{operation} 1，同名跳过 1，已取消 0，失败 0，未开始 0，需核对 1，名称未变 1。"
                )
            );
        }
    }

    #[test]
    fn restored_results_locate_only_verified_originals_and_preserve_report_text() {
        let name = OsString::from_vec(b"restored-\x80".to_vec());
        let report = BatchCopyReport::from_operations(
            Path::new("/original"),
            "恢复原件",
            [
                (
                    name.clone(),
                    BatchStatus::PublishedRestore {
                        entry: PublishedEntry {
                            name: name.clone(),
                            identity: FileIdentity {
                                device: 4,
                                inode: 8,
                            },
                            kind: FileKind::Directory,
                        },
                    },
                ),
                ("conflict".into(), BatchStatus::ExistingTarget),
                (
                    "uncertain".into(),
                    BatchStatus::Uncertain("请核对回收站记录。".into()),
                ),
                ("later".into(), BatchStatus::NotStarted),
            ],
        );
        assert!(report.copies.is_empty());
        assert!(report.moves.is_empty());
        assert!(report.renames.is_empty());
        assert_eq!(report.restores.len(), 1);
        assert_eq!(report.restores[0].name, name);
        assert_eq!(
            report.restores[0].identity,
            FileIdentity {
                device: 4,
                inode: 8
            }
        );
        assert_eq!(report.restores[0].kind, FileKind::Directory);
        assert_eq!(
            report.details,
            "restored-\\x80：已恢复原件\nconflict：目标同名，未覆盖\nuncertain：请核对回收站记录。\nlater：未开始"
        );
        assert_eq!(
            report.summary,
            "批量恢复原件：已恢复原件 1，同名跳过 1，已取消 0，失败 0，未开始 1，需核对 1。"
        );
    }

    #[test]
    fn staging_notice_counts_verified_publication_and_preserves_native_route() {
        let path = PathBuf::from(OsString::from_vec(b"/target/stage-\x80\n".to_vec()));
        let report = BatchCopyReport::from_operations(
            Path::new("/target"),
            "移动",
            [
                (
                    "folder".into(),
                    BatchStatus::PublishedWithStaging(path.clone()),
                ),
                ("later".into(), BatchStatus::Published),
                (
                    "review".into(),
                    BatchStatus::Uncertain("源清理待核对。".into()),
                ),
            ],
        );
        assert!(report.has_publication);
        assert!(
            report.copies.is_empty(),
            "legacy move results are not copied outputs"
        );
        assert!(
            report.moves.is_empty(),
            "unwitnessed moves cannot be located"
        );
        assert_eq!(
            report.summary,
            "批量移动：已移动 2，同名跳过 0，已取消 0，失败 0，未开始 0，需核对 1，暂存目录待核对 1。"
        );
        assert_eq!(
            staging_notice(&path),
            r"请核对目标侧暂存目录 /target/stage-\x80\n。"
        );
        let lines = report.details.lines().collect::<Vec<_>>();
        assert_eq!(
            lines.len(),
            3,
            "native control bytes stay inside one report row"
        );
        assert_eq!(
            lines[0],
            r"folder：已移动。请核对目标侧暂存目录 /target/stage-\x80\n。"
        );
        assert_eq!(lines[1], "later：已移动");
        assert_eq!(lines[2], "review：源清理待核对。");
    }
}
