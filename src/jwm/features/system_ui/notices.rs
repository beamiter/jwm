//! Presentation state for notification history. The history remains in
//! delivery order. Only this panel groups or collapses its borrowed records.

use super::{ListKind, ListRow, RowData, SystemUiState};
use crate::backend::compositor_common::system_ui_panel::notices::{
    Metrics, NoticeBoard, NoticeDetail, NoticeRow, QuietBar, QuietHeader,
};
use crate::jwm::features::notifications::{self, NotificationCenter, NotificationRecord};
use std::sync::Arc;

/// The query inside a sender is independent. Keep the opening selection
/// and action identity, never a stale copy of the history itself.
#[derive(Clone, Debug)]
pub struct NoticeScope {
    pub(super) app: String,
    query: Option<String>,
    id: u32,
    actions: Vec<notifications::NotificationAction>,
    cursor: usize,
    expanded: Option<(u32, String)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoticeView {
    pub(super) capacity: Option<usize>,
    pub(super) grouped: bool,
    pub(super) expanded: Option<u32>,
    pub(super) confirm: Option<u32>,
    // A repaint must not display an age outside the filter's interval.
    pub(super) age_snapshot_ms: Option<u64>,
}

impl ListKind {
    pub(super) fn notices(self) -> Option<NoticeView> {
        match self {
            Self::Notifications(v) | Self::NotificationSearch(v) => Some(v),
            _ => None,
        }
    }

    pub(super) fn notice_cards(self) -> bool {
        self.notices().is_some_and(|view| view.capacity.is_some())
    }
}

impl NoticeView {
    pub(super) fn records<'a>(
        &self,
        center: &'a NotificationCenter,
        search: bool,
        keep: Option<u32>,
    ) -> Vec<&'a NotificationRecord> {
        if !self.grouped || search {
            return center.recent().collect();
        }
        center.grouped_recent(self.expanded, keep)
    }
}

impl SystemUiState {
    pub(super) fn notice_view(&self) -> Option<NoticeView> {
        self.list_panel()?.0.notices()
    }

    fn notice_view_mut(&mut self) -> Option<&mut NoticeView> {
        match self {
            Self::ListPanel {
                kind: ListKind::Notifications(view) | ListKind::NotificationSearch(view),
                ..
            } => Some(view),
            _ => None,
        }
    }

    pub(super) fn notice_scope(&self) -> Option<&Arc<NoticeScope>> {
        match self {
            Self::ListPanel { notice_scope, .. } => notice_scope.as_ref(),
            _ => None,
        }
    }

    pub(crate) fn notice_scope_app(&self) -> Option<&str> {
        self.notice_scope().map(|scope| scope.app.as_str())
    }

    pub(crate) fn notice_scope_title(&self) -> Option<String> {
        Some(format!(
            "{}  ·  {}",
            self.notice_scope_app()?,
            self.list_panel()?.1.len()
        ))
    }

    pub(crate) fn notice_sender_target(&self) -> Option<u32> {
        if self.notice_scope().is_some() || self.notice_clear_pending().is_some() {
            return None;
        }
        match &self.selected_notification_row()?.data {
            RowData::Notification {
                id,
                sender: Some(_),
                ..
            } => Some(*id),
            _ => None,
        }
    }

    pub(crate) fn notification_copy_text(&self, center: &NotificationCenter) -> Option<String> {
        if self.notice_clear_pending().is_some() {
            return None;
        }
        let RowData::Notification {
            id,
            sender,
            actions,
            ..
        } = &self.selected_notification_row()?.data
        else {
            return None;
        };
        let record = center.get(*id)?;
        if sender
            .as_ref()
            .is_some_and(|sender| sender.sender_name() != record.app)
            || self.notice_scope_app().is_some_and(|app| app != record.app)
        {
            return None;
        }
        let query = super::lowercase_key(self.search_query().unwrap_or(""));
        let now = self
            .notice_view()?
            .age_snapshot_ms
            .unwrap_or_else(notifications::now_unix_ms);
        let filter = notifications::NotificationSearch::parse(&query, now)?;
        if filter.visible_actions(record).as_ref() != Some(actions) {
            return None;
        }
        record.copy_text()
    }

    pub(crate) fn set_notification_message(&mut self, text: &str) {
        if self.is_notification_center()
            && let Self::ListPanel { message, .. } = self
        {
            message.clear();
            message.push_str(text);
        }
    }

    pub(crate) fn enter_notice_scope(&mut self, center: &NotificationCenter, id: u32) {
        if self.notice_sender_target() != Some(id) {
            return;
        }
        let Some(ListRow {
            data:
                RowData::Notification {
                    sender: Some(sender),
                    actions,
                    cursor,
                    ..
                },
            ..
        }) = self.selected_notification_row()
        else {
            return;
        };
        // A press that outlives a sender replacement must be inert.
        if center.get(id).is_none_or(|r| r.app != sender.sender_name()) {
            return;
        }
        let Some(mut view) = self.notice_view() else {
            return;
        };
        let scope = NoticeScope {
            app: sender.sender_name().to_owned(),
            query: self.search_query().map(str::to_owned),
            id,
            actions: actions.clone(),
            cursor: *cursor,
            expanded: view
                .expanded
                .take()
                .and_then(|i| center.get(i).map(|r| (i, r.app.clone()))),
        };
        let mut next = Self::build_notices(
            center,
            notifications::now_unix_ms(),
            Some(String::new()),
            view,
            Some(id),
            Some(Arc::new(scope)),
        );
        next.restore_visible_action(id, actions, *cursor);
        if let (Some((_, history)), Some((_, inner))) = (self.query_editor(), next.query_editor()) {
            *inner = history.begin_nested_search();
        }
        *self = next;
    }

    pub(super) fn leave_notice_scope(&mut self, center: &NotificationCenter) -> bool {
        let (Some(scope), Some(mut view)) = (self.notice_scope(), self.notice_view()) else {
            return false;
        };
        view.expanded = scope
            .expanded
            .as_ref()
            .and_then(|(id, app)| center.get(*id).filter(|r| r.app == *app).map(|_| *id));
        let original = center.get(scope.id).filter(|r| r.app == scope.app);
        let mut next = Self::build_notices(
            center,
            notifications::now_unix_ms(),
            scope.query.clone(),
            view,
            original.map(|r| r.id),
            None,
        );
        // Don't arm a neighbour if the old selection left the history or
        // was changed so that it no longer satisfies the original query.
        if let Self::ListPanel { rows, selected, .. } = &mut next {
            *selected = rows.len().max(1);
        }
        if original.is_some() {
            next.restore_visible_action(scope.id, &scope.actions, scope.cursor);
        }
        if let (Some((_, history)), Some((_, outer))) = (self.query_editor(), next.query_editor()) {
            *outer = history.resume_outer_search();
        }
        *self = next;
        true
    }

    pub(crate) fn prepare_quiet_bar(
        &self,
        parts: &mut super::OverlayParts,
        width: f32,
        font: f32,
        enabled: bool,
        until: Option<u64>,
    ) -> Option<Box<QuietHeader>> {
        if !self.is_notification_center() || self.notice_clear_pending().is_some() {
            return None;
        }
        if enabled && until.is_none() {
            parts.title = format!("DND on  ·  {}", parts.title);
            return None;
        }
        let mut status = until
            .and_then(notifications::quiet_label)
            .unwrap_or_else(|| "Quiet".into());
        if !self.searching_notifications() {
            let command = if until.is_some() {
                "Q  end quiet"
            } else if self.notice_view()?.capacity.is_none() && width < 22. * font {
                // Leave space for the sender shortcut in the compact list.
                "F1–F3  quiet"
            } else {
                "F1–F3  quiet 15m / 30m / 1h"
            };
            parts.hint = format!("{command}    {}", parts.hint);
            if let Some(bar) = QuietBar::new(width, font, until) {
                if bar.label_width < 8.5 * font {
                    status = status.replace("Quiet until", "Until");
                }
                return Some(Box::new(QuietHeader { bar, status }));
            }
        }
        if until.is_some() {
            parts.title = format!("{status}  ·  {}", parts.title);
        }
        None
    }

    pub(crate) fn notifications_grouped(&self) -> bool {
        matches!(self, Self::ListPanel { kind: ListKind::Notifications(v), .. } if v.grouped)
    }

    pub(crate) fn notice_clear_pending(&self) -> Option<u32> {
        self.notice_view()?.confirm
    }

    pub(crate) fn cancel_notice_clear(&mut self) -> bool {
        self.notice_view_mut()
            .and_then(|v| v.confirm.take())
            .is_some()
    }

    pub(crate) fn selected_notice_group(
        &self,
        center: &NotificationCenter,
    ) -> Option<(u32, usize)> {
        if self.searching_notifications() {
            return None;
        }
        let RowData::Notification {
            id,
            sender: Some(sender),
            ..
        } = &self.selected_notification_row()?.data
        else {
            return None;
        };
        let app = sender.sender_name();
        if center.get(*id)?.app != app {
            return None;
        }
        let count = center.recent().filter(|r| r.app == app).count();
        (count > 1).then_some((*id, count))
    }

    pub(crate) fn request_notice_clear(&mut self, center: &NotificationCenter, id: u32) {
        if let Some((selected, _)) = self.selected_notice_group(center)
            && selected == id
            && let Some(view) = self.notice_view_mut()
            && view.capacity.is_some()
        {
            view.confirm = Some(id);
        }
    }

    pub(crate) fn toggle_notice_groups(
        &mut self,
        center: &NotificationCenter,
        expand: Option<u32>,
    ) {
        if self.searching_notifications() {
            return;
        }
        let Some(view) = self.notice_view() else {
            return;
        };
        if view.capacity.is_none() || view.confirm.is_some() {
            return;
        }
        let mut open = None;
        if let Some(id) = expand {
            if self
                .selected_notice_group(center)
                .is_none_or(|(selected, _)| selected != id)
            {
                return;
            }
            let Some(record) = center.get(id) else {
                return;
            };
            if !view
                .expanded
                .and_then(|id| center.get(id))
                .is_some_and(|r| r.app == record.app)
            {
                open = Some(id);
            }
        }
        if let Some(view) = self.notice_view_mut() {
            view.grouped = expand.is_some() || !view.grouped;
            view.expanded = open;
        }
        self.resume_keyboard_viewport();
        self.rebuild_notification_rows(center, notifications::now_unix_ms(), false);
    }

    /// The disclosure arrow only selects a card. It never invokes the
    /// application's default action or closes an action-less record.
    pub(crate) fn read_notice(&mut self, id: u32) {
        if let Self::ListPanel { rows, selected, .. } = self
            && let Some(index) = rows.iter().position(
                |r| matches!(r.data, RowData::Notification { id: other, .. } if id == other),
            )
        {
            *selected = index;
            self.resume_keyboard_viewport();
        }
    }

    pub(crate) fn prepare_notices(
        &mut self,
        center: &NotificationCenter,
        viewport: [f32; 2],
        font: f32,
    ) -> Option<NoticeBoard> {
        let view = self.notice_view()?;
        let searching = self.searching_notifications();
        let Some(metrics) = Metrics::new(viewport, font, searching, self.list_panel()?.1.len())
        else {
            if let Some(v) = self.notice_view_mut() {
                if searching {
                    // The query bar alone may have forced the compact layout.
                    // The full list still has room for groups after Escape.
                    v.capacity = None;
                } else {
                    *v = NoticeView::default();
                }
            }
            if view.grouped && !searching {
                self.rebuild_notification_rows(center, notifications::now_unix_ms(), false);
            }
            return None;
        };
        if view.capacity != Some(metrics.capacity) {
            if let Some(v) = self.notice_view_mut() {
                v.capacity = Some(metrics.capacity);
            }
            self.resume_keyboard_viewport();
        }
        let Self::ListPanel {
            rows,
            selected,
            message,
            ..
        } = &*self
        else {
            return None;
        };
        if rows.is_empty() {
            return None;
        }
        let slice = self.pointer_list_slice()?;
        let now = view
            .age_snapshot_ms
            .unwrap_or_else(notifications::now_unix_ms);
        let grouped = view.grouped && !searching;
        let expanded = view
            .expanded
            .and_then(|id| center.get(id))
            .filter(|_| grouped);
        let make_row = |row: &ListRow| {
            let RowData::Notification { id, sender, .. } = &row.data else {
                return None;
            };
            let r = center.get(*id)?;
            let count =
                if grouped && sender.is_some() && expanded.is_none_or(|item| item.app != r.app) {
                    center.recent().filter(|other| other.app == r.app).count()
                } else {
                    1
                };
            Some(NoticeRow {
                id: *id,
                app: if r.app.is_empty() {
                    "Notification".into()
                } else {
                    r.app.clone()
                },
                title: if r.summary.is_empty() {
                    r.body.clone()
                } else {
                    r.summary.clone()
                },
                urgency: r.urgency,
                suppressed: r.suppressed,
                age: notifications::format_age(now, r.posted_unix_ms),
                count,
            })
        };
        let current = rows.get(*selected).and_then(|selected| {
            let RowData::Notification {
                id,
                sender,
                actions,
                cursor,
            } = &selected.data
            else {
                return None;
            };
            let r = center.get(*id)?;
            // The list borrows a body-only message for its headline. Keep
            // the reading pane's entire body budget for that message.
            let mut row = make_row(selected)?;
            row.title.clone_from(&r.summary);
            Some(NoticeDetail {
                row,
                body: r.body.clone(),
                actions: actions.iter().map(|a| a.label.clone()).collect(),
                cursor: *cursor,
                group_size: self
                    .selected_notice_group(center)
                    .map_or(usize::from(sender.is_some()), |(_, n)| n),
                expanded: expanded.is_some_and(|other| other.app == r.app),
                quiet: sender.as_ref().and_then(|sender| sender.quiet_label()),
            })
        });
        let visible = rows[slice.first..slice.first + slice.rendered]
            .iter()
            .map(make_row)
            .collect::<Option<Vec<_>>>()?;
        let confirming = current
            .as_ref()
            .is_some_and(|d| view.confirm == Some(d.row.id));
        let message = if let Some(d) = current.as_ref().filter(|_| confirming) {
            format!(
                "Remove all {} notifications from {}?",
                d.group_size, d.row.app
            )
        } else {
            message.clone()
        };
        // Count matching messages before grouping, even if the selected
        // representative of a stack is a newer, routine notification.
        let (mut urgent, mut actionable) = (0, 0);
        for record in center.recent() {
            urgent += usize::from(record.urgency == 2);
            actionable += usize::from(!record.actions.is_empty());
        }
        Some(NoticeBoard {
            metrics,
            rows: visible,
            current,
            grouped,
            searching,
            scoped: self.notice_scope().is_some(),
            confirming,
            urgent,
            actionable,
            message,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::notifications::{NotificationAction, NotificationRequest};
    use crate::jwm::features::system_ui::NotificationEdit;

    fn post(center: &mut NotificationCenter, app: &str, id: u32) -> u32 {
        center.push(
            &NotificationRequest {
                app: app.into(),
                summary: "Build done".into(),
                body: "Review the result".into(),
                replaces_id: id,
                actions: (0..6)
                    .map(|i| NotificationAction {
                        key: i.to_string(),
                        label: format!("Choice {i}"),
                    })
                    .collect(),
                ..Default::default()
            },
            1000,
            false,
        )
    }

    #[test]
    fn age_filter_cards_and_details_share_the_snapshot_until_refresh() {
        let mut center = NotificationCenter::new();
        post(&mut center, "Build", 0);
        post(&mut center, "Test", 0);
        let mut panel = SystemUiState::notification_rows(&center, 60_999, Some("age:<2m".into()));
        let check = |panel: &mut SystemUiState, age: &str| {
            let board = panel.prepare_notices(&center, [1280., 800.], 18.).unwrap();
            assert_eq!(board.rows.len(), 2);
            assert!(board.rows.iter().all(|row| row.age == age));
            assert_eq!(board.current.unwrap().row.age, age);
        };
        check(&mut panel, "now");
        panel.move_selection(1);
        assert!(panel.prepare_notices(&center, [480., 360.], 18.).is_none());
        check(&mut panel, "now");
        panel.refresh_notification_center(&center, 61_000);
        check(&mut panel, "1m");
        panel.refresh_notification_center(&center, 121_000);
        assert_eq!(panel.selected_notification(), None);
        panel.edit_notification_query(&center, NotificationEdit::Clear);
        assert_eq!(panel.notice_view().unwrap().age_snapshot_ms, None);
    }

    #[test]
    fn notification_action_queries_match_one_visible_label_and_preserve_original_keys() {
        let mut center = NotificationCenter::new();
        let item = NotificationRequest {
            app: "Build service".into(),
            summary: "Release".into(),
            body: "项目 A".into(),
            urgency: 2,
            actions: notifications::parse_action_args(&serde_json::json!({
                "actions": ["default", "Open logs", "opaque", "Retry Café", "test", "Retry tests"]
            })),
            ..Default::default()
        };
        let id = center.push(&item, 1000, false);
        let query = |text: &str| SystemUiState::notification_rows(&center, 2000, Some(text.into()));
        for filter in [
            r#"app:build action:"retry café" -is:muted,low"#,
            "正文：项目 操作：“Retry Cafe\u{301}” 状态：普通、紧急 有：正文",
            "has:body,actions is:muted,critical action:retry action:café",
        ] {
            let mut panel = query(filter);
            assert_eq!(
                panel.selected_notification(),
                Some((id, Some("opaque".into()))),
                "{filter}"
            );
            assert_eq!(panel.notification_action_at(0), Some((id, "opaque".into())));
            assert_eq!(panel.notification_action_at(1), None);
            assert!(!panel.hover_notification_action(1));
            let board = panel.prepare_notices(&center, [1280., 800.], 18.).unwrap();
            assert_eq!(board.current.unwrap().actions, ["Retry Café"]);
            assert!(panel.prepare_notices(&center, [480., 360.], 18.).is_none());
            let strip = panel.selected_action_strip().unwrap();
            assert!(strip.contains("Retry Café") && !strip.contains("Open logs"));
        }
        for filter in [
            "action:opaque",
            "opaque",
            "retry",
            "action:open action:retry",
            "action:retry -action:logs",
            "操作：重试",
            "-操作：",
            "action:",
            "-is:muted,unknown",
            "is:critical,",
            "－状态：普通、",
            "-has:actions,,body",
            "is:low,normal",
            "has:unknown",
            "-has:body",
            "is:critical is:normal",
        ] {
            assert_eq!(query(filter).selected_notification(), None, "{filter}");
        }
        assert_eq!(
            query("-action:other").notification_action_at(2),
            Some((id, "test".into()))
        );
        assert_eq!(center.get(id).unwrap().actions.len(), 3);
    }

    #[test]
    fn matching_buttons_keep_their_key_across_search_scope_and_live_reordering() {
        let mut center = NotificationCenter::new();
        let mut item = NotificationRequest {
            app: "Mail".into(),
            summary: "Inbox".into(),
            actions: notifications::parse_action_args(&serde_json::json!({
                "actions": ["default", "Open", "soon", "稍后回复", "all", "回复全部"]
            })),
            ..Default::default()
        };
        let other = center.push(&item, 1000, false);
        let id = center.push(&item, 2000, false);
        let mut panel = SystemUiState::notification_center(&center, 2000);
        panel.edit_notification_query(&center, NotificationEdit::Search("操作：回复"));
        assert_eq!(
            panel.selected_notification(),
            Some((id, Some("soon".into())))
        );
        panel.move_notification_action(1);
        assert_eq!(
            panel.selected_notification(),
            Some((id, Some("all".into())))
        );
        panel.enter_notice_scope(&center, id);
        assert_eq!(panel.selected_notification_cursor(), Some((id, 2)));
        panel.edit_notification_query(&center, NotificationEdit::Cancel);
        assert_eq!(panel.selected_notification_cursor(), Some((id, 1)));
        item.replaces_id = id;
        item.actions.swap(1, 2);
        center.push(&item, 3000, false);
        panel.refresh_notification_center(&center, 3000);
        assert_eq!(panel.selected_notification_cursor(), Some((id, 0)));
        assert_eq!(
            panel.selected_notification(),
            Some((id, Some("all".into())))
        );
        item.actions.truncate(1);
        center.push(&item, 4000, false);
        panel.refresh_notification_center(&center, 4000);
        assert_eq!(panel.selected_notification(), None);
        assert_eq!(panel.notification_action_at(0), None);
        panel.move_selection(1);
        assert_eq!(panel.selected_notification_cursor(), Some((other, 0)));
    }

    #[test]
    fn negative_button_queries_keep_actionless_messages_but_positive_ones_never_do() {
        let mut center = NotificationCenter::new();
        let id = center.push(&NotificationRequest::default(), 1000, true);
        for (text, expected) in [
            ("action:retry", None),
            (
                "-action:retry -has:body,actions is:critical,muted",
                Some((id, None)),
            ),
            ("action:retry -action:logs", None),
        ] {
            let panel = SystemUiState::notification_rows(&center, 2000, Some(text.into()));
            assert_eq!(panel.selected_notification(), expected, "{text}");
        }
    }

    #[test]
    fn body_only_card_uses_the_body_region_in_the_reading_pane() {
        let mut center = NotificationCenter::new();
        let body = "单独的正文".repeat(18);
        center.push(
            &NotificationRequest {
                app: "Messages".into(),
                body: body.clone(),
                ..Default::default()
            },
            1000,
            false,
        );
        let mut panel = SystemUiState::notification_center(&center, 2000);
        let board = panel.prepare_notices(&center, [1280., 800.], 18.).unwrap();
        assert_eq!(board.rows[0].title, body);
        let reading = board.current.unwrap();
        assert!(reading.row.title.is_empty());
        assert_eq!(reading.body, body);
    }

    #[test]
    fn group_and_expand_keep_selected_id_and_action_through_live_arrivals() {
        let mut center = NotificationCenter::new();
        let old = post(&mut center, "Mail", 0);
        post(&mut center, "Chat", 0);
        let newest = post(&mut center, "Mail", 0);
        let mut panel = SystemUiState::notification_center(&center, 2000);
        let view = |panel: &mut SystemUiState, history: &NotificationCenter| {
            panel.prepare_notices(history, [1280., 800.], 18.).unwrap()
        };
        assert_eq!(view(&mut panel, &center).rows.len(), 3);
        panel.move_notification_action(2);
        panel.toggle_notice_groups(&center, None);
        let grouped = view(&mut panel, &center);
        assert_eq!(grouped.rows.len(), 2);
        assert_eq!(grouped.rows[0].count, 2);
        assert_eq!(panel.selected_notification_cursor(), Some((newest, 2)));
        panel.toggle_notice_groups(&center, Some(newest));
        let expanded = view(&mut panel, &center);
        assert_eq!(expanded.rows[1].id, old);
        assert!(expanded.current.unwrap().expanded);
        panel.edit_notification_query(&center, NotificationEdit::Search("is:critical "));
        assert!(panel.selected_notification().is_none());
        panel.edit_notification_query(&center, NotificationEdit::Cancel);
        assert!(view(&mut panel, &center).current.unwrap().expanded);
        panel.read_notice(old);
        panel.toggle_notice_groups(&center, Some(old));
        post(&mut center, "Mail", 0);
        panel.refresh_notification_center(&center, 3000);
        let grouped = view(&mut panel, &center);
        assert_eq!(grouped.rows[0].id, old);
        assert_eq!(grouped.rows[0].count, 3);
        assert_eq!(panel.selected_notification_cursor().unwrap().0, old);
        assert_eq!(center.len(), 4);
        assert!(panel.prepare_notices(&center, [500., 420.], 18.).is_none());
        assert!(!panel.notifications_grouped());
        assert_eq!(
            panel.overlay_parts().scroll.unwrap().total,
            5,
            "four notices and the compact action strip"
        );
    }

    #[test]
    fn sender_scope_uses_exact_names_and_restores_search_group_and_action() {
        use crate::backend::api::NoticeButton;
        let mut center = NotificationCenter::new();
        let older = post(&mut center, "Work Mail", 0);
        post(&mut center, "Work Mail Pro", 0);
        post(&mut center, "work mail", 0);
        let id = post(&mut center, "Work Mail", 0);
        let mut panel = SystemUiState::notification_center(&center, 2000);
        panel.prepare_notices(&center, [1280., 800.], 18.).unwrap();
        panel.toggle_notice_groups(&center, Some(id));
        panel.edit_notification_query(&center, NotificationEdit::Search("app:mail "));
        panel.move_notification_action(1);
        panel.enter_notice_scope(&center, id);
        assert_eq!(panel.search_query(), Some(""));
        let board = panel.prepare_notices(&center, [1280., 800.], 18.).unwrap();
        assert_eq!(
            board.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [id, older]
        );
        assert!(board.scoped && board.searching && !board.grouped);
        assert_eq!(
            board.toolbar_buttons().next().unwrap().0,
            NoticeButton::LeaveSender
        );
        assert!(board.sender_slot().is_none());
        panel.move_selection(1);
        panel.edit_notification_query(&center, NotificationEdit::Type('z'));
        assert!(panel.selected_notification().is_none());
        let arrival = post(&mut center, "Work Mail", 0);
        let mut update = NotificationRequest {
            app: "Work Mail".into(),
            summary: "Updated".into(),
            replaces_id: id,
            actions: center.get(id).unwrap().actions.clone(),
            ..Default::default()
        };
        update.actions.swap(1, 4);
        center.push(&update, 3000, false);
        panel.refresh_notification_center(&center, 3000);
        panel.edit_notification_query(&center, NotificationEdit::Clear);
        assert_eq!(panel.selected_notification_cursor(), Some((arrival, 0)));
        panel.edit_notification_query(&center, NotificationEdit::Cancel);
        assert_eq!(panel.search_query(), Some("app:mail "));
        assert_eq!(panel.selected_notification_cursor(), Some((id, 4)));
        panel.edit_notification_query(&center, NotificationEdit::Cancel);
        let board = panel.prepare_notices(&center, [1280., 800.], 18.).unwrap();
        assert!(board.grouped && board.current.unwrap().expanded);
        assert_eq!(board.rows.len(), 5);
    }

    #[test]
    fn sender_scope_never_redirects_to_a_renamed_or_missing_message() {
        let mut center = NotificationCenter::new();
        let first = post(&mut center, "Files", 0);
        let id = post(&mut center, "Files", 0);
        let mut panel = SystemUiState::notification_center(&center, 2000);
        post(&mut center, "Other", id);
        panel.enter_notice_scope(&center, id);
        assert!(panel.notice_scope_app().is_none(), "stale press");
        post(&mut center, "Files", id);
        panel.enter_notice_scope(&center, id);
        post(&mut center, "Other", id);
        panel.refresh_notification_center(&center, 3000);
        assert_eq!(panel.notice_scope_app(), Some("Files"));
        assert!(panel.selected_notification().is_none());
        assert_eq!(panel.list_panel().unwrap().1.len(), 1);
        center.close(first);
        panel.refresh_notification_center(&center, 3000);
        assert_eq!(panel.list_panel().unwrap().1.len(), 0);
        panel.edit_notification_query(&center, NotificationEdit::Cancel);
        assert!(panel.selected_notification().is_none());
        post(&mut center, "More", 0);
        panel.refresh_notification_center(&center, 4000);
        assert!(panel.selected_notification().is_none());
        for app in ["", &"x".repeat(2048)] {
            let id = post(&mut center, app, 0);
            let mut p = SystemUiState::notification_center(&center, 3000);
            assert!(p.notice_sender_target().is_none());
            p.enter_notice_scope(&center, id);
            assert!(!p.searching_notifications());
        }
    }

    #[test]
    fn group_clear_excludes_search_and_cancels_for_live_changes() {
        let mut center = NotificationCenter::new();
        let older = post(&mut center, "Build", 0);
        let current = post(&mut center, "Build", 0);
        let mut panel = SystemUiState::notification_center(&center, 2000);
        panel.prepare_notices(&center, [1280., 800.], 18.).unwrap();
        panel.request_notice_clear(&center, current);
        assert!(panel.is_prompting());
        assert!(!panel.seek_scroll(1.));
        post(&mut center, "Other", older);
        panel.refresh_notification_center(&center, 3000);
        assert_eq!(panel.notice_clear_pending(), None);
        assert!(panel.selected_notice_group(&center).is_none());
        post(&mut center, "Build", 0);
        panel.refresh_notification_center(&center, 4000);
        panel.edit_notification_query(&center, NotificationEdit::Search(""));
        panel.request_notice_clear(&center, current);
        assert_eq!(panel.notice_clear_pending(), None);
        let board = panel.prepare_notices(&center, [740., 650.], 17.6).unwrap();
        assert!(board.searching);
        assert_eq!(
            board.detail_buttons().count(),
            8,
            "six actions, sender filter and dismiss"
        );
        assert_eq!(board.toolbar_buttons().count(), 1, "only end search");
        assert_eq!(center.len(), 3);
    }

    #[test]
    fn shortcuts_count_hidden_messages_and_open_editable_search_without_invoking() {
        use crate::backend::api::NoticeButton;
        let mut center = NotificationCenter::new();
        let older = post(&mut center, "Build", 0);
        let alert = center.push(
            &NotificationRequest {
                app: "Build".into(),
                summary: "Disk full".into(),
                urgency: 2,
                ..Default::default()
            },
            1000,
            false,
        );
        let newest = post(&mut center, "Build", 0);
        let mut panel = SystemUiState::notification_center(&center, 2000);
        let prepare = |panel: &mut SystemUiState, center: &NotificationCenter| {
            panel.prepare_notices(center, [1280., 800.], 18.).unwrap()
        };
        prepare(&mut panel, &center);
        panel.toggle_notice_groups(&center, None);
        let board = prepare(&mut panel, &center);
        assert_eq!(board.rows.len(), 1);
        assert_eq!(board.rows[0].id, newest);
        assert_eq!((board.urgent, board.actionable), (1, 2));
        let labels: Vec<_> = board.toolbar_buttons().map(|(_, _, s)| s).collect();
        assert_eq!(labels, ["Urgent  1", "Actions  2", "Recent", "Search"]);

        panel.edit_notification_query(&center, NotificationEdit::Search("is:critical "));
        let results = prepare(&mut panel, &center);
        assert_eq!(results.rows[0].id, alert);
        assert_eq!(results.toolbar_buttons().count(), 1);
        assert_eq!(panel.selected_notification(), Some((alert, None)));
        panel.edit_notification_query(&center, NotificationEdit::Type('d'));
        assert_eq!(panel.search_query(), Some("is:critical d"));
        assert!(panel.prepare_notices(&center, [500., 400.], 18.).is_none());
        panel.edit_notification_query(&center, NotificationEdit::Cancel);
        assert!(prepare(&mut panel, &center).grouped);

        // Keep the representative and its actions fixed. A replacement
        // hidden behind it should invalidate the toolbar alone.
        panel.edit_notification_query(&center, NotificationEdit::Search("has:actions "));
        assert_eq!(panel.selected_notification_cursor(), Some((newest, 0)));
        panel.edit_notification_query(&center, NotificationEdit::Cancel);
        assert!(prepare(&mut panel, &center).same_detail(&board));
        post(&mut center, "Build", alert);
        panel.refresh_notification_center(&center, 3000);
        let changed = prepare(&mut panel, &center);
        assert_eq!(changed.rows, board.rows);
        assert!(!changed.same_detail(&board));
        assert_eq!((changed.urgent, changed.actionable), (0, 3));
        assert!(
            !changed
                .toolbar_buttons()
                .any(|(b, _, _)| b == NoticeButton::Urgent)
        );
        assert!(center.get(older).is_some());
        assert_eq!(center.len(), 3);
    }

    #[test]
    fn notification_quiet_controls_use_the_painted_title_even_without_rows() {
        use crate::backend::compositor_common::system_ui_panel::{Hit, HitGeometry, PanelContents};
        let center = NotificationCenter::new();
        let panel = SystemUiState::notification_center(&center, 0);
        for (width, px) in [(184., 17.), (420., 18.), (640., 26.)] {
            let mut parts = panel.overlay_parts();
            for until in [None, Some(123456789)] {
                let bar = panel
                    .prepare_quiet_bar(&mut parts, width, px, until.is_some(), until)
                    .unwrap()
                    .bar;
                let card = [-600., 80., width + 40., 340.];
                let layout = PanelContents {
                    title: [-580., 100.],
                    ..Default::default()
                };
                assert!(bar.place(card, &layout, (0., 0.)).is_none());
                let placed = bar.place(card, &layout, bar.size).unwrap();
                let hits = HitGeometry::new(card, &layout, 0).with_quiet_bar(Some(placed));
                assert_eq!(
                    placed.buttons().count(),
                    if until.is_some() { 1 } else { 3 }
                );
                for (button, _, [x, y, w, h]) in placed.buttons() {
                    assert!(x >= layout.title[0] && x + w <= layout.title[0] + width + 0.01);
                    assert_eq!(
                        hits.panel_hit((x + w / 2.) as f64, (y + h / 2.) as f64, None),
                        Hit::Notice(button)
                    );
                }
            }
        }
    }

    #[test]
    fn toolbar_targets_match_paint_across_scales_and_theme_overrides() {
        use crate::backend::api::{NoticeButton, SystemUiButton, SystemUiButtonState};
        use crate::backend::compositor_common::{system_ui_panel::ControlStyle, ui_theme::UiTheme};
        let mut center = NotificationCenter::new();
        post(&mut center, "Chat", 0);
        center.push(
            &NotificationRequest {
                app: "Calendar".into(),
                summary: "Alert".into(),
                urgency: 2,
                ..Default::default()
            },
            1000,
            false,
        );
        let mut panel = SystemUiState::notification_center(&center, 2000);
        for (width, height, px) in [(740., 650., 17.6), (1440., 900., 24.)] {
            let board = panel.prepare_notices(&center, [width, height], px).unwrap();
            let m = board.metrics;
            let card = [0., 0., width, height];
            let frame = [width - m.detail_width - 20., 88., m.detail_width, m.height];
            let [left, top, _, _] = m.toolbar_frame(card, frame);
            assert!(left > width - 20. - m.content_width() + m.title_width() as f32);
            for theme in [UiTheme::Paper, UiTheme::GlassDark] {
                let style = ControlStyle {
                    ui: theme.palette(),
                    accent: [0.2, 0.7, 0.4, 1.],
                    opacity: 1.,
                };
                let button = SystemUiButton::Notice(NoticeButton::Actionable);
                let state = SystemUiButtonState {
                    hovered: Some(button),
                    pressed: Some(button),
                };
                let mut controls = board.controls(card, frame, &style, state).skip(1);
                for (button, [x, y, w, h], _) in board.toolbar_buttons() {
                    let rect = [left + x, top + y, w, h];
                    let paint = controls.next().unwrap();
                    assert_eq!(paint.rect, rect);
                    let cy = rect[1] + h * 0.5;
                    assert_eq!(
                        board.button_hit(card, frame, rect[0] + w * 0.5, cy),
                        Some(button)
                    );
                    assert_eq!(board.button_hit(card, frame, rect[0] - 3., cy), None);
                    if button == NoticeButton::Actionable {
                        assert_eq!(paint.stroke, Some(style.accent));
                    }
                }
            }
        }
    }

    #[test]
    fn all_action_hits_survive_scaling_without_a_seventh_or_hidden_target() {
        use crate::backend::api::NoticeButton;
        let mut center = NotificationCenter::new();
        let id = post(&mut center, "Files", 0);
        let mut panel = SystemUiState::notification_center(&center, 2000);
        for (width, height, px) in [(740., 650., 17.6), (1280., 800., 18.), (1440., 900., 24.)] {
            let board = panel.prepare_notices(&center, [width, height], px).unwrap();
            let m = board.metrics;
            let card = [0., 0., width, height];
            let frame = [width - m.detail_width - 20., 88., m.detail_width, m.height];
            let mut count = 0;
            for (button, [x, y, w, h], _) in board.detail_buttons() {
                assert!(x >= 0. && y >= 0. && x + w <= m.detail_width && y + h <= m.height);
                assert_eq!(
                    board.button_hit(card, frame, frame[0] + x + w * 0.5, frame[1] + y + h * 0.5),
                    Some(button)
                );
                assert_eq!(
                    board.button_hit(card, frame, frame[0] + x - 3., frame[1] + y + h * 0.5),
                    None
                );
                if let NoticeButton::Action(actual, i) = button {
                    assert_eq!((actual, i), (id, count));
                    count += 1;
                }
            }
            assert_eq!(count, 6);
        }
    }
}
