//! Actual App input/draw path plus a private real SSH session. Opt-in so
//! routine test runners do not need sshd or permission to listen on loopback.
use crate::{
    app::{Action, App, Dialog, Document, sync_preview::SyncPreview},
    notes_scope::NotebookScope,
};
use std::{
    fs,
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use winit::keyboard::ModifiersState;

struct Fixture(PathBuf);
impl Drop for Fixture {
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
fn checked(cmd: &mut Command) {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
fn click(app: &mut App, cr: &cairo::Context, pick: impl Fn(&Action) -> bool) {
    app.draw(cr, 540., 360., false);
    let rect = app
        .hits
        .iter()
        .find(|h| pick(&h.action))
        .expect("visible action")
        .rect;
    assert!(rect.x >= 0.0 && rect.y >= 0.0 && rect.x + rect.w <= 540.0 && rect.y + rect.h <= 360.0);
    app.motion(rect.x + rect.w / 2., rect.y + rect.h / 2.);
    app.press(ModifiersState::default());
    app.release();
}

#[test]
#[ignore = "opt-in private OpenSSH + separately built matching note helpers; offscreen App, not native display"]
fn sync_import_real_ssh_pointer_path_retains_late_release_result() {
    // Recent/index/history side effects must also remain inside a freshly
    // allocated test state directory, not the developer's desktop profile.
    let state =
        PathBuf::from(std::env::var_os("JWM_SYNC_TEST_STATE").expect("private test state root"));
    assert!(state.is_absolute());
    for (var, subdir) in [
        ("XDG_STATE_HOME", "state"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_RUNTIME_DIR", "runtime"),
    ] {
        let path = PathBuf::from(std::env::var_os(var).expect("private XDG test directory"));
        assert_eq!(path, state.join(subdir));
        assert!(
            path.is_dir() && fs::read_dir(&path).unwrap().next().is_none(),
            "{var} must be freshly empty"
        );
    }
    let helpers = PathBuf::from(
        std::env::var_os("JWM_SYNC_TEST_HELPERS")
            .expect("point to matching built notes sync helpers"),
    );
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-app-import-{}",
        jwm_knowledge::markdown::new_id().unwrap()
    )));
    let dir = &fixture.0;
    fs::create_dir(dir).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        dir.to_str()
            .unwrap()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
    );
    let home = dir.join("home");
    let bin = home.join(".local/lib/jwm/notes-sync/current");
    fs::create_dir_all(&bin).unwrap();
    for name in ["jwm-notes-sync-lock", "jwm-notes-sync-preview"] {
        fs::copy(helpers.join(name), bin.join(name)).unwrap();
    }
    for name in ["client", "host"] {
        checked(
            Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(dir.join(name)),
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
    let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
    let user = user.trim();
    assert!(
        !user.is_empty()
            && user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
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
    fs::write(&config,format!("Port {port}\nListenAddress 127.0.0.1\nHostKey {0}/host\nPidFile {0}/pid\nAuthorizedKeysFile {0}/authorized_keys\nStrictModes no\nUsePAM no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitRootLogin no\nAllowUsers {user}\nAllowTcpForwarding no\nX11Forwarding no\nAllowAgentForwarding no\nPermitTTY no\nPrintMotd no\nLogLevel ERROR\n",dir.display())).unwrap();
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
        assert!(server.0.try_wait().unwrap().is_none());
        if TcpStream::connect_timeout(&address, Duration::from_millis(50)).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(25));
    }
    let cr =
        cairo::Context::new(cairo::ImageSurface::create(cairo::Format::ARgb32, 540, 360).unwrap())
            .unwrap();
    for (round, late) in [(1, false), (2, true)] {
        let case = dir.join(format!("case-{round}"));
        let local = case.join("local");
        let peer = case.join("peer");
        fs::create_dir_all(&local).unwrap();
        fs::create_dir(&peer).unwrap();
        let (a, b) = (
            [[1u8; 16], [2u8; 16]].concat(),
            [[3u8; 16], [4u8; 16]].concat(),
        );
        fs::write(local.join(".jwm-notes-replica"), &a).unwrap();
        fs::write(peer.join(".jwm-notes-replica"), &b).unwrap();
        let original = local.join("原笔记.md");
        fs::write(&original, b"original\n").unwrap();
        let body = b"\xef\xbb\xbf# exact\r\n";
        fs::write(peer.join("研究.md"), body).unwrap();
        let marker = case.join("release-error");
        let helper = case.join("peer-helper");
        fs::write(&helper,format!("#!/bin/sh\n'{0}/jwm-notes-sync-lock' \"$@\"\nr=$?\nif [ \"$r\" -eq 0 ] && [ -f '{1}' ]; then sleep 1; exit 9; fi\nexit \"$r\"\n",bin.display(),marker.display())).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let meta = fs::metadata(&peer).unwrap();
        let pair = case.join("pair.json");
        fs::write(&pair,serde_json::to_vec(&serde_json::json!({
            "local_root":local,"local_identity":"01".repeat(16)+&"02".repeat(16),"peer_identity":"03".repeat(16)+&"04".repeat(16),
            "peer_host":"127.0.0.1","peer_user":user,"peer_port":port,"peer_root":peer,"peer_helper":helper,
            "known_hosts":dir.join("known_hosts"),"identity_file":dir.join("client"),"peer_body_read":{"device":meta.dev(),"inode":meta.ino()}
        })).unwrap()).unwrap();
        let scope = NotebookScope::open(&local).unwrap();
        let mut app = App::new_scoped(scope.clone(), Some(original.clone()), None).unwrap();
        let (text, revision) = match &app.document {
            Document::Notes(notes) => (notes.editor.text.clone(), notes.editor.revision),
            _ => panic!(),
        };
        app.dialog = Some(Dialog::SyncPreview(Box::new(
            SyncPreview::start_offers(round, scope, home.clone(), pair).unwrap(),
        )));
        let deadline = Instant::now() + Duration::from_secs(35);
        while app.loading() {
            assert!(Instant::now() < deadline);
            app.tick();
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            matches!(&app.dialog,Some(Dialog::SyncPreview(v)) if v.message().contains("研究.md"))
        );
        click(&mut app, &cr, |a| matches!(a, Action::SyncSelect(..)));
        assert!(matches!(&app.dialog,Some(Dialog::SyncPreview(v)) if v.viewing_detail()));
        while matches!(&app.dialog,Some(Dialog::SyncPreview(v)) if v.can_page(true)) {
            click(&mut app, &cr, |a| matches!(a, Action::SyncPage(_, _, true)));
        }
        assert!(!local.join("研究.md").exists());
        if late {
            fs::write(&marker, b"1").unwrap();
        }
        click(&mut app, &cr, |a| matches!(a, Action::SyncConfirm(..)));
        assert!(app.sync_import_active());
        assert!(app.loading());
        // Try routes that would normally touch the draft. None may replace
        // the saved draft or dismiss the independent operation.
        app.ime("not inserted".into(), true);
        app.action(Action::New);
        app.action(Action::Cancel);
        let deadline = Instant::now() + Duration::from_secs(35);
        let mut cancelled = false;
        while app.loading() {
            assert!(Instant::now() < deadline);
            app.tick();
            if late && !cancelled && local.join("研究.md").exists() {
                assert!(
                    app.loading(),
                    "late test must request cancellation before release observation"
                );
                app.close(); // no window close effect; result must survive
                assert!(app.effects.is_empty());
                cancelled = true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(cancelled, late);
        assert_eq!(fs::read(local.join("研究.md")).unwrap(), body);
        assert_eq!(fs::read(peer.join("研究.md")).unwrap(), body);
        assert_eq!(fs::read(&original).unwrap(), b"original\n");
        assert!(app.sync_import_active());
        let receipt = app.sync_import.as_ref().unwrap().message();
        assert!(receipt.contains("新笔记已导入"), "{receipt}");
        assert_eq!(receipt.contains("释放确认失败"), late);
        click(&mut app, &cr, |a| matches!(a, Action::SyncImportDismiss(_)));
        assert!(!app.sync_import_active());
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            app.tick();
            let Document::Notes(notes) = &app.document else {
                panic!()
            };
            assert_eq!(notes.editor.text, text);
            assert_eq!(notes.editor.revision, revision);
            if notes
                .rows
                .iter()
                .any(|(path, _)| path == &local.join("研究.md"))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "originating notebook did not refresh"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}
