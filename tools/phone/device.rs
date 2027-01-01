//! Optional relay pairing. Only the phone has the signing key. A QR authorizes
//! one enrollment, never frame access. Every connection proves possession of
//! that key and receives a new, in-memory session token.
use jwm::remote::{
    RemoteResult,
    key::generate_session_key,
    relay::RelayTarget,
    relay_setup::{current_remote_dir, ensure_private_dir},
};
use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const PROOF_TTL: Duration = Duration::from_secs(30);
const MAX_CHALLENGES: usize = 16;
pub(super) const MAX_BROWSERS: usize = 12;
const ROUTE_VERSION: u8 = 1;

pub(super) fn digest(text: impl AsRef<[u8]>) -> String {
    Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(super) fn directory(target: &RelayTarget) -> RemoteResult<PathBuf> {
    let remote = current_remote_dir()?;
    ensure_private_dir(&remote)?;
    let dir = remote.join("phones");
    ensure_private_dir(&dir)?;
    let dir = dir.join(digest(target.as_str()));
    ensure_private_dir(&dir)?;
    Ok(dir)
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> RemoteResult<Option<T>> {
    let Some(bytes) = read_private(path)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(super) fn read_private(path: &Path) -> RemoteResult<Option<Zeroizing<Vec<u8>>>> {
    read_private_with(path, |path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    })
}

fn read_private_with(
    path: &Path,
    mut open: impl FnMut(&Path) -> io::Result<fs::File>,
) -> RemoteResult<Option<Zeroizing<Vec<u8>>>> {
    let mut retried = false;
    let (file, m) = loop {
        let file = match open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let m = file.metadata()?;
        // A browser update atomically replaces paired.json. If the file
        // was unlinked between open and metadata, discard it and try the
        // current path once. The replacement must pass all the same checks.
        if m.nlink() == 0 && !retried {
            retried = true;
            continue;
        }
        break (file, m);
    };
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || m.nlink() != 1
    {
        return Err("phone state requires an owner-only regular file".into());
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(16385).read_to_end(&mut bytes)?;
    if bytes.len() > 16384 {
        return Err("phone state exceeds 16 KiB".into());
    }
    Ok(Some(bytes))
}

pub(super) fn save(path: &Path, value: &impl Serialize, replace: bool) -> RemoteResult<()> {
    let dir = path.parent().ok_or("missing phone directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(&Zeroizing::new(serde_json::to_vec(value)?))?;
    temp.as_file().sync_all()?;
    if replace {
        temp.persist(path)?;
    } else {
        temp.persist_noclobber(path)?;
    }
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub(super) struct Identity {
    pub certificate: Vec<u8>,
    pub key: Zeroizing<Vec<u8>>,
    pub expires: SystemTime,
}

pub(super) fn certificate_path(dir: &Path, host: &str) -> PathBuf {
    dir.join(format!("tls-{}.json", digest(host)))
}

pub(super) fn certificate(phone: &SavedPhone) -> RemoteResult<Vec<u8>> {
    let path = certificate_path(&directory(&phone.target)?, &phone.host);
    let identity = read::<Identity>(&path)?.ok_or("Missing saved phone certificate.")?;
    Ok(identity.certificate)
}

// Retain the same fingerprint across explicit starts. Renewal changes the
// machine fingerprint, so the owner must scan again to grant access.
pub(super) fn identity(
    dir: &Path,
    host: &str,
    create: impl FnOnce() -> RemoteResult<Identity>,
) -> RemoteResult<Identity> {
    let path = certificate_path(dir, host);
    let existing = read::<Identity>(&path)?;
    let replace = existing.is_some();
    if let Some(saved) = existing
        && saved.expires > SystemTime::now() + Duration::from_secs(3600)
    {
        return Ok(saved);
    }
    let identity = create()?;
    save(&path, &identity, replace)?;
    Ok(identity)
}

pub(super) fn forget(target: &RelayTarget) -> RemoteResult<bool> {
    let dir = directory(target)?;
    let lock = lock_pairing(&dir)?;
    let removed = match fs::remove_file(dir.join("paired.json")) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    // The shortcut grants nothing. Removing paired.json is the revocation.
    let _ = fs::remove_file(dir.join("route.json"));
    drop(lock);
    super::access::forget(target)?;
    Ok(removed)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    challenge: String,
    public_key: Vec<u8>,
    signature: Vec<u8>,
    invitation: Option<Zeroizing<String>>,
    // Distinct from a temporary PIN. A browser code always requires proof
    // of possession and cannot create an initial pairing.
    pub browser_code: Option<Zeroizing<String>>,
}

impl Proof {
    pub fn id(&self) -> String {
        digest(&self.public_key)[..10].to_owned()
    }
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct Pairing {
    machine: String,
    monitor: Option<String>,
    control: bool,
    // The original key remains part of the stable automatic-access binding.
    // Once a list exists ONLY its entries authorize connections. Old versions
    // reject the unknown field rather than readmitting a revoked first key.
    public_key: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    browsers: Option<Vec<Browser>>,
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Browser {
    public_key: Vec<u8>,
    pub control: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(
        default,
        skip_serializing_if = "super::permissions::Permissions::empty"
    )]
    pub permissions: super::permissions::Permissions,
}

impl Browser {
    pub fn fingerprint(&self) -> String {
        digest(&self.public_key)
    }

    pub fn id(&self) -> String {
        self.fingerprint()[..10].to_owned()
    }

    fn valid_label(label: &str) -> bool {
        label.chars().count() <= 32
            && label
                .chars()
                .all(|c| c.is_alphanumeric() || " ._-".contains(c))
    }

    pub fn display_name(&self) -> String {
        if self.label.is_empty() {
            self.id()
        } else {
            format!("{} · {}", self.label, self.id())
        }
    }
}

fn lock_pairing(dir: &Path) -> RemoteResult<fs::File> {
    let lock = fs::File::open(dir)?;
    lock.lock()?;
    Ok(lock)
}

impl Pairing {
    // A replacement browser, TLS identity, relay route or display must never
    // inherit an automatic grant, even when the friendly ID stays the same.
    fn binding(&self) -> RemoteResult<String> {
        Ok(digest(serde_json::to_vec(&Self {
            browsers: None,
            ..self.clone()
        })?))
    }

    fn members(&self) -> Vec<Browser> {
        self.browsers.clone().unwrap_or_else(|| {
            vec![Browser {
                public_key: self.public_key.clone(),
                control: self.control,
                label: String::new(),
                permissions: Default::default(),
            }]
        })
    }

    fn valid(&self) -> bool {
        let members = self.members();
        let mut ids = HashSet::new();
        self.public_key.len() == 65
            && (1..=MAX_BROWSERS).contains(&members.len())
            && members.iter().all(|member| {
                member.public_key.len() == 65
                    && (!member.control || self.control)
                    && Browser::valid_label(&member.label)
                    && member.permissions.valid(member.control)
                    && ids.insert(member.id())
            })
    }

    fn matching(path: &Path, binding: &str) -> RemoteResult<Option<Self>> {
        let Some(saved) = read::<Self>(path)? else {
            return Ok(None);
        };
        Ok((saved.valid() && saved.binding()? == binding).then_some(saved))
    }
}

// Keep routing hints separate from the trusted list. Never persist a
// custom key path, invitation or new permission in a shortcut.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteHint {
    schema_version: u8,
    target: String,
    host: String,
    port: u16,
    machine: String,
}

#[derive(Clone)]
pub(super) struct SavedPhone {
    pub target: RelayTarget,
    pub host: String,
    pub port: u16,
    pub monitor: Option<String>,
    pub control: bool,
    pub binding: String,
}

// This local signal can only request a fresh on-screen QR. There is no
// enrollment secret on disk, in IPC or in the HTTP challenge.
fn management_address(binding: &str) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!("jwm-phone-add-{}-{binding}", unsafe {
        libc::geteuid()
    }))
}

fn revoke_member(path: &Path, binding: &str, id: &str) -> RemoteResult<()> {
    let mut saved = Pairing::matching(path, binding)?.ok_or("Pairing changed.")?;
    let mut members = saved.members();
    let index = members
        .iter()
        .position(|m| m.id() == id)
        .ok_or("Browser not found.")?;
    if members.len() == 1 {
        return Err("Last browser. Use Forget all browsers to remove this pairing.".into());
    }
    members.remove(index);
    saved.browsers = Some(members);
    save(path, &saved, true)
}

impl SavedPhone {
    pub fn request_add(&self, wait: bool) -> RemoteResult<bool> {
        let mut stream = match UnixStream::connect_addr(&management_address(&self.binding)?) {
            Ok(stream) => stream,
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        jwm_ipc_transport::verify_same_user(&stream)?;
        if wait {
            // Keep the Hub from grabbing focus over the QR. The host drops
            // this connection when the invitation closes, even on lock.
            stream.set_read_timeout(Some(Duration::from_secs(130)))?;
            if stream.read(&mut [0])? != 0 {
                return Err("The display is busy or unavailable. End other desktop sharing before showing a QR code.".into());
            }
        }
        Ok(true)
    }

    pub fn browsers(&self) -> RemoteResult<Vec<Browser>> {
        let path = directory(&self.target)?.join("paired.json");
        Ok(Pairing::matching(&path, &self.binding)?
            .ok_or("Pairing changed. Reopen Phone connection.")?
            .members())
    }

    pub fn revoke(&self, id: &str) -> RemoteResult<()> {
        let dir = directory(&self.target)?;
        let _lock = lock_pairing(&dir)?;
        let path = dir.join("paired.json");
        revoke_member(&path, &self.binding, id)
    }

    fn update_member(
        &self,
        id: &str,
        edit: impl FnOnce(&mut Browser) -> RemoteResult<()>,
    ) -> RemoteResult<()> {
        let dir = directory(&self.target)?;
        let _lock = lock_pairing(&dir)?;
        let path = dir.join("paired.json");
        let mut pairing = Pairing::matching(&path, &self.binding)?.ok_or("Pairing changed.")?;
        let mut members = pairing.members();
        let member = members
            .iter_mut()
            .find(|m| m.id() == id)
            .ok_or("Browser not found.")?;
        edit(member)?;
        pairing.browsers = Some(members);
        save(&path, &pairing, true)
    }

    pub fn rename(&self, original: &Browser, label: &str) -> RemoteResult<()> {
        if !Browser::valid_label(label) {
            return Err(
                "Use up to 32 letters, numbers, spaces, dots, dashes or underscores.".into(),
            );
        }
        self.update_member(&original.id(), |member| {
            if member.label != original.label {
                return Err("Browser name changed. Reopen Devices.".into());
            }
            member.label = label.to_owned();
            Ok(())
        })
    }

    pub fn set_permissions(
        &self,
        id: &str,
        permissions: super::permissions::Permissions,
        expected: Option<&Browser>,
    ) -> RemoteResult<()> {
        self.update_member(id, |member| {
            if expected.is_some_and(|previous| previous != member) {
                return Err("Browser settings changed. Reopen Devices.".into());
            }
            if !permissions.valid(member.control) {
                return Err("This browser does not have permission to control the desktop.".into());
            }
            permissions.check()?;
            member.permissions = permissions;
            Ok(())
        })
    }

    pub fn bookmark(&self) -> String {
        format!(
            "https://{}/connect",
            super::authority(&self.host, self.port)
        )
    }

    pub(super) fn read(path: &Path) -> Option<Self> {
        ensure_private_dir(path).ok()?;
        let route = read::<RouteHint>(&path.join("route.json")).ok()??;
        if route.schema_version != ROUTE_VERSION {
            return None;
        }
        let scope = read::<Pairing>(&path.join("paired.json")).ok()??;
        let target: RelayTarget = route.target.parse().ok()?;
        if path.file_name()?.to_str()? != digest(target.as_str())
            || scope.machine != route.machine
            || !scope.valid()
            || route.port == 0
            || scope
                .monitor
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.len() > 255 || s.chars().any(char::is_control))
        {
            return None;
        }
        Some(Self {
            target,
            binding: scope.binding().ok()?,
            host: super::public_host(&route.host).ok()?,
            port: route.port,
            monitor: scope.monitor,
            control: scope.control,
        })
    }

    // Browsing the Hub must not create configuration or contact a relay.
    // A malformed or obsolete shortcut never prevents manual setup.
    pub fn list(remote: &Path) -> Vec<Self> {
        let root = remote.join("phones");
        if !root.exists()
            || ensure_private_dir(remote).is_err()
            || ensure_private_dir(&root).is_err()
        {
            return vec![];
        }
        let Ok(entries) = fs::read_dir(root) else {
            return vec![];
        };
        let mut phones = entries
            .take(256)
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let hash = name.to_str()?;
                if hash.len() != 64
                    || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                    || !entry.file_type().ok()?.is_dir()
                {
                    return None;
                }
                Self::read(&entry.path())
            })
            .collect::<Vec<_>>();
        phones.sort_by(|a, b| a.target.as_str().cmp(b.target.as_str()));
        phones
    }
}

struct Challenge {
    nonce: String,
    issued: Instant,
    retired: Vec<String>,
}

// Only valid while the local Add browser invitation is open. The retry
// budget belongs to the invitation, across every client and challenge.
struct BrowserCode {
    digits: Zeroizing<String>,
    attempts: u8,
}

impl BrowserCode {
    fn new() -> Self {
        Self {
            digits: Zeroizing::new(format!("{:08}", rand::random_range(0..100_000_000u32))),
            attempts: 5,
        }
    }

    fn accepts(&mut self, supplied: &str) -> bool {
        if self.attempts == 0
            || supplied.len() != 8
            || !supplied.bytes().all(|c| c.is_ascii_digit())
        {
            return false;
        }
        if bool::from(self.digits.as_bytes().ct_eq(supplied.as_bytes())) {
            return true;
        }
        self.attempts -= 1;
        false
    }
}

pub(super) struct Device {
    pub name: String,
    path: PathBuf,
    scope: Pairing,
    ticket: Option<Zeroizing<String>>,
    browser_code: Option<BrowserCode>,
    challenges: VecDeque<Challenge>,
    pub start_adding: bool,
    listener: Option<UnixListener>,
    requester: Option<UnixStream>,
    pub fingerprint: String,
    pub bookmark: String,
    control: bool,
    route: Option<RouteHint>,
    pub access: Option<super::access::Access>,
    pub join: Option<super::join::Gate>,
}

impl Device {
    pub fn load(
        dir: &Path,
        target: &RelayTarget,
        authority: &str,
        fingerprint: &str,
        monitor: Option<String>,
        control: bool,
    ) -> RemoteResult<Self> {
        let machine = digest(format!("{}\n{authority}\n{fingerprint}", target.as_str()));
        Self::load_scope(
            dir,
            target,
            authority,
            fingerprint,
            machine,
            monitor,
            control,
        )
    }

    /// Two applications can share the HTTPS authority and certificate, but
    /// their browser challenges, keys, grants and bookmarks are independent.
    pub fn load_shared_terminal(
        dir: &Path,
        target: &RelayTarget,
        authority: &str,
        fingerprint: &str,
        scope: String,
        control: bool,
    ) -> RemoteResult<Self> {
        let machine = digest(format!(
            "jterm-shared-v1\n{}\n{authority}\n{fingerprint}\n{scope}",
            target.as_str()
        ));
        let mut device = Self::load_scope(
            dir,
            target,
            authority,
            fingerprint,
            machine,
            Some(scope),
            control,
        )?;
        device.bookmark = format!("https://{authority}/terminal/connect");
        Ok(device)
    }

    fn load_scope(
        dir: &Path,
        target: &RelayTarget,
        authority: &str,
        fingerprint: &str,
        machine: String,
        monitor: Option<String>,
        control: bool,
    ) -> RemoteResult<Self> {
        let path = dir.join("paired.json");
        let mut scope = Pairing {
            machine,
            monitor,
            control,
            public_key: Vec::new(),
            browsers: None,
        };
        if let Some(saved) = read::<Pairing>(&path)?
            && saved.machine == scope.machine
            && saved.monitor == scope.monitor
            && (!control || saved.control)
            && saved.valid()
        {
            scope = saved;
        }
        let ticket = scope
            .public_key
            .is_empty()
            .then(|| Zeroizing::new(generate_session_key().1));
        Ok(Self {
            name: target.id().to_owned(),
            path,
            scope,
            ticket,
            browser_code: None,
            challenges: VecDeque::new(),
            start_adding: false,
            listener: None,
            requester: None,
            fingerprint: fingerprint.to_owned(),
            bookmark: format!("https://{authority}/connect"),
            control,
            route: None,
            access: None,
            join: None,
        })
    }

    pub fn remember_route(&mut self, target: &RelayTarget, host: &str, port: u16) {
        self.route = Some(RouteHint {
            schema_version: ROUTE_VERSION,
            target: target.as_str().to_owned(),
            host: host.to_owned(),
            port,
            machine: self.scope.machine.clone(),
        });
        if self.trusted() {
            self.save_route();
        }
    }

    fn save_route(&mut self) {
        if let Some(route) = self.route.take() {
            // A missing hint can be restored by reopening the original route.
            // Never interrupt a successful pairing if only this write failed.
            let path = self.path.with_file_name("route.json");
            let Ok(existing) = read::<RouteHint>(&path) else {
                return;
            };
            if existing.is_none_or(|old| old.schema_version == ROUTE_VERSION) {
                let _ = save(&path, &route, true);
            }
        }
    }

    pub fn ticket(&self) -> Option<&str> {
        self.ticket.as_ref().map(|t| t.as_str())
    }

    pub fn trusted(&self) -> bool {
        !self.scope.public_key.is_empty()
    }

    pub fn pairing_binding(&self) -> RemoteResult<String> {
        if !self.trusted() {
            return Err("Pair a browser before enabling automatic access.".into());
        }
        self.scope.binding()
    }

    pub fn use_access(&mut self, access: super::access::Access, locked: bool) -> RemoteResult<()> {
        if !self.trusted() || self.scope.binding()? != access.binding || !access.current()? {
            return Err("Phone pairing changed. Enable phone access again.".into());
        }
        if !locked {
            self.join = Some(super::join::Gate::bind(&access.binding)?);
        }
        self.access = Some(access);
        Ok(())
    }

    pub fn refresh(&mut self) -> RemoteResult<bool> {
        if let Some(access) = &self.access
            && !access.current()?
        {
            return Ok(false);
        }
        let Some(saved) = Pairing::matching(&self.path, &self.scope.binding()?)? else {
            return Ok(false);
        };
        self.scope = saved;
        Ok(true)
    }

    pub fn desktop_services(&self) -> (bool, bool) {
        self.scope.members().iter().filter(|m| m.control).fold(
            (false, false),
            |(clipboard, audio), member| {
                (
                    clipboard || member.permissions.clipboard,
                    audio || member.permissions.audio,
                )
            },
        )
    }

    pub fn member(&self, id: &str) -> Option<Browser> {
        self.scope.members().into_iter().find(|m| m.id() == id)
    }

    pub fn requested(&mut self) -> RemoteResult<bool> {
        if !self.trusted() {
            return Ok(false);
        }
        if self.listener.is_none() {
            let socket = UnixListener::bind_addr(&management_address(&self.scope.binding()?)?)?;
            socket.set_nonblocking(true)?;
            self.listener = Some(socket);
        }
        if std::mem::take(&mut self.start_adding) {
            return Ok(true);
        }
        match self.listener.as_ref().unwrap().accept() {
            Ok((stream, _))
                if jwm_ipc_transport::verify_same_user(&stream).is_ok()
                    && self.ticket.is_none()
                    && self.scope.members().len() < MAX_BROWSERS =>
            {
                self.requester = Some(stream);
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub fn invite(&mut self) -> Option<Zeroizing<String>> {
        if !self.trusted() || self.scope.members().len() >= MAX_BROWSERS {
            return None;
        }
        let ticket = Zeroizing::new(generate_session_key().1);
        let url = Zeroizing::new(format!("{}#pair={}", self.bookmark, ticket.as_str()));
        self.ticket = Some(ticket);
        self.browser_code = Some(BrowserCode::new());
        Some(url)
    }

    pub fn code(&self) -> Option<&str> {
        self.browser_code.as_ref().map(|code| code.digits.as_str())
    }

    pub fn attempts(&self) -> u8 {
        self.browser_code.as_ref().map_or(0, |code| code.attempts)
    }

    pub fn cancel_invite(&mut self) {
        self.ticket = None;
        self.browser_code = None;
        self.requester = None;
    }

    pub fn refuse_invite(&mut self) {
        if let Some(mut stream) = self.requester.take() {
            let _ = stream.write_all(&[1]);
        }
    }

    pub fn challenge(&mut self, now: Instant) -> serde_json::Value {
        if self.challenges.len() == MAX_CHALLENGES {
            self.challenges.pop_front();
        }
        let nonce = generate_session_key().1;
        let challenge = format!("jwm-phone-v1:{}:{nonce}", self.scope.machine);
        self.challenges.push_back(Challenge {
            nonce: challenge.clone(),
            issued: now,
            retired: Vec::new(),
        });
        serde_json::json!({
            "challenge":challenge, "machine":self.scope.machine,
            "enrolled":self.trusted(), "adding":self.trusted() && self.ticket.is_some(),
            "browser_codes": self.trusted(),
        })
    }

    pub fn verify(&mut self, proof: Proof, now: Instant) -> RemoteResult<bool> {
        self.verify_with(proof, now, |_| Ok(()))
    }

    /// Validate the invitation and proof before asking the local controller
    /// to commit a new enrollment. A failed controller must leave the saved
    /// browser and the in-memory trust state untouched.
    pub fn verify_with(
        &mut self,
        proof: Proof,
        now: Instant,
        before_save: impl FnOnce(String) -> RemoteResult<()>,
    ) -> RemoteResult<bool> {
        let Some(index) = self
            .challenges
            .iter()
            .position(|entry| entry.nonce == proof.challenge)
        else {
            return Ok(false);
        };
        let challenge = self.challenges.remove(index).unwrap();
        let browser = Browser {
            public_key: proof.public_key,
            control: self.control,
            label: String::new(),
            permissions: Default::default(),
        };
        let id = browser.id();
        let enrolling = proof.invitation.is_some() || proof.browser_code.is_some();
        if now.duration_since(challenge.issued) >= PROOF_TTL
            || challenge.retired.contains(&id)
            || browser.public_key.len() != 65
            || proof.signature.len() != 64
            || (!enrolling && (!self.trusted() || self.member(&id).is_none()))
            || (enrolling && self.ticket.is_none())
            || (proof.browser_code.is_some()
                && (proof.invitation.is_some() || self.browser_code.is_none()))
            || UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &browser.public_key)
                .verify(proof.challenge.as_bytes(), &proof.signature)
                .is_err()
        {
            return Ok(false);
        }
        let _lock = lock_pairing(self.path.parent().unwrap())?;
        if self.trusted() && !self.refresh()? {
            return Ok(false);
        }
        let known = self.trusted()
            && self
                .member(&id)
                .is_some_and(|saved| saved.public_key == browser.public_key);
        if known && enrolling {
            // A phone camera may have opened the default browser. Do not
            // spend the new browser's invitation on an already trusted key.
            return Ok(false);
        }
        if !known {
            let authorized = match (proof.invitation, proof.browser_code) {
                (Some(supplied), None) => self
                    .ticket()
                    .is_some_and(|ticket| bool::from(ticket.as_bytes().ct_eq(supplied.as_bytes()))),
                (None, Some(supplied)) => {
                    self.trusted()
                        && self
                            .browser_code
                            .as_mut()
                            .is_some_and(|code| code.accepts(&supplied))
                }
                _ => false,
            };
            if !authorized {
                return Ok(false);
            }
            let mut next = self.scope.clone();
            if self.trusted() {
                let mut members = self.scope.members();
                if members.len() >= MAX_BROWSERS || self.member(&id).is_some() {
                    return Ok(false);
                }
                members.push(browser.clone());
                next.browsers = Some(members);
            } else {
                next.public_key = browser.public_key.clone();
            }
            before_save(next.binding()?)?;
            save(&self.path, &next, true)?;
            self.scope = next;
            self.ticket = None;
            self.browser_code = None;
            self.save_route();
        }
        // An older simultaneous login by the same browser cannot replace
        // this session. A different browser's outstanding proof stays valid.
        for pending in &mut self.challenges {
            if !pending.retired.contains(&id) {
                pending.retired.push(id.clone());
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn concurrent_browser_update_reads_only_the_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired.json");
        save(&path, &1, false).unwrap();
        let mut attempts = 0;
        let result = read_private_with(&path, |path| {
            let file = fs::File::open(path)?;
            attempts += 1;
            if attempts == 1 {
                save(path, &2, true).unwrap();
            }
            Ok(file)
        });
        assert_eq!(result.unwrap().unwrap().as_slice(), b"2");
        assert_eq!(attempts, 2);

        let removed = read_private_with(&path, |path| {
            let file = fs::File::open(path)?;
            fs::remove_file(path)?;
            Ok(file)
        });
        assert!(removed.unwrap().is_none());
    }

    #[test]
    fn replacement_retry_is_bounded_and_rechecks_file_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paired.json");
        save(&path, &1, false).unwrap();
        let mut attempts = 0;
        let changed = read_private_with(&path, |path| {
            let file = fs::File::open(path)?;
            attempts += 1;
            assert!(attempts <= 2);
            save(path, &2, true).unwrap();
            Ok(file)
        });
        assert!(changed.is_err());
        assert_eq!(attempts, 2);

        let extra = dir.path().join("extra");
        let linked = read_private_with(&path, |path| {
            let file = fs::File::open(path)?;
            if !extra.exists() {
                save(path, &3, true).unwrap();
                fs::hard_link(path, &extra)?;
            }
            Ok(file)
        });
        assert!(linked.is_err());
    }

    fn signer() -> EcdsaKeyPair {
        let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let rng = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(algorithm, &rng).unwrap();
        EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &rng).unwrap()
    }

    fn proof(device: &mut Device, key: &EcdsaKeyPair, now: Instant) -> Proof {
        let challenge = device.challenge(now)["challenge"]
            .as_str()
            .unwrap()
            .to_owned();
        let signature = key
            .sign(&SystemRandom::new(), challenge.as_bytes())
            .unwrap();
        Proof {
            challenge,
            public_key: key.public_key().as_ref().to_vec(),
            signature: signature.as_ref().to_vec(),
            invitation: device.ticket().map(|value| value.to_owned().into()),
            browser_code: None,
        }
    }

    fn load(dir: &Path) -> Device {
        Device::load(
            dir,
            &"office@relay.example".parse().unwrap(),
            "public.example:8443",
            "fingerprint",
            None,
            false,
        )
        .unwrap()
    }

    #[test]
    fn cancelled_enrollment_does_not_replace_a_retained_browser() {
        let dir = tempfile::tempdir().unwrap();
        let now = Instant::now();
        let mut first = load(dir.path());
        let first_proof = proof(&mut first, &signer(), now);
        assert!(first.verify(first_proof, now).unwrap());
        let original = first.pairing_binding().unwrap();
        let target = "office@relay.example".parse().unwrap();
        let mut replacement = Device::load_shared_terminal(
            dir.path(),
            &target,
            "public.example:8443",
            "fingerprint",
            digest("frost"),
            true,
        )
        .unwrap();
        let mut invalid = proof(&mut replacement, &signer(), now);
        invalid.invitation = None;
        assert!(
            !replacement
                .verify_with(invalid, now, |_| panic!("invalid proof"))
                .unwrap()
        );
        let enrollment = proof(&mut replacement, &signer(), now);
        let error = replacement
            .verify_with(enrollment, now, |binding| {
                assert_ne!(binding, original);
                Err("startup failed".into())
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "startup failed");
        assert!(!replacement.trusted());
        assert!(replacement.ticket().is_some());
        assert_eq!(load(dir.path()).pairing_binding().unwrap(), original);
    }

    #[test]
    fn shared_terminals_use_an_independent_browser_and_bookmark() {
        let desktop = tempfile::tempdir().unwrap();
        let terminals = tempfile::tempdir().unwrap();
        let target = "office@relay.example".parse().unwrap();
        let new_terminal = |scope: &str| {
            Device::load_shared_terminal(
                terminals.path(),
                &target,
                "public.example:8443",
                "fingerprint",
                digest(scope),
                true,
            )
            .unwrap()
        };
        let mut host = load(desktop.path());
        let mut phone = new_terminal("frost");
        assert!(phone.pairing_binding().is_err());
        assert_eq!(host.bookmark, "https://public.example:8443/connect");
        assert_eq!(
            phone.bookmark,
            "https://public.example:8443/terminal/connect"
        );
        let now = Instant::now();
        assert_ne!(
            host.challenge(now)["machine"],
            phone.challenge(now)["machine"]
        );
        let desktop_proof = proof(&mut host, &signer(), now);
        assert!(host.verify(desktop_proof, now).unwrap());
        assert!(!phone.trusted());
        let terminal_proof = proof(&mut phone, &signer(), now);
        assert!(phone.verify(terminal_proof, now).unwrap());
        let binding = phone.pairing_binding().unwrap();
        assert_ne!(binding, host.pairing_binding().unwrap());
        assert_eq!(binding, new_terminal("frost").pairing_binding().unwrap());
        assert!(!new_terminal("all").trusted());
        fs::remove_file(terminals.path().join("paired.json")).unwrap();
        assert!(!phone.refresh().unwrap());
        assert!(host.refresh().unwrap());
    }

    #[test]
    fn shortcuts_need_a_successful_pairing_and_cannot_change_its_scope() {
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote");
        assert!(SavedPhone::list(&remote).is_empty());
        assert!(!remote.exists());
        let target: RelayTarget = "office@relay.example".parse().unwrap();
        let phones = remote.join("phones");
        let dir = phones.join(digest(target.as_str()));
        for path in [&remote, &phones, &dir] {
            ensure_private_dir(path).unwrap();
        }
        let mut host = Device::load(
            &dir,
            &target,
            "phone.example:8444",
            "fingerprint",
            Some("DP-1".into()),
            false,
        )
        .unwrap();
        host.remember_route(&target, "phone.example", 8444);
        assert!(!dir.join("route.json").exists());
        assert!(SavedPhone::list(&remote).is_empty());

        let now = Instant::now();
        let enrollment = proof(&mut host, &signer(), now);
        assert!(host.verify(enrollment, now).unwrap());
        let saved = SavedPhone::list(&remote);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].target, target);
        assert_eq!(saved[0].host, "phone.example");
        assert_eq!(saved[0].port, 8444);
        assert_eq!(saved[0].monitor.as_deref(), Some("DP-1"));
        assert!(!saved[0].control);

        let route = dir.join("route.json");
        assert_eq!(fs::metadata(&route).unwrap().mode() & 0o777, 0o600);
        let mut hint = read::<RouteHint>(&route).unwrap().unwrap();
        assert_eq!(hint.schema_version, 1);
        hint.schema_version = 2;
        save(&route, &hint, true).unwrap();
        host.remember_route(&target, "phone.example", 8444);
        assert!(SavedPhone::list(&remote).is_empty());
        assert_eq!(
            read::<RouteHint>(&route).unwrap().unwrap().schema_version,
            2
        );
        hint.schema_version = ROUTE_VERSION;
        hint.target = "other@relay.example".to_owned();
        save(&route, &hint, true).unwrap();
        assert!(SavedPhone::list(&remote).is_empty());
        assert!(host.refresh().unwrap());
        host.remember_route(&target, "phone.example", 8444);
        assert_eq!(SavedPhone::list(&remote).len(), 1);
        fs::remove_file(dir.join("paired.json")).unwrap();
        assert!(SavedPhone::list(&remote).is_empty());
    }

    #[test]
    fn enrollment_and_resume_require_fresh_proof_and_the_correct_browser() {
        let root = tempfile::tempdir().unwrap();
        let mut host = load(root.path());
        let now = Instant::now();
        let key = signer();
        let mut wrong_ticket = proof(&mut host, &key, now);
        wrong_ticket.invitation = Some("wrong".to_owned().into());
        assert!(!host.verify(wrong_ticket, now).unwrap());
        let expired = proof(&mut host, &key, now);
        assert!(!host.verify(expired, now + PROOF_TTL).unwrap());
        let mut wrong_key = proof(&mut host, &key, now);
        wrong_key.signature[0] ^= 1;
        assert!(!host.verify(wrong_key, now).unwrap());
        assert!(!host.trusted());
        let enrollment = proof(&mut host, &key, now);
        assert!(host.verify(enrollment, now).unwrap());
        assert!(host.ticket().is_none());
        let mut host = load(root.path());
        assert!(host.trusted());
        let guest = proof(&mut host, &signer(), now);
        assert!(!host.verify(guest, now).unwrap());
        let stale = proof(&mut host, &key, now);
        let fresh = proof(&mut host, &key, now);
        assert!(host.verify(fresh, now).unwrap());
        assert!(!host.verify(stale, now).unwrap());
        let pending = proof(&mut host, &key, now);
        fs::remove_file(&host.path).unwrap();
        assert!(!host.verify(pending, now).unwrap());
    }

    #[test]
    fn browser_code_requires_a_local_invitation_and_a_fresh_signed_key() {
        let root = tempfile::tempdir().unwrap();
        let mut host = load(root.path());
        let now = Instant::now();
        let first = signer();
        let second = signer();
        let with_code = |host: &mut Device, key: &EcdsaKeyPair, digits: &str| {
            let mut proof = proof(host, key, now);
            proof.invitation = None;
            proof.browser_code = Some(digits.to_owned().into());
            proof
        };
        let uninvited = with_code(&mut host, &first, "01234567");
        assert!(!host.verify(uninvited, now).unwrap());
        let enrollment = proof(&mut host, &first, now);
        assert!(host.verify(enrollment, now).unwrap());
        let uninvited = with_code(&mut host, &second, "01234567");
        assert!(!host.verify(uninvited, now).unwrap());
        host.invite().unwrap();
        let digits = host.code().unwrap().to_owned();
        let canceled = with_code(&mut host, &second, &digits);
        host.cancel_invite();
        assert!(!host.verify(canceled, now).unwrap());

        host.invite().unwrap();
        host.browser_code.as_mut().unwrap().digits = "01234567".to_owned().into();
        let mut mixed = proof(&mut host, &second, now);
        mixed.browser_code = Some("01234567".to_owned().into());
        assert!(!host.verify(mixed, now).unwrap());
        let mut invalid = with_code(&mut host, &second, "01234567");
        invalid.signature[0] ^= 1;
        assert!(!host.verify(invalid, now).unwrap());
        for remaining in (0..5).rev() {
            let wrong = with_code(&mut host, &signer(), "11234567");
            assert!(!host.verify(wrong, now).unwrap());
            assert_eq!(host.attempts(), remaining);
        }
        let blocked = with_code(&mut host, &second, "01234567");
        assert!(!host.verify(blocked, now).unwrap());
        // Lockout is limited to the short code. QR and known keys still work.
        let qr = proof(&mut host, &second, now);
        assert!(host.verify(qr, now).unwrap());
        let known = proof(&mut host, &first, now);
        assert!(host.verify(known, now).unwrap());

        host.invite().unwrap();
        let third = signer();
        let digits = host.code().unwrap().to_owned();
        let old_qr = proof(&mut host, &signer(), now);
        let valid = with_code(&mut host, &third, &digits);
        assert!(host.verify(valid, now).unwrap());
        assert!(host.ticket().is_none() && host.code().is_none());
        assert!(!host.verify(old_qr, now).unwrap());
        let replay = with_code(&mut host, &signer(), &digits);
        assert!(!host.verify(replay, now).unwrap());
        let mut restarted = load(root.path());
        let returning = proof(&mut restarted, &third, now);
        assert!(restarted.verify(returning, now).unwrap());
        assert_eq!(restarted.scope.members().len(), 3);
    }

    #[test]
    fn legacy_binding_survives_adding_and_revoking_the_first_browser() {
        let root = tempfile::tempdir().unwrap();
        let target = "office@relay.example".parse().unwrap();
        let dir = root.path();
        let now = Instant::now();
        let first = signer();
        let second = signer();
        let mut host = Device::load(
            dir,
            &target,
            "public.example:8443",
            "fingerprint",
            None,
            true,
        )
        .unwrap();
        let original = proof(&mut host, &first, now);
        let id = original.id();
        assert!(host.verify(original, now).unwrap());
        let legacy = fs::read_to_string(dir.join("paired.json")).unwrap();
        assert!(!legacy.contains("browsers"));
        let binding = digest(&legacy);

        // A view-only share of a control-capable route must not give a new
        // browser control next time, even under a broader automatic grant.
        let mut host = load(dir);
        host.invite().unwrap();
        let wrong_browser = proof(&mut host, &first, now);
        assert!(!host.verify(wrong_browser, now).unwrap());
        let canceled = proof(&mut host, &second, now);
        host.cancel_invite();
        host.invite().unwrap();
        assert!(!host.verify(canceled, now).unwrap());
        let add = proof(&mut host, &second, now);
        let new_id = add.id();
        let reuse = proof(&mut host, &signer(), now);
        assert!(host.verify(add, now).unwrap());
        assert!(!host.verify(reuse, now).unwrap());
        assert!(host.member(&id).unwrap().control);
        assert!(!host.member(&new_id).unwrap().control);
        assert_eq!(host.scope.binding().unwrap(), binding);
        // Both outstanding challenges remain valid for their own keys.
        let a = proof(&mut host, &first, now);
        let b = proof(&mut host, &second, now);
        assert!(host.verify(b, now).unwrap());
        assert!(host.verify(a, now).unwrap());
        let pending = proof(&mut host, &first, now);
        let path = dir.join("paired.json");
        revoke_member(&path, &binding, &id).unwrap();
        assert!(!host.verify(pending, now).unwrap());
        assert!(revoke_member(&path, &binding, &new_id).is_err());
        let mut restarted = load(dir);
        assert_eq!(restarted.scope.binding().unwrap(), binding);
        let a = proof(&mut restarted, &first, now);
        let b = proof(&mut restarted, &second, now);
        assert!(!restarted.verify(a, now).unwrap());
        assert!(restarted.verify(b, now).unwrap());
        assert!(!restarted.member(&new_id).unwrap().control);
    }

    #[test]
    fn saved_phone_cannot_gain_input_change_monitors_or_follow_another_route() {
        let root = tempfile::tempdir().unwrap();
        let mut host = load(root.path());
        let now = Instant::now();
        let enrollment = proof(&mut host, &signer(), now);
        assert!(host.verify(enrollment, now).unwrap());
        let trusted = |id, port, cert, monitor, control| {
            let target = format!("{id}@relay.example").parse().unwrap();
            Device::load(
                root.path(),
                &target,
                &format!("public.example:{port}"),
                cert,
                monitor,
                control,
            )
            .unwrap()
            .trusted()
        };
        assert!(trusted("office", 8443, "fingerprint", None, false));
        assert!(!trusted("office", 8443, "fingerprint", None, true));
        assert!(!trusted(
            "office",
            8443,
            "fingerprint",
            Some("DP-1".into()),
            false
        ));
        assert!(!trusted("other", 8443, "fingerprint", None, false));
        assert!(!trusted("office", 8444, "fingerprint", None, false));
        assert!(!trusted("office", 8443, "other", None, false));
    }

    #[test]
    fn a_valid_certificate_survives_restart_and_an_expired_one_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let make = |expires| {
            Ok(Identity {
                certificate: vec![1],
                key: vec![2].into(),
                expires,
            })
        };
        identity(root.path(), "home", || make(SystemTime::UNIX_EPOCH)).unwrap();
        let renewed = identity(root.path(), "home", || {
            make(SystemTime::now() + Duration::from_secs(86400))
        })
        .unwrap();
        assert!(renewed.expires > SystemTime::now());
        let reused = identity(root.path(), "home", || panic!("unexpected renewal")).unwrap();
        assert_eq!(renewed.expires, reused.expires);
    }

    #[test]
    fn phone_files_are_private_bounded_and_do_not_follow_links() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("test.json");
        save(&file, &42, false).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert_eq!(read::<u32>(&file).unwrap(), Some(42));
        assert!(save(&file, &43, false).is_err());
        let link = root.path().join("link.json");
        symlink(&file, &link).unwrap();
        assert!(read::<u32>(&link).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read::<u32>(&file).is_err());
        save(&file, &"a".repeat(16384), true).unwrap();
        assert!(read::<String>(&file).is_err());
    }
}
