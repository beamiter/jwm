//! Check the separate phone port before asking the user to scan a QR.
use crate::{RelayArgs, RelayRoute, child::Foreground, phone, picker_ui};
use jwm::remote::RemoteResult;
use jwm::remote::relay::{Endpoint, PhoneRelay, RelayTarget};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const OVERALL_LIMIT: Duration = Duration::from_secs(30);
const TIMEOUT: &str = "Phone check timed out. Check the relay address and DNS.";

pub(super) fn run(
    relay: Option<RelayRoute>,
    relay_key_file: Option<PathBuf>,
    public_host: Option<String>,
) -> RemoteResult<()> {
    let args = RelayArgs {
        relay,
        relay_key_file,
    };
    if args.relay.is_none() {
        return Err("select a phone ID: jwm-remote doctor --phone --relay ID[@HOST[:PORT]]".into());
    }
    let Endpoint::Relay {
        target, key_file, ..
    } = args.endpoint(None)?
    else {
        unreachable!()
    };
    let host = match public_host {
        Some(host) => host,
        None => phone::public_host(
            target
                .address()
                .rsplit_once(':')
                .ok_or("missing relay port")?
                .0,
        )?,
    };
    println!("Checking phone route {target} without sharing a desktop.");
    // This command exits after one report. Bound the total wall time including
    // both system resolver calls, which have no portable per-call timeout.
    let (send, receive) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("phone-route-check".into())
        .spawn(move || {
            let _ = send.send(check(&target, &key_file, &host));
        })?;
    match receive.recv_timeout(OVERALL_LIMIT) {
        Ok(result) => println!("{}", result?),
        Err(mpsc::RecvTimeoutError::Disconnected) => return Err("Phone check stopped.".into()),
        Err(mpsc::RecvTimeoutError::Timeout) => return Err(TIMEOUT.into()),
    }
    Ok(())
}

fn check(target: &RelayTarget, key: &Path, host: &str) -> RemoteResult<String> {
    let relay = PhoneRelay::connect(target.clone(), key).map_err(|error| {
        std::io::Error::other(format!("Cannot reserve the phone route {target}.\n{error}"))
    })?;
    let port = relay.port();
    let start = Instant::now();
    relay.check_https(host, &AtomicBool::new(false))?;
    Ok(format!(
        "Phone route {} is reachable from this network.\n\n{host}:{port}   ·   TLS 1.3   ·   {} ms for the HTTPS test\n\nThe test has stopped. Open Share with phone to connect.\nThe phone's network must also allow TCP {port}. Verify the certificate shown when sharing.",
        target.id(),
        start.elapsed().as_millis()
    ))
}

pub(super) fn dialog(target: &RelayTarget, key: &Path, host: &str) -> RemoteResult<()> {
    if !phone::can_return_to_hub() {
        return Ok(());
    }
    let message = format!(
        "Checking {target}\n\nTesting the phone port on {host} from this network.\nThe desktop stays private. No pairing will be saved."
    );
    // A worker thread cannot interrupt a blocking DNS lookup. Use a short-
    // lived child so Esc, lock and display loss close all sockets immediately.
    // Capture only the bounded diagnostic, with no inherited Hub notifications.
    let mut report = tempfile::tempfile()?;
    let mut command = Command::new(crate::child::installed_executable()?);
    command
        .args([
            "doctor",
            "--phone",
            "--relay",
            target.as_str(),
            "--relay-key-file",
        ])
        .arg(key)
        .args(["--public-host", host])
        .stdin(Stdio::null())
        .stdout(Stdio::from(report.try_clone()?))
        .stderr(Stdio::from(report.try_clone()?));
    let mut child = Foreground::spawn(&mut command)?;
    let start = Instant::now();
    let result = picker_ui::wait_for("Test phone relay", &message, || match child.try_wait() {
        Ok(Some(status)) => Some(Ok(status)),
        Ok(None) if start.elapsed() < OVERALL_LIMIT => None,
        Ok(None) => Some(Err(io::Error::new(io::ErrorKind::TimedOut, TIMEOUT))),
        Err(error) => Some(Err(error)),
    });
    drop(child);
    if let Some(result) = result?
        && phone::can_return_to_hub()
    {
        let status = result?;
        report.rewind()?;
        let mut text = String::new();
        report.take(8192).read_to_string(&mut text)?;
        let title = if status.success() {
            "Phone relay test passed"
        } else {
            "Phone relay test failed"
        };
        let body = text
            .trim()
            .split_once('\n')
            .map_or(text.trim(), |(_, body)| body);
        let body = body.strip_prefix("jwm-remote: ").unwrap_or(body);
        picker_ui::notice(
            title,
            if body.is_empty() {
                "Phone check stopped."
            } else {
                body
            },
        )?;
    }
    Ok(())
}
