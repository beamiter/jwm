//! Explicitly configured, read-only first-pair Notes SSH preview.
#[cfg(target_os = "linux")]
mod linux {
    use jwm_knowledge::notes_sync::pair_config::{
        Pair, absolute_member, identity, parse_pair, ssh_command,
    };
    use jwm_knowledge::notes_sync::{
        FirstSyncKind, LocalRootWitness, MAX_OFFERS_JSON_BYTES, MAX_SELECTABLE_OFFERS,
        encode_preview_summary, open_notebook_root, preview_child_pair, preview_child_pair_offers,
        read_replica_identity, verify_identity_pair,
    };
    use std::{
        io::Write,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Output {
        Entries,
        Summary,
        Offers,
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
