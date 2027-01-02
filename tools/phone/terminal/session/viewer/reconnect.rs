//! After a lost connection, only rejoin the already resolved source. All
//! previous input, write authority, pending receipts and history cursors die
//! with the connection. Keep the draft and the user's local input guard.
use super::*;
use std::sync::mpsc;
use std::thread;

const WINDOW: Duration = Duration::from_secs(15);

fn same_source(old: &State, fresh: &State) -> bool {
    old.id == fresh.id
        && old.title == fresh.title
        && old.role == fresh.role
        && old.turn <= fresh.turn
        && matches!((&old.frame, &fresh.frame), (Some(a), Some(b)) if a.generation == b.generation)
        && !fresh.focus.as_ref().is_some_and(|f| f.mine)
}

impl View {
    pub(super) fn reconnected(&mut self, uncertain: bool) {
        let draft = std::mem::take(&mut self.draft);
        let screen = std::mem::take(&mut self.screen);
        *self = Self {
            draft,
            screen,
            protected: self.protected,
            paused: true,
            notice: if uncertain {
                "已重连 · ^G 继续 · 上次操作未确认，未重发".into()
            } else {
                "已重连 · ^G 继续 · 断线期间输入已丢弃".into()
            },
            ..Self::default()
        };
    }
}

pub(super) fn recover(
    endpoint: &Arc<Endpoint>,
    old: &State,
    tty: &Tty,
    stopped: &AtomicBool,
    uncertain: bool,
) -> RemoteResult<Option<(Client, State)>> {
    let deadline = Instant::now() + WINDOW;
    let mut delay = Duration::from_millis(250);
    let mut next = Instant::now();
    let mut waiting = None;
    let mut keyboard = Keyboard::default();
    {
        let mut out = io::stdout().lock();
        // Clear stale contents, including during a lock or revocation.
        write!(
            out,
            "\x1b[0m\x1b[2J\x1b[H镜像连接中断 · 正在重连原会话 · ^Q 退出\r\n"
        )?;
        if uncertain {
            write!(out, "上次操作未确认，不会自动重发。\r\n")?;
        }
        write!(out, "输入已暂停，恢复后请先核对画面。")?;
        out.flush()?;
    }
    while !stopped.load(Ordering::Acquire) && Instant::now() < deadline {
        if waiting.is_none() && Instant::now() >= next {
            // A relay handshake may block. Do not trap a user who wants to
            // detach. Never have two simultaneous attempts on one invitation.
            let (send, receive) = mpsc::sync_channel(1);
            let pinned = endpoint.clone();
            thread::Builder::new()
                .name("mirror-rejoin".into())
                .spawn(move || {
                    let _ = send.send(pinned.join());
                })?;
            waiting = Some(receive);
        }
        if let Err(e) = tty.read(&mut keyboard.bytes, 50) {
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e.into());
        }
        while let Some(event) = keyboard.next() {
            if matches!(event, Event::Control('q' | '}')) {
                return Ok(None);
            }
        }
        if let Some(rx) = &waiting {
            match rx.try_recv() {
                Ok(Ok((client, fresh))) => {
                    if !same_source(old, &fresh) {
                        return Err("共享来源或权限已变，已停止重连".into());
                    }
                    tty.discard_input()?;
                    return Ok(Some((client, fresh)));
                }
                Ok(Err(_)) => {
                    waiting = None;
                    next = Instant::now() + delay;
                    delay = (delay * 2).min(Duration::from_secs(2));
                }
                Err(mpsc::TryRecvError::Disconnected) => return Err("重连中断".into()),
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
    }
    if stopped.load(Ordering::Acquire) {
        return Ok(None);
    }
    Err("无法接回原共享会话，已断开。请核对源端，未自动重发任何操作。".into())
}

#[cfg(test)]
mod tests {
    use super::super::tests::state;
    use super::*;

    #[test]
    fn reconnect_never_follows_a_replacement_or_inherits_focus() {
        let old = state(Role::Edit);
        let mut fresh = old.clone();
        fresh.turn += 1;
        assert!(same_source(&old, &fresh));
        assert!(!same_source(&fresh, &old));
        fresh.frame.as_mut().unwrap().generation += 1;
        assert!(!same_source(&old, &fresh));
        fresh = old.clone();
        fresh.id = "3".repeat(32);
        assert!(!same_source(&old, &fresh));
        fresh = old.clone();
        fresh.role = Role::View;
        assert!(!same_source(&old, &fresh));
        fresh = old.clone();
        fresh.focus = Some(super::super::super::Focus {
            holder: "alice".into(),
            mine: true,
        });
        assert!(!same_source(&old, &fresh));
    }

    #[test]
    fn reconnect_preserves_the_local_guard_and_draft_and_pauses_after_a_lost_receipt() {
        let mut view = View {
            screen: Screen::MirrorBoard,
            draft: "计划甲".into(),
            selected: Some(8),
            details: true,
            mode: Mode::Submit,
            protected: true,
            ..View::default()
        };
        view.reconnected(true);
        assert!(view.screen == Screen::MirrorBoard && view.paused);
        assert!(view.protected && !view.can_write(&state(Role::Edit)));
        assert!(view.notice.contains("未确认"));
        assert!(view.mode == Mode::Proposal && view.selected.is_none() && !view.details);
        assert_eq!(view.draft, "计划甲");
    }
}
