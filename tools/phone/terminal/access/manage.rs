//! Native launcher for the same access profiles and controller as the CLI.
use super::{LockGuard, Overview, Profile, disable, enable, ready_route, resume};
use crate::phone::terminal::APPS;
use crate::picker_ui::ZH_CN;
use jwm::remote::RemoteResult;

const TITLE: &str = "五终端手机远控";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Choice {
    Connect { input: bool, locked: bool },
    Information,
    Opening(bool),
    Check,
    Resume,
    Restore,
    Pause,
    Forget,
}

fn choices(state: &Overview) -> Vec<(Choice, String)> {
    let mut items = vec![];
    if state.service == "Waiting for a terminal QR scan" {
        return vec![(
            Choice::Information,
            "正在等待手机扫码  |  回到已打开的配对窗口".into(),
        )];
    }
    if state.profile.is_some() {
        items.push((
            Choice::Information,
            format!("查看连接信息  |  {}", state.summary()),
        ));
        if state.service == "Not running" && state.issue.is_none() {
            items.push((
                Choice::Resume,
                "启动终端服务  |  继续使用已授权的手机和权限".into(),
            ));
        } else if state.issue.is_none() {
            items.push((
                Choice::Check,
                "出门前自检  |  通过中继检查五终端书签，最长约 8 秒".into(),
            ));
        }
        if state.profile.as_ref().is_some_and(|profile| profile.input)
            && (state.opening || state.issue.is_none())
        {
            items.push((
                Choice::Opening(!state.opening),
                if state.opening {
                    "禁止手机新建  |  保留已打开的窗口和标签".into()
                } else {
                    "允许手机新建  |  在已选应用中新开窗口或标签".into()
                },
            ));
        }
        items.push((
            Choice::Pause,
            "暂停远控  |  停止当前连接和登录自启，保留配对".into(),
        ));
    } else {
        if let Some(saved) = &state.paused_profile {
            items.push((
                Choice::Restore,
                format!(
                    "按原权限恢复  |  {}，无需重新扫码",
                    saved.local_permissions()
                ),
            ));
        }
        for (input, locked, label) in [
            (
                true,
                true,
                "允许输入 · 锁屏可用  |  手机能执行命令，电脑桌面保持锁定",
            ),
            (
                true,
                false,
                "允许输入 · 仅解锁时可用  |  电脑锁屏后暂停查看和输入",
            ),
            (
                false,
                false,
                "仅查看 · 仅解锁时可用  |  可查看输出和历史，不能输入",
            ),
            (
                false,
                true,
                "仅查看 · 锁屏可用  |  锁屏时仍可查看输出和历史，不能输入",
            ),
        ] {
            items.push((Choice::Connect { input, locked }, label.into()));
        }
        items.push((
            Choice::Information,
            format!("查看连接信息  |  {}", state.summary()),
        ));
    }
    if state.pairing_saved {
        items.push((
            Choice::Forget,
            "撤销手机配对  |  下次需要重新扫码，手机桌面不受影响".into(),
        ));
    }
    items
}

impl Profile {
    fn confirmation(&self, known: bool, pairing_saved: bool) -> String {
        // A 320x240 display has just three lines above the scroll hint.
        // Never allow a long host name to push the permissions off-screen.
        let permission = if self.input {
            "手机可用本账户执行命令。"
        } else {
            "仅可查看终端和历史。"
        };
        let when = if self.locked {
            "锁屏可用，桌面保持锁定。"
        } else {
            "电脑锁屏后暂停访问。"
        };
        let browser = if known {
            "使用原来配对的浏览器。"
        } else if pairing_saved {
            "扫码后会替换旧的终端配对。"
        } else {
            "请用自己的手机扫码。"
        };
        format!(
            "{permission}\n{when}\n{browser}\n\n电脑  {}\n应用  {}\n登录后自动通过现有公网中继连接。",
            self.name,
            self.app_names().replace('、', " · ")
        )
    }

    pub(super) fn local_permissions(&self) -> String {
        format!(
            "{} · {} · {}",
            self.name,
            if self.input {
                "允许输入"
            } else {
                "仅查看"
            },
            if self.locked {
                "锁屏时可用"
            } else {
                "仅解锁时可用"
            }
        )
    }

    pub(super) fn app_names(&self) -> String {
        self.apps
            .iter()
            .map(|app| {
                let mut name = app.name().to_owned();
                name[..1].make_ascii_uppercase();
                name
            })
            .collect::<Vec<_>>()
            .join("、")
    }
}

impl Overview {
    fn summary(&self) -> &'static str {
        if self.issue.is_some() {
            "需要检查连接"
        } else if self.service == "Waiting for a terminal QR scan" {
            "正在等待手机扫码"
        } else if self.profile.is_none() {
            if self.pairing_saved {
                "已暂停，保留配对"
            } else {
                "尚未配对"
            }
        } else {
            match self.service.as_str() {
                super::CONNECTED => "手机已连接",
                super::WAITING => "正在等待手机",
                "Not running" => "终端服务未启动",
                "Reconnecting" => "终端服务正在重连",
                _ => "终端服务正在启动",
            }
        }
    }

    pub(super) fn details(&self) -> String {
        let mut lines = vec![self.summary().to_owned()];
        if let Some(profile) = self.profile.as_ref().or(self.paused_profile.as_ref()) {
            lines.push(profile.local_permissions());
            lines.push(profile.app_names());
            if profile.input {
                lines.push(
                    if self.opening {
                        "允许手机新建窗口和标签"
                    } else {
                        "仅连接已有标签"
                    }
                    .into(),
                );
            }
        }
        if let Some(problem) = &self.issue {
            lines.push("请先检查 JWM 手机桌面的自动连接和中继状态。".into());
            lines.push(problem.clone());
        } else if self.profile.is_some() {
            if let Some(hint) = self.tab_hint() {
                lines.push(hint);
            }
            if let Some(url) = &self.bookmark {
                lines.push(String::new());
                lines.push("用扫码时的浏览器打开并收藏这个固定地址".into());
                lines.push(url.clone());
                lines.push("电脑需保持登录、联网且未休眠。".into());
            }
        } else if self.service == "Waiting for a terminal QR scan" {
            lines.push("请在两分钟内扫描电脑上的二维码，用常用浏览器打开。".into());
        } else if self.pairing_saved {
            if self.paused_profile.is_some() {
                lines.push("选择「按原权限恢复」或运行 jterm-phone resume，无需重新扫码。".into());
            } else {
                lines.push("请选择原来的应用和权限，配对仍然有效时无需重新扫码。".into());
            }
            lines.push("更换手机或浏览器前，请先撤销原终端配对。".into());
        } else {
            lines.push("打开「五终端手机远控」选择权限，再用手机浏览器扫码配对。".into());
            lines.push("手机桌面和终端分别配对，共用一个公网中继。".into());
        }
        if self.profile.is_none()
            && self.issue.is_none()
            && let Some(url) = &self.bookmark
        {
            lines.push(String::new());
            lines.push(
                if self.paused_profile.is_some() {
                    "恢复后使用原来的固定地址"
                } else {
                    "配对成功后使用这个固定地址"
                }
                .into(),
            );
            lines.push(url.clone());
        }
        lines.join("\n")
    }

    pub(super) fn tab_hint(&self) -> Option<String> {
        self.tab_count.map(|count| match count {
            0 if self.opening => "尚未打开终端。可在手机终端列表点「新建」打开窗口。".into(),
            n if self.opening => format!("已发现 {n} 个终端标签。可在手机上新建窗口或标签。"),
            0 => "尚未发现终端标签。请在电脑上打开需要的终端，稍等几秒再检查。".into(),
            _ => format!("已发现 {count} 个终端标签。请保留要使用的窗口。"),
        })
    }
}

fn action(guard: &mut LockGuard) -> RemoteResult<()> {
    let state = Overview::collect()?;
    let choices = choices(&state);
    let rows = choices
        .iter()
        .map(|(_, label)| label.clone())
        .collect::<Vec<_>>();
    let Some(index) = ZH_CN.choose(TITLE, &rows)? else {
        return Ok(());
    };
    guard.check()?;
    match choices[index].0 {
        Choice::Connect { .. } | Choice::Restore => {
            let route = ready_route()?;
            let restoring = choices[index].0 == Choice::Restore;
            let profile = if let Choice::Connect { input, locked } = choices[index].0 {
                Profile::new(
                    route.target.id().to_owned(),
                    APPS.into_iter().collect(),
                    input,
                    locked,
                )?
            } else {
                state
                    .paused_profile
                    .ok_or("Paused terminal access changed.")?
            };
            let known = restoring || profile.device(&route)?.trusted();
            let message = profile.confirmation(known, state.pairing_saved);
            if !ZH_CN.confirm_choice(
                "确认终端权限",
                &message,
                "取消",
                if known {
                    "恢复远控"
                } else {
                    "显示二维码"
                },
            )? {
                return Ok(());
            }
            guard.check()?;
            if restoring {
                resume(Some(&profile))?;
            } else {
                enable(profile, &route, None)?;
            }
        }
        Choice::Resume => {
            let profile = state.profile.ok_or("Terminal access is not enabled.")?;
            enable(profile, &ready_route()?, None)?;
        }
        Choice::Opening(enabled) => {
            let profile = state.profile.ok_or("Terminal access is not enabled.")?;
            if enabled && !ZH_CN.confirm_choice(
                "允许手机新建窗口和标签",
                &format!("{}\n{}\n即使当前没有终端，已配对的手机也能在这些应用中新开本地终端、Codex CLI 或 agy CLI。", profile.local_permissions(), profile.app_names()),
                "取消", "允许新建",
            )? { return Ok(()); }
            guard.check()?;
            super::set_opening(enabled, Some(&profile))?;
            return ZH_CN.notice("已更新新建权限", &Overview::collect()?.details());
        }
        Choice::Pause => {
            if !ZH_CN.confirm_choice(
                "暂停远控",
                "终止手机的终端连接，并关闭登录自启。已配对的浏览器会保留。",
                "取消",
                "暂停",
            )? {
                return Ok(());
            }
            guard.check()?;
            disable(false)?;
            return Ok(());
        }
        Choice::Forget => {
            if !ZH_CN.confirm_choice(
                "撤销手机配对",
                "停止终端远控并移除浏览器授权。下次需要重新扫码。原手机桌面配对将保留。",
                "取消",
                "撤销",
            )? {
                return Ok(());
            }
            guard.check()?;
            disable(true)?;
            return Ok(());
        }
        Choice::Information => return ZH_CN.notice("终端连接信息", &state.details()),
        Choice::Check => {
            let result = super::check::run(true);
            guard.check()?;
            return match result {
                Ok(text) => ZH_CN.notice("公网入口可用", &text),
                Err(error) => ZH_CN.notice("未能确认公网连接", &error.to_string()),
            };
        }
    }
    guard.check()?;
    ZH_CN.notice("已开启终端远控", &Overview::collect()?.details())
}

pub(super) fn open() -> RemoteResult<()> {
    use super::setup::End;

    let mut guard = LockGuard::require_jwm()?;
    let Err(error) = action(&mut guard) else {
        return Ok(());
    };
    guard.check()?;
    match error.downcast_ref::<End>() {
        Some(End::Cancelled) => Ok(()),
        Some(End::Expired) => ZH_CN.notice(
            "二维码已过期",
            "两分钟内没有完成配对。\n准备好手机后，请重新打开「五终端手机远控」获取新二维码。",
        ),
        Some(End::Interrupted) => ZH_CN.notice(
            "配对已中断",
            "本次配对尚未完成。请检查电脑和手机的网络，再重新打开「五终端手机远控」。",
        ),
        Some(End::ScreenBusy) => ZH_CN.notice(
            "请先断开远程桌面",
            "为保护配对码，桌面共享期间不会显示二维码。\n请在手机桌面点「断开连接」，或结束其他屏幕共享，再重新打开「五终端手机远控」。\n原来的桌面配对可以保留。",
        ),
        Some(End::WorkerUnavailable) => ZH_CN.notice(
            "暂时无法共享终端",
            "请先关闭其他临时终端共享，再检查 JWM 手机桌面的自动连接和中继状态。\n可运行 jterm-phone status 查看连接信息。",
        ),
        None => ZH_CN.notice(
            "未完成终端设置",
            &format!("请检查手机桌面自动连接是否开启，并关闭其他临时终端共享。\n\n{error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_confirmation_starts_with_permissions_and_pairing_effect() {
        for (input, locked) in [(true, true), (true, false), (false, true), (false, false)] {
            let profile =
                Profile::new("x".repeat(32), APPS.into_iter().collect(), input, locked).unwrap();
            for (known, paired) in [(true, true), (false, true), (false, false)] {
                let message = profile.confirmation(known, paired);
                let top = message.lines().take(3).collect::<Vec<_>>();
                assert!(top.iter().all(|line| line.chars().count() <= 14));
                assert_eq!(top[0].contains("执行命令"), input);
                assert_eq!(top[1].contains("保持锁定"), locked);
                assert_eq!(top[2].contains("替换"), !known && paired);
                assert_eq!(top[2].contains("原来"), known);
                assert!(message.contains(&profile.name));
                assert!(message.contains("Anvil") && message.contains("Aether"));
            }
        }
    }

    #[test]
    fn management_options_follow_the_actual_grant() {
        let mut state = Overview {
            profile: None,
            paused_profile: None,
            pairing_saved: false,
            opening: false,
            tab_count: None,
            service: "Not running".into(),
            bookmark: None,
            certificate_sha256: None,
            endpoint_ready: true,
            issue: None,
        };
        assert_eq!(choices(&state).len(), 5);
        assert!(
            choices(&state)
                .iter()
                .all(|(item, _)| matches!(item, Choice::Connect { .. } | Choice::Information))
        );
        state.pairing_saved = true;
        assert_eq!(choices(&state).last().unwrap().0, Choice::Forget);
        state.paused_profile = Some(
            Profile::new(
                "desk".into(),
                super::super::apps("frost").unwrap().0,
                false,
                false,
            )
            .unwrap(),
        );
        assert_eq!(choices(&state)[0].0, Choice::Restore);
        assert!(state.details().contains("Frost"));
        assert!(!state.details().contains("Anvil"));
        assert!(state.details().contains("jterm-phone resume"));
        state.service = "Waiting for a terminal QR scan".into();
        assert_eq!(choices(&state).len(), 1);
        assert_eq!(choices(&state)[0].0, Choice::Information);
        state.service = "Not running".into();
        state.paused_profile = None;
        state.profile =
            Some(Profile::new("desk".into(), APPS.into_iter().collect(), true, true).unwrap());
        assert_eq!(
            choices(&state)
                .iter()
                .map(|item| item.0)
                .collect::<Vec<_>>(),
            [
                Choice::Information,
                Choice::Resume,
                Choice::Opening(true),
                Choice::Pause,
                Choice::Forget
            ]
        );
        state.service = "Waiting for terminal browser".into();
        assert_eq!(choices(&state)[1].0, Choice::Check);
        assert_eq!(choices(&state).len(), 5);
        state.opening = true;
        state.tab_count = Some(0);
        assert!(state.tab_hint().unwrap().contains("新建"));
        assert!(
            choices(&state)
                .iter()
                .any(|(item, _)| *item == Choice::Opening(false))
        );
        state.profile.as_mut().unwrap().input = false;
        assert!(
            !choices(&state)
                .iter()
                .any(|(item, _)| matches!(item, Choice::Opening(_)))
        );
        state.opening = false;
        state.profile.as_mut().unwrap().input = true;
        state.issue = Some("Offline".into());
        assert!(
            !choices(&state)
                .iter()
                .any(|(item, _)| item == &Choice::Check)
        );
        state.issue = None;
        state.bookmark = Some("https://test:8443/terminal/connect".into());
        assert!(state.details().contains("/terminal/connect"));
        assert!(!state.details().contains("#pair="));
    }
}
