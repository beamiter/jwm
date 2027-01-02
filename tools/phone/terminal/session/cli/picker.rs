//! Interactive owner actions. Row numbers are just a presentation detail:
//! every action below uses the full UUID from the exact list the user saw.
use super::*;
use crate::phone::terminal::APPS;
use ui::Tone;
use viewer::menu::Menu;

pub(super) fn ask(prompt: &str) -> RemoteResult<String> {
    print!("{prompt} ");
    io::stdout().flush()?;
    let mut value = String::new();
    if io::stdin().read_line(&mut value)? == 0 {
        return Err("input closed".into());
    }
    Ok(value.trim().to_owned())
}

fn join(session: Option<String>, invite: Option<PathBuf>) -> RemoteResult<()> {
    let name = ask("你的显示名 [guest]")?;
    super::run(Some(Action::Join(Target {
        session,
        invite,
        relay_key_file: None,
        name: if name.is_empty() {
            "guest".into()
        } else {
            name
        },
    })))
}

fn role_choices(limit: Role, menu: &mut Menu) {
    menu.note(Tone::Body, "");
    menu.choice('1', Tone::Quiet, "只读    查看画面、历史和提案");
    if limit >= Role::Propose {
        menu.choice('2', Tone::Focus, "提案    讨论方案，不执行命令");
    }
    if limit == Role::Edit {
        menu.choice('3', Tone::Alert, "编辑    可用源账户执行命令");
    }
    menu.note(Tone::Body, "");
}

fn role(limit: Role, mut menu: Menu) -> RemoteResult<Option<Role>> {
    role_choices(limit, &mut menu);
    parse_role(limit, &menu.choose("选择权限 · 直接回车取消  ›", ask)?)
}

fn parse_role(limit: Role, value: &str) -> RemoteResult<Option<Role>> {
    Ok(match value {
        "1" => Some(Role::View),
        "2" if limit >= Role::Propose => Some(Role::Propose),
        "3" if limit == Role::Edit && ask("确认授予命令执行权限，请输入 edit")? == "edit" => {
            Some(Role::Edit)
        }
        _ => None,
    })
}

fn invite(room: &Summary) -> RemoteResult<()> {
    let Some(role) = role(room.role, Menu::new("邀请协作者", room.title.clone()))? else {
        return Ok(());
    };
    println!("每位同时在线的协作者使用不同的中继 ID。双方需要已有的 JWM 中继配置。");
    let target = ask("中继 ID 或 ID@主机:端口")?;
    let path = ask("新邀请文件的保存路径 · 只交给这位协作者")?;
    if path.is_empty() || target.is_empty() {
        return Ok(());
    }
    relay::invite(
        room.id.clone(),
        RelayArgs {
            relay: Some(target.parse()?),
            relay_key_file: None,
        },
        path.into(),
        role,
    )
}

fn confirm_pool(peer: &str, grant: Role, heading: &str) -> RemoteResult<bool> {
    let mut m = Menu::new("确认共享", heading.into());
    m.note(
        Tone::Body,
        format!("共享范围  ·  本机 + {peer}  ·  {}", ui::access(grant)),
    );
    m.note(
        Tone::Hint,
        "共享实时画面与可用历史，最多同时接入 4 个公网镜像。",
    );
    if grant == Role::Edit {
        m.note(Tone::Alert, "对方可以用你的账户执行命令。");
    }
    m.choice('y', Tone::Live, format!("发布到 {peer}"));
    m.choice('q', Tone::Quiet, "取消");
    Ok(m.choose("输入 y 确认，回车取消", ask)? == "y")
}

fn preview(app: wire::App, pane: &wire::Pane, native: bool) -> RemoteResult<Option<Summary>> {
    let response = setup_request(app, || Request::Preview {
        pane: pane.id.clone(),
    })?;
    let Response::Preview { frame } = response else {
        return Err("missing pane preview".into());
    };
    let mut menu = Menu::new(
        "共享预览",
        format!(
            "{}  #{}  ·  PID {}",
            ui::app_name(pane.app),
            pane.number,
            pane.pid
        ),
    );
    menu.note(Tone::Heading, "最近的输出");
    let (width, height) = ui::size();
    let lines: Vec<_> = frame
        .rows
        .iter()
        .map(|r| r.iter().map(|run| run.0.as_str()).collect::<String>())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if lines.is_empty() {
        menu.note(Tone::Body, "  （空白窗格）");
    }
    for line in &lines[lines
        .len()
        .saturating_sub(height.saturating_sub(10).clamp(1, 6))..]
    {
        menu.note(
            Tone::Body,
            format!("  │ {}", ui::fit(line, width.saturating_sub(5).min(88))),
        );
    }
    menu.note(Tone::Body, "");
    menu.note(Tone::Hint, "会共享实时输出和历史，请先核对内容。");
    let limit = if frame.writable {
        Role::Edit
    } else {
        Role::Propose
    };
    let default = format!("{} · #{}", ui::app_name(pane.app), pane.number);
    let pair = if native {
        pool::Pair::load().ok().flatten()
    } else {
        None
    };
    if native {
        menu.note(Tone::Heading, "本机共享池  ·  仅当前用户");
    }
    role_choices(limit, &mut menu);
    if let Some(pair) = &pair {
        menu.note(Tone::Heading, format!("本机 + {}  ·  已配对", pair.peer));
        menu.choice('v', Tone::Focus, "公网只读  ·  共享 2 小时");
        menu.choice('t', Tone::Focus, "公网提案  ·  可讨论，不能执行命令");
        if frame.writable {
            menu.choice('w', Tone::Live, "公网可控  ·  共享 2 小时");
        }
    }
    let choice = menu.choose("选择权限 · 直接回车取消  ›", ask)?;
    let (role, title, peer) = if let Some(pair) = pair
        && (matches!(choice.as_str(), "v" | "t") || (choice == "w" && frame.writable))
    {
        let grant = match choice.as_str() {
            "v" => Role::View,
            "t" => Role::Propose,
            _ => Role::Edit,
        };
        if !confirm_pool(&pair.peer, grant, &default)? {
            return Ok(None);
        }
        (
            grant,
            format!("{} · {default}", pair.local),
            Some(pair.peer),
        )
    } else {
        let Some(role) = parse_role(limit, &choice)? else {
            return Ok(None);
        };
        let title = ask(&format!("会话名 [{default}]"))?;
        (role, if title.is_empty() { default } else { title }, None)
    };
    let room = share(app, pane.id.clone(), Some(title), role, 120)?;
    if let Some(peer) = peer
        && let Err(e) = browser::publish(&room.id, role, &peer)
    {
        let stopped = Client::connect(app).and_then(|mut c| {
            c.exchange(Request::Stop {
                id: room.id.clone(),
            })
        });
        if !matches!(stopped, Ok(Response::Ok)) {
            return Err(format!("未确认公网发布和回退，请核对会话 {} · {e}", room.id).into());
        }
        return Err(format!("公网发布失败，已结束本次共享 · {e}").into());
    }
    Ok(Some(room))
}

// Native command tabs can close on exit. Keep setup failures readable,
// without delaying scripts, a normal detach or a revoked session.
pub(super) fn interactive<T>(result: RemoteResult<T>) -> RemoteResult<T> {
    if let Err(error) = &result
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
    {
        println!("共享会话 · {error}");
        let _ = ask("回车关闭");
    }
    result
}

fn action_menu(source: &status::Source, activity: Option<&Activity>) -> Menu {
    let room = &source.room;
    let heading = if activity.is_some() {
        "共享中"
    } else {
        "状态待确认"
    };
    let mut menu = Menu::new(heading, room.title.clone());
    menu.note(
        if activity.is_some_and(|a| a.input_paused == Some(true)) {
            Tone::Alert
        } else {
            Tone::Strong
        },
        format!(
            "{} #{}  ·  {}  ·  {}",
            ui::app_name(source.pane.app),
            source.pane.number,
            if activity.is_some_and(|a| a.input_paused == Some(true)) {
                "输入已暂停"
            } else {
                ui::access(room.role)
            },
            &room.id[..8]
        ),
    );
    let sealed = activity
        .and_then(|a| a.admission.as_ref())
        .is_some_and(|a| a.sealed);
    if let Some(info) = activity {
        menu.note(Tone::Heading, info.summary());
        if info.members.is_empty() {
            menu.note(
                Tone::Body,
                if sealed {
                    "接入已锁定 · 新连接和重连均被拒绝"
                } else {
                    "等待加入 · 可关闭管理页，请保留源标签"
                },
            );
        } else {
            menu.note(Tone::Body, format!("成员  {}", info.members.join(" · ")));
        }
    } else {
        menu.note(Tone::Hint, "未能读取状态，共享可能已结束");
        menu.note(Tone::Body, "输入 r 刷新，或按 Esc 返回");
    }
    if source.has_admission {
        menu.choice(
            'g',
            if sealed { Tone::Alert } else { Tone::Focus },
            if sealed {
                "成员管理  ·  已锁定接入，移除成员或解锁"
            } else if source.has_writer && room.role == Role::Edit {
                "成员管理  ·  指定主笔、锁定接入与移除"
            } else {
                "成员管理  ·  权限、锁定接入与移除"
            },
        );
    } else {
        menu.note(Tone::Body, "");
    }
    if !sealed {
        let missing = source
            .peers()
            .filter(|&app| !activity.is_some_and(|info| info.online(app)))
            .count();
        let action = if activity.is_none() {
            "刷新并补齐其余四端".into()
        } else if missing == 0 {
            "四端已在线 · 再次核对".into()
        } else {
            format!("补齐 {missing} 个终端")
        };
        menu.choice(
            '5',
            Tone::Live,
            format!("{action}    ·  跳过在线的同名终端"),
        );
        for (key, app) in ('6'..='9').zip(source.peers()) {
            let name = ui::app_name(app);
            let (tone, mark) = match activity {
                Some(info) if info.online(app) => (Tone::Live, "● 在线  ·  另开一个镜像"),
                _ => (Tone::Quiet, "○ 新开镜像"),
            };
            menu.choice(key, tone, format!("{name:<8} {mark}"));
        }
    }
    if let Ok(Some(pair)) = pool::Pair::load()
        && let Ok(status) = browser::inspect(source.broker, &room.id, pool::Action::Inspect)
    {
        if let Some(role) = status.role {
            let state = if status.occupied {
                "已接入"
            } else if status.ready {
                "等待接入"
            } else {
                "连接中"
            };
            menu.choice(
                'x',
                Tone::Alert,
                format!(
                    "撤回公网共享  ·  {}  ·  {}  ·  {state}",
                    pair.peer,
                    ui::access(role)
                ),
            );
        } else if !sealed {
            menu.choice(
                'w',
                Tone::Focus,
                format!("发布到配对设备 {}  ·  {}", pair.peer, ui::access(room.role)),
            );
        }
    }
    if !sealed {
        menu.choice('4', Tone::Quiet, "在此镜像");
        menu.choice('1', Tone::Focus, "进入提案板");
        menu.choice('2', Tone::Focus, "邀请中继协作者");
    }
    if source.has_controls {
        if room.role == Role::Edit {
            menu.choice('p', Tone::Quiet, "暂停共享输入  ·  仍可浏览和提案");
            menu.choice('u', Tone::Alert, "恢复共享输入  ·  需要确认");
        }
        menu.choice('+', Tone::Focus, "延长共享时间");
    }
    menu.choice('r', Tone::Quiet, "刷新在线状态");
    menu.choice('3', Tone::Alert, "结束共享    ·  保留源窗格");
    menu.note(Tone::Body, "");
    menu
}

// Keep each page immutable until the owner acts or refreshes. Display
// names and page positions are never sent back as connection identifiers.
fn members(source: &status::Source) -> RemoteResult<()> {
    let mut page = 0;
    let mut info = source.control(Control::Members)?;
    let writer_available = source.has_writer && source.room.role == Role::Edit;
    let mut assigning = false;
    loop {
        let access = info.admission.as_ref().ok_or("成员管理不可用")?;
        let mut menu = Menu::new("成员管理", source.room.title.clone());
        menu.note(Tone::Heading, info.summary());
        menu.note(Tone::Hint, "显示名由成员填写。连接编号只在本次共享中有效。");
        let per_page = ui::size().1.saturating_sub(14).clamp(1, 8);
        let pages = access.connections.len().div_ceil(per_page).max(1);
        page = page.min(pages - 1);
        let start = page * per_page;
        let rows = &access.connections[start..(start + per_page).min(access.connections.len())];
        if assigning {
            menu.note(
                Tone::Focus,
                "选择一位在线编辑者作为主笔，其余成员继续浏览和提案。",
            );
            menu.note(Tone::Alert, "主笔离开自动暂停输入。指定主笔不会解除暂停。");
        } else if access.sealed {
            menu.note(
                Tone::Alert,
                "已拒绝新连接和重连。选择一位成员可移除该连接。",
            );
        } else {
            menu.note(
                Tone::Body,
                "允许加入。锁定后可单独移除成员，已有连接继续工作。",
            );
        }
        for (i, c) in rows.iter().enumerate() {
            let row = format!(
                "#{}  ·  {}  ·  {}{}{}",
                c.member,
                ui::access(c.role),
                if access.writer == Some(c.member) {
                    "主笔  ·  "
                } else {
                    ""
                },
                if c.focused { "专注中  ·  " } else { "" },
                c.name
            );
            if (assigning && c.role == Role::Edit) || (!assigning && access.sealed) {
                menu.choice((b'1' + i as u8) as char, Tone::Quiet, row);
            } else {
                menu.note(Tone::Strong, row);
            }
        }
        if pages > 1 {
            menu.choice(
                'n',
                Tone::Quiet,
                format!("下一页  ·  {}/{}  ·  b 上一页", page + 1, pages),
            );
        }
        if assigning {
            menu.choice('q', Tone::Quiet, "返回成员管理");
        } else if access.sealed {
            menu.choice('u', Tone::Alert, "解锁接入  ·  原有邀请和发布将重新生效");
        } else {
            menu.choice('l', Tone::Focus, "锁定接入  ·  暂时从共享池隐藏");
        }
        if writer_available && !assigning {
            menu.choice('w', Tone::Focus, "指定主笔  ·  仅此编辑者可输入");
            if access.writer.is_some() {
                menu.choice('a', Tone::Alert, "取消指定主笔  ·  恢复编辑者轮流输入");
            }
        }
        menu.choice('r', Tone::Quiet, "刷新成员");
        let choice = menu.choose("选择操作 · 回车返回", ask)?;
        info = match choice.as_str() {
            "" | "q" if assigning => {
                assigning = false;
                continue;
            }
            "" | "q" => return Ok(()),
            "w" if writer_available && !assigning => {
                assigning = true;
                continue;
            }
            "a" if !assigning && access.writer.is_some() => {
                if ask("允许所有编辑者轮流输入，保持现有暂停状态。输入 edit 确认")? != "edit"
                {
                    continue;
                }
                source.control(Control::ClearWriter)?
            }
            "r" => source.control(Control::Members)?,
            "n" => {
                page = (page + 1) % pages;
                continue;
            }
            "b" => {
                page = (page + pages - 1) % pages;
                continue;
            }
            number if assigning => {
                let Some(c) = number
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|i| rows.get(i))
                    .filter(|c| c.role == Role::Edit)
                else {
                    continue;
                };
                if ask(&format!(
                    "指定主笔 #{}（{}），输入 writer 确认",
                    c.member, c.name
                ))? != "writer"
                {
                    continue;
                }
                assigning = false;
                match source.control(Control::Assign { member: c.member }) {
                    Ok(info) => info,
                    Err(error) => {
                        ask(&format!("主笔未确认 · {error} · 回车刷新"))?;
                        source.control(Control::Members)?
                    }
                }
            }
            "l" if !access.sealed => source.control(Control::Seal { sealed: true })?,
            "u" if access.sealed => {
                if ask("有效邀请与发布均可再次加入，输入 open 解锁")? != "open" {
                    continue;
                }
                source.control(Control::Seal { sealed: false })?
            }
            number if access.sealed => {
                let Some(c) = number
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|i| rows.get(i))
                else {
                    continue;
                };
                let prompt = format!("移除连接 #{}（{}），输入 remove 确认", c.member, c.name);
                if ask(&prompt)? != "remove" {
                    continue;
                }
                match source.control(Control::Remove { member: c.member }) {
                    Ok(info) => info,
                    Err(error) => {
                        ask(&format!("移除未确认 · {error} · 回车刷新"))?;
                        source.control(Control::Members)?
                    }
                }
            }
            _ => continue,
        };
    }
}

fn existing(room: &Summary) -> RemoteResult<bool> {
    let source = status::Source::find(Some(&room.id))?;
    loop {
        let activity = source.activity();
        if let Err(error) = &activity {
            println!("成员暂不可用 · {error}");
        }
        let mut menu = action_menu(&source, activity.as_ref().ok());
        if source.has_activity {
            let origin = source.clone();
            menu.update_with(move || action_menu(&origin, origin.activity().as_ref().ok()));
        }
        match menu
            .choose("输入编号或应用名 · 回车返回  ›", ask)?
            .to_ascii_lowercase()
            .as_str()
        {
            "r" => continue,
            "g" if source.has_admission => {
                members(&source)?;
                continue;
            }
            "w" => {
                let pair = pool::Pair::required()?;
                if confirm_pool(&pair.peer, room.role, &room.title)? {
                    browser::publish(&room.id, room.role, &pair.peer)?;
                }
                continue;
            }
            "x" => {
                browser::change(&room.id, pool::Action::Withdraw)?;
                continue;
            }
            "p" if room.role == Role::Edit && source.has_controls => {
                source.control(Control::Pause)?;
                continue;
            }
            "u" if room.role == Role::Edit && source.has_controls => {
                if ask("恢复后编辑者可执行命令，输入 edit 确认")? == "edit" {
                    source.control(Control::Resume)?;
                }
                continue;
            }
            "+" if source.has_controls => {
                let value = ask("增加几分钟？剩余时间最多 24 小时，直接回车取消")?;
                if !value.is_empty() {
                    let minutes = value.parse().map_err(|_| "请输入整数分钟")?;
                    source.control(Control::Extend { minutes })?;
                }
                continue;
            }
            "1" => join(Some(room.id.clone()), None)?,
            "2" => invite(room)?,
            "3" => {
                if ask("结束会断开所有协作者，原窗格继续运行。输入 stop 确认")? != "stop"
                {
                    return Ok(false);
                }
                super::run(Some(Action::Stop {
                    session: room.id.clone(),
                    json: false,
                }))?;
            }
            "4" => {
                Target {
                    session: Some(room.id.clone()),
                    name: "mirror".into(),
                    invite: None,
                    relay_key_file: None,
                }
                .mirror()?;
            }
            "" | "q" => return Ok(false),
            value => {
                let targets = match value {
                    "5" | "all" | "missing" => open::Targets::Missing,
                    "6" | "7" | "8" | "9" => {
                        let index = usize::from(value.as_bytes()[0] - b'6');
                        let app = source.peers().nth(index).ok_or("目标应用不可用")?;
                        open::targets(app.name())?
                    }
                    _ => match open::targets(value) {
                        Ok(targets) => targets,
                        Err(_) => {
                            println!("未识别目标。输入 5 补齐，或输入列表中的编号。");
                            continue;
                        }
                    },
                };
                open::run(Some(&room.id), targets, false)?;
            }
        }
        return Ok(true);
    }
}

pub(super) fn manage(id: &str) -> RemoteResult<()> {
    if !wire::valid_pane(id) {
        return Err("请从要共享的标签打开菜单".into());
    }
    // A brand new tab can precede its registration by a catalog heartbeat.
    let start = std::time::Instant::now();
    loop {
        let local = catalogs()?;
        if local.is_empty() {
            return Err(NO_BROKER.into());
        }
        for (app, catalog) in local {
            let Some(pane) = catalog.panes.iter().find(|p| p.id == id) else {
                continue;
            };
            if let Some(room) = catalog.sessions.iter().find(|s| s.pane == id) {
                existing(room)?;
            } else if let Some(room) = preview(app, pane, true)? {
                println!("\n共享有效期 2 小时。关闭管理标签不影响共享。");
                existing(&room)?;
            }
            return Ok(());
        }
        if start.elapsed() >= Duration::from_secs(3) {
            return Err("窗格未连接，请检查服务的应用范围".into());
        }
        thread::sleep(Duration::from_millis(150));
    }
}

fn select_mirror(target: &mut Target) -> RemoteResult<bool> {
    let filter = target.session.as_deref();
    if target.invite.is_some()
        || filter.is_some_and(|app| !APPS.iter().any(|a| a.name().eq_ignore_ascii_case(app)))
    {
        return Ok(true);
    }
    let catalogs = catalogs()?;
    let candidates: Vec<_> = shared(&catalogs)
        .filter(|(pane, _)| filter.is_none_or(|app| pane.app.name().eq_ignore_ascii_case(app)))
        .collect();
    if let [(_, only)] = candidates.as_slice() {
        target.session = Some(only.id.clone());
        return Ok(true);
    }
    if candidates.is_empty() {
        let message = if catalogs.is_empty() {
            NO_BROKER
        } else {
            "没有符合条件的共享会话。请先右键源标签开启共享。"
        };
        if filter.is_some() || !io::stdin().is_terminal() {
            return Err(message.into());
        }
        println!("{message}");
    } else {
        println!("选择镜像来源");
        for (i, (pane, room)) in candidates.iter().enumerate() {
            println!(
                "  {}  {}  PID {}  #{}  {}  {}  {}",
                i + 1,
                pane.app.name(),
                pane.pid,
                pane.number,
                room.title,
                room.role.label(),
                &room.id[..8]
            );
        }
    }
    let prompt = if candidates.is_empty() {
        "i 用邀请文件连接 · 回车取消"
    } else {
        "输入编号 · i 用邀请文件连接 · 回车取消"
    };
    match ask(prompt)?.as_str() {
        "" => return Ok(false),
        "i" => {
            let path = ask("邀请文件路径")?;
            if path.is_empty() {
                return Ok(false);
            }
            target.session = None;
            target.invite = Some(path.into());
        }
        value => {
            let (_, room) = value
                .parse::<usize>()
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| candidates.get(i))
                .ok_or("无效编号")?;
            target.session = Some(room.id.clone());
        }
    }
    Ok(true)
}

pub(super) fn mirror(mut target: Target) -> RemoteResult<()> {
    if !interactive(select_mirror(&mut target))? {
        return Ok(());
    }
    target.mirror()
}

pub(super) fn run() -> RemoteResult<()> {
    loop {
        let catalogs = catalogs()?;
        let mut panes = vec![];
        println!("\n五终端  /  共享会话\n");
        for (app, catalog) in &catalogs {
            for pane in &catalog.panes {
                let room = catalog.sessions.iter().find(|r| r.pane == pane.id);
                panes.push((*app, pane, room));
                let number = panes.len();
                print!(
                    "  {number:>2}  {:<7}  PID {:<7}  #{:<3}",
                    pane.app.name(),
                    pane.pid,
                    pane.number
                );
                if let Some(room) = room {
                    println!(
                        "  ● {}  {}  {}",
                        room.title,
                        room.role.label(),
                        &room.id[..8]
                    );
                } else {
                    println!("  ○ {}  {}", &pane.id[..8], pane.label);
                }
            }
        }
        if catalogs.is_empty() {
            println!(
                "未发现支持共享会话的本机服务。若已有旧版手机服务，请先升级。\n  b   在这里启动本机服务"
            );
        } else if panes.is_empty() {
            println!("等待终端连接，请稍后刷新。");
        } else {
            println!("\n  ○  选中后预览并共享    ●  加入、邀请或结束");
        }
        let choice = ask("输入编号 · r 刷新 · i 用邀请文件加入 · q 退出")?;
        match choice.as_str() {
            "" | "q" => return Ok(()),
            "r" => continue,
            "b" if catalogs.is_empty() => {
                let edit = ask("允许创建可编辑会话请输入 edit，回车仅开启只读和提案")? == "edit";
                return serve(apps("all")?, edit);
            }
            "i" => {
                let path = ask("邀请文件路径")?;
                if !path.is_empty() {
                    return join(None, Some(path.into()));
                }
                continue;
            }
            _ => {}
        }
        let Some((app, pane, room)) = choice
            .parse::<usize>()
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| panes.get(i))
            .copied()
        else {
            println!("请按列表中的编号选择。");
            continue;
        };
        if let Some(room) = room {
            if existing(room)? {
                return Ok(());
            }
        } else {
            if let Some(room) = preview(app, pane, true)? {
                receipt(&room, 120);
            }
            return Ok(());
        }
    }
}
