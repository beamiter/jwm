//! Opt-in real OpenSSH integration. All credentials, roots and pairings are
//! generated inside one private fixture. No existing SSH configuration or
//! notebook is used; the daemon binds only an ephemeral loopback port.
#![cfg(all(target_os = "linux", feature = "local"))]
use jwm_knowledge::notes_sync::{
    DesktopPullCompletion, DesktopPullError, DesktopPullJob, NewNoteOutcome, PairPreviewError,
    SelectedDesktopOffer, SelectedPullError, Side, open_notebook_root, run_desktop_bound_offers,
    run_desktop_selected_pull,
};
use std::{
    fs, io,
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};

const HELPER: &str = env!("CARGO_BIN_EXE_jwm-notes-sync-lock");
const PREVIEW: &str = env!("CARGO_BIN_EXE_jwm-notes-sync-preview");
const BODY: &[u8] = b"\xef\xbb\xbf# \xe7\xa0\x94\xe7\xa9\xb6\r\nexact\r\n";

struct Private(PathBuf);
impl Private {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "jwm-job-ssh-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        // ssh_file admits only literal ASCII paths.
        assert!(
            path.to_str()
                .unwrap()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        );
        Self(path)
    }
}
impl Drop for Private {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn command_ok(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
fn reacquire(root: &Path) {
    use std::io::Write;
    let mut child = Command::new(HELPER)
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"JWMNS\x01LQ")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("replica lock re-acquisition timed out");
        }
        thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"RL");
}

#[test]
#[ignore = "requires installed OpenSSH server and permission for a private loopback listener"]
fn confirmed_owner_real_ssh_each_gate_both_lock_orders() {
    let fixture = Private::new();
    let dir = &fixture.0;
    for key in ["host", "client"] {
        command_ok(
            Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(dir.join(key)),
        );
    }
    fs::copy(dir.join("client.pub"), dir.join("authorized_keys")).unwrap();
    fs::set_permissions(
        dir.join("authorized_keys"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let port = address.port();
    let user = Command::new("id").arg("-un").output().unwrap();
    assert!(user.status.success());
    let user = String::from_utf8(user.stdout).unwrap();
    let user = user.trim();
    assert!(
        !user.is_empty()
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    );
    let public = fs::read_to_string(dir.join("host.pub")).unwrap();
    let mut parts = public.split_whitespace();
    fs::write(
        dir.join("known_hosts"),
        format!(
            "[127.0.0.1]:{port} {} {}\n",
            parts.next().unwrap(),
            parts.next().unwrap()
        ),
    )
    .unwrap();
    let config = dir.join("sshd_config");
    fs::write(&config,format!(
        "Port {port}\nListenAddress 127.0.0.1\nHostKey {0}/host\nPidFile {0}/pid\nAuthorizedKeysFile {0}/authorized_keys\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitRootLogin no\nAllowUsers {user}\nAllowTcpForwarding no\nX11Forwarding no\nAllowAgentForwarding no\nPermitTTY no\nPrintMotd no\nLogLevel ERROR\n",dir.display()
    )).unwrap();
    let mut server = Server(
        Command::new("/usr/sbin/sshd")
            .args(["-D", "-e", "-f"])
            .arg(config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "private sshd exited"
        );
        if TcpStream::connect_timeout(&address, Duration::from_millis(50)).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "private sshd unavailable");
        thread::sleep(Duration::from_millis(25));
    }
    let home = dir.join("home");
    let bin = home.join(".local/lib/jwm/notes-sync/current");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(PREVIEW, bin.join("jwm-notes-sync-preview")).unwrap();
    fs::copy(HELPER, bin.join("jwm-notes-sync-lock")).unwrap();
    for reverse in [false, true] {
        for mode in [
            "success",
            "deny-1",
            "deny-2",
            "deny-3",
            "deny-4",
            "deny-5",
            "deny-6",
            "cancel-before",
            "no-poll",
            "swap-pair",
            "release-error",
            "disconnect-4",
            "disconnect-5",
            "disconnect-6",
        ] {
            let case = dir.join(format!("{reverse}-{mode}"));
            let local = case.join("local");
            let peer = case.join("peer");
            fs::create_dir_all(&local).unwrap();
            fs::create_dir(&peer).unwrap();
            let mut ids = [
                [1u8; 16].into_iter().chain([2u8; 16]).collect::<Vec<_>>(),
                [3u8; 16].into_iter().chain([4u8; 16]).collect(),
            ];
            if reverse {
                ids.swap(0, 1);
            }
            for (root, id) in [(&local, &ids[0]), (&peer, &ids[1])] {
                fs::write(root.join(".jwm-notes-replica"), id).unwrap();
            }
            fs::write(local.join("原笔记.md"), b"local unchanged\n").unwrap();
            fs::write(peer.join("研究.md"), BODY).unwrap();
            let marker = case.join("release_error");
            let wrapper = case.join("peer_helper");
            // Paths are generated locally; quote apostrophes in the built helper.
            let quoted =
                |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\"'\"'"));
            let peer_pid = case.join("peer_pid");
            if mode.starts_with("disconnect-") {
                // The fixture records only its own command PID, then execs
                // the actual helper in that same SSH session. Preview also
                // uses the wrapper; remove that registration before pulling.
                fs::write(
                    &wrapper,
                    format!(
                        "#!/bin/sh\nprintf '%s\\n' \"$$\" > {}\nexec {} \"$@\"\n",
                        quoted(&peer_pid),
                        quoted(Path::new(HELPER))
                    ),
                )
                .unwrap();
            } else {
                fs::write(&wrapper,format!("#!/bin/sh\n{} \"$@\"\nr=$?\nif [ \"$r\" -eq 0 ] && [ -f {} ]; then exit 9; fi\nexit \"$r\"\n",quoted(Path::new(HELPER)),quoted(&marker))).unwrap();
            }
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
            let meta = fs::metadata(&peer).unwrap();
            let hex = |id: &[u8]| id.iter().map(|b| format!("{b:02x}")).collect::<String>();
            let pair = case.join("pair.json");
            fs::write(&pair,serde_json::to_vec(&serde_json::json!({
                "local_root":local,"local_identity":hex(&ids[0]),"peer_identity":hex(&ids[1]),
                "peer_host":"127.0.0.1","peer_user":user,"peer_port":port,"peer_root":peer,
                "peer_helper":wrapper,"known_hosts":dir.join("known_hosts"),"identity_file":dir.join("client"),
                "peer_body_read":{"device":meta.dev(),"inode":meta.ino()}
            })).unwrap()).unwrap();
            let pinned = open_notebook_root(&local, None).unwrap();
            let offers =
                run_desktop_bound_offers(&home, &pair, &local, &pinned, &AtomicBool::new(false))
                    .unwrap();
            let index = offers
                .preview()
                .offers
                .iter()
                .position(|o| o.path == "研究.md")
                .unwrap();
            let selection = offers.select(index).unwrap();
            drop(offers);
            if mode.starts_with("disconnect-") {
                fs::remove_file(&peer_pid).unwrap();
            }
            if mode == "swap-pair" {
                let bytes = fs::read(&pair).unwrap();
                let replacement = pair.with_extension("new");
                fs::write(&replacement, bytes).unwrap();
                fs::rename(replacement, &pair).unwrap();
            }
            if mode == "release-error" {
                fs::write(&marker, b"1").unwrap();
            }
            let mut job = DesktopPullJob::start_confirmed(selection).unwrap();
            if mode == "cancel-before" {
                job.cancel();
            }
            if mode == "no-poll" {
                thread::sleep(Duration::from_millis(2200));
            }
            let mut checks = 0;
            let deadline = Instant::now() + Duration::from_secs(35);
            while job.pending() {
                job.poll(|selected| {
                    checks += 1;
                    assert_eq!(selected.root(), local);
                    assert_eq!(selected.offer().path, "研究.md");
                    if mode
                        .strip_prefix("disconnect-")
                        .is_some_and(|n| n.parse::<usize>().unwrap() == checks)
                    {
                        // Terminate only the helper in this test-owned SSH
                        // command. Observe actual remote lock release, not
                        // a simulated transport error. Before the final
                        // remote V proof no destination may be published.
                        assert!(!local.join("研究.md").exists());
                        stop_fixture_helper(&peer_pid, &peer);
                        await_release(&peer);
                        assert!(matches!(
                            jwm_knowledge::notes_sync::ReplicaLock::try_acquire(&pinned),
                            Err(jwm_knowledge::notes_sync::ReplicaLockError::Busy)
                        ));
                    }
                    if mode
                        .strip_prefix("deny-")
                        .is_some_and(|n| n.parse::<usize>().unwrap() == checks)
                    {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    Ok(())
                });
                assert!(Instant::now() < deadline, "{reverse} {mode}");
                thread::sleep(Duration::from_millis(1));
            }
            eprintln!("{reverse} {mode}: checks={checks} {:?}", job.completion());
            match mode {
                "success" | "release-error" | "disconnect-6" => {
                    assert!(
                        matches!(job.completion(),Some(DesktopPullCompletion::Finished(Ok(r))) if r.outcome==NewNoteOutcome::Published && r.release.is_ok()==(mode=="success"))
                    );
                    assert_eq!(checks, 6);
                    assert_eq!(fs::read(local.join("研究.md")).unwrap(), BODY);
                }
                _ => {
                    assert!(matches!(
                        job.completion(),
                        Some(DesktopPullCompletion::Finished(Err(_)))
                    ));
                    assert!(!local.join("研究.md").exists());
                    if let Some(n) = mode.strip_prefix("deny-") {
                        assert_eq!(checks, n.parse::<usize>().unwrap());
                    }
                    if let Some(n) = mode.strip_prefix("disconnect-") {
                        assert_eq!(checks, n.parse::<usize>().unwrap());
                    }
                    if mode == "cancel-before" || mode == "no-poll" {
                        assert_eq!(checks, 0);
                    }
                }
            }
            assert_eq!(
                fs::read(local.join("原笔记.md")).unwrap(),
                b"local unchanged\n"
            );
            assert_eq!(fs::read(peer.join("研究.md")).unwrap(), BODY);
            for (root, id) in [(&local, &ids[0]), (&peer, &ids[1])] {
                assert_eq!(fs::read(root.join(".jwm-notes-replica")).unwrap(), *id);
                reacquire(root);
            }
            if mode.starts_with("disconnect-") {
                use jwm_knowledge::notes_sync::NewNoteError;
                match (mode, job.completion()) {
                    (
                        "disconnect-4",
                        Some(DesktopPullCompletion::Finished(Err(DesktopPullError::Transfer(
                            SelectedPullError::Transport(error),
                        )))),
                    ) => {
                        assert!(peer_command_lost(error));
                    }
                    (
                        "disconnect-5",
                        Some(DesktopPullCompletion::Finished(Err(DesktopPullError::Transfer(
                            SelectedPullError::Import(NewNoteError::BeforePublication(error)),
                        )))),
                    ) => {
                        assert_eq!(error.kind(), io::ErrorKind::Other);
                        assert!(
                            error
                                .to_string()
                                .starts_with("source revalidation: Io(Peer, ")
                        );
                        assert!(
                            error.to_string().contains("BrokenPipe")
                                || error.to_string().contains("UnexpectedEof")
                                || error.to_string().contains("ConnectionReset")
                        );
                    }
                    ("disconnect-6", Some(DesktopPullCompletion::Finished(Ok(result)))) => {
                        assert!(peer_command_lost(result.release.as_ref().unwrap_err()));
                    }
                    _ => panic!(
                        "unexpected disconnect observation: {mode} {:?}",
                        job.completion()
                    ),
                }
                // The final-gate case may have published the verified
                // snapshot despite loss of release confirmation; no retry.
                eprintln!(
                    "PASS real SSH peer command loss {reverse} {mode}; exact publication boundary and reusable locks"
                );
            }
        }
    }
    overlapping_pair_transfers(dir, &home, user, port);
}

fn peer_command_lost(error: &PairPreviewError) -> bool {
    matches!(
        error,
        PairPreviewError::Io(
            Side::Peer,
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
        )
    )
}

// The PID file is private to this case, written by the wrapper before exec.
// Verify the executable and exact notebook argument before terminating it;
// never search for or signal unrelated SSH or helper processes.
fn stop_fixture_helper(registration: &Path, peer: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let pid: u32 = fs::read_to_string(registration)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid > 1 && pid <= i32::MAX as u32);
    let process = PathBuf::from(format!("/proc/{pid}"));
    assert_eq!(
        fs::read_link(process.join("exe")).unwrap(),
        fs::canonicalize(HELPER).unwrap()
    );
    let args = fs::read(process.join("cmdline")).unwrap();
    assert!(
        args.split(|&byte| byte == 0)
            .any(|arg| arg == peer.as_os_str().as_bytes())
    );
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
}

// Unlike the immediate-success check above, the losing SSH process can
// disconnect before its remote helper observes EOF. Accept only an actual
// lock receipt, retrying the explicit busy response within a fixed deadline.
fn await_release(root: &Path) {
    use std::io::Write;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut child = Command::new(HELPER)
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"JWMNS\x01LQ")
            .unwrap();
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("triad lock release timed out");
            }
            thread::sleep(Duration::from_millis(5));
        }
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        match result.stdout.as_slice() {
            b"RL" => return,
            b"RB" => (),
            other => panic!("unexpected lock response: {other:?}"),
        }
        assert!(Instant::now() < deadline, "triad lock remained busy");
        thread::sleep(Duration::from_millis(10));
    }
}

// Run actual scoped production preview and transfer code, not a simulated
// SSH command or a stand-in flock. The fourth eligibility call is the
// pre-body checkpoint: both locks and the peer inventory already exist.
// Nested transfer attempts keep the owner suspended at that checkpoint
// without consuming its permit or altering the production session budget.
fn overlapping_pair_transfers(dir: &Path, home: &Path, user: &str, port: u16) {
    let triad = dir.join("triad");
    fs::create_dir(&triad).unwrap();
    // C orders before A and B, so overlap attempts exercise rollback of
    // either a local first lock or a remote first lock on a second refusal.
    let roots = ["a", "b", "c"].map(|name| triad.join(name));
    let ids = [(3u8, 4u8), (5, 6), (1, 2)].map(|(replica, root)| {
        let mut id = [replica; 32];
        id[16..].fill(root);
        id
    });
    let names = ["A.md", "B.md", "C.md"];
    let bodies = [b"# A\r\n".as_slice(), BODY, b"# C\n".as_slice()];
    for i in 0..3 {
        fs::create_dir(&roots[i]).unwrap();
        fs::write(roots[i].join(".jwm-notes-replica"), ids[i]).unwrap();
        fs::write(roots[i].join(names[i]), bodies[i]).unwrap();
    }
    let helper = home.join(".local/lib/jwm/notes-sync/current/jwm-notes-sync-lock");
    let selection = |local: usize, peer: usize| -> SelectedDesktopOffer {
        let witness = fs::metadata(&roots[peer]).unwrap();
        let hex = |id: &[u8]| id.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let config = triad.join(format!("{local}-{peer}.json"));
        fs::write(
            &config,
            serde_json::to_vec(&serde_json::json!({
                "local_root": roots[local], "local_identity": hex(&ids[local]),
                "peer_identity": hex(&ids[peer]), "peer_host": "127.0.0.1",
                "peer_user": user, "peer_port": port, "peer_root": roots[peer],
                "peer_helper": helper, "known_hosts": dir.join("known_hosts"),
                "identity_file": dir.join("client"),
                "peer_body_read": {"device": witness.dev(), "inode": witness.ino()}
            }))
            .unwrap(),
        )
        .unwrap();
        let pinned = open_notebook_root(&roots[local], None).unwrap();
        let offers = run_desktop_bound_offers(
            home,
            &config,
            &roots[local],
            &pinned,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(offers.preview().offers.len(), 1);
        assert_eq!(offers.preview().offers[0].path, names[peer]);
        offers.select(0).unwrap()
    };
    let ab = selection(0, 1);
    let ba = selection(1, 0);
    let ac = selection(0, 2);
    let cb = selection(2, 1);
    let unchanged = || {
        for i in 0..3 {
            assert_eq!(
                fs::read(roots[i].join(".jwm-notes-replica")).unwrap(),
                ids[i]
            );
            for j in 0..3 {
                if i == j {
                    assert_eq!(fs::read(roots[i].join(names[j])).unwrap(), bodies[j]);
                } else {
                    assert!(!roots[i].join(names[j]).exists());
                }
            }
        }
    };
    for owner in [&ab, &ba] {
        let mut checks = 0;
        let result = run_desktop_selected_pull(owner, || {
            checks += 1;
            if checks == 4 {
                for (candidate, expected) in [
                    (&ab, Side::Local),
                    (&ba, Side::Peer),
                    (&ac, Side::Local),
                    (&cb, Side::Peer),
                ] {
                    let refused = run_desktop_selected_pull(candidate, || Ok(()));
                    assert!(
                        matches!(&refused, Err(DesktopPullError::Transfer(
                            SelectedPullError::Transport(PairPreviewError::Busy(side))
                        )) if *side == expected),
                        "expected exactly {expected:?} busy: {refused:?}"
                    );
                    // C must remain available even when it was acquired as
                    // the first lock by the contender before refusal.
                    await_release(&roots[2]);
                    unchanged();
                }
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(())
        });
        assert_eq!(checks, 4);
        assert!(
            matches!(
                result,
                Err(DesktopPullError::Transfer(SelectedPullError::Transport(
                    PairPreviewError::Io(Side::Local, io::ErrorKind::Interrupted)
                )))
            ),
            "{result:?}"
        );
        for root in &roots {
            await_release(root);
        }
        unchanged();
        eprintln!(
            "PASS real SSH held pair refused reverse and overlapping transfers; all replica locks released"
        );
    }
    let result = run_desktop_selected_pull(&ab, || Ok(())).unwrap();
    assert_eq!(result.outcome, NewNoteOutcome::Published);
    assert!(result.release.is_ok());
    assert_eq!(fs::read(roots[0].join(names[1])).unwrap(), bodies[1]);
    for i in 0..3 {
        assert_eq!(
            fs::read(roots[i].join(".jwm-notes-replica")).unwrap(),
            ids[i]
        );
        assert_eq!(fs::read(roots[i].join(names[i])).unwrap(), bodies[i]);
        for (j, name) in names.iter().enumerate() {
            if i != j && (i, j) != (0, 1) {
                assert!(!roots[i].join(name).exists());
            }
        }
        await_release(&roots[i]);
    }
    eprintln!(
        "PASS real SSH triad two lock orders, eight Busy refusals, cancellation and exact single-note retry"
    );
}
