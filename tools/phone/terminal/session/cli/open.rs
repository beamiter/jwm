//! Only a local user can open windows. No launch action is part of the
//! socket, phone, relay or agent protocols. No title or path becomes argv.
use super::*;
use crate::phone::terminal::{APPS, opening};
use serde::Serialize;

#[derive(Clone, Debug)]
pub(crate) enum Targets {
    Others,
    Named(Selection),
}

pub(super) fn targets(raw: &str) -> Result<Targets, String> {
    let names = raw
        .split(',')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(",")
        .to_ascii_lowercase();
    if names == "all" {
        Ok(Targets::Others)
    } else {
        apps(&names).map(Targets::Named)
    }
}

impl Targets {
    fn select(self, source: wire::App) -> Selection {
        match self {
            Self::Others => Selection(APPS.into_iter().filter(|app| *app != source).collect()),
            Self::Named(names) => names,
        }
    }
}

#[derive(Serialize)]
struct Started {
    app: wire::App,
    pid: u32,
}

#[derive(Serialize)]
struct Failure {
    app: wire::App,
    error: String,
}

#[derive(Serialize)]
struct Report {
    id: String,
    opened: Vec<Started>,
    failed: Vec<Failure>,
}

pub(super) fn run(session: &str, targets: Targets, json: bool) -> RemoteResult<()> {
    let local = catalogs()?;
    if local.is_empty() {
        return Err(NO_BROKER.into());
    }
    let by_id = (6..=32).contains(&session.len()) && session.bytes().all(|b| b.is_ascii_hexdigit());
    let mut matches = shared(&local).filter(|(pane, room)| {
        pane.app.name().eq_ignore_ascii_case(session) || (by_id && room.id.starts_with(session))
    });
    let (source, room) = matches
        .next()
        .ok_or("未找到共享来源，请核对应用名或会话 ID")?;
    if matches.next().is_some() {
        return Err("有多个匹配的会话，请用 session list 查看并指定完整 ID".into());
    }
    let mut report = Report {
        id: room.id.clone(),
        opened: vec![],
        failed: vec![],
    };
    for app in targets.select(source.app).0 {
        match opening::launch_mirror(app, &report.id) {
            Ok(pid) => report.opened.push(Started { app, pid }),
            Err(error) => report.failed.push(Failure { app, error }),
        }
    }
    if json {
        line(&report)?;
    } else {
        for entry in &report.opened {
            println!("已启动 {} 镜像窗口 · PID {}", entry.app.name(), entry.pid);
        }
        for entry in &report.failed {
            eprintln!("{} 未启动 · {}", entry.app.name(), entry.error);
        }
    }
    if !report.failed.is_empty() {
        return Err("部分窗口未启动，已启动的镜像保持运行".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire::App::*;
    #[test]
    fn all_excludes_the_source_but_an_explicit_destination_can_match_it() {
        for app in APPS {
            let peers = targets("all").unwrap().select(app).0;
            assert_eq!(peers.len(), 4);
            assert!(!peers.contains(&app));
        }
        assert_eq!(
            targets("Ember, Frost").unwrap().select(Frost).0,
            [Ember, Frost].into_iter().collect()
        );
        for invalid in [
            "",
            "ember,ember",
            "all,ember",
            "fake",
            "/bin/sh",
            "frost --help",
        ] {
            assert!(targets(invalid).is_err());
        }
    }
}
