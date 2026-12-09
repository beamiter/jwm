//! Bounded TCP reachability checks for explicitly known remote peers.
//!
//! A reachable TCP port has not authenticated a remote desktop or SSH account.
//! SSH configuration is read without invoking `ssh -G`, which can run Match exec.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum ProbeTarget {
    Direct(String),
    Ssh(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeStatus {
    Reachable,
    Refused,
    TimedOut,
    Unresolved,
    Unchecked(String),
    Failed(String),
}

impl ProbeStatus {
    pub fn label(&self) -> &str {
        match self {
            Self::Reachable => "TCP reachable · authentication unchecked",
            Self::Refused => "TCP connection refused",
            Self::TimedOut => "TCP probe timed out",
            Self::Unresolved => "Address unresolved",
            Self::Unchecked(_) => "TCP probe unavailable",
            Self::Failed(_) => "TCP probe failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub status: ProbeStatus,
    pub latency_ms: Option<u64>,
}

impl ProbeResult {
    fn status(status: ProbeStatus) -> Self {
        Self {
            status,
            latency_ms: None,
        }
    }
}

/// Probe only the supplied candidates, preserving their input order. All workers
/// share one deadline, including DNS resolution; no network scan is performed.
pub fn probe_all(targets: &[ProbeTarget], timeout: Duration) -> Vec<ProbeResult> {
    let deadline = Instant::now() + timeout.min(Duration::from_secs(5));
    let next = AtomicUsize::new(0);
    let results = Mutex::new(vec![
        ProbeResult::status(ProbeStatus::Unchecked(
            "probe budget exhausted".into()
        ));
        targets.len()
    ]);
    std::thread::scope(|scope| {
        for _ in 0..targets.len().min(8) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(target) = targets.get(index) else {
                        break;
                    };
                    if Instant::now() >= deadline {
                        break;
                    }
                    let result = probe(
                        target,
                        deadline.min(Instant::now() + Duration::from_millis(350)),
                    );
                    results.lock().unwrap()[index] = result;
                }
            });
        }
    });
    results.into_inner().unwrap()
}

fn probe(target: &ProbeTarget, deadline: Instant) -> ProbeResult {
    let endpoint = match target {
        ProbeTarget::Direct(address) => direct_endpoint(address),
        ProbeTarget::Ssh(destination) => ssh_endpoint(destination),
    };
    let (host, port) = match endpoint {
        Ok(endpoint) => endpoint,
        Err(reason) => return ProbeResult::status(ProbeStatus::Unchecked(reason)),
    };
    let addresses = match resolve(&host, port, deadline) {
        Ok(addresses) => addresses,
        Err(status) => return ProbeResult::status(status),
    };
    let started = Instant::now();
    let mut status = ProbeStatus::Unresolved;
    for (index, address) in addresses.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let allowance = remaining / (addresses.len() - index) as u32;
        if allowance.is_zero() {
            return ProbeResult::status(ProbeStatus::TimedOut);
        }
        match TcpStream::connect_timeout(address, allowance) {
            Ok(stream) => {
                drop(stream);
                return ProbeResult {
                    status: ProbeStatus::Reachable,
                    latency_ms: Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64),
                };
            }
            Err(error) => {
                status = match error.kind() {
                    io::ErrorKind::ConnectionRefused => ProbeStatus::Refused,
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => ProbeStatus::TimedOut,
                    _ => ProbeStatus::Failed(error.to_string()),
                }
            }
        }
    }
    ProbeResult::status(status)
}

fn direct_endpoint(address: &str) -> Result<(String, u16), String> {
    let normalized = super::usability::normalize_address(address)?;
    let (host, port) = normalized.rsplit_once(':').ok_or("missing TCP port")?;
    Ok((
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned(),
        port.parse().map_err(|_| "invalid TCP port")?,
    ))
}

fn resolve(host: &str, port: u16, deadline: Instant) -> Result<Vec<SocketAddr>, ProbeStatus> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    if let Some((ip, zone)) = host.split_once('%') {
        let ip = ip
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| ProbeStatus::Unresolved)?;
        let scope = zone
            .parse::<u32>()
            .ok()
            .or_else(|| {
                let zone = std::ffi::CString::new(zone).ok()?;
                let index = unsafe { libc::if_nametoindex(zone.as_ptr()) };
                (index != 0).then_some(index)
            })
            .ok_or(ProbeStatus::Unresolved)?;
        return Ok(vec![SocketAddr::V6(std::net::SocketAddrV6::new(
            ip, port, 0, scope,
        ))]);
    }
    if Instant::now() >= deadline {
        return Err(ProbeStatus::TimedOut);
    }
    let mut child = Command::new("getent")
        .args(["ahosts", "--", host])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| ProbeStatus::Unchecked(format!("DNS helper: {error}")))?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return Err(ProbeStatus::Unresolved);
                }
                let mut text = String::new();
                child
                    .stdout
                    .take()
                    .unwrap()
                    .take(64 * 1024)
                    .read_to_string(&mut text)
                    .map_err(|_| ProbeStatus::Unresolved)?;
                let mut seen = HashSet::new();
                let addresses: Vec<_> = text
                    .lines()
                    .filter_map(|line| line.split_whitespace().next()?.parse::<IpAddr>().ok())
                    .filter(|ip| seen.insert(*ip))
                    .take(16)
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect();
                return if addresses.is_empty() {
                    Err(ProbeStatus::Unresolved)
                } else {
                    Ok(addresses)
                };
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(
                    Duration::from_millis(5)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProbeStatus::TimedOut);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProbeStatus::Failed(error.to_string()));
            }
        }
    }
}

#[derive(Default)]
struct SshConfig {
    hostname: Option<String>,
    port: Option<u16>,
    proxy_command: Option<String>,
    proxy_jump: Option<String>,
    files: usize,
}

fn ssh_endpoint(destination: &str) -> Result<(String, u16), String> {
    super::ssh::validate_destination(destination).map_err(|error| error.to_string())?;
    let host = destination
        .rsplit('@')
        .next()
        .unwrap()
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.is_empty() {
        return Err("missing SSH host".into());
    }
    let mut config = SshConfig::default();
    let mut active = true;
    if let Some(home) = std::env::var_os("HOME") {
        parse_config(
            &PathBuf::from(home).join(".ssh/config"),
            host,
            &mut active,
            &mut config,
            0,
        )?;
    }
    active = true;
    parse_config(
        Path::new("/etc/ssh/ssh_config"),
        host,
        &mut active,
        &mut config,
        0,
    )?;
    if config
        .proxy_command
        .as_deref()
        .is_some_and(|value| value != "none")
        || config
            .proxy_jump
            .as_deref()
            .is_some_and(|value| value != "none")
    {
        return Err("SSH proxy configured; direct TCP probe would bypass it".into());
    }
    let hostname = config.hostname.unwrap_or_else(|| host.to_owned());
    if hostname.contains('%') || hostname.starts_with('-') {
        return Err("SSH hostname expansion requires the SSH client".into());
    }
    Ok((hostname, config.port.unwrap_or(22)))
}

fn parse_config(
    path: &Path,
    host: &str,
    active: &mut bool,
    config: &mut SshConfig,
    depth: usize,
) -> Result<(), String> {
    if depth > 8 || config.files >= 32 {
        return Err("SSH config includes exceed probe limit".into());
    }
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect SSH config: {error}")),
    };
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("SSH config is not a regular file".into());
    }
    let mut text = String::new();
    file.take(128 * 1024 + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("cannot inspect SSH config: {error}"))?;
    if text.len() > 128 * 1024 {
        return Err("SSH config exceeds probe limit".into());
    }
    config.files += 1;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line
            .split_once(|c: char| c.is_whitespace() || c == '=')
            .ok_or("unsupported SSH configuration syntax")?;
        let value = value
            .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
            .trim();
        match key.to_ascii_lowercase().as_str() {
            "host" => *active = host_matches(value, host)?,
            "match" => return Err("SSH Match rules require the SSH client".into()),
            "include" if *active => {
                for pattern in value.split_whitespace() {
                    if pattern.contains(['\'', '"', '%', '$']) {
                        return Err("complex SSH Include requires the SSH client".into());
                    }
                    let pattern = if let Some(suffix) = pattern.strip_prefix("~/") {
                        PathBuf::from(std::env::var_os("HOME").ok_or("HOME missing")?).join(suffix)
                    } else if Path::new(pattern).is_absolute() {
                        PathBuf::from(pattern)
                    } else {
                        return Err("relative SSH Include requires the SSH client".into());
                    };
                    let matches =
                        glob::glob(pattern.to_str().ok_or("SSH Include path is not UTF-8")?)
                            .map_err(|_| "invalid SSH Include pattern")?;
                    for included in matches {
                        parse_config(
                            &included.map_err(|_| "cannot inspect SSH Include")?,
                            host,
                            active,
                            config,
                            depth + 1,
                        )?;
                    }
                }
            }
            "hostname" if *active && config.hostname.is_none() => {
                config.hostname = Some(single_value(value)?.to_owned())
            }
            "port" if *active && config.port.is_none() => {
                let port = single_value(value)?
                    .parse::<u16>()
                    .map_err(|_| "invalid SSH port")?;
                if port == 0 {
                    return Err("invalid SSH port".into());
                }
                config.port = Some(port);
            }
            "proxycommand" if *active && config.proxy_command.is_none() => {
                config.proxy_command = Some(value.to_owned())
            }
            "proxyjump" if *active && config.proxy_jump.is_none() => {
                config.proxy_jump = Some(value.to_owned())
            }
            "canonicalizehostname" if *active && value != "no" && value != "false" => {
                return Err("SSH hostname canonicalization requires the SSH client".into());
            }
            _ => {}
        }
    }
    Ok(())
}

fn single_value(value: &str) -> Result<&str, String> {
    let value = if let Some(quote) = value.chars().next().filter(|c| *c == '\'' || *c == '"') {
        value
            .strip_prefix(quote)
            .and_then(|value| value.strip_suffix(quote))
            .ok_or("unclosed SSH option quote")?
    } else {
        value
    };
    if value.is_empty()
        || value.chars().any(char::is_whitespace)
        || value.contains(['"', '\'', '\\'])
    {
        return Err("complex SSH option requires the SSH client".into());
    }
    Ok(value)
}

fn host_matches(patterns: &str, host: &str) -> Result<bool, String> {
    let mut matched = false;
    for pattern in patterns.split_whitespace() {
        let (negated, pattern) = pattern
            .strip_prefix('!')
            .map_or((false, pattern), |pattern| (true, pattern));
        if pattern.contains(['[', ']', '\\', '\'', '"']) {
            return Err("complex SSH Host pattern requires the SSH client".into());
        }
        let pattern = glob::Pattern::new(&pattern.to_ascii_lowercase())
            .map_err(|_| "invalid SSH Host pattern")?;
        if pattern.matches(&host.to_ascii_lowercase()) {
            if negated {
                return Ok(false);
            }
            matched = true;
        }
    }
    Ok(matched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn reachable_and_closed_ports_have_distinct_statuses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap();
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_address = closed.local_addr().unwrap();
        drop(closed);
        let results = probe_all(
            &[
                ProbeTarget::Direct(open.to_string()),
                ProbeTarget::Direct(closed_address.to_string()),
            ],
            Duration::from_millis(300),
        );
        assert_eq!(results[0].status, ProbeStatus::Reachable);
        assert!(results[0].latency_ms.is_some());
        assert_eq!(results[1].status, ProbeStatus::Refused);
    }

    #[test]
    fn exhausted_batch_budget_starts_no_connection() {
        let result = probe_all(
            &[ProbeTarget::Direct("127.0.0.1:22".into())],
            Duration::ZERO,
        );
        assert!(matches!(result[0].status, ProbeStatus::Unchecked(_)));
    }

    #[test]
    fn ssh_patterns_and_precedence_preserve_proxy_routes() {
        assert!(host_matches("*.example !secret.example", "desk.example").unwrap());
        assert!(!host_matches("*.example !secret.example", "secret.example").unwrap());
        assert_eq!(
            direct_endpoint("[::1]:48221").unwrap(),
            ("::1".into(), 48221)
        );
        let directory = std::env::temp_dir().join(format!("jwm-peer-probe-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("ssh_config");
        fs::write(
            &file,
            "Host desk\n HostName 192.0.2.10\n Port 2222\n ProxyJump gateway\nHost *\n Port 22\n",
        )
        .unwrap();
        let mut config = SshConfig::default();
        parse_config(&file, "desk", &mut true, &mut config, 0).unwrap();
        assert_eq!(config.hostname.as_deref(), Some("192.0.2.10"));
        assert_eq!(config.port, Some(2222));
        assert_eq!(config.proxy_jump.as_deref(), Some("gateway"));
        fs::write(
            &file,
            "Match exec touch /tmp/should-not-run\n HostName 192.0.2.1\n",
        )
        .unwrap();
        assert!(parse_config(&file, "desk", &mut true, &mut SshConfig::default(), 0).is_err());
        fs::remove_dir_all(directory).unwrap();
    }
}
