#![cfg(all(target_os = "linux", feature = "local"))]

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

struct Sandbox(PathBuf);
impl Sandbox {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "notes-sync-helper-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Session(Child);
impl Session {
    fn start(root: &Path) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-lock"))
                .arg(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
    fn write(&mut self, bytes: &[u8]) {
        self.0.stdin.as_mut().unwrap().write_all(bytes).unwrap();
    }
    fn receive(&mut self) -> u8 {
        let mut byte = [0];
        self.0
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut byte)
            .unwrap();
        byte[0]
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn two_sessions_contend_and_eof_releases_without_touching_notes() {
    let notebook = Sandbox::new();
    let note = notebook.0.join("研究.md");
    let bytes = b"note\r\n";
    fs::write(&note, bytes).unwrap();
    let mut first = Session::start(&notebook.0);
    first.write(b"JWMNS\x01");
    assert_eq!(first.receive(), b'R');
    let mut second = Session::start(&notebook.0.join("."));
    second.write(b"JWMNS\x01L");
    assert_eq!(second.receive(), b'R');
    assert_eq!(second.receive(), b'L'); // Hello alone didn't acquire.
    first.write(b"L");
    assert_eq!(first.receive(), b'B');
    assert!(first.0.wait().unwrap().success());
    drop(second.0.stdin.take()); // OpenSSH channel EOF passes through this pipe.
    assert!(second.0.wait().unwrap().success());
    let mut third = Session::start(&notebook.0);
    third.write(b"JWMNS\x01L");
    assert_eq!(third.receive(), b'R');
    assert_eq!(third.receive(), b'L');
    third.write(b"Q");
    assert!(third.0.wait().unwrap().success());
    assert_eq!(fs::read(&note).unwrap(), bytes);
    assert_eq!(fs::read_dir(&notebook.0).unwrap().count(), 1);
}

#[test]
fn wrong_version_and_symlink_are_rejected_without_taking_the_lock() {
    let notebook = Sandbox::new();
    let link = notebook.0.join("alias");
    std::os::unix::fs::symlink(&notebook.0, &link).unwrap();
    let mut symlink = Session::start(&link);
    assert!(!symlink.0.wait().unwrap().success());
    let mut wrong_version = Session::start(&notebook.0);
    wrong_version.write(b"JWMNS\x04L");
    assert!(!wrong_version.0.wait().unwrap().success());
    let mut valid = Session::start(&notebook.0);
    valid.write(b"JWMNS\x01LQ");
    assert_eq!(valid.receive(), b'R');
    assert_eq!(valid.receive(), b'L');
    assert!(valid.0.wait().unwrap().success());
}

fn acquire(root: &Path) -> Result<Session, u8> {
    let mut session = Session::start(root);
    session.write(b"JWMNS\x01L");
    assert_eq!(session.receive(), b'R');
    match session.receive() {
        b'L' => Ok(session),
        b'B' => {
            assert!(session.0.wait().unwrap().success());
            Err(b'B')
        }
        other => panic!("unexpected lock reply: {other}"),
    }
}

#[test]
fn ordered_pairs_exclude_reverse_and_overlap_across_helper_processes() {
    use jwm_knowledge::notes_sync::{PairLockError, Side, try_lock_pair};

    let a = Sandbox::new();
    let b = Sandbox::new();
    let c = Sandbox::new();
    let id_a = [1; 16];
    let id_b = [2; 16];
    let id_c = [3; 16];

    // C→A must take A first, then roll it back when C is already busy.
    let held_c = acquire(&c.0).unwrap();
    let mut order = Vec::new();
    let attempt = try_lock_pair(id_c, id_a, |side| {
        order.push(side);
        match side {
            Side::Local => acquire(&c.0),
            Side::Peer => acquire(&a.0),
        }
    });
    assert!(matches!(
        attempt,
        Err(PairLockError::Acquire(Side::Local, b'B'))
    ));
    assert_eq!(order, [Side::Peer, Side::Local]);
    drop(acquire(&a.0).expect("A must be released after C refused the pair"));
    drop(held_c);

    let pair = try_lock_pair(id_a, id_b, |side| match side {
        Side::Local => acquire(&a.0),
        Side::Peer => acquire(&b.0),
    })
    .unwrap();

    let mut order = Vec::new();
    let reverse = try_lock_pair(id_b, id_a, |side| {
        order.push(side);
        match side {
            Side::Local => acquire(&b.0),
            Side::Peer => acquire(&a.0.join(".")),
        }
    });
    assert!(matches!(
        reverse,
        Err(PairLockError::Acquire(Side::Peer, b'B'))
    ));
    assert_eq!(order, [Side::Peer]);

    let mut order = Vec::new();
    let overlap = try_lock_pair(id_a, id_c, |side| {
        order.push(side);
        match side {
            Side::Local => acquire(&a.0),
            Side::Peer => acquire(&c.0),
        }
    });
    assert!(matches!(
        overlap,
        Err(PairLockError::Acquire(Side::Local, b'B'))
    ));
    assert_eq!(order, [Side::Local]);
    drop(acquire(&c.0).expect("unrelated C remains available"));

    drop(pair);
    let free_a = acquire(&a.0).unwrap();
    let free_b = acquire(&b.0).unwrap();
    let free_c = acquire(&c.0).unwrap();
    for root in [&a.0, &b.0, &c.0] {
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }
    drop((free_a, free_b, free_c));
}

fn v2(root: &Path) -> Session {
    let mut session = Session::start(root);
    session.write(b"JWMNS\x02L");
    assert_eq!(session.receive(), b'R');
    assert_eq!(session.receive(), b'L');
    session
}

fn manifest(session: &mut Session) -> Vec<(String, u64, [u8; 32])> {
    let input = session.0.stdout.as_mut().unwrap();
    let mut length = [0; 4];
    let mut marker = [0; 1];
    input.read_exact(&mut marker).unwrap();
    assert_eq!(marker, [b'M']);
    input.read_exact(&mut length).unwrap();
    let length = u32::from_be_bytes(length) as usize;
    assert!(length <= 4 * 1024 * 1024);
    let mut payload = vec![0; length];
    input.read_exact(&mut payload).unwrap();
    let mut reader = payload.as_slice();
    let mut count = [0; 4];
    reader.read_exact(&mut count).unwrap();
    let count = u32::from_be_bytes(count);
    assert!(count <= 16_384);
    let mut result = Vec::new();
    for _ in 0..count {
        let mut len = [0; 2];
        reader.read_exact(&mut len).unwrap();
        let mut path = vec![0; u16::from_be_bytes(len) as usize];
        reader.read_exact(&mut path).unwrap();
        let mut bytes = [0; 8];
        reader.read_exact(&mut bytes).unwrap();
        let mut digest = [0; 32];
        reader.read_exact(&mut digest).unwrap();
        result.push((
            String::from_utf8(path).unwrap(),
            u64::from_be_bytes(bytes),
            digest,
        ));
    }
    assert!(reader.is_empty());
    let mut wire = marker.to_vec();
    wire.extend_from_slice(&(length as u32).to_be_bytes());
    wire.extend(payload);
    let decoded = jwm_knowledge::notes_sync::decode_manifest_frame(&wire).unwrap();
    assert_eq!(decoded.entries().len(), result.len());
    for (path, size, digest) in &result {
        assert_eq!(decoded.entries()[path].bytes, *size);
        assert_eq!(decoded.entries()[path].digest, *digest);
    }
    result
}

#[test]
fn v2_inventory_is_exact_read_only_and_retains_the_exclusive_lock() {
    use sha2::{Digest, Sha256};
    let notebook = Sandbox::new();
    fs::create_dir(notebook.0.join("nested")).unwrap();
    let first = b"\xef\xbb\xbfnotes\r\n";
    let second = "正文\n".as_bytes();
    fs::write(notebook.0.join("nested/研究.md"), first).unwrap();
    fs::write(notebook.0.join("z.txt"), second).unwrap();
    fs::write(notebook.0.join(".ignore.md"), b"hidden").unwrap();
    fs::write(notebook.0.join("picture.png"), b"unrelated").unwrap();
    let mut session = v2(&notebook.0);
    session.write(b"M");
    assert_eq!(
        manifest(&mut session),
        [
            (
                "nested/研究.md".into(),
                first.len() as u64,
                <[u8; 32]>::from(Sha256::digest(first))
            ),
            (
                "z.txt".into(),
                second.len() as u64,
                <[u8; 32]>::from(Sha256::digest(second))
            )
        ]
    );
    assert!(matches!(acquire(&notebook.0), Err(b'B')));
    // A repeated inventory is rejected rather than silently issuing a new witness.
    session.write(b"M");
    assert!(!session.0.wait().unwrap().success());
    drop(acquire(&notebook.0).expect("failed second request releases the lock"));
    assert_eq!(fs::read(notebook.0.join("nested/研究.md")).unwrap(), first);
    assert_eq!(fs::read(notebook.0.join("z.txt")).unwrap(), second);
}

#[test]
fn manifest_protocol_refuses_unlocked_legacy_and_replaced_roots() {
    let notebook = Sandbox::new();
    let mut unlocked = Session::start(&notebook.0);
    unlocked.write(b"JWMNS\x02M");
    assert_eq!(unlocked.receive(), b'R');
    assert!(!unlocked.0.wait().unwrap().success());
    let mut legacy = acquire(&notebook.0).unwrap();
    legacy.write(b"M");
    assert!(!legacy.0.wait().unwrap().success());
    let parent = Sandbox::new();
    let root = parent.0.join("root");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("old.md"), b"old").unwrap();
    let mut session = v2(&root);
    fs::rename(&root, parent.0.join("held")).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(root.join("new.md"), b"new").unwrap();
    session.write(b"M");
    // No inventory marker, even though the old inode remains locked.
    let mut bytes = Vec::new();
    session
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert!(bytes.is_empty());
    assert!(!session.0.wait().unwrap().success());
    assert_eq!(fs::read(root.join("new.md")).unwrap(), b"new");
    drop(acquire(&parent.0.join("held")).expect("old inode released"));
}

#[test]
fn manifest_refuses_entire_inventory_on_unsafe_entry_and_releases_on_eof() {
    let notebook = Sandbox::new();
    fs::write(notebook.0.join("good.md"), b"good").unwrap();
    std::os::unix::fs::symlink("good.md", notebook.0.join("bad.md")).unwrap();
    let mut session = v2(&notebook.0);
    session.write(b"M");
    let mut bytes = Vec::new();
    session
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert!(bytes.is_empty());
    assert!(!session.0.wait().unwrap().success());
    fs::remove_file(notebook.0.join("bad.md")).unwrap();
    let mut session = v2(&notebook.0);
    session.write(b"M");
    assert_eq!(manifest(&mut session).len(), 1);
    drop(session.0.stdin.take());
    assert!(session.0.wait().unwrap().success());
    drop(acquire(&notebook.0).expect("EOF released v2 lock"));
}

#[test]
fn aggregate_limit_is_complete_at_boundary_and_no_frame_above_it() {
    let notebook = Sandbox::new();
    for i in 0..8 {
        fs::File::create(notebook.0.join(format!("{i}.md")))
            .unwrap()
            .set_len(8 * 1024 * 1024)
            .unwrap();
    }
    let mut session = v2(&notebook.0);
    session.write(b"M");
    let complete = manifest(&mut session);
    assert_eq!(complete.len(), 8);
    assert_eq!(
        complete.iter().map(|(_, bytes, _)| bytes).sum::<u64>(),
        64 * 1024 * 1024
    );
    session.write(b"Q");
    assert!(session.0.wait().unwrap().success());
    fs::write(notebook.0.join("over.md"), b"x").unwrap();
    let mut session = v2(&notebook.0);
    session.write(b"M");
    let mut wire = Vec::new();
    session
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_to_end(&mut wire)
        .unwrap();
    assert!(wire.is_empty());
    assert!(!session.0.wait().unwrap().success());
    assert_eq!(
        jwm_knowledge::notes_sync::decode_manifest_frame(&wire),
        Err(jwm_knowledge::notes_sync::ManifestDecodeError::Incomplete)
    );
    drop(acquire(&notebook.0).expect("capacity failure releases the notebook lock"));
}

fn provision(root: &Path, replica: u8, notebook: u8) -> [u8; 32] {
    let mut identity = [replica; 32];
    identity[16..].fill(notebook);
    fs::write(root.join(".jwm-notes-replica"), identity).unwrap();
    identity
}

fn hello_v3(root: &Path, expected: [u8; 32]) -> Session {
    let mut session = Session::start(root);
    session.write(b"JWMNS\x03");
    assert_eq!(session.receive(), b'R');
    let mut observed = [0; 32];
    session
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut observed)
        .unwrap();
    assert_eq!(observed, expected);
    session
}

#[test]
fn v3_requires_provisioning_and_revalidates_before_lock_and_inventory() {
    let notebook = Sandbox::new();
    let note = notebook.0.join("note.md");
    fs::write(&note, b"exact\r\n").unwrap();
    let mut missing = Session::start(&notebook.0);
    missing.write(b"JWMNS\x03");
    assert!(!missing.0.wait().unwrap().success());

    let old = provision(&notebook.0, 1, 2);
    let mut stale = hello_v3(&notebook.0, old);
    let new = provision(&notebook.0, 1, 3);
    stale.write(b"L");
    assert!(!stale.0.wait().unwrap().success());
    let mut locked = hello_v3(&notebook.0, new);
    locked.write(b"L");
    assert_eq!(locked.receive(), b'L');
    let third = provision(&notebook.0, 4, 5);
    locked.write(b"M");
    assert!(!locked.0.wait().unwrap().success());
    assert_eq!(
        locked.0.stdout.as_mut().unwrap().read(&mut [0; 1]).unwrap(),
        0
    );

    let mut good = hello_v3(&notebook.0, third);
    good.write(b"LM");
    assert_eq!(good.receive(), b'L');
    assert_eq!(good.receive(), b'M');
    let mut len = [0; 4];
    good.0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut len)
        .unwrap();
    let mut data = vec![0; u32::from_be_bytes(len) as usize];
    good.0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut data)
        .unwrap();
    let frame = [&b"M"[..], &len, &data].concat();
    assert!(jwm_knowledge::notes_sync::decode_manifest_frame(&frame).is_ok());
    good.write(b"Q");
    assert!(good.0.wait().unwrap().success());
    assert_eq!(fs::read(&note).unwrap(), b"exact\r\n");
}

#[test]
fn v3_rejects_malformed_alias_and_replaced_notebook() {
    let notebook = Sandbox::new();
    let identity_file = notebook.0.join(".jwm-notes-replica");
    fs::write(&identity_file, [1; 31]).unwrap();
    let mut invalid = Session::start(&notebook.0);
    invalid.write(b"JWMNS\x03");
    assert!(!invalid.0.wait().unwrap().success());
    let id = provision(&notebook.0, 1, 2);
    let alias = notebook.0.join(".alias");
    fs::hard_link(&identity_file, &alias).unwrap();
    let mut hard = Session::start(&notebook.0);
    hard.write(b"JWMNS\x03");
    assert!(!hard.0.wait().unwrap().success());
    fs::remove_file(&identity_file).unwrap();
    std::os::unix::fs::symlink(&alias, &identity_file).unwrap();
    let mut symbolic = Session::start(&notebook.0);
    symbolic.write(b"JWMNS\x03");
    assert!(!symbolic.0.wait().unwrap().success());

    let parent = Sandbox::new();
    let directory = parent.0.join("root");
    fs::create_dir(&directory).unwrap();
    provision(&directory, 1, 2);
    let mut replaced = hello_v3(&directory, id);
    fs::rename(&directory, parent.0.join("old")).unwrap();
    fs::create_dir(&directory).unwrap();
    provision(&directory, 1, 2); // Same tokens are not the same held inode.
    replaced.write(b"L");
    assert!(!replaced.0.wait().unwrap().success());
    let mut good = hello_v3(&directory, id);
    good.write(b"LQ");
    assert_eq!(good.receive(), b'L');
    assert!(good.0.wait().unwrap().success());
}

#[test]
fn v3_first_pair_preview_uses_two_real_locked_inventories_without_writes() {
    use jwm_knowledge::notes_sync::{
        CompleteManifest, FirstSyncKind, MAX_MANIFEST_PAYLOAD, ReplicaIdentity,
        decode_manifest_frame, preview_first_sync, verify_identity_pair,
    };

    fn inventory(session: &mut Session) -> CompleteManifest {
        session.write(b"M");
        assert_eq!(session.receive(), b'M');
        let stdout = session.0.stdout.as_mut().unwrap();
        let mut len = [0; 4];
        stdout.read_exact(&mut len).unwrap();
        let size = u32::from_be_bytes(len) as usize;
        assert!(size <= MAX_MANIFEST_PAYLOAD);
        let mut data = vec![0; size];
        stdout.read_exact(&mut data).unwrap();
        decode_manifest_frame(&[&b"M"[..], &len, &data].concat()).unwrap()
    }

    let a = Sandbox::new();
    let b = Sandbox::new();
    let id_a = provision(&a.0, 1, 3);
    let id_b = provision(&b.0, 2, 4);
    let pair = (
        ReplicaIdentity::decode(&id_a).unwrap(),
        ReplicaIdentity::decode(&id_b).unwrap(),
    );
    let a_notes = [
        ("same.md", "研究\r\n"),
        ("shared.md", "local"),
        ("only.txt", ""),
    ];
    let b_notes = [
        ("same.md", "研究\r\n"),
        ("shared.md", "peer"),
        ("remote.txt", "new"),
    ];
    for (root, notes) in [(&a.0, &a_notes[..]), (&b.0, &b_notes[..])] {
        for (name, body) in notes {
            fs::write(root.join(name), body.as_bytes()).unwrap();
        }
    }
    let mut local = hello_v3(&a.0, id_a);
    let mut peer = hello_v3(&b.0, id_b);
    assert!(verify_identity_pair(pair, pair).is_ok());
    // Both authenticated identities have been checked before either lock.
    local.write(b"L");
    assert_eq!(local.receive(), b'L');
    peer.write(b"L");
    assert_eq!(peer.receive(), b'L');
    assert!(matches!(acquire(&a.0), Err(b'B')));
    assert!(matches!(acquire(&b.0), Err(b'B')));
    let a_inventory = inventory(&mut local);
    let b_inventory = inventory(&mut peer);
    let preview = preview_first_sync(pair, pair, &a_inventory, &b_inventory).unwrap();
    assert_eq!(
        preview
            .iter()
            .map(|item| (item.path, item.kind))
            .collect::<Vec<_>>(),
        [
            ("only.txt", FirstSyncKind::LocalOnly),
            ("remote.txt", FirstSyncKind::PeerOnly),
            ("same.md", FirstSyncKind::Identical),
            ("shared.md", FirstSyncKind::Different),
        ]
    );
    for session in [&mut local, &mut peer] {
        session.write(b"Q");
        assert!(session.0.wait().unwrap().success());
    }
    drop(acquire(&a.0).expect("local released"));
    drop(acquire(&b.0).expect("peer released"));
    for (root, notes) in [(&a.0, &a_notes[..]), (&b.0, &b_notes[..])] {
        assert_eq!(fs::read_dir(root).unwrap().count(), notes.len() + 1);
        for (name, body) in notes {
            assert_eq!(fs::read(root.join(name)).unwrap(), body.as_bytes());
        }
    }
}

fn pair_child(root: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-lock"))
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn owned_pair_transport_previews_and_releases_both_real_helpers() {
    use jwm_knowledge::notes_sync::{
        FirstSyncKind, OwnedFirstSyncEntry, ReplicaIdentity, preview_child_pair,
    };
    use std::time::{Duration, Instant};

    let a = Sandbox::new();
    let b = Sandbox::new();
    let a_id = ReplicaIdentity::decode(&provision(&a.0, 1, 3)).unwrap();
    let b_id = ReplicaIdentity::decode(&provision(&b.0, 2, 4)).unwrap();
    fs::write(a.0.join("left.md"), "左\r\n").unwrap();
    fs::write(b.0.join("right.md"), "右\r\n").unwrap();
    fs::write(a.0.join("same.txt"), "").unwrap();
    fs::write(b.0.join("same.txt"), "").unwrap();

    for reverse in [false, true] {
        let (local, peer, expected, kinds) = if reverse {
            (
                &b.0,
                &a.0,
                (b_id, a_id),
                [FirstSyncKind::PeerOnly, FirstSyncKind::LocalOnly],
            )
        } else {
            (
                &a.0,
                &b.0,
                (a_id, b_id),
                [FirstSyncKind::LocalOnly, FirstSyncKind::PeerOnly],
            )
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let result =
            preview_child_pair(pair_child(local), pair_child(peer), expected, deadline).unwrap();
        assert_eq!(
            result,
            [
                OwnedFirstSyncEntry {
                    path: "left.md".into(),
                    kind: kinds[0]
                },
                OwnedFirstSyncEntry {
                    path: "right.md".into(),
                    kind: kinds[1]
                },
                OwnedFirstSyncEntry {
                    path: "same.txt".into(),
                    kind: FirstSyncKind::Identical
                },
            ]
        );
        drop(acquire(&a.0).unwrap());
        drop(acquire(&b.0).unwrap());
    }
    assert_eq!(fs::read(a.0.join("left.md")).unwrap(), "左\r\n".as_bytes());
    assert_eq!(fs::read(b.0.join("right.md")).unwrap(), "右\r\n".as_bytes());
    assert_eq!(fs::read_dir(&a.0).unwrap().count(), 3);
    assert_eq!(fs::read_dir(&b.0).unwrap().count(), 3);
}

#[test]
fn owned_pair_transport_rejects_mismatch_busy_and_failed_inventory() {
    use jwm_knowledge::notes_sync::{
        IdentityError, PairPreviewError, ReplicaIdentity, Side, preview_child_pair,
    };
    use std::time::{Duration, Instant};
    let a = Sandbox::new();
    let b = Sandbox::new();
    let a_id = ReplicaIdentity::decode(&provision(&a.0, 1, 3)).unwrap();
    let b_id = ReplicaIdentity::decode(&provision(&b.0, 2, 4)).unwrap();
    let expected = (a_id, b_id);
    fs::write(a.0.join("safe.md"), b"original").unwrap();
    let attempt = |expected| {
        let deadline = Instant::now() + Duration::from_secs(5);
        preview_child_pair(pair_child(&a.0), pair_child(&b.0), expected, deadline)
    };
    assert_eq!(
        attempt((b_id, a_id)),
        Err(PairPreviewError::Identity(IdentityError::Mismatch))
    );
    drop(acquire(&a.0).unwrap());
    // A is acquired first. Busy B must not leave A locked.
    let held_b = acquire(&b.0).unwrap();
    assert_eq!(attempt(expected), Err(PairPreviewError::Busy(Side::Peer)));
    drop(acquire(&a.0).unwrap());
    drop(held_b);
    std::os::unix::fs::symlink(a.0.join("safe.md"), b.0.join("unsafe.md")).unwrap();
    assert_eq!(
        attempt(expected),
        Err(PairPreviewError::Io(
            Side::Peer,
            std::io::ErrorKind::UnexpectedEof
        ))
    );
    drop(acquire(&a.0).unwrap());
    drop(acquire(&b.0).unwrap());
    assert_eq!(fs::read(a.0.join("safe.md")).unwrap(), b"original");
}

#[test]
fn owned_pair_transport_never_returns_complete_half_when_other_stalls_or_trails() {
    use jwm_knowledge::notes_sync::{PairPreviewError, ReplicaIdentity, Side, preview_child_pair};
    use std::time::{Duration, Instant};

    // A controlled peer speaking v3 over real pipes. No fixture reaches a
    // network host. The good helper must finish its frame before the other
    // sends a truncated frame or unsolicited trailing byte.
    let fixture = Sandbox::new();
    let marker = fixture.0.join("complete");
    let script = r#"
import pathlib,sys,time
i=sys.stdin.buffer; o=sys.stdout.buffer
side=int(sys.argv[1]); mode=sys.argv[2]; marker=pathlib.Path(sys.argv[3])
assert i.read(6)==b'JWMNS\x03'
o.write(b'R'+bytes([side])*16+bytes([side+2])*16); o.flush()
assert i.read(1)==b'L'
o.write(b'L'); o.flush()
assert i.read(1)==b'M'
frame=b'M\x00\x00\x00\x04\x00\x00\x00\x00'
if side==1:
    o.write(frame); o.flush(); marker.touch()
else:
    while not marker.exists(): time.sleep(.002)
    if mode=='stall':
        o.write(frame[:7]); o.flush()
        i.read(1)
        sys.exit(1)
    o.write(frame+b'!'); o.flush()
assert i.read(1)==b'Q'
"#;
    let expected = (
        ReplicaIdentity::decode(&[1; 16].into_iter().chain([3; 16]).collect::<Vec<_>>()).unwrap(),
        ReplicaIdentity::decode(&[2; 16].into_iter().chain([4; 16]).collect::<Vec<_>>()).unwrap(),
    );
    for mode in ["stall", "trail"] {
        let _ = fs::remove_file(&marker);
        let spawn = |side: &str| {
            Command::new("python3")
                .args(["-c", script, side, mode])
                .arg(&marker)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let started = Instant::now();
        let deadline = started + Duration::from_secs(2);
        let result = preview_child_pair(spawn("1"), spawn("2"), expected, deadline);
        if mode == "stall" {
            assert_eq!(
                result,
                Err(PairPreviewError::Io(
                    Side::Peer,
                    std::io::ErrorKind::TimedOut
                ))
            );
        } else {
            assert_eq!(result, Err(PairPreviewError::Protocol(Side::Peer)));
        }
        assert!(
            marker.is_file(),
            "first complete frame must have been emitted"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

#[test]
fn expected_local_root_rejects_a_copied_identity_after_directory_replacement() {
    use jwm_knowledge::notes_sync::{LocalRootWitness, open_notebook_root};

    let fixture = Sandbox::new();
    let root = fixture.0.join("notebook");
    fs::create_dir(&root).unwrap();
    let token = [[1_u8; 16], [2_u8; 16]].concat();
    fs::write(root.join(".jwm-notes-replica"), &token).unwrap();
    fs::write(root.join("研究.md"), b"original\r\n").unwrap();
    let pinned = open_notebook_root(&root, None).unwrap();
    let witness = LocalRootWitness::from_file(&pinned).unwrap();
    let (device, inode) = witness.parts();

    let run = |path: &Path, dev: u64, ino: u64| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-lock"))
            .arg(path)
            .args(["--expect-root", &dev.to_string(), &ino.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"JWMNS\x03LQ").ok();
        child.wait_with_output().unwrap()
    };
    let valid = run(&root, device, inode);
    assert!(valid.status.success());
    let expected = [b"R".as_slice(), &token, b"L"].concat();
    assert_eq!(valid.stdout, expected);
    // The same absolute path and copied 32-byte replica token must not
    // satisfy a caller holding the original directory observation.
    let old = fixture.0.join("old");
    fs::rename(&root, &old).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(root.join(".jwm-notes-replica"), &token).unwrap();
    fs::write(root.join("研究.md"), b"clone").unwrap();
    let replacement = run(&root, device, inode);
    assert!(!replacement.status.success());
    assert!(replacement.stdout.is_empty());
    let alias = fixture.0.join("alias");
    std::os::unix::fs::symlink(&old, &alias).unwrap();
    let symlink = run(&alias, device, inode);
    assert!(!symlink.status.success());
    assert!(symlink.stdout.is_empty());
    let original = run(&old, device, inode);
    assert!(original.status.success());
    assert_eq!(original.stdout, expected);
    assert_eq!(fs::read(old.join("研究.md")).unwrap(), b"original\r\n");
    assert_eq!(fs::read(root.join("研究.md")).unwrap(), b"clone");
}

#[test]
fn scoped_preview_refuses_wrong_path_witness_and_replica_before_ssh() {
    use jwm_knowledge::notes_sync::{LocalRootWitness, open_notebook_root};

    let fixture = Sandbox::new();
    let root = fixture.0.join("notebook");
    fs::create_dir(&root).unwrap();
    let token = [[1_u8; 16], [2_u8; 16]].concat();
    fs::write(root.join(".jwm-notes-replica"), &token).unwrap();
    let (dev, ino) = LocalRootWitness::from_file(&open_notebook_root(&root, None).unwrap())
        .unwrap()
        .parts();
    let config = fixture.0.join("pair.json");
    // Invalid SSH arguments would fail after the scope checks. These error
    // messages must prove path/witness/replica rejection happened first.
    let pair = serde_json::json!({
        "local_root": root,
        "local_identity": "01".repeat(16) + &"02".repeat(16),
        "peer_identity": "03".repeat(16) + &"04".repeat(16),
        "peer_host": "-invalid",
        "peer_user": "fixture",
        "peer_port": 22,
        "peer_root": "/peer",
        "peer_helper": "/bin/peer-helper",
        "known_hosts": "/tmp/known",
        "identity_file": "/tmp/key",
    });
    fs::write(&config, serde_json::to_vec(&pair).unwrap()).unwrap();
    let run = |path: &Path, device: u64, inode: u64| {
        Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-preview"))
            .arg(&config)
            .arg("--expect-local-root")
            .arg(path)
            .args([device.to_string(), inode.to_string()])
            .output()
            .unwrap()
    };
    for (output, detail) in [
        (
            run(&fixture.0, dev, ino),
            "does not select the current notebook",
        ),
        (
            run(&root, dev, ino ^ 1),
            "Current notebook directory changed",
        ),
    ] {
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(detail));
    }
    fs::write(
        root.join(".jwm-notes-replica"),
        [[5_u8; 16], [6_u8; 16]].concat(),
    )
    .unwrap();
    let wrong = run(&root, dev, ino);
    assert!(!wrong.status.success());
    assert!(wrong.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&wrong.stderr)
            .contains("Current notebook replica identity changed")
    );
    fs::write(root.join(".jwm-notes-replica"), token).unwrap();
    let scope_valid = run(&root, dev, ino);
    assert!(!scope_valid.status.success());
    assert!(scope_valid.stdout.is_empty());
    assert!(String::from_utf8_lossy(&scope_valid.stderr).contains("Invalid explicit SSH host"));
    // The desktop's expected pair hash is checked against the exact bytes
    // that will be parsed, before argument validation or SSH startup.
    use sha2::{Digest, Sha256};
    let expected: String = Sha256::digest(fs::read(&config).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let bound = |digest: &str| {
        Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-preview"))
            .arg(&config)
            .arg("--expect-local-root")
            .arg(&root)
            .args([dev.to_string(), ino.to_string()])
            .args(["--offers-json", "--expect-pair-sha256", digest])
            .output()
            .unwrap()
    };
    let exact = bound(&expected);
    assert!(!exact.status.success() && exact.stdout.is_empty());
    assert!(String::from_utf8_lossy(&exact.stderr).contains("Invalid explicit SSH host"));
    let wrong = bound(&"00".repeat(32));
    assert!(!wrong.status.success() && wrong.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("Pair configuration changed"));
    // The compact output is only available with an explicit current-root
    // witness. A scope error must never become a successful empty summary.
    let summary = Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-preview"))
        .arg(&config)
        .arg("--expect-local-root")
        .arg(&root)
        .args([dev.to_string(), (ino ^ 1).to_string()])
        .arg("--summary-json")
        .output()
        .unwrap();
    assert!(!summary.status.success());
    assert!(summary.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&summary.stderr).contains("Current notebook directory changed")
    );
    let unscoped = Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-preview"))
        .arg(&config)
        .arg("--summary-json")
        .output()
        .unwrap();
    assert!(!unscoped.status.success());
    assert!(unscoped.stdout.is_empty());
    assert!(String::from_utf8_lossy(&unscoped.stderr).contains("Usage:"));
}

fn start_v4(root: &Path, identity: [u8; 32]) -> Session {
    use std::os::unix::fs::MetadataExt;
    let witness = fs::metadata(root).unwrap();
    let mut session = Session(
        Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-lock"))
            .arg(root)
            .arg("--expect-root")
            .arg(witness.dev().to_string())
            .arg(witness.ino().to_string())
            .arg("--allow-body-read")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    session.write(b"JWMNS\x04");
    assert_eq!(session.receive(), b'R');
    let mut received = [0; 32];
    session
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut received)
        .unwrap();
    assert_eq!(received, identity);
    session.write(b"L");
    assert_eq!(session.receive(), b'L');
    session
}

fn body_request(name: &str, bytes: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut request = vec![b'N'];
    request.extend_from_slice(&(name.len() as u16).to_be_bytes());
    request.extend_from_slice(name.as_bytes());
    request.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    request.extend_from_slice(&Sha256::digest(bytes));
    request
}

fn assert_no_body(mut session: Session) {
    let mut output = Vec::new();
    session
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_to_end(&mut output)
        .unwrap();
    assert!(output.is_empty());
    assert!(!session.0.wait().unwrap().success());
}

#[test]
fn v4_body_is_opt_in_exact_bounded_and_one_per_locked_offer() {
    use jwm_knowledge::notes_sync::{ManifestEntry, decode_note_body};
    use sha2::{Digest, Sha256};
    let notebook = Sandbox::new();
    let identity = provision(&notebook.0, 1, 2);
    let name = "研究.MD";
    let bytes = b"\xef\xbb\xbfexact\r\n";
    fs::write(notebook.0.join(name), bytes).unwrap();
    let mut default = Session::start(&notebook.0);
    default.write(b"JWMNS\x04");
    assert_no_body(default);
    let mut legacy = hello_v3(&notebook.0, identity);
    legacy.write(b"LM");
    assert_eq!(legacy.receive(), b'L');
    manifest(&mut legacy);
    legacy.write(&body_request(name, bytes));
    assert_no_body(legacy);

    let mut locked = start_v4(&notebook.0, identity);
    locked.write(b"M");
    assert_eq!(manifest(&mut locked).len(), 1);
    let request = body_request(name, bytes);
    locked.write(&request);
    let mut frame = vec![0; 5 + bytes.len()];
    locked
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut frame)
        .unwrap();
    let expected = ManifestEntry {
        bytes: bytes.len() as u64,
        digest: Sha256::digest(bytes).into(),
    };
    assert_eq!(decode_note_body(&frame, &expected).unwrap(), bytes);
    for i in 0..frame.len() {
        assert!(decode_note_body(&frame[..i], &expected).is_err());
    }
    let mut trailing = frame.clone();
    trailing.push(0);
    assert!(decode_note_body(&trailing, &expected).is_err());
    frame[5] ^= 1;
    assert!(decode_note_body(&frame, &expected).is_err());
    assert!(matches!(acquire(&notebook.0), Err(b'B')));
    locked.write(&request);
    assert_no_body(locked);
    drop(acquire(&notebook.0).unwrap());
    assert_eq!(fs::read(notebook.0.join(name)).unwrap(), bytes);
    assert_eq!(fs::read_dir(&notebook.0).unwrap().count(), 2);
}

#[test]
fn v4_refuses_out_of_offer_or_changed_source_without_emitting_body() {
    let notebook = Sandbox::new();
    let identity = provision(&notebook.0, 1, 2);
    let note = notebook.0.join("note.md");
    let bytes = b"exact";
    fs::write(&note, bytes).unwrap();
    fs::write(notebook.0.join(".hidden.md"), bytes).unwrap();
    fs::create_dir(notebook.0.join("nested")).unwrap();
    fs::write(notebook.0.join("nested/child.md"), bytes).unwrap();
    let mut unoffered = start_v4(&notebook.0, identity);
    unoffered.write(&body_request("note.md", bytes));
    assert_no_body(unoffered);
    for (name, requested) in [
        ("../note.md", &bytes[..]),
        (".hidden.md", &bytes[..]),
        ("nested/child.md", &bytes[..]),
        ("note.md", &b"wrong"[..]),
    ] {
        let mut session = start_v4(&notebook.0, identity);
        session.write(b"M");
        manifest(&mut session);
        session.write(&body_request(name, requested));
        assert_no_body(session);
    }
    for mode in 0..4 {
        fs::write(&note, bytes).unwrap();
        let mut session = start_v4(&notebook.0, identity);
        session.write(b"M");
        manifest(&mut session);
        match mode {
            0 => fs::write(&note, b"wrong").unwrap(),
            1 => {
                fs::remove_file(&note).unwrap();
                std::os::unix::fs::symlink(".hidden.md", &note).unwrap();
            }
            2 => fs::hard_link(&note, notebook.0.join("alias.md")).unwrap(),
            _ => {
                provision(&notebook.0, 1, 3);
            }
        }
        session.write(&body_request("note.md", bytes));
        assert_no_body(session);
        if mode == 1 {
            fs::remove_file(&note).unwrap();
        }
        if mode == 2 {
            fs::remove_file(notebook.0.join("alias.md")).unwrap();
        }
        if mode == 3 {
            provision(&notebook.0, 1, 2);
        }
    }
    drop(acquire(&notebook.0).unwrap());
    assert_eq!(fs::read(notebook.0.join(".hidden.md")).unwrap(), bytes);
}

#[test]
fn v4_rejects_same_name_replacement_root_even_with_copied_identity() {
    let parent = Sandbox::new();
    let root = parent.0.join("notes");
    fs::create_dir(&root).unwrap();
    let identity = provision(&root, 1, 2);
    fs::write(root.join("a.md"), b"same").unwrap();
    let mut session = start_v4(&root, identity);
    session.write(b"M");
    manifest(&mut session);
    fs::rename(&root, parent.0.join("old")).unwrap();
    fs::create_dir(&root).unwrap();
    provision(&root, 1, 2);
    fs::write(root.join("a.md"), b"same").unwrap();
    session.write(&body_request("a.md", b"same"));
    assert_no_body(session);
    assert_eq!(fs::read(parent.0.join("old/a.md")).unwrap(), b"same");
    assert_eq!(fs::read(root.join("a.md")).unwrap(), b"same");
}

#[test]
fn v4_revalidates_once_under_lock_after_verified_body() {
    let root = Sandbox::new();
    let identity = provision(&root.0, 1, 2);
    let bytes = b"\xef\xbb\xbfexact\r\n";
    fs::write(root.0.join("a.md"), bytes).unwrap();
    let mut early = start_v4(&root.0, identity);
    early.write(b"V");
    assert_no_body(early);
    let mut legacy = hello_v3(&root.0, identity);
    legacy.write(b"LM");
    assert_eq!(legacy.receive(), b'L');
    manifest(&mut legacy);
    legacy.write(b"V");
    assert_no_body(legacy);

    let mut session = start_v4(&root.0, identity);
    session.write(b"M");
    manifest(&mut session);
    session.write(&body_request("a.md", bytes));
    let mut frame = vec![0; 5 + bytes.len()];
    session
        .0
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut frame)
        .unwrap();
    assert_eq!(&frame[5..], bytes);
    session.write(b"V");
    assert_eq!(session.receive(), b'V');
    assert!(matches!(acquire(&root.0), Err(b'B')));
    session.write(b"V");
    assert_no_body(session);
    drop(acquire(&root.0).unwrap());
    assert_eq!(fs::read(root.0.join("a.md")).unwrap(), bytes);
}

#[test]
fn publication_callback_requires_fresh_witness_not_matching_replacement_bytes() {
    use jwm_knowledge::notes_sync::{
        LocalRootWitness, ManifestEntry, NewNoteOutcome, NewNoteTarget, ReplicaIdentity,
        ReplicaLock, decode_note_body, import_new_note,
    };
    use sha2::{Digest, Sha256};
    use std::io;
    for case in [
        "unchanged",
        "replace",
        "disconnect",
        "identity",
        "late-create",
    ] {
        let destination = Sandbox::new();
        let source = Sandbox::new();
        let id = provision(&destination.0, 1, 2);
        let remote = provision(&source.0, 3, 4);
        let root = fs::File::open(&destination.0).unwrap();
        // The smaller replica ID is always locked first.
        let lock = ReplicaLock::try_acquire(&root).unwrap();
        let name = "a.md";
        let bytes = b"\xef\xbb\xbfsource\r\n";
        fs::write(source.0.join(name), bytes).unwrap();
        let mut session = start_v4(&source.0, remote);
        session.write(b"M");
        manifest(&mut session);
        session.write(&body_request(name, bytes));
        let mut frame = vec![0; 5 + bytes.len()];
        session
            .0
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut frame)
            .unwrap();
        let expected = ManifestEntry {
            bytes: bytes.len() as u64,
            digest: Sha256::digest(bytes).into(),
        };
        let body = decode_note_body(&frame, &expected).unwrap();
        let target = NewNoteTarget {
            path: &destination.0,
            witness: LocalRootWitness::from_file(&root).unwrap(),
            identity: ReplicaIdentity::decode(&id).unwrap(),
            lock: &lock,
        };
        let result = import_new_note(target, name, &expected, body, || {
            // The actual destination implementation has staged and synced
            // its anonymous file when this callback is invoked.
            assert!(!destination.0.join(name).exists());
            match case {
                "replace" => {
                    fs::rename(source.0.join(name), source.0.join("old.md"))?;
                    fs::write(source.0.join(name), bytes)?;
                }
                "disconnect" => {
                    session.0.kill()?;
                    session.0.wait()?;
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                "identity" => {
                    provision(&source.0, 3, 5);
                }
                "late-create" => {
                    fs::write(destination.0.join(name), b"external")?;
                }
                _ => {}
            }
            session.write(b"V");
            let mut proof = [0; 1];
            session.0.stdout.as_mut().unwrap().read_exact(&mut proof)?;
            if proof != *b"V" {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        });
        match case {
            "unchanged" => {
                assert_eq!(result.unwrap(), NewNoteOutcome::Published);
                assert_eq!(fs::read(destination.0.join(name)).unwrap(), bytes);
                session.write(b"Q");
                assert!(session.0.wait().unwrap().success());
            }
            "late-create" => {
                assert!(matches!(
                    result,
                    Err(jwm_knowledge::notes_sync::NewNoteError::Conflict)
                ));
                assert_eq!(fs::read(destination.0.join(name)).unwrap(), b"external");
                session.write(b"Q");
                assert!(session.0.wait().unwrap().success());
            }
            _ => {
                assert!(result.is_err(), "{case}");
                assert!(!destination.0.join(name).exists(), "{case}");
                assert_eq!(fs::read_dir(&destination.0).unwrap().count(), 1);
                assert!(!session.0.wait().unwrap().success());
            }
        }
        assert_eq!(fs::read(source.0.join(name)).unwrap(), bytes);
        drop(acquire(&source.0).unwrap());
    }
}

#[test]
fn selected_pull_owns_ordered_locks_and_refuses_changed_or_cancelled_offer() {
    use jwm_knowledge::notes_sync::{
        LocalRootWitness, ManifestEntry, NewNoteError, NewNoteOutcome, ReplicaIdentity,
        ReplicaLock, ReplicaLockError, SelectedNotePull, SelectedPullError, pull_selected_note,
    };
    use sha2::{Digest, Sha256};
    use std::{
        io,
        os::unix::fs::MetadataExt,
        time::{Duration, Instant},
    };
    for reverse in [false, true] {
        for case in [
            "publish",
            "matching",
            "changed-offer",
            "replace",
            "cancel",
            "late-create",
            "late-cancel",
            "release-failure",
        ] {
            let destination = Sandbox::new();
            let source = Sandbox::new();
            let (local_ids, peer_ids) = if reverse {
                ((3, 4), (1, 2))
            } else {
                ((1, 2), (3, 4))
            };
            let local =
                ReplicaIdentity::decode(&provision(&destination.0, local_ids.0, local_ids.1))
                    .unwrap();
            let remote =
                ReplicaIdentity::decode(&provision(&source.0, peer_ids.0, peer_ids.1)).unwrap();
            let name = "研究 space.md";
            let bytes = b"\xef\xbb\xbfsource\r\n";
            fs::write(source.0.join(name), bytes).unwrap();
            if case == "matching" {
                fs::write(destination.0.join(name), bytes).unwrap();
            }
            let expected = ManifestEntry {
                bytes: bytes.len() as u64,
                digest: Sha256::digest(bytes).into(),
            };
            if case == "changed-offer" {
                fs::write(source.0.join(name), b"changed").unwrap();
            }
            let root = fs::File::open(&destination.0).unwrap();
            let peer_root = fs::File::open(&source.0).unwrap();
            let peer_meta = peer_root.metadata().unwrap();
            let mut command = if case == "release-failure" {
                let mut wrapper = Command::new("sh");
                wrapper.args([
                    "-c",
                    "\"$@\"; exit 7",
                    "--",
                    env!("CARGO_BIN_EXE_jwm-notes-sync-lock"),
                ]);
                wrapper
            } else {
                Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-lock"))
            };
            let peer = command
                .arg(&source.0)
                .arg("--expect-root")
                .arg(peer_meta.dev().to_string())
                .arg(peer_meta.ino().to_string())
                .arg("--allow-body-read")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut calls = 0;
            let result = pull_selected_note(
                peer,
                SelectedNotePull {
                    local_root: &destination.0,
                    local_witness: LocalRootWitness::from_file(&root).unwrap(),
                    identities: (local, remote),
                    name,
                    offered: &expected,
                },
                Instant::now() + Duration::from_secs(10),
                || {
                    calls += 1;
                    if calls >= 2 {
                        assert!(matches!(
                            ReplicaLock::try_acquire(&root),
                            Err(ReplicaLockError::Busy)
                        ));
                        assert!(matches!(
                            ReplicaLock::try_acquire(&peer_root),
                            Err(ReplicaLockError::Busy)
                        ));
                    }
                    if calls == 4 && case == "late-cancel" {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    if calls == 3 {
                        match case {
                            "replace" => {
                                fs::rename(source.0.join(name), source.0.join("held.md"))?;
                                fs::write(source.0.join(name), bytes)?;
                            }
                            "cancel" => return Err(io::ErrorKind::Interrupted.into()),
                            "late-create" => fs::write(destination.0.join(name), b"external")?,
                            _ => {}
                        }
                    }
                    Ok(())
                },
            );
            eprintln!("{reverse} {case} calls={calls} result={result:?}");
            match case {
                "publish" | "matching" | "release-failure" => {
                    let result = result.unwrap();
                    assert_eq!(
                        result.outcome,
                        if case == "matching" {
                            NewNoteOutcome::AlreadyMatching
                        } else {
                            NewNoteOutcome::Published
                        }
                    );
                    assert_eq!(result.release.is_ok(), case != "release-failure");
                    assert_eq!(fs::read(destination.0.join(name)).unwrap(), bytes);
                    assert_eq!(calls, 4);
                }
                "late-create" => {
                    assert!(matches!(
                        result,
                        Err(SelectedPullError::Import(NewNoteError::Conflict))
                    ));
                    assert_eq!(fs::read(destination.0.join(name)).unwrap(), b"external");
                }
                "changed-offer" => {
                    assert!(matches!(result, Err(SelectedPullError::OfferChanged)));
                    assert!(!destination.0.join(name).exists());
                }
                _ => {
                    assert!(matches!(
                        result,
                        Err(SelectedPullError::Import(NewNoteError::BeforePublication(
                            _
                        )))
                    ));
                    assert!(!destination.0.join(name).exists());
                }
            }
            assert!(
                ReplicaLock::try_acquire(&root).is_ok(),
                "local lock leaked {reverse} {case}"
            );
            // Child cleanup is owned by the function, no remote lock survives.
            assert!(
                ReplicaLock::try_acquire(&peer_root).is_ok(),
                "peer lock leaked {reverse} {case}"
            );
        }
    }
}

#[test]
fn selectable_preview_binds_exact_offer_and_never_selects_conflict_or_nested_note() {
    use jwm_knowledge::notes_sync::{
        FirstSyncKind, LocalRootWitness, ManifestEntry, ReplicaIdentity, ReplicaLock,
        SelectedNotePull, SelectedPullError, preview_child_pair_offers, pull_selected_note,
    };
    use sha2::{Digest, Sha256};
    use std::{
        os::unix::fs::MetadataExt,
        time::{Duration, Instant},
    };
    for reverse in [false, true] {
        let destination = Sandbox::new();
        let source = Sandbox::new();
        let (a, b) = if reverse {
            ((3, 4), (1, 2))
        } else {
            ((1, 2), (3, 4))
        };
        let ids = (
            ReplicaIdentity::decode(&provision(&destination.0, a.0, a.1)).unwrap(),
            ReplicaIdentity::decode(&provision(&source.0, b.0, b.1)).unwrap(),
        );
        let name = "研究 note.md";
        let original = b"\xef\xbb\xbfsource\r\n";
        fs::write(source.0.join(name), original).unwrap();
        fs::write(source.0.join("different.md"), b"remote").unwrap();
        fs::write(destination.0.join("different.md"), b"local").unwrap();
        fs::write(source.0.join("same.md"), b"same").unwrap();
        fs::write(destination.0.join("same.md"), b"same").unwrap();
        fs::create_dir(source.0.join("nested")).unwrap();
        fs::write(source.0.join("nested/child.md"), b"nested").unwrap();
        fs::create_dir(destination.0.join("conflict.md")).unwrap();
        fs::write(destination.0.join("conflict.md/child.md"), b"local child").unwrap();
        fs::write(source.0.join("conflict.md"), b"remote").unwrap();
        let root = fs::File::open(&destination.0).unwrap();
        let peer_root = fs::File::open(&source.0).unwrap();
        let peer_meta = peer_root.metadata().unwrap();
        let peer = || {
            Command::new(env!("CARGO_BIN_EXE_jwm-notes-sync-lock"))
                .arg(&source.0)
                .arg("--expect-root")
                .arg(peer_meta.dev().to_string())
                .arg(peer_meta.ino().to_string())
                .arg("--allow-body-read")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        let deadline = || Instant::now() + Duration::from_secs(10);
        let preview =
            preview_child_pair_offers(pair_child(&destination.0), peer(), ids, deadline()).unwrap();
        assert_eq!(preview.offers.len(), 1);
        let offer = &preview.offers[0];
        assert_eq!(offer.path, name);
        assert_eq!(
            offer.offered,
            ManifestEntry {
                bytes: original.len() as u64,
                digest: Sha256::digest(original).into()
            }
        );
        assert!(
            preview
                .entries
                .iter()
                .any(|entry| entry.path == "nested/child.md"
                    && entry.kind == FirstSyncKind::PeerOnly)
        );
        assert!(
            preview
                .entries
                .iter()
                .any(|entry| entry.path == "conflict.md"
                    && entry.kind == FirstSyncKind::PathConflict)
        );
        assert!(!destination.0.join(name).exists());
        assert!(ReplicaLock::try_acquire(&root).is_ok());
        assert!(ReplicaLock::try_acquire(&peer_root).is_ok());
        assert!(
            preview_child_pair_offers(
                pair_child(&destination.0),
                pair_child(&source.0),
                ids,
                deadline()
            )
            .is_err()
        );
        // Peer-only inventory excludes empty local directories. A target can
        // therefore appear selectable without being vacant. Preserve it and
        // report a collision separately from a changed remote revision.
        fs::create_dir(destination.0.join(name)).unwrap();
        let collision_preview =
            preview_child_pair_offers(pair_child(&destination.0), peer(), ids, deadline()).unwrap();
        assert_eq!(collision_preview.offers, preview.offers);
        let collision = pull_selected_note(
            peer(),
            SelectedNotePull {
                local_root: &destination.0,
                local_witness: LocalRootWitness::from_file(&root).unwrap(),
                identities: ids,
                name: &offer.path,
                offered: &offer.offered,
            },
            deadline(),
            || Ok(()),
        );
        assert!(matches!(
            collision,
            Err(SelectedPullError::Import(
                jwm_knowledge::notes_sync::NewNoteError::Conflict
            ))
        ));
        assert!(destination.0.join(name).is_dir());
        assert_eq!(fs::read_dir(destination.0.join(name)).unwrap().count(), 0);
        assert_eq!(fs::read(source.0.join(name)).unwrap(), original);
        fs::remove_dir(destination.0.join(name)).unwrap();
        // The original selection must survive UI delays unchanged. Even a
        // same-length new revision must be refused instead of silently read.
        fs::write(source.0.join(name), b"\xef\xbb\xbfchange\r\n").unwrap();
        let result = pull_selected_note(
            peer(),
            SelectedNotePull {
                local_root: &destination.0,
                local_witness: LocalRootWitness::from_file(&root).unwrap(),
                identities: ids,
                name: &offer.path,
                offered: &offer.offered,
            },
            deadline(),
            || Ok(()),
        );
        assert!(matches!(result, Err(SelectedPullError::OfferChanged)));
        assert!(!destination.0.join(name).exists());
        assert_eq!(
            fs::read(source.0.join(name)).unwrap(),
            b"\xef\xbb\xbfchange\r\n"
        );
    }
}
