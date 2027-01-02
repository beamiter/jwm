//! Interactive owner actions. Row numbers are just a presentation detail:
//! every action below uses the full UUID from the exact list the user saw.
use super::*;
use crate::phone::terminal::APPS;
use unicode_width::UnicodeWidthStr;

fn ask(prompt: &str) -> RemoteResult<String> {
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

fn role(limit: Role) -> RemoteResult<Option<Role>> {
    println!("  1  只读    查看画面、历史和提案");
    if limit >= Role::Propose {
        println!("  2  提案    还可提出方案，提案不会送入终端");
    }
    if limit == Role::Edit {
        println!("  3  编辑    还可输入、执行命令，拥有该终端的账户权限");
    }
    Ok(match ask("选择权限 · 直接回车取消")?.as_str() {
        "1" => Some(Role::View),
        "2" if limit >= Role::Propose => Some(Role::Propose),
        "3" if limit == Role::Edit && ask("确认授予命令执行权限，请输入 edit")? == "edit" => {
            Some(Role::Edit)
        }
        _ => None,
    })
}

fn invite(room: &Summary) -> RemoteResult<()> {
    let Some(role) = role(room.role)? else {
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

fn preview(app: wire::App, pane: &wire::Pane) -> RemoteResult<Option<Summary>> {
    let response = Client::connect(app)?.exchange(Request::Preview {
        pane: pane.id.clone(),
    })?;
    let Response::Preview { frame } = response.result()? else {
        return Err("missing pane preview".into());
    };
    println!(
        "\n{}  PID {}  #{}  ·  末尾预览",
        pane.app.name(),
        pane.pid,
        pane.number
    );
    let lines: Vec<_> = frame
        .rows
        .iter()
        .map(|r| r.iter().map(|run| run.0.as_str()).collect::<String>())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if lines.is_empty() {
        println!("  （空白窗格）");
    }
    for line in &lines[lines.len().saturating_sub(6)..] {
        let short = viewer::slice(line, 0, 68);
        println!("  │ {short}{}", if line.width() > 68 { "…" } else { "" });
    }
    println!("共享范围包括本窗格的实时输出和可回看的历史。请先核对内容。");
    let Some(role) = role(if frame.writable {
        Role::Edit
    } else {
        Role::Propose
    })?
    else {
        return Ok(None);
    };
    let default = format!("{} · #{}", pane.app.name(), pane.number);
    let title = ask(&format!("会话名 [{default}]"))?;
    let room = share(
        app,
        pane.id.clone(),
        Some(if title.is_empty() { default } else { title }),
        role,
        120,
    )?;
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

fn existing(room: &Summary) -> RemoteResult<bool> {
    let accent = |s: &str| {
        if io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
            format!("\x1b[1;36m{s}\x1b[0m")
        } else {
            s.to_owned()
        }
    };
    let role = match room.role {
        Role::View => "只读",
        Role::Propose => "提案",
        Role::Edit => "可编辑",
    };
    println!(
        "\n{}  {}  ·  {role}  ·  {}",
        accent("共享中"),
        room.title,
        &room.id[..8]
    );
    println!(
        "\n{}  anvil   forge   ember   frost   aether",
        accent("打开镜像")
    );
    println!(
        "          输入 {} 同时打开其余四端，或用 {} 指定多端。",
        accent("all"),
        accent("ember,forge")
    );
    println!("\n其他操作  1 提案协作    2 邀请中继协作者    3 结束共享    4 在此镜像");
    match ask("输入目标应用或操作编号 · 回车返回  ›")?.as_str() {
        "1" => join(Some(room.id.clone()), None)?,
        "2" => invite(room)?,
        "3" if ask("结束会断开所有协作者，原窗格继续运行。输入 stop 确认")? == "stop" =>
        {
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
        value if !value.is_empty() && value != "3" => {
            open::run(&room.id, open::targets(value)?, false)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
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
            } else if let Some(room) = preview(app, pane)? {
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
            if let Some(room) = preview(app, pane)? {
                receipt(&room, 120);
            }
            return Ok(());
        }
    }
}
