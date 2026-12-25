//! Explicitly configured, read-only first-pair Notes SSH preview.
#[cfg(target_os = "linux")]
mod linux {
    use jwm_knowledge::notes_sync::{
        FirstSyncKind, LocalRootWitness, ReplicaIdentity, encode_preview_summary,
        open_notebook_root, preview_child_pair, read_replica_identity, verify_identity_pair,
    };
    use serde::Deserialize;
    use std::{
        fs::OpenOptions,
        io::{Read, Write},
        os::unix::fs::OpenOptionsExt,
        path::{Component, Path, PathBuf},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Pair {
        local_root: PathBuf,
        local_identity: String,
        peer_identity: String,
        peer_host: String,
        peer_user: String,
        peer_port: u16,
        peer_root: String,
        peer_helper: String,
        known_hosts: PathBuf,
        identity_file: PathBuf,
    }

    fn identity(hex: &str) -> Result<ReplicaIdentity, &'static str> {
        if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Expected a 64-character hexadecimal replica/root identity");
        }
        let mut raw = [0; 32];
        for (i, byte) in raw.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                .map_err(|_| "Invalid replica/root identity")?;
        }
        ReplicaIdentity::decode(&raw).map_err(|_| "Invalid replica/root identity")
    }

    fn absolute_member(path: &Path) -> bool {
        path.is_absolute()
            && path != Path::new("/")
            && path
                .components()
                .skip(1)
                .all(|p| matches!(p, Component::Normal(_)))
    }

    fn ssh_file(path: &Path) -> Result<&str, &'static str> {
        // OpenSSH expands percent tokens in some path options and interprets
        // whitespace in its configuration syntax. Admit only literal paths.
        let name = path.to_str().ok_or("SSH file path must be UTF-8")?;
        if !absolute_member(path)
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        {
            return Err("SSH file path must be an absolute literal path without spaces or tokens");
        }
        Ok(name)
    }

    fn remote_word(path: &str) -> Result<String, &'static str> {
        if !absolute_member(Path::new(path))
            || path.len() > 4096
            || path.chars().any(char::is_control)
        {
            return Err("Remote path must be absolute, bounded, and contain no control characters");
        }
        // OpenSSH passes the command to the remote login shell. One quoted
        // POSIX word per path, including literal apostrophes.
        Ok(format!("'{}'", path.replace('\'', "'\\''")))
    }

    fn token(value: &str, allowed: &[u8], max: usize) -> bool {
        !value.is_empty()
            && value.len() <= max
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || allowed.contains(&b))
    }

    fn ssh_command(pair: &Pair) -> Result<Command, &'static str> {
        if !token(&pair.peer_host, b".-:", 253)
            || !token(&pair.peer_user, b"._-", 64)
            || pair.peer_port == 0
        {
            return Err("Invalid explicit SSH host, user or port");
        }
        let known = ssh_file(&pair.known_hosts)?;
        let key = ssh_file(&pair.identity_file)?;
        let command = format!(
            "{} {}",
            remote_word(&pair.peer_helper)?,
            remote_word(&pair.peer_root)?
        );
        let mut ssh = Command::new("/usr/bin/ssh");
        ssh.args([
            "-F",
            "/dev/null",
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oGlobalKnownHostsFile=/dev/null",
            "-oUpdateHostKeys=no",
            "-oIdentitiesOnly=yes",
            "-oIdentityAgent=none",
            "-oPreferredAuthentications=publickey",
            "-oPasswordAuthentication=no",
            "-oKbdInteractiveAuthentication=no",
            "-oControlMaster=no",
            "-oControlPath=none",
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
            "-oForwardX11=no",
            "-oPermitLocalCommand=no",
            "-oConnectTimeout=10",
            "-oConnectionAttempts=1",
        ]);
        ssh.arg(format!("-oUserKnownHostsFile={known}")).args([
            "-i",
            key,
            "-p",
            &pair.peer_port.to_string(),
            "-l",
            &pair.peer_user,
            "--",
            &pair.peer_host,
            &command,
        ]);
        Ok(ssh)
    }

    fn parse_pair(path: &Path) -> Result<Pair, &'static str> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| "Could not open pair configuration")?;
        if !file
            .metadata()
            .map_err(|_| "Could not read pair metadata")?
            .is_file()
        {
            return Err("Pair configuration must be a regular file");
        }
        let mut data = Vec::new();
        file.take(16385)
            .read_to_end(&mut data)
            .map_err(|_| "Could not read pair configuration")?;
        if data.len() > 16384 {
            return Err("Pair configuration exceeds 16 KiB");
        }
        serde_json::from_slice(&data).map_err(|_| "Invalid pair configuration")
    }

    fn preview(
        pair: Pair,
        local_scope: Option<(&Path, LocalRootWitness)>,
        summary: bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let expected = (
            identity(&pair.local_identity)?,
            identity(&pair.peer_identity)?,
        );
        verify_identity_pair(expected, expected)
            .map_err(|e| format!("Invalid paired identities: {e:?}"))?;
        if !absolute_member(&pair.local_root) {
            return Err("Local notebook root must be absolute".into());
        }
        if let Some((path, witness)) = local_scope {
            if !absolute_member(path) || path != pair.local_root {
                return Err("Pair configuration does not select the current notebook".into());
            }
            // Check before starting either child. The local helper repeats
            // the same witness on its own pinned descriptor, closing the
            // gap between this check and its actual lock/inventory open.
            let opened = open_notebook_root(path, Some(witness))
                .map_err(|_| "Current notebook directory changed")?;
            if read_replica_identity(&opened).ok() != Some(expected.0) {
                return Err("Current notebook replica identity changed".into());
            }
        }
        let mut ssh = ssh_command(&pair)?;
        let helper = std::env::current_exe()
            .map_err(|_| "Could not locate local helper")?
            .with_file_name("jwm-notes-sync-lock");
        if Instant::now() >= deadline {
            return Err("Pair preview deadline expired during local scope verification".into());
        }
        let mut local_command = Command::new(helper);
        local_command.arg(&pair.local_root);
        if let Some((_, witness)) = local_scope {
            let (device, inode) = witness.parts();
            local_command.args(["--expect-root", &device.to_string(), &inode.to_string()]);
        }
        let mut local = local_command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Could not start local lock helper")?;
        let peer = match ssh
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(peer) => peer,
            Err(_) => {
                let _ = local.kill();
                let _ = local.wait();
                return Err("Could not start SSH client".into());
            }
        };
        let entries = preview_child_pair(local, peer, expected, deadline)
            .map_err(|e| format!("Pair preview rejected: {e:?}"))?;
        if summary {
            let bytes = encode_preview_summary(&entries).map_err(|_| "Invalid preview summary")?;
            return std::io::stdout()
                .lock()
                .write_all(&bytes)
                .map_err(|_| "Could not write preview summary".into());
        }
        let entries: Vec<_> = entries
            .into_iter()
            .map(|entry| {
                let kind = match entry.kind {
                    FirstSyncKind::Identical => "identical",
                    FirstSyncKind::LocalOnly => "local-only",
                    FirstSyncKind::PeerOnly => "peer-only",
                    FirstSyncKind::Different => "different",
                    FirstSyncKind::PathConflict => "path-conflict",
                };
                serde_json::json!({"path": entry.path, "kind": kind})
            })
            .collect();
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer(
            &mut stdout,
            &serde_json::json!({"preview_only": true, "entries": entries}),
        )
        .map_err(|_| "Could not write preview")?;
        stdout
            .write_all(b"\n")
            .map_err(|_| "Could not write preview")?;
        Ok(())
    }

    pub fn run() -> Result<(), String> {
        let mut args = std::env::args_os().skip(1);
        const USAGE: &str = "Usage: jwm-notes-sync-preview <pair.json> [--expect-local-root <path> <device> <inode> [--summary-json]]";
        let config = args.next().ok_or(USAGE)?;
        let mut summary = false;
        let scope = match args.next() {
            None => None,
            Some(flag) if flag == "--expect-local-root" => {
                let path = args.next().ok_or(USAGE)?;
                let device = args.next().ok_or(USAGE)?;
                let inode = args.next().ok_or(USAGE)?;
                match args.next() {
                    None => {}
                    Some(flag) if flag == "--summary-json" && args.next().is_none() => {
                        summary = true
                    }
                    Some(_) => return Err(USAGE.into()),
                }
                Some((
                    PathBuf::from(path),
                    LocalRootWitness::parse(&device, &inode)
                        .map_err(|_| "Invalid current notebook directory witness")?,
                ))
            }
            Some(_) => return Err(USAGE.into()),
        };
        preview(
            parse_pair(Path::new(&config))?,
            scope
                .as_ref()
                .map(|(path, witness)| (path.as_path(), *witness)),
            summary,
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn remote_words_preserve_spaces_and_apostrophes() {
            assert_eq!(remote_word("/a b/c'd").unwrap(), "'/a b/c'\\''d'");
            for bad in ["relative", "/", "/a/../b", "/a\nb"] {
                assert!(remote_word(bad).is_err());
            }
            for bad in ["/a b", "/%d", "/a\nb", "relative"] {
                assert!(ssh_file(Path::new(bad)).is_err());
            }
        }

        #[test]
        fn pair_configuration_keeps_authentication_and_shell_boundaries() {
            let mut pair = Pair {
                local_root: "/local".into(),
                local_identity: "01".repeat(16) + &"02".repeat(16),
                peer_identity: "03".repeat(16) + &"04".repeat(16),
                peer_host: "127.0.0.1".into(),
                peer_user: "fixture".into(),
                peer_port: 2222,
                peer_root: "/peer/it's fine".into(),
                peer_helper: "/opt/bin/jwm-notes-sync-lock".into(),
                known_hosts: "/tmp/known".into(),
                identity_file: "/tmp/key".into(),
            };
            let command = ssh_command(&pair).unwrap();
            let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
            assert_eq!(command.get_program(), "/usr/bin/ssh");
            for required in [
                "-F",
                "/dev/null",
                "-T",
                "-oStrictHostKeyChecking=yes",
                "-oUserKnownHostsFile=/tmp/known",
                "-oIdentityAgent=none",
                "-oClearAllForwardings=yes",
                "-oControlPath=none",
                "-oUpdateHostKeys=no",
            ] {
                assert!(args.contains(&required), "{required}");
            }
            assert_eq!(
                args[args.len() - 3..],
                [
                    "--",
                    "127.0.0.1",
                    "'/opt/bin/jwm-notes-sync-lock' '/peer/it'\\''s fine'"
                ]
            );
            assert!(
                verify_identity_pair(
                    (
                        identity(&pair.local_identity).unwrap(),
                        identity(&pair.peer_identity).unwrap()
                    ),
                    (
                        identity(&pair.local_identity).unwrap(),
                        identity(&pair.peer_identity).unwrap()
                    )
                )
                .is_ok()
            );
            for bad in ["-proxy", "host;command", "user@host", "host name"] {
                pair.peer_host = bad.into();
                assert!(ssh_command(&pair).is_err());
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    if let Err(error) = linux::run() {
        eprintln!("jwm-notes-sync-preview: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("jwm-notes-sync-preview requires Linux");
    std::process::exit(1);
}
