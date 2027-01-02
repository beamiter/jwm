//! Keep one immutable snapshot per selection. Never re-resolve row numbers,
//! application names or a title after refresh, window launch or reconnect.
use super::*;
use crate::phone::terminal::{APPS, opening};
use std::collections::BTreeSet;
use ui::Tone;
use viewer::menu::Menu;

pub(super) fn change(id: &str, action: pool::Action) -> RemoteResult<pool::Status> {
    let (app, id) = find(id, true)?;
    inspect(app, &id, action)
}

pub(super) fn inspect(
    app: wire::App,
    id: &str,
    action: pool::Action,
) -> RemoteResult<pool::Status> {
    match Client::connect(app)?
        .exchange(Request::Pool {
            id: id.into(),
            action,
        })?
        .result()?
    {
        Response::Pool { status_info } => Ok(status_info),
        _ => Err("请更新共享服务后重试".into()),
    }
}

pub(super) fn publish(id: &str, role: Role, peer: &str) -> RemoteResult<()> {
    let (broker, id) = find(id, true)?;
    let mut status = inspect(
        broker,
        &id,
        pool::Action::Publish {
            role,
            peer: peer.into(),
        },
    )?;
    for _ in 0..15 {
        if status.ready || status.role.is_none() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
        status = inspect(broker, &id, pool::Action::Inspect)?;
    }
    if status.role.is_none() {
        return Err("中继注册失败，请检查配对和中继配置".into());
    }
    println!(
        "{}  ·  {}  ·  {}  ·  {}",
        &id[..8],
        peer,
        ui::access(role),
        if status.ready {
            "已发布"
        } else {
            "正在连接中继，请在管理页核对状态"
        }
    );
    Ok(())
}

#[derive(Serialize)]
struct Row {
    origin: String,
    #[serde(flatten)]
    entry: pool::Entry,
}

impl Row {
    fn slot(&self) -> Option<&str> {
        (!self.entry.slot.is_empty()).then_some(self.entry.slot.as_str())
    }
    fn text(&self, width: usize) -> String {
        let e = &self.entry;
        let mut access = ui::access(e.role).to_owned();
        if e.paused {
            access.push_str(" · 已暂停");
        }
        if e.occupied {
            access.push_str(" · 已接入");
        }
        let origin = if self.slot().is_some() {
            self.origin.as_str()
        } else {
            "本机"
        };
        let app = ui::app_name(e.app);
        let id = &e.id[..8];
        let number = e.number;
        if width < 52 {
            let status = if e.occupied {
                "已接入"
            } else if e.paused {
                "已暂停"
            } else {
                &access
            };
            return format!("{id} {status} {origin} {app}#{number}");
        }
        let mut row = format!("{origin} · {app} #{number} · {access} · {id}");
        let default = format!("{app} · #{number}");
        if e.title != default && e.title != format!("{origin} · {default}") {
            row.push_str(" · ");
            row.push_str(&e.title);
        }
        if let Some(s) = e.remaining_seconds {
            row.push_str(&format!(" · {}m", s.div_ceil(60)));
        }
        row
    }
}

#[derive(Serialize)]
struct Snapshot {
    sessions: Vec<Row>,
    peer: Option<String>,
    remote_status: &'static str,
}

fn discover(local_only: bool) -> RemoteResult<Snapshot> {
    let mut snap = Snapshot {
        sessions: vec![],
        peer: None,
        remote_status: "local_only",
    };
    let mut pending = None;
    if !local_only {
        match pool::Pair::load() {
            Ok(Some(pair)) => {
                snap.peer = Some(pair.peer.clone());
                let (tx, rx) = std::sync::mpsc::channel();
                thread::Builder::new()
                    .name("pool-probe".into())
                    .spawn(move || {
                        let _ = tx.send(pair.probe());
                    })?;
                pending = Some(rx);
            }
            Ok(None) => snap.remote_status = "unpaired",
            Err(_) => snap.remote_status = "invalid_config",
        }
    }
    let catalogs = catalogs()?;
    for (app, catalog) in &catalogs {
        let checked = catalog
            .has_controls
            .then(|| pool::activities(*app, catalog.sessions.iter().map(|r| r.id.as_str())));
        for room in &catalog.sessions {
            let Some(pane) = catalog.panes.iter().find(|p| p.id == room.pane) else {
                continue;
            };
            let activity = checked.as_ref().and_then(|replies| replies.get(&room.id));
            if catalog.has_controls && activity.is_none() {
                continue;
            }
            snap.sessions.push(Row {
                origin: "local".into(),
                entry: pool::Entry {
                    id: room.id.clone(),
                    slot: String::new(),
                    app: pane.app,
                    number: pane.number,
                    title: room.title.clone(),
                    role: room.role,
                    occupied: false,
                    paused: activity.and_then(|a| a.input_paused).unwrap_or(false),
                    remaining_seconds: activity.and_then(|a| a.remaining_seconds),
                },
            });
        }
    }
    if let Some(rx) = pending {
        match rx.recv_timeout(Duration::from_millis(2700)) {
            Ok(Ok(rows)) => {
                snap.remote_status = "online";
                for entry in rows {
                    snap.sessions.push(Row {
                        origin: snap.peer.clone().unwrap(),
                        entry,
                    });
                }
            }
            _ => snap.remote_status = "unavailable",
        }
    }
    snap.sessions.sort_by(|a, b| {
        let key = |r: &Row| (r.slot().is_some(), r.entry.app, r.entry.number);
        key(a).cmp(&key(b)).then(a.entry.id.cmp(&b.entry.id))
    });
    Ok(snap)
}

impl Snapshot {
    fn heading(&self) -> String {
        let local = self.sessions.iter().filter(|s| s.slot().is_none()).count();
        let other = match self.remote_status {
            "online" => format!(
                "{} {}",
                self.peer.as_deref().unwrap_or_default(),
                self.sessions.len() - local
            ),
            "unavailable" => format!(
                "{} 暂无发布或离线",
                self.peer.as_deref().unwrap_or_default()
            ),
            "invalid_config" => "请检查配对配置".into(),
            "unpaired" => "未配对".into(),
            _ => "仅本机".into(),
        };
        format!("本机 {local}  ·  {other}")
    }
}

pub(super) fn probe(local: bool, json: bool) -> RemoteResult<()> {
    let snap = discover(local)?;
    if json {
        return line(&snap);
    }
    println!("共享池  ·  {}", snap.heading());
    for row in &snap.sessions {
        println!("{}", row.text(usize::MAX));
    }
    Ok(())
}

pub(super) fn remote(id: &str, slot: &str, name: &str) -> RemoteResult<()> {
    if !wire::valid_pane(id) {
        return Err("需要完整的会话 ID".into());
    }
    pool::Pair::required()?;
    let endpoint = Endpoint {
        destination: Destination::Relay(pool::mirror(slot)?),
        id: id.into(),
        name: name.into(),
    };
    let (client, state) = endpoint.join()?;
    viewer::run(client, state, Some(Arc::new(endpoint)))
}

// Open the first selected session here, the others in the same kind of
// terminal. Each process owns its input, transport, resize and detach state.
fn open(rows: &[Row], selected: &BTreeSet<usize>, name: &str) -> RemoteResult<()> {
    let app = APPS
        .into_iter()
        .find(|a| a.name().eq_ignore_ascii_case(name))
        .ok_or("请选择五终端中的一个作为镜像应用")?;
    if selected.is_empty() || selected.len() > 8 {
        return Err("一次请选择 1 到 8 个会话".into());
    }
    let mut chosen = selected
        .iter()
        .map(|&i| {
            rows.get(i)
                .filter(|r| !r.entry.occupied)
                .ok_or("会话已接入或编号无效，请刷新")
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter();
    let first = chosen.next().unwrap();
    let mut failures = Vec::new();
    for row in chosen {
        if let Err(e) = opening::launch_pool_mirror(app, &row.entry.id, row.slot()) {
            failures.push(format!("{} · {e}", &row.entry.id[..8]));
        }
    }
    if !failures.is_empty() {
        println!("以下镜像未启动，其余窗口保留\n{}", failures.join("\n"));
        picker::ask("回车继续")?;
    }
    match first.slot() {
        Some(slot) => remote(&first.entry.id, slot, name),
        None => Target {
            session: Some(first.entry.id.clone()),
            invite: None,
            relay_key_file: None,
            name: name.into(),
        }
        .mirror(),
    }
}

fn by_id(rows: &[Row], ids: &str) -> RemoteResult<BTreeSet<usize>> {
    ids.split(',')
        .map(|s| {
            let s = s.trim();
            if s.len() < 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("请使用至少六位的会话 ID".into());
            }
            let mut hits = rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.entry.id.starts_with(s));
            match (hits.next(), hits.next()) {
                (Some((i, _)), None) => Ok(i),
                _ => Err("会话不存在或前缀不唯一，请重新发现".into()),
            }
        })
        .collect()
}

fn numbers(value: &str, len: usize) -> Option<BTreeSet<usize>> {
    value
        .split(',')
        .map(|n| {
            n.trim()
                .parse::<usize>()
                .ok()?
                .checked_sub(1)
                .filter(|&i| i < len)
        })
        .collect()
}

pub(super) fn browse(name: &str, local: bool, ids: Option<&str>) -> RemoteResult<()> {
    loop {
        if ids.is_none() && io::stdout().is_terminal() {
            println!("正在查找共享会话…");
        }
        let snap = discover(local)?;
        let rows = &snap.sessions;
        if let Some(ids) = ids {
            return open(rows, &by_id(rows, ids)?, name);
        }
        let mut selected = BTreeSet::<usize>::new();
        let mut multi = false;
        let mut page = 0;
        let mut notice = "";
        let per_page = ui::size().1.saturating_sub(14).clamp(1, 8);
        let pages = rows.len().div_ceil(per_page).max(1);
        loop {
            let start = page * per_page;
            let visible = &rows[start..(start + per_page).min(rows.len())];
            let mut menu = Menu::new("共享池", snap.heading());
            if rows.is_empty() {
                menu.note(
                    Tone::Hint,
                    "暂无可加入的会话，请在源标签右键选择 Share to Pool。",
                );
            } else {
                menu.note(
                    Tone::Heading,
                    if multi {
                        format!("已选 {} / 8   ·   点击勾选或取消", selected.len())
                    } else {
                        "选择一个直接进入，或多选后分别打开".into()
                    },
                );
                for (i, row) in visible.iter().enumerate() {
                    let mark = if selected.contains(&(start + i)) {
                        "✓ "
                    } else if multi {
                        "○ "
                    } else {
                        ""
                    };
                    menu.choice(
                        (b'1' + i as u8) as char,
                        if row.entry.occupied {
                            Tone::Quiet
                        } else if row.slot().is_some() {
                            Tone::Focus
                        } else {
                            Tone::Live
                        },
                        format!("{mark}{}", row.text(ui::size().0.saturating_sub(12))),
                    );
                }
                if pages > 1 {
                    menu.choice(
                        'n',
                        Tone::Quiet,
                        format!("下一页  ·  {}/{}  ·  b 上一页", page + 1, pages),
                    );
                }
                if multi {
                    menu.choice(
                        'o',
                        Tone::Live,
                        format!("打开已选的 {} 个会话  ·  独立输入", selected.len()),
                    );
                    menu.choice('a', Tone::Focus, "选中本页可接入的会话");
                }
                menu.choice(
                    'm',
                    Tone::Focus,
                    if multi {
                        "取消多选"
                    } else {
                        "多选会话  ·  分窗口控制"
                    },
                );
            }
            menu.choice('r', Tone::Quiet, "重新发现  ·  清空选择");
            menu.choice('i', Tone::Quiet, "用邀请文件连接");
            if !notice.is_empty() {
                menu.note(Tone::Alert, notice)
            }
            let choice = menu.choose("编号或 1,3  ·  回车返回", picker::ask)?;
            notice = "";
            match choice.to_ascii_lowercase().as_str() {
                "" | "q" => return Ok(()),
                "r" => break,
                "m" => {
                    multi = !multi;
                    selected.clear()
                }
                "n" => page = (page + 1) % pages,
                "b" => page = (page + pages - 1) % pages,
                "a" if multi => {
                    let mut next = selected.clone();
                    next.extend(
                        visible
                            .iter()
                            .enumerate()
                            .filter(|(_, r)| !r.entry.occupied)
                            .map(|(i, _)| start + i),
                    );
                    if next.len() > 8 {
                        notice = "一次最多打开 8 个镜像"
                    } else {
                        selected = next
                    }
                }
                "o" if multi && !selected.is_empty() => return open(rows, &selected, name),
                "i" => {
                    let path = picker::ask("邀请文件路径")?;
                    if path.is_empty() {
                        continue;
                    }
                    return Target {
                        session: None,
                        invite: Some(path.into()),
                        relay_key_file: None,
                        name: name.into(),
                    }
                    .mirror();
                }
                v => {
                    let Some(nums) = numbers(v, visible.len()) else {
                        notice = "请输入本页编号";
                        continue;
                    };
                    if nums.iter().any(|&i| visible[i].entry.occupied) {
                        notice = "已在其他窗口接入，退出那个镜像后可刷新";
                        continue;
                    }
                    let indices: BTreeSet<_> = nums.into_iter().map(|i| start + i).collect();
                    if !multi {
                        return open(rows, &indices, name);
                    }
                    let next: BTreeSet<_> =
                        selected.symmetric_difference(&indices).copied().collect();
                    if next.len() > 8 {
                        notice = "一次最多打开 8 个镜像"
                    } else {
                        selected = next
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_selection_is_bounded_and_deduplicated() {
        assert_eq!(numbers("3, 1,3", 3), Some(BTreeSet::from([0, 2])));
        for invalid in ["", "0", "1,", "1,4", "-1", "3,2a"] {
            assert!(numbers(invalid, 3).is_none());
        }
    }

    #[test]
    fn explicit_ids_must_be_unique_across_local_and_remote() {
        let row = |id: &str, slot: &str| Row {
            origin: if slot.is_empty() { "local" } else { "studio" }.into(),
            entry: pool::Entry {
                id: id.into(),
                slot: slot.into(),
                app: wire::App::Frost,
                number: 1,
                title: "job".into(),
                role: Role::Edit,
                occupied: false,
                paused: false,
                remaining_seconds: None,
            },
        };
        let rows = [row("abcdef01", ""), row("abcdef02", "paired")];
        assert!(by_id(&rows, "abcdef").is_err());
        assert!(by_id(&rows, "job").is_err());
        assert!(by_id(&rows, "abcdef01,ffffee").is_err());
        assert_eq!(
            by_id(&rows, "abcdef02, abcdef01").unwrap(),
            BTreeSet::from([0, 1])
        );
    }
}
