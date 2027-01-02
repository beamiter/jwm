//! The first row stays visible even when a host clips its last cell row.
//! Width is measured before applying SGR, including for CJK and emoji.
use super::*;
use ui::{Tone, fit, style};

pub(super) fn bar(width: usize, tone: Tone, label: &str, body: &str, end: &str) -> String {
    let label = if width >= label.width() + 2 {
        format!(" {label} ")
    } else {
        fit(label, width)
    };
    let rest = width.saturating_sub(label.width());
    let tail = if end.width() < rest { end } else { "" };
    let room = rest - tail.width();
    let body = fit(body, room);
    let fill = " ".repeat(room.saturating_sub(body.width()));
    format!(
        "{}{}",
        style(tone, &label),
        style(Tone::Bar, &format!("{body}{fill}{tail}"))
    )
}

impl View {
    fn access(&self, state: &State, width: usize) -> (Tone, String) {
        let compact = width < 24;
        if self.paused || self.mode == Mode::Check {
            return (Tone::Alert, "暂停".into());
        }
        if self.protected {
            return (
                Tone::Quiet,
                if compact { "只看" } else { "本地只看" }.into(),
            );
        }
        if let Some(p) = &state.presence
            && let Some(w) = &p.writer
            && !p.paused
        {
            if w.member != p.member {
                return (
                    Tone::Quiet,
                    if compact {
                        "旁观".into()
                    } else {
                        format!("主笔 #{} {}", w.member, fit(&w.name, (width / 3).min(16)))
                    },
                );
            }
            if state.frame.as_ref().is_some_and(|f| f.writable) && state.focus.is_none() {
                return (
                    Tone::Live,
                    if compact {
                        "主笔"
                    } else {
                        "主笔 · 直接输入"
                    }
                    .into(),
                );
            }
        }
        if state.role == Role::Edit && state.frame.as_ref().is_some_and(|f| !f.writable) {
            return (
                Tone::Alert,
                if compact { "禁写" } else { "输入已暂停" }.into(),
            );
        }
        if let Some(focus) = &state.focus {
            if focus.mine {
                return (
                    Tone::Focus,
                    if compact { "专注" } else { "专注输入" }.into(),
                );
            }
            if compact {
                return (Tone::Quiet, "旁观".into());
            }
            return (
                Tone::Quiet,
                format!("{} 专注中", fit(&focus.holder, (width / 3).min(18))),
            );
        }
        if state.role == Role::Edit && state.frame.as_ref().is_some_and(|f| f.writable) {
            (Tone::Live, if compact { "输入" } else { "直接输入" }.into())
        } else {
            (Tone::Quiet, "只读".into())
        }
    }

    pub(super) fn mirror_bar(&self, state: &State, width: usize) -> String {
        if self.notice == WAITING {
            return bar(
                width,
                Tone::Alert,
                "等待",
                "  源窗格繁忙 · 输入已暂停",
                " ^Q 退出 ",
            );
        }
        let (tone, label) = self.access(state, width);
        if self.paused || self.mode == Mode::Check {
            let text = format!("  {}", self.notice);
            let used = label.width() + 2 + text.width();
            if text.contains("^G") && used <= width {
                let quit = " ^Q 退出 ";
                let end = if used + quit.width() <= width {
                    quit
                } else {
                    ""
                };
                return bar(width, tone, &label, &text, end);
            }
            let reason = text.split_once("^G").map_or(text.as_str(), |(before, _)| {
                before.trim_end_matches([' ', '·'])
            });
            let end = match width {
                0..=17 => " ^G ",
                18..=49 => " ^G 核对 ",
                _ => " ^G 核对  ^Q 退出 ",
            };
            return bar(width, tone, &label, reason, end);
        }
        if !self.notice.is_empty() {
            return bar(
                width,
                tone,
                &label,
                &format!("  {}", self.notice),
                if width >= 56 {
                    " ^O 帮助   ^Q 退出 "
                } else {
                    ""
                },
            );
        }
        let online = state.members.len();
        let proposals = state.proposals.len();
        let crop = if state.frame.as_ref().is_some_and(|f| f.clipped) {
            " · 裁剪"
        } else {
            ""
        };
        let focus = if state.focus.as_ref().is_some_and(|f| f.mine) {
            "   ^T 释放"
        } else if self.can_write(state) {
            "   ^T 专注"
        } else {
            ""
        };
        let mut title = format!("  镜像 {:.8} · {}{crop}", state.id, state.title);
        let full = format!(
            "  在线 {online}  ^G 提案 {proposals}{focus}  ^B 回看  ^N 回放  ^P 列表  ^F 搜索  ^O 帮助  ^Q 退出 "
        );
        let expanded = full.replace('^', "Ctrl+");
        let short = format!(
            "  {online}人  ^G 提案{proposals}  ^B 回看  ^N 回放  ^P 列表  ^O 帮助  ^Q 退出 "
        );
        let compact = format!(" {online}人 ^G提案{proposals} ^B回看 ^P列表 ^O帮助 ^Q退出 ");
        let tiny = format!(" {online}人 ^G提案 ^O帮助 ^Q退出 ");
        let free = width.saturating_sub(label.width() + 2);
        let tail = if free >= expanded.width() + 16 {
            expanded
        } else if free >= full.width() + 16 {
            full
        } else if free >= short.width() + 12 {
            short
        } else if free >= compact.width() + 8 {
            compact
        } else if free >= tiny.width() + 8 {
            tiny
        } else if width >= 24 {
            title = " 镜像".into();
            format!(" {online}人 ^O? ^Q ")
        } else {
            title.clear();
            " ^O ^Q".into()
        };
        bar(width, tone, &label, &title, &tail)
    }

    pub(super) fn board_bar(&self, state: &State, width: usize) -> String {
        let (tone, label) = if self.notice == WAITING {
            (Tone::Alert, "等待")
        } else if self.paused || self.mode == Mode::Check {
            (Tone::Alert, "暂停")
        } else if self.review.is_some() {
            (Tone::Quiet, "回看")
        } else if self.details {
            (Tone::Focus, "提案详情")
        } else {
            match self.mode {
                Mode::Submit => (Tone::Alert, "文字+回车"),
                Mode::Text => (Tone::Alert, "仅文字"),
                Mode::Key => (Tone::Alert, "发送按键"),
                _ => (Tone::Focus, "提案板"),
            }
        };
        let back = if self.notice == WAITING {
            "^Q 退出"
        } else if self.paused {
            "^G 继续"
        } else if self.screen == Screen::MirrorBoard {
            "^G 返回镜像"
        } else {
            "^Q 退出"
        };
        let end = if width >= 46 {
            format!("  {back}   ^O 帮助 ")
        } else {
            format!(" {back} ")
        };
        let role = if self.protected {
            "本地只看"
        } else if let Some(p) = &state.presence
            && let Some(w) = &p.writer
            && !p.paused
            && w.member != p.member
        {
            "仅主笔可输入"
        } else if state.role == Role::Edit && state.frame.as_ref().is_some_and(|f| !f.writable) {
            "输入已暂停"
        } else {
            ui::access(state.role)
        };
        let title = if self.paused || self.notice == WAITING {
            format!("  {}", self.notice)
        } else {
            format!("  {role} · {}  #{}", state.title, state.turn)
        };
        bar(width, tone, label, &title, &end)
    }

    // Everything on this screen is local. No bytes are passed to the source,
    // a draft or an armed board action. Closing requires a new input read.
    pub(super) fn info_key(&mut self, state: &State, event: Event, rows: usize) {
        let page = rows.saturating_sub(2).max(1);
        match event {
            Event::Control('q' | '}') => self.quit = true,
            Event::Control('o') | Event::Key(Key::Escape) => self.info = None,
            Event::Key(Key::Tab) if state.role == Role::Edit => {
                if !state.focus.as_ref().is_some_and(|f| f.mine) {
                    self.protected = !self.protected;
                }
                self.info = Some(0);
            }
            Event::Key(key) => {
                let top = self.info.unwrap_or(0);
                self.info = Some(match key {
                    Key::Up => top.saturating_sub(1),
                    Key::Down => top.saturating_add(1),
                    Key::PageUp => top.saturating_sub(page),
                    Key::PageDown => top.saturating_add(page),
                    Key::Home => 0,
                    Key::End => usize::MAX,
                    _ => top,
                });
            }
            _ => {}
        }
    }

    pub(super) fn info_lines(
        &mut self,
        state: &State,
        (cols, rows): (usize, usize),
    ) -> Vec<String> {
        let width = cols.saturating_sub(1);
        let mut content = Vec::new();
        let mut add = |tone, text: &str| {
            let inset = if width >= 40 { "  " } else { "" };
            for line in wrap(text, width.saturating_sub(inset.len()).max(1)) {
                let row = fit(&format!("{inset}{line}"), width);
                content.push(if let Some(t) = tone {
                    style(t, &row)
                } else {
                    row
                });
            }
        };
        let members = state.members.join("  ·  ");
        let meta = format!("{} · {}", ui::access(state.role), &state.id[..8]);
        let available = width.saturating_sub(if width >= 40 { 2 } else { 0 });
        if available >= state.title.width() + meta.width() + 3 {
            add(Some(Tone::Strong), &format!("{} · {meta}", state.title));
        } else {
            add(Some(Tone::Strong), &state.title);
            add(None, &meta);
        }
        let mut observing = false;
        if let Some(p) = &state.presence {
            if let Some(w) = &p.writer {
                let mine = w.member == p.member;
                observing = !mine && !p.paused;
                let mark = if mine { "（你）" } else { "" };
                add(
                    Some(Tone::Focus),
                    &format!(
                        "我的连接 #{}  ·  主笔 #{} {}{mark}",
                        p.member, w.member, w.name
                    ),
                );
                add(None, "仅主笔可向终端输入  ·  主笔离开自动暂停");
            } else {
                add(None, &format!("我的连接 #{}", p.member));
            }
        }
        if state.role == Role::Edit {
            if !observing && state.frame.as_ref().is_some_and(|f| !f.writable) {
                add(Some(Tone::Alert), "共享输入已暂停  ·  仍可浏览和提案");
            }
            add(
                Some(Tone::Hint),
                if self.protected {
                    "本地只看已开启  ·  Tab 恢复输入"
                } else if state.focus.as_ref().is_some_and(|f| f.mine) {
                    "你正在专注输入  ·  返回后按 Ctrl+T 释放"
                } else {
                    "Tab 开启本地只看  ·  仍可发布提案"
                },
            );
        }
        if let Some(holder) = &state.focus {
            add(
                None,
                &format!("专注输入  {}  ·  空闲 30 秒自动释放", holder.holder),
            );
        }
        add(
            Some(Tone::Heading),
            &format!(
                "在线 {}  ·  提案 {}",
                state.members.len(),
                state.proposals.len()
            ),
        );
        add(None, &members);
        add(None, "Ctrl+B   全屏回看  ·  ↑↓ 逐行  ·  End 实时");
        add(None, "Ctrl+N   画面回放  ·  ←→ 逐帧  ·  / 搜全部帧");
        add(None, "         本机暂存最近两分钟  ·  回放中 Ctrl+U 清空");
        add(None, "Ctrl+F   本地搜索  ·  PgUp 载入更早的历史");
        add(None, "Tab      搜索时切换英文大小写匹配");
        if state.role != Role::View {
            add(None, "Ctrl+Y   搜索时引用选中行到空草稿");
        }
        add(None, "Ctrl+P   提案列表  ·  Enter 查看详情");
        if self.screen != Screen::Board {
            add(Some(Tone::Heading), "镜像");
            add(None, "Ctrl+G   切换镜像与提案板");
            if state.role == Role::Edit && !self.protected {
                add(None, "Ctrl+T   申请或释放专注输入");
                add(None, "直接输入时，Enter 和 Ctrl+C 发往源终端");
                add(None, "新版源窗格支持组合方向键、Alt+字母和 F1–F12");
            }
        }
        add(Some(Tone::Heading), "提案板");
        if state.role != Role::View {
            add(None, "Enter    发布提案，默认不执行");
            add(None, "Ctrl+Y   复制提案到空草稿");
            add(None, "Ctrl+U   清空草稿");
        }
        add(None, "↑ ↓      选择提案  ·  Tab 查看全文");
        add(None, "PgUp/Dn  回看  ·  ← → 平移  ·  End 实时");
        if state.role == Role::Edit && !self.protected {
            add(None, "Ctrl+E   提案 / 仅文字 / 文字+回车");
            add(None, "Ctrl+R   发送下一按键  ·  空格取消");
            add(None, "Ctrl+D   在详情中移除提案");
        }
        add(None, "Ctrl+Q   离开本窗口，保留源终端");
        let page = rows.saturating_sub(2);
        let top = self
            .info
            .unwrap_or(0)
            .min(content.len().saturating_sub(page));
        self.info = Some(top);
        let mut lines = vec![bar(
            width,
            Tone::Focus,
            "会话信息",
            "  本页不发送输入",
            " ^O 返回 ",
        )];
        if rows > 1 {
            lines.extend(content.iter().skip(top).take(page).cloned());
            lines.resize(rows - 1, String::new());
            let footer = if content.len() > page {
                format!(
                    " ^O 返回  ↑↓ 滚动  {}/{}   ^Q 退出",
                    (top + page).min(content.len()),
                    content.len()
                )
            } else {
                " ^O 或 Esc 返回    ^Q 退出".into()
            };
            lines.push(style(Tone::Bar, &fit(&footer, width)));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{cells, state};
    use super::*;

    #[test]
    fn narrow_headers_and_info_do_not_wrap_into_the_shared_grid() {
        let mut session = state(Role::Edit);
        session.title = "Frost · 进度 👩‍💻 · 长标题".repeat(2);
        session.members = vec!["小组 A".into(), "Ember".into()];
        let mut view = View::default();
        for w in 1..=144 {
            let header = view.mirror_bar(&session, w);
            assert_eq!(cells(&header), w);
            if w >= 32 {
                assert!(header.contains("镜像") && header.contains("直接输入"));
            }
            assert_eq!(cells(&view.board_bar(&session, w)), w);
            let lines = view.info_lines(&session, (w + 1, 10));
            assert_eq!(lines.len(), 10);
            assert!(lines.iter().all(|l| cells(l) <= w));
        }
        view.mode = Mode::Check;
        view.notice = "输入已恢复 · ^G 核对后继续".to_owned();
        for w in 14..=80 {
            let header = view.mirror_bar(&session, w);
            assert_eq!(cells(&header), w);
            assert_eq!(header.matches("^G").count(), 1);
        }
        view.notice = "输入未确认，请核对后继续".to_owned();
        for w in 14..=80 {
            let header = view.mirror_bar(&session, w);
            assert_eq!(cells(&header), w);
            assert!(header.contains("^G"));
        }
    }
}
