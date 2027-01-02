//! Keep one append-only snapshot per selection. Never re-resolve row numbers,
//! application names or a title after filtering, window launch or reconnect.
use super::*;
use crate::phone::terminal::{APPS, opening};
use std::collections::BTreeSet;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Instant;
use ui::Tone;
use viewer::menu::{Menu, QUERY_MAX};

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

// A local session ID belongs to one broker and one source process. This
// identity stays inside the picker, never in the published directory or JSON.
#[derive(Clone, PartialEq)]
struct Source {
    broker: wire::App,
    pane: String,
    pid: u32,
    writable: bool,
}

#[derive(Clone, Serialize)]
struct Row {
    origin: String,
    #[serde(skip)]
    source: Option<Source>,
    #[serde(flatten)]
    entry: pool::Entry,
}

pub(super) fn filter(value: &str) -> Result<String, &'static str> {
    if value.len() > QUERY_MAX || value.chars().any(wire::unsafe_character) {
        return Err("只支持单行搜索，最多 256 字节");
    }
    Ok(value.trim().to_owned())
}

impl Row {
    fn slot(&self) -> Option<&str> {
        (!self.entry.slot.is_empty()).then_some(self.entry.slot.as_str())
    }

    fn order(&self, other: &Self) -> std::cmp::Ordering {
        let (a, b) = (&self.entry, &other.entry);
        (a.app, a.number, &a.id).cmp(&(b.app, b.number, &b.id))
    }

    // A republish has a fresh slot, even for an unchanged room ID and title.
    // Expiry and participant count can change without changing the grant.
    fn same_share(&self, other: &Self) -> bool {
        let (a, b) = (&self.entry, &other.entry);
        self.origin == other.origin
            && self.source == other.source
            && a.id == b.id
            && a.slot == b.slot
            && a.app == b.app
            && a.number == b.number
            && a.title == b.title
            && a.role == b.role
            && a.paused == b.paused
    }

    fn matches(&self, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let e = &self.entry;
        let local = self.slot().is_none();
        let text = format!(
            "{} {} {} #{} {} {} {} {} {} {}",
            self.origin,
            e.app.name(),
            e.id,
            e.number,
            e.title,
            e.role.label(),
            ui::access(e.role),
            if local {
                "本机 local"
            } else {
                "公网 remote"
            },
            if e.occupied {
                "已满 full"
            } else {
                "可接入 free"
            },
            if e.paused { "已暂停 paused" } else { "" }
        )
        .to_lowercase();
        query
            .split_whitespace()
            .all(|word| match word.split_once(':') {
                Some(("app", app)) => e.app.name() == app,
                Some(("role", role)) => e.role.label() == role,
                Some(("from", origin)) => self.origin.eq_ignore_ascii_case(origin),
                Some(("id", id)) => !id.is_empty() && e.id.starts_with(id),
                Some(("is", state)) => match state {
                    "free" => !e.occupied,
                    "full" => e.occupied,
                    "paused" => e.paused,
                    "local" => local,
                    "remote" => !local,
                    _ => false,
                },
                _ => text.contains(word),
            })
    }

    fn text(&self, width: usize) -> String {
        let e = &self.entry;
        let local = self.slot().is_none();
        let capacity = if local { MAX_PEOPLE } else { pool::MAX_MIRRORS };
        let count = e
            .connections
            .map_or_else(String::new, |n| format!(" {n}/{capacity}"));
        let origin = if local {
            "本机"
        } else {
            self.origin.as_str()
        };
        let app = ui::app_name(e.app);
        let id = &e.id[..8];
        let number = e.number;
        let mut row = if width < 36 {
            let status = if e.occupied {
                "满"
            } else if e.paused {
                "停"
            } else {
                match e.role {
                    Role::View => "看",
                    Role::Propose => "议",
                    Role::Edit => "编",
                }
            };
            let source = if local { "本" } else { "远" };
            format!("{id} {source}{app} {status}{count} #{number}")
        } else {
            let mut access = ui::access(e.role).to_owned();
            if e.paused {
                access.push_str(" 已暂停");
            }
            access.push_str(&count);
            if e.occupied {
                access.push_str(" 已满");
            }
            if width < 52 {
                let source = if local { "本机" } else { "公网" };
                format!("{id} {source} {app} {access} #{number}")
            } else {
                format!("{id} · {app} #{number} · {access} · {origin}")
            }
        };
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
    #[serde(skip)]
    pending: Option<Pending>,
}

struct Pending {
    rx: mpsc::Receiver<RemoteResult<Vec<pool::Entry>>>,
    deadline: Instant,
}

fn discover(local_only: bool, interactive: bool) -> RemoteResult<Snapshot> {
    let mut snap = Snapshot {
        sessions: vec![],
        peer: None,
        remote_status: "local_only",
        pending: None,
    };
    if !local_only {
        match pool::Pair::load() {
            Ok(Some(pair)) => {
                snap.peer = Some(pair.peer.clone());
                let (tx, rx) = mpsc::channel();
                Menu::background("pool-probe", move || {
                    let _ = tx.send(pair.probe());
                })?;
                snap.remote_status = "probing";
                snap.pending = Some(Pending {
                    rx,
                    deadline: Instant::now() + Duration::from_millis(2700),
                });
            }
            Ok(None) => snap.remote_status = "unpaired",
            Err(_) => snap.remote_status = "invalid_config",
        }
    }
    let catalogs = catalogs()?;
    for (app, catalog) in &catalogs {
        let checked = catalog.has_controls.then(|| {
            pool::activities(
                *app,
                catalog.has_admission,
                catalog.sessions.iter().map(|r| r.id.as_str()),
            )
        });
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
                source: Some(Source {
                    broker: *app,
                    pane: pane.id.clone(),
                    pid: pane.pid,
                    writable: pane.writable,
                }),
                entry: pool::Entry {
                    id: room.id.clone(),
                    slot: String::new(),
                    app: pane.app,
                    number: pane.number,
                    title: room.title.clone(),
                    role: room.role,
                    occupied: activity.is_some_and(|a| a.members.len() >= MAX_PEOPLE),
                    connections: activity.map(|a| a.members.len()),
                    paused: activity.and_then(|a| a.input_paused).unwrap_or(false),
                    remaining_seconds: activity.and_then(|a| a.remaining_seconds),
                },
            });
        }
    }
    snap.sessions.sort_by(Row::order);
    snap.receive(!interactive);
    Ok(snap)
}

impl Snapshot {
    // Remote rows are always appended, never interleaved with local choices.
    // Only the interactive menu can run with a partial snapshot. In particular
    // --open has to check for duplicate ID prefixes on the paired host too.
    fn receive(&mut self, wait: bool) -> bool {
        let Some(pending) = &self.pending else {
            return false;
        };
        let remaining = pending.deadline.saturating_duration_since(Instant::now());
        let timeout = if wait { remaining } else { Duration::ZERO };
        match pending.rx.recv_timeout(timeout) {
            Err(RecvTimeoutError::Timeout) if !wait && !remaining.is_zero() => return false,
            Ok(Ok(rows)) => {
                self.remote_status = "online";
                let start = self.sessions.len();
                for entry in rows {
                    self.sessions.push(Row {
                        origin: self.peer.clone().unwrap(),
                        source: None,
                        entry,
                    });
                }
                self.sessions[start..].sort_by(Row::order);
            }
            _ => self.remote_status = "unavailable",
        }
        self.pending = None;
        true
    }
    fn heading(&self) -> String {
        let local = self.sessions.iter().filter(|s| s.slot().is_none()).count();
        let other = match self.remote_status {
            "probing" => format!("{} 查找中…", self.peer.as_deref().unwrap_or_default()),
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

pub(super) fn probe(local: bool, json: bool, query: Option<&str>) -> RemoteResult<()> {
    let mut snap = discover(local, false)?;
    if let Some(query) = query {
        let term = query.to_lowercase();
        snap.sessions.retain(|row| row.matches(&term));
    }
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
    remote_near(id, slot, name, None)
}

fn remote_near(id: &str, slot: &str, name: &str, preferred: Option<usize>) -> RemoteResult<()> {
    if !wire::valid_pane(id) {
        return Err("需要完整的会话 ID".into());
    }
    pool::Pair::required()?;
    let endpoint = Endpoint {
        destination: Destination::Relay(pool::mirrors_near(slot, preferred)?),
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
                .ok_or("会话已满或编号无效，请刷新")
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
        Some(slot) => remote_near(&first.entry.id, slot, name, first.entry.connections),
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

pub(super) fn open_ids(
    name: &str,
    local: bool,
    ids: &str,
    query: Option<&str>,
) -> RemoteResult<()> {
    let rows = discover(local, false)?.sessions;
    // Filtering must never turn an ambiguous prefix into a unique match.
    // Reject the whole request before launching even one window.
    let selected = by_id(&rows, ids)?;
    if let Some(query) = query {
        let term = query.to_lowercase();
        if selected.iter().any(|&i| !rows[i].matches(&term)) {
            return Err("所选会话不符合筛选条件，未打开任何镜像".into());
        }
    }
    open(&rows, &selected, name)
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

#[derive(Default)]
struct Refresh {
    // At most eight original rows. Remote selections are reserved until
    // the peer replies or times out. They cannot be opened in the meantime.
    waiting: Vec<Row>,
    kept: usize,
    removed: usize,
}

#[derive(Default)]
struct Picker {
    // All indices here refer to Snapshot.sessions. Page-relative numbers
    // are translated exactly once through the page the user saw.
    selected: BTreeSet<usize>,
    refresh: Refresh,
    multi: bool,
    only_selected: bool,
    query: String,
    page: usize,
    notice: &'static str,
}

struct Page {
    indices: Vec<usize>,
    number: usize,
    pages: usize,
    matches: usize,
}

impl Picker {
    fn begin_refresh(&mut self, rows: &[Row]) {
        self.refresh = Refresh {
            waiting: std::mem::take(&mut self.selected)
                .into_iter()
                .map(|i| rows[i].clone())
                .collect(),
            ..Refresh::default()
        };
        self.only_selected = false;
        self.page = 0;
    }

    fn reconcile(&mut self, snap: &Snapshot) {
        let progress = &mut self.refresh;
        if !progress.waiting.is_empty() {
            self.notice = "";
        }
        progress.waiting.retain(|old| {
            if old.slot().is_some() && snap.pending.is_some() {
                return true;
            }
            let mut candidates = snap.sessions.iter().enumerate().filter(|(_, row)| {
                row.slot().is_some() == old.slot().is_some() && row.entry.id == old.entry.id
            });
            if let (Some((i, current)), None) = (candidates.next(), candidates.next())
                && current.same_share(old)
                && !current.entry.occupied
                && self.selected.insert(i)
            {
                progress.kept += 1;
            } else {
                progress.removed += 1;
            }
            false
        });
    }

    fn ready_to_open(&mut self, visible: &[usize]) -> bool {
        if !self.refresh.waiting.is_empty() {
            self.notice = "正在核对配对会话，按 m 可取消多选";
        } else if self.selected.is_empty() {
            self.notice = "请先勾选可接入的会话";
        } else if !self.only_selected
            && (self.refresh.removed > 0 || self.selected.iter().any(|i| !visible.contains(i)))
        {
            self.only_selected = true;
            self.page = 0;
            self.notice = if self.refresh.removed > 0 {
                "请核对保留的会话，再按 o 打开"
            } else {
                "请核对跨页已选，再按 o 打开"
            };
        } else {
            return true;
        }
        false
    }

    fn page(&self, rows: &[Row], query: Option<&str>, per_page: usize) -> Page {
        let term = query.unwrap_or(&self.query).to_lowercase();
        let indices: Vec<_> = if self.only_selected && query.is_none() {
            self.selected.iter().copied().collect()
        } else {
            rows.iter()
                .enumerate()
                .filter_map(|(i, r)| r.matches(&term).then_some(i))
                .collect()
        };
        let pages = indices.len().div_ceil(per_page).max(1);
        let number = if query.is_some() {
            0
        } else {
            self.page.min(pages - 1)
        };
        let start = number * per_page;
        Page {
            indices: indices[start..(start + per_page).min(indices.len())].to_vec(),
            number,
            pages,
            matches: indices.len(),
        }
    }

    fn draw(
        &self,
        snap: &Snapshot,
        query: Option<&str>,
        (cols, height): (usize, usize),
    ) -> (Menu, Page) {
        let compact = height < 14;
        let overhead = if compact {
            9 + usize::from(self.multi)
        } else if self.multi {
            13
        } else {
            10
        };
        let page = self.page(
            &snap.sessions,
            query,
            height.saturating_sub(overhead).clamp(1, 8),
        );
        let width = cols
            .saturating_sub(5)
            .min(88)
            .saturating_sub(7 + usize::from(self.multi) * 2);
        let mut menu = Menu::new("共享池", snap.heading());
        let filter = query.unwrap_or(&self.query);
        if !self.notice.is_empty() && query.is_none() {
            menu.note(Tone::Alert, self.notice);
        } else if self.only_selected && query.is_none() {
            menu.note(
                Tone::Heading,
                format!("核对已选 {} / 8   ·   点击取消", self.selected.len()),
            );
        } else if query.is_none() && !self.refresh.waiting.is_empty() {
            menu.note(
                Tone::Hint,
                format!(
                    "已选 {} · 取消 {} · 待核对 {}",
                    self.selected.len(),
                    self.refresh.removed,
                    self.refresh.waiting.len()
                ),
            );
        } else if query.is_none() && self.refresh.removed > 0 {
            menu.note(
                Tone::Alert,
                format!(
                    "保留 {} · 取消 {} · 已失效、已满或变更",
                    self.refresh.kept, self.refresh.removed
                ),
            );
        } else if !filter.is_empty() || query.is_some() {
            let count = if self.multi {
                format!("已选 {} · ", self.selected.len())
            } else {
                String::new()
            };
            menu.note(
                Tone::Heading,
                format!(
                    "{count}匹配 {} / {}   ·   /{filter}",
                    page.matches,
                    snap.sessions.len()
                ),
            );
        } else if snap.sessions.is_empty() {
            menu.note(
                Tone::Hint,
                if snap.pending.is_some() {
                    "正在查找配对设备的共享…"
                } else {
                    "暂无可加入的会话，请在源标签右键选择 Share to Pool。"
                },
            );
        } else if self.multi && self.refresh.kept > 0 {
            menu.note(
                Tone::Heading,
                format!("刷新后保留 {} 个勾选", self.refresh.kept),
            );
        } else if self.multi {
            menu.note(
                Tone::Heading,
                format!("已选 {} / 8   ·   点击勾选或取消", self.selected.len()),
            );
        } else {
            menu.note(Tone::Heading, "选择一个直接进入，或多选后分别打开");
        }
        for (i, &index) in page.indices.iter().enumerate() {
            let row = &snap.sessions[index];
            let mark = if self.selected.contains(&index) {
                "✓ "
            } else if self.multi {
                "○ "
            } else {
                ""
            };
            menu.choice(
                (b'1' + i as u8) as char,
                if row.entry.occupied {
                    Tone::Quiet
                } else if row.entry.paused {
                    Tone::Alert
                } else if row.slot().is_some() {
                    Tone::Focus
                } else {
                    Tone::Live
                },
                format!("{mark}{}", row.text(width)),
            );
        }
        if page.pages > 1 {
            menu.choice(
                'n',
                Tone::Quiet,
                format!(
                    "下一页  ·  {}/{}  ·  b 上一页  ·  PgUp/PgDn",
                    page.number + 1,
                    page.pages
                ),
            );
        }
        if self.multi {
            let pending = !self.refresh.waiting.is_empty();
            menu.choice(
                'o',
                if pending { Tone::Quiet } else { Tone::Live },
                if pending {
                    "核对完成后可打开已选会话".into()
                } else if self.only_selected && page.pages > 1 {
                    format!("打开全部 {} 个会话  ·  包含其他页", self.selected.len())
                } else {
                    format!("打开已选的 {} 个会话  ·  独立输入", self.selected.len())
                },
            );
            if !compact {
                menu.choice('a', Tone::Focus, "选中本页可接入的会话");
                menu.choice(
                    's',
                    Tone::Focus,
                    if self.only_selected {
                        "返回筛选结果"
                    } else {
                        "核对全部已选"
                    },
                );
            }
        }
        if self.multi || !snap.sessions.is_empty() {
            menu.choice(
                'm',
                Tone::Focus,
                if self.multi {
                    "取消多选"
                } else {
                    "多选会话  ·  分窗口控制"
                },
            );
        }
        if !filter.is_empty() || self.only_selected {
            menu.choice('/', Tone::Focus, "更改筛选  ·  空白回车清除");
        } else {
            menu.choice(
                '/',
                Tone::Focus,
                "搜索  ·  应用、标题、ID、权限、来源  ·  Ctrl+F",
            );
        }
        if height > 10 || !self.multi {
            menu.choice('r', Tone::Quiet, "重新发现  ·  保留仍可接入的勾选");
        }
        if !compact {
            menu.choice('i', Tone::Quiet, "用邀请文件连接");
        }
        (menu, page)
    }

    fn select(&mut self, next: BTreeSet<usize>) {
        if next.len() + self.refresh.waiting.len() > 8 {
            self.notice = "含待核对的会话，最多选择 8 个";
        } else {
            self.selected = next;
            if self.refresh.waiting.is_empty() {
                self.refresh = Refresh::default();
            } else {
                // A manual change to the local subset can race a slow peer.
                // Count only the checks still active when its reply lands.
                self.refresh.kept = self.selected.len();
            }
            if self.selected.is_empty() {
                self.only_selected = false;
            }
        }
    }

    fn apply_query(&mut self, query: &str) {
        self.query = match filter(query) {
            Ok(value) => value,
            Err(message) => {
                self.notice = message;
                return;
            }
        };
        self.only_selected = false;
        self.page = 0;
    }
}

pub(super) fn browse(name: &str, local: bool, query: Option<String>) -> RemoteResult<()> {
    let mut picker = Picker {
        query: query.unwrap_or_default(),
        ..Picker::default()
    };
    let interactive = Menu::interactive();
    loop {
        if io::stdout().is_terminal() {
            println!("正在查找共享会话…");
        }
        let mut snap = discover(
            local,
            interactive && ui::size().0 >= 38 && ui::size().1 >= 10,
        )?;
        picker.reconcile(&snap);
        loop {
            let (menu, mut page) = picker.draw(&snap, None, ui::size());
            let prompt = if ui::size().1 < 14 {
                "a 全选 s 核对 i 邀请 r 刷新"
            } else {
                "编号或 1,3  ·  回车返回"
            };
            let choice = menu.choose_with(
                prompt,
                picker::ask,
                Some(&mut |query, size, dirty| {
                    if snap.receive(false) {
                        picker.reconcile(&snap);
                    } else if !dirty {
                        return None;
                    }
                    let (menu, next) = picker.draw(&snap, query, size);
                    page = next;
                    Some(menu)
                }),
            )?;
            let rows = &snap.sessions;
            let visible = &page.indices;
            picker.notice = "";
            picker.page = page.number;
            if let Some(query) = choice.strip_prefix('/') {
                picker.apply_query(query);
                continue;
            }
            match choice.to_ascii_lowercase().as_str() {
                "" | "q" => return Ok(()),
                "r" | "s" if !picker.refresh.waiting.is_empty() => {
                    picker.notice = "正在核对配对会话，按 m 可取消多选";
                }
                "r" => {
                    picker.begin_refresh(rows);
                    break;
                }
                "m" => {
                    picker.multi = !picker.multi;
                    picker.refresh = Refresh::default();
                    picker.select(BTreeSet::new());
                }
                "n" => picker.page = (page.number + 1) % page.pages,
                "b" => picker.page = (page.number + page.pages - 1) % page.pages,
                "s" if picker.multi && (!picker.selected.is_empty() || picker.only_selected) => {
                    picker.only_selected = !picker.only_selected;
                    picker.page = 0;
                }
                "a" if picker.multi => {
                    let mut next = picker.selected.clone();
                    next.extend(visible.iter().copied().filter(|&i| !rows[i].entry.occupied));
                    picker.select(next)
                }
                "o" if picker.multi => {
                    if picker.ready_to_open(visible) {
                        return open(rows, &picker.selected, name);
                    }
                }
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
                        picker.notice = "请输入本页编号，按 / 搜索";
                        continue;
                    };
                    let indices: BTreeSet<_> = nums.into_iter().map(|i| visible[i]).collect();
                    if indices.iter().any(|&i| rows[i].entry.occupied) {
                        picker.notice = "当前没有空位，请稍后刷新";
                        continue;
                    }
                    if !picker.multi {
                        return open(rows, &indices, name);
                    }
                    picker.select(
                        picker
                            .selected
                            .symmetric_difference(&indices)
                            .copied()
                            .collect(),
                    );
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

    fn row(id: &str, slot: &str) -> Row {
        Row {
            origin: if slot.is_empty() { "local" } else { "studio" }.into(),
            source: slot.is_empty().then(|| Source {
                broker: wire::App::Anvil,
                pane: "a".repeat(32),
                pid: 1,
                writable: true,
            }),
            entry: pool::Entry {
                id: id.into(),
                slot: slot.into(),
                app: wire::App::Frost,
                number: 1,
                title: "job".into(),
                role: Role::Edit,
                occupied: false,
                connections: None,
                paused: false,
                remaining_seconds: None,
            },
        }
    }

    #[test]
    fn refresh_requires_a_unique_unchanged_source_and_grant() {
        let local = row("abc00100", "");
        let remote = row("abc00100", "slot");
        let mut snap = Snapshot {
            sessions: vec![],
            peer: Some("studio".into()),
            remote_status: "online",
            pending: None,
        };
        let mut picker = Picker::default();
        let mut check = |previous: &Row, next: Vec<Row>, keep: bool| {
            picker.select(BTreeSet::from([0]));
            picker.begin_refresh(std::slice::from_ref(previous));
            snap.sessions = next;
            picker.reconcile(&snap);
            assert_eq!(picker.selected.len(), usize::from(keep));
            assert_eq!(picker.refresh.removed, usize::from(!keep));
        };
        for previous in [&local, &remote] {
            check(previous, vec![], false);
            check(previous, vec![previous.clone(), previous.clone()], false);
            let mut other = previous.clone();
            other.entry.connections = Some(2);
            other.entry.remaining_seconds = Some(600);
            check(previous, vec![other], true);
            for change in [
                |r: &mut Row| r.entry.id.push('1'),
                |r: &mut Row| r.entry.occupied = true,
                |r: &mut Row| r.entry.role = Role::View,
                |r: &mut Row| r.entry.paused = true,
                |r: &mut Row| r.entry.slot.push('2'),
                |r: &mut Row| r.origin.push('x'),
                |r: &mut Row| r.entry.number += 1,
                |r: &mut Row| r.entry.app = wire::App::Ember,
            ] {
                let mut next = previous.clone();
                change(&mut next);
                check(previous, vec![next], false);
            }
        }
        check(&local, vec![remote], false);
        for change in [
            |s: &mut Source| s.pid += 1,
            |s: &mut Source| s.broker = wire::App::Forge,
            |s: &mut Source| s.pane.push('1'),
            |s: &mut Source| s.writable = false,
        ] {
            let mut next = local.clone();
            change(next.source.as_mut().unwrap());
            check(&local, vec![next], false);
        }
    }

    #[test]
    fn refresh_waits_for_selected_peer_and_never_opens_a_partial_set_silently() {
        let local = row("abc00100", "");
        let old = [local.clone(), row("abc00200", "slot")];
        for slot in [Some("slot"), Some("replacement"), None] {
            let (tx, rx) = mpsc::channel();
            let mut snap = Snapshot {
                sessions: vec![row("abc00000", ""), local.clone()],
                peer: Some("studio".into()),
                remote_status: "probing",
                pending: Some(Pending {
                    rx,
                    deadline: Instant::now() + Duration::from_secs(2),
                }),
            };
            let mut picker = Picker {
                multi: true,
                ..Picker::default()
            };
            picker.select(BTreeSet::from([0, 1]));
            picker.begin_refresh(&old);
            picker.reconcile(&snap);
            assert_eq!(picker.selected, BTreeSet::from([1]));
            assert!(!picker.ready_to_open(&[1]));
            assert_eq!(picker.refresh.waiting.len(), 1);
            picker.select((0..8).collect());
            assert_eq!(picker.selected, BTreeSet::from([1]));
            if let Some(slot) = slot {
                tx.send(Ok(vec![row("abc00200", slot).entry])).unwrap();
            }
            drop(tx);
            assert!(snap.receive(false));
            picker.reconcile(&snap);
            assert!(picker.refresh.waiting.is_empty());
            if slot == Some("slot") {
                assert_eq!(picker.selected, BTreeSet::from([1, 2]));
                assert!(!picker.ready_to_open(&[1]));
                assert!(picker.ready_to_open(&[1, 2]));
            } else {
                assert_eq!(picker.selected, BTreeSet::from([1]));
                assert!(!picker.ready_to_open(&[1]));
                assert!(picker.only_selected);
                assert!(picker.ready_to_open(&[1]));
            }
        }
    }

    #[test]
    fn explicit_ids_must_be_unique_across_local_and_remote() {
        let rows = [row("abcdef01", ""), row("abcdef02", "paired")];
        assert!(by_id(&rows, "abcdef").is_err());
        assert!(by_id(&rows, "job").is_err());
        assert!(by_id(&rows, "abcdef01,ffffee").is_err());
        assert_eq!(
            by_id(&rows, "abcdef02, abcdef01").unwrap(),
            BTreeSet::from([0, 1])
        );
    }

    #[test]
    fn filter_uses_exact_fields_and_never_uses_titles_to_grant_availability() {
        let mut job = row("abc12345", "paired");
        job.entry.title = "构建 job Forge free".into();
        job.entry.occupied = true;
        job.entry.paused = true;
        job.entry.connections = Some(pool::MAX_MIRRORS);
        assert!(
            job.matches("构建 #1 frost is:paused is:full is:remote id:abc from:studio role:edit")
        );
        assert!(job.text(81).contains("4/4 已满"));
        for word in [
            "is:free",
            "is:local",
            "app:forge",
            "role:view",
            "id:123",
            "from:local",
        ] {
            assert!(!job.matches(word), "{word}");
        }
        let mut local = row("ccc12345", "");
        local.entry.connections = Some(3);
        assert!(local.text(32).contains("3/32"));
        let rows = [job, local];
        let mut picker = Picker::default();
        picker.apply_query("APP:Frost is:free");
        assert_eq!(picker.page(&rows, None, 8).indices, [1]);
        for invalid in ["\x1b[2J", "\u{202e}unsafe", &"a".repeat(QUERY_MAX + 1)] {
            picker.apply_query(invalid);
            assert_eq!(picker.query, "APP:Frost is:free");
        }
    }

    #[test]
    fn late_peer_rows_append_only_and_selection_survives_view_changes() {
        let (tx, rx) = mpsc::channel();
        let mut snap = Snapshot {
            sessions: vec![row("cccccccc", "")],
            peer: Some("studio".into()),
            remote_status: "probing",
            pending: Some(Pending {
                rx,
                deadline: Instant::now() + Duration::from_secs(2),
            }),
        };
        assert!(!snap.receive(false));
        let mut picker = Picker {
            multi: true,
            ..Picker::default()
        };
        picker.select(BTreeSet::from([0]));
        tx.send(Ok(vec![
            row("bbbbbbbb", "2").entry,
            row("aaaaaaaa", "1").entry,
        ]))
        .unwrap();
        assert!(snap.receive(false));
        assert_eq!(
            snap.sessions
                .iter()
                .map(|r| r.entry.id.as_str())
                .collect::<Vec<_>>(),
            ["cccccccc", "aaaaaaaa", "bbbbbbbb"]
        );
        picker.apply_query("is:remote");
        picker.page = 1;
        assert_eq!(picker.page(&snap.sessions, None, 1).indices, [2]);
        picker.select(BTreeSet::from([0, 2]));
        picker.select((0..9).collect());
        picker.only_selected = true;
        assert_eq!(picker.page(&snap.sessions, None, 8).indices, [0, 2]);
        assert_eq!(
            picker.page(&snap.sessions, Some("is:local"), 8).indices,
            [0]
        );
        assert_eq!(picker.page(&snap.sessions, None, 8).indices, [0, 2]);
    }

    #[test]
    fn compact_and_full_layouts_keep_page_controls_reachable() {
        let snap = Snapshot {
            sessions: (0..20).map(|id| row(&format!("{id:08x}"), "")).collect(),
            peer: None,
            remote_status: "local_only",
            pending: None,
        };
        for height in 10..=30 {
            let size = (38, height);
            for multi in [false, true] {
                let picker = Picker {
                    multi,
                    ..Picker::default()
                };
                let (menu, page) = picker.draw(&snap, None, size);
                assert!(menu.fits(size), "{height} rows, multi={multi}");
                assert!((1..=8).contains(&page.indices.len()));
            }
        }
    }
}
