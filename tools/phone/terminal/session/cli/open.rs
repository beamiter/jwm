//! Only a local user can open windows. No launch action is part of the
//! socket, phone, relay or agent protocols. No title or path becomes argv.
use super::status::{Monitor, Source};
use super::*;
use crate::phone::terminal::{APPS, opening};
use serde::Serialize;
use std::time::Instant;

#[derive(Clone, Debug)]
pub(crate) enum Targets {
    Others,
    Missing,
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
    } else if names == "missing" {
        Ok(Targets::Missing)
    } else {
        apps(&names).map(Targets::Named)
    }
}

impl Targets {
    fn select(self, source: wire::App) -> Selection {
        match self {
            Self::Others | Self::Missing => {
                Selection(APPS.into_iter().filter(|app| *app != source).collect())
            }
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<wire::App>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending: Vec<wire::App>,
}

pub(super) fn run(session: Option<&str>, targets: Targets, json: bool) -> RemoteResult<()> {
    let source = Source::find(session)?;
    let missing = matches!(targets, Targets::Missing);
    // Serialize the short check-and-launch interval, including double clicks.
    // No persistent pid files or locks on the terminal's own socket.
    let _guard = if missing {
        let path = socket_path(source.broker)?;
        let dir = std::fs::File::open(path.parent().ok_or("missing runtime directory")?)?;
        dir.try_lock()
            .map_err(|_| "正在接入镜像，稍后可用 session status 查看")?;
        Some(dir)
    } else {
        None
    };
    let mut monitor = Monitor::new(&source);
    let before = (missing || source.has_admission)
        .then(|| monitor.read())
        .transpose()?;
    if before
        .as_ref()
        .and_then(|a| a.admission.as_ref())
        .is_some_and(|a| a.sealed)
    {
        return Err("已锁定接入，请先解锁再打开新镜像".into());
    }
    let mut report = Report {
        id: source.room.id.clone(),
        opened: vec![],
        failed: vec![],
        skipped: vec![],
        pending: vec![],
    };
    for app in targets.select(source.pane.app).0 {
        if missing && before.as_ref().is_some_and(|info| info.online(app)) {
            report.skipped.push(app);
            continue;
        }
        match opening::launch_mirror(app, &report.id) {
            Ok(pid) => report.opened.push(Started { app, pid }),
            Err(error) => report.failed.push(Failure { app, error }),
        }
    }
    if missing && !report.opened.is_empty() {
        if !json {
            println!("正在接入  {}", names(report.opened.iter().map(|p| p.app)));
        }
        let start = Instant::now();
        report.pending = report.opened.iter().map(|p| p.app).collect();
        while !report.pending.is_empty() && start.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(150));
            let Ok(info) = monitor.read() else {
                break;
            };
            report.pending = report
                .opened
                .iter()
                .map(|p| p.app)
                .filter(|&app| !info.online(app))
                .collect();
        }
    }
    if json {
        line(&report)?;
    } else {
        if !report.skipped.is_empty() {
            println!("已在线，跳过  {}", names(report.skipped.iter().copied()));
        }
        for entry in &report.opened {
            if missing && !report.pending.contains(&entry.app) {
                println!("已接入  {}", ui::app_name(entry.app));
            } else {
                println!("已启动 {} 镜像窗口 · PID {}", entry.app.name(), entry.pid);
            }
        }
        if !report.pending.is_empty() {
            println!(
                "等待确认  {}  ·  用 session status 查看",
                names(report.pending.iter().copied())
            );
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

fn names(apps: impl Iterator<Item = wire::App>) -> String {
    apps.map(ui::app_name).collect::<Vec<_>>().join(" / ")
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
