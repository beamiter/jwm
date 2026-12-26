//! Explicitly configured, read-only first-pair Notes SSH preview.
#[cfg(target_os = "linux")]
mod linux {
    use jwm_knowledge::notes_sync::{
        FirstSyncKind, LocalRootWitness, MAX_OFFERS_JSON_BYTES, MAX_SELECTABLE_OFFERS,
        ReplicaIdentity, encode_preview_summary, open_notebook_root, preview_child_pair,
        preview_child_pair_offers, read_replica_identity, verify_identity_pair,
    };
    use serde::Deserialize;
    use sha2::{Digest, Sha256};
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
        #[serde(default)]
        peer_body_read: Option<PeerBodyRead>,
    }

    /// Presence is an explicit operator opt-in for the fixed v4 root.
    /// Ordinary previews continue negotiating v3 even when this is present.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PeerBodyRead {
        device: u64,
        inode: u64,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Output {
        Entries,
        Summary,
        Offers,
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

    fn ssh_command(pair: &Pair, body_read: bool) -> Result<Command, &'static str> {
        if !token(&pair.peer_host, b".-:", 253)
            || !token(&pair.peer_user, b"._-", 64)
            || pair.peer_port == 0
        {
            return Err("Invalid explicit SSH host, user or port");
        }
        let known = ssh_file(&pair.known_hosts)?;
        let key = ssh_file(&pair.identity_file)?;
        let mut command = format!(
            "{} {}",
            remote_word(&pair.peer_helper)?,
            remote_word(&pair.peer_root)?
        );
        if body_read {
            let root = pair
                .peer_body_read
                .as_ref()
                .ok_or("Pair has no explicit v4 body-read root")?;
            command.push_str(&format!(
                " --expect-root {} {} --allow-body-read",
                root.device, root.inode
            ));
        }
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

    fn parse_pair(path: &Path, expected_sha: Option<&str>) -> Result<Pair, &'static str> {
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
        if let Some(expected) = expected_sha
            && Sha256::digest(&data)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
                != expected
        {
            return Err("Pair configuration changed; obtain a new preview");
        }
        serde_json::from_slice(&data).map_err(|_| "Invalid pair configuration")
    }

    fn preview(
        pair: Pair,
        local_scope: Option<(&Path, LocalRootWitness)>,
        output: Output,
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
        if output == Output::Offers && local_scope.is_none() {
            return Err("Selectable preview needs the current local notebook witness".into());
        }
        let mut ssh = ssh_command(&pair, output == Output::Offers)?;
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
        if output == Output::Offers {
            let preview = preview_child_pair_offers(local, peer, expected, deadline)
                .map_err(|e| format!("Pair preview rejected: {e:?}"))?;
            // Both locks are released. Check the current local route again,
            // but do not interpret the observations as publication authority.
            let (path, witness) = local_scope.expect("required scope");
            let opened = open_notebook_root(path, Some(witness))
                .map_err(|_| "Current notebook directory changed")?;
            if read_replica_identity(&opened).ok() != Some(expected.0) {
                return Err("Current notebook replica identity changed".into());
            }
            let total = preview.offers.len();
            let summary =
                encode_preview_summary(&preview.entries).map_err(|_| "Invalid preview summary")?;
            let counts = jwm_knowledge::notes_sync::decode_preview_summary(&summary)
                .map_err(|_| "Invalid preview summary")?;
            let offers: Vec<_> = preview.offers.into_iter().take(MAX_SELECTABLE_OFFERS)
                .map(|entry| {
                    let digest: String = entry.offered.digest.iter().map(|b| format!("{b:02x}")).collect();
                    serde_json::json!({"path":entry.path,"bytes":entry.offered.bytes,"sha256":digest})
                }).collect();
            let mut bytes = serde_json::to_vec(&serde_json::json!({
                "schema":1,"preview_only":true,"counts":counts,"offers_total":total,
                "offers_omitted":total-offers.len(),"offers":offers
            }))
            .map_err(|_| "Could not encode selectable preview")?;
            bytes.push(b'\n');
            if bytes.len() > MAX_OFFERS_JSON_BYTES || Instant::now() >= deadline {
                return Err("Selectable preview exceeds output or deadline bound".into());
            }
            return std::io::stdout()
                .lock()
                .write_all(&bytes)
                .map_err(|_| "Could not write selectable preview".into());
        }
        let entries = preview_child_pair(local, peer, expected, deadline)
            .map_err(|e| format!("Pair preview rejected: {e:?}"))?;
        if output == Output::Summary {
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
        const USAGE: &str = "Usage: jwm-notes-sync-preview <pair.json> [--expect-local-root <path> <device> <inode> [--summary-json|--offers-json [--expect-pair-sha256 <digest>]]]";
        let config = args.next().ok_or(USAGE)?;
        let mut output = Output::Entries;
        let mut expected_pair = None;
        let scope = match args.next() {
            None => None,
            Some(flag) if flag == "--expect-local-root" => {
                let path = args.next().ok_or(USAGE)?;
                let device = args.next().ok_or(USAGE)?;
                let inode = args.next().ok_or(USAGE)?;
                match args.next() {
                    None => {}
                    Some(flag) if flag == "--summary-json" && args.next().is_none() => {
                        output = Output::Summary
                    }
                    Some(flag) if flag == "--offers-json" => {
                        output = Output::Offers;
                        match args.next() {
                            None => {}
                            Some(flag) if flag == "--expect-pair-sha256" => {
                                let digest =
                                    args.next().ok_or(USAGE)?.into_string().map_err(|_| USAGE)?;
                                if digest.len() != 64
                                    || !digest
                                        .bytes()
                                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                                    || args.next().is_some()
                                {
                                    return Err(USAGE.into());
                                }
                                expected_pair = Some(digest);
                            }
                            Some(_) => return Err(USAGE.into()),
                        }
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
            parse_pair(Path::new(&config), expected_pair.as_deref())?,
            scope
                .as_ref()
                .map(|(path, witness)| (path.as_path(), *witness)),
            output,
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
                peer_body_read: None,
            };
            let command = ssh_command(&pair, false).unwrap();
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
            assert!(ssh_command(&pair, true).is_err());
            pair.peer_body_read = Some(PeerBodyRead {
                device: 12,
                inode: 34,
            });
            let command = ssh_command(&pair, true).unwrap();
            assert_eq!(
                command.get_args().last().unwrap(),
                "'/opt/bin/jwm-notes-sync-lock' '/peer/it'\\''s fine' --expect-root 12 34 --allow-body-read"
            );
            assert!(
                !ssh_command(&pair, false)
                    .unwrap()
                    .get_args()
                    .last()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .contains("--allow-body-read")
            );
            for bad in ["-proxy", "host;command", "user@host", "host name"] {
                pair.peer_host = bad.into();
                assert!(ssh_command(&pair, false).is_err());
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
