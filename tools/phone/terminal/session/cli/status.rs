//! Owner-side status for a single resolved share. Resolve once; display names
//! are only hints for the picker and never identify a writer or grant input.
use super::*;
use crate::phone::terminal::APPS;
use serde::Serialize;

#[derive(Clone)]
pub(super) struct Source {
    pub broker: wire::App,
    pub pane: wire::Pane,
    pub room: Summary,
    pub has_activity: bool,
}

impl Source {
    pub(super) fn find(filter: Option<&str>) -> RemoteResult<Self> {
        let local = catalogs()?;
        if local.is_empty() {
            return Err(NO_BROKER.into());
        }
        let mut result = None;
        for (broker, catalog) in local {
            for room in catalog.sessions {
                let Some(pane) = catalog.panes.iter().find(|p| p.id == room.pane) else {
                    continue;
                };
                if let Some(key) = filter
                    && !pane.app.name().eq_ignore_ascii_case(key)
                    && !(key.len() >= 6 && room.id.starts_with(key))
                {
                    continue;
                }
                if result.is_some() {
                    return Err("有多个匹配的会话，请用 session list 查看并指定完整 ID".into());
                }
                result = Some(Self {
                    broker,
                    pane: pane.clone(),
                    room,
                    has_activity: catalog.has_activity,
                });
            }
        }
        result.ok_or_else(|| {
            "未找到共享来源，请在源标签选择 Share / Manage Session… 或核对会话 ID".into()
        })
    }

    pub(super) fn peers(&self) -> impl Iterator<Item = wire::App> {
        APPS.into_iter().filter(|app| *app != self.pane.app)
    }

    pub(super) fn activity(&self) -> RemoteResult<Activity> {
        Monitor::new(self).read()
    }
}

// Older brokers do not provide Activity. Use one temporary read-only
// connection for the entire lookup and exclude only its own display name.
const OBSERVER: &str = "状态查询";

pub(super) struct Monitor<'a> {
    source: &'a Source,
    legacy: Option<Client>,
}

impl<'a> Monitor<'a> {
    pub(super) fn new(source: &'a Source) -> Self {
        Self {
            source,
            legacy: None,
        }
    }

    pub(super) fn read(&mut self) -> RemoteResult<Activity> {
        let id = self.source.room.id.clone();
        let broker = self.source.broker;
        if self.source.has_activity {
            let response = Client::connect(broker)?
                .exchange(Request::Activity { id: id.clone() })?
                .result()?;
            if let Response::Activity(info) = response
                && info.id == id
            {
                return Ok(info);
            }
            return Err("会话状态已变化，请刷新".into());
        }
        let response = if let Some(client) = &mut self.legacy {
            client.exchange(Request::Poll {
                known: String::new(),
            })?
        } else {
            let mut client = Client::connect(broker)?;
            let response = client.exchange(Request::Join {
                id: id.clone(),
                name: OBSERVER.into(),
                role: Role::View,
            })?;
            self.legacy = Some(client);
            response
        };
        let Response::State(mut state) = response.result()? else {
            return Err("无法读取在线成员".into());
        };
        if state.id != id || state.role != Role::View {
            return Err("会话状态已变化，请刷新".into());
        }
        if let Some(i) = state.members.iter().rposition(|name| name == OBSERVER) {
            state.members.remove(i);
        }
        Ok(Activity {
            id,
            members: state.members,
            focus: state.focus.map(|f| f.holder),
            proposal_count: state.proposals.len(),
            remaining_seconds: None,
        })
    }
}

impl Activity {
    pub(super) fn online(&self, app: wire::App) -> bool {
        self.members
            .iter()
            .any(|name| name.eq_ignore_ascii_case(app.name()))
    }

    pub(super) fn summary(&self) -> String {
        let mut summary = format!(
            "在线 {}  ·  提案 {}",
            self.members.len(),
            self.proposal_count
        );
        if let Some(seconds) = self.remaining_seconds {
            summary.push_str(&format!("  ·  剩余 {} 分钟", seconds.div_ceil(60).max(1)));
        }
        if let Some(holder) = &self.focus {
            summary.push_str(&format!("  ·  {holder} 专注中"));
        }
        summary
    }
}

#[derive(Serialize)]
struct Report<'a> {
    app: wire::App,
    pane: &'a str,
    title: &'a str,
    role: Role,
    #[serde(flatten)]
    activity: &'a Activity,
}

pub(super) fn run(filter: Option<&str>, json: bool) -> RemoteResult<()> {
    let source = Source::find(filter)?;
    let activity = source.activity()?;
    if json {
        return line(&Report {
            app: source.pane.app,
            pane: &source.pane.id,
            title: &source.room.title,
            role: source.room.role,
            activity: &activity,
        });
    }
    println!(
        "{}  {} #{}  ·  {}  ·  {}  ·  {}",
        ui::badge(ui::Tone::Live, "共享中"),
        ui::app_name(source.pane.app),
        source.pane.number,
        source.room.title,
        ui::access(source.room.role),
        &source.room.id[..8]
    );
    println!("{}", activity.summary());
    if !activity.members.is_empty() {
        println!("成员  {}", activity.members.join("  ·  "));
    }
    let missing: Vec<_> = source
        .peers()
        .filter(|&app| !activity.online(app))
        .map(ui::app_name)
        .collect();
    if missing.is_empty() {
        println!("其余四端的显示名均在线");
    } else {
        println!(
            "待接入  {}  ·  jterm-phone session open {}",
            missing.join(" / "),
            source.room.id
        );
    }
    Ok(())
}
