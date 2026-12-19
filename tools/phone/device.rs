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
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const PROOF_TTL: Duration = Duration::from_secs(30);
const MAX_CHALLENGES: usize = 16;

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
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

fn read<T: DeserializeOwned>(path: &Path) -> RemoteResult<Option<T>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let m = file.metadata()?;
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
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn save(path: &Path, value: &impl Serialize, replace: bool) -> RemoteResult<()> {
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

// Retain the same fingerprint across explicit starts. Renewal changes the
// machine fingerprint, so the owner must scan again to grant access.
pub(super) fn identity(
    dir: &Path,
    host: &str,
    create: impl FnOnce() -> RemoteResult<Identity>,
) -> RemoteResult<Identity> {
    let path = dir.join(format!("tls-{}.json", digest(host)));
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
    let path = directory(target)?.join("paired.json");
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    challenge: String,
    public_key: Vec<u8>,
    signature: Vec<u8>,
    invitation: Option<Zeroizing<String>>,
}

#[derive(Serialize, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct Pairing {
    machine: String,
    monitor: Option<String>,
    control: bool,
    public_key: Vec<u8>,
}

pub(super) struct Device {
    pub name: String,
    path: PathBuf,
    scope: Pairing,
    ticket: Option<Zeroizing<String>>,
    challenges: VecDeque<(String, Instant)>,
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
        let path = dir.join("paired.json");
        let mut scope = Pairing {
            machine: digest(&format!("{}\n{authority}\n{fingerprint}", target.as_str())),
            monitor,
            control,
            public_key: Vec::new(),
        };
        if let Some(saved) = read::<Pairing>(&path)?
            && saved.machine == scope.machine
            && saved.monitor == scope.monitor
            && (!control || saved.control)
            && saved.public_key.len() == 65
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
            challenges: VecDeque::new(),
        })
    }

    pub fn ticket(&self) -> Option<&str> {
        self.ticket.as_ref().map(|t| t.as_str())
    }

    pub fn trusted(&self) -> bool {
        !self.scope.public_key.is_empty()
    }

    pub fn still_trusted(&self) -> RemoteResult<bool> {
        Ok(read::<Pairing>(&self.path)?.as_ref() == Some(&self.scope))
    }

    pub fn challenge(&mut self, now: Instant) -> serde_json::Value {
        if self.challenges.len() == MAX_CHALLENGES {
            self.challenges.pop_front();
        }
        let nonce = generate_session_key().1;
        let challenge = format!("jwm-phone-v1:{}:{nonce}", self.scope.machine);
        self.challenges.push_back((challenge.clone(), now));
        serde_json::json!({"challenge":challenge, "machine": self.scope.machine, "enrolled":self.trusted()})
    }

    pub fn verify(&mut self, proof: Proof, now: Instant) -> RemoteResult<bool> {
        let Some(index) = self
            .challenges
            .iter()
            .position(|(challenge, _)| challenge == &proof.challenge)
        else {
            return Ok(false);
        };
        let (_, issued) = self.challenges.remove(index).unwrap();
        if now.duration_since(issued) >= PROOF_TTL
            || proof.public_key.len() != 65
            || proof.signature.len() != 64
        {
            return Ok(false);
        }
        if self.trusted() {
            if proof.invitation.is_some()
                || self.scope.public_key != proof.public_key
                || !self.still_trusted()?
            {
                return Ok(false);
            }
        } else if !self
            .ticket()
            .zip(proof.invitation.as_ref())
            .is_some_and(|(ticket, supplied)| {
                bool::from(ticket.as_bytes().ct_eq(supplied.as_bytes()))
            })
        {
            return Ok(false);
        }
        if UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &proof.public_key)
            .verify(proof.challenge.as_bytes(), &proof.signature)
            .is_err()
        {
            return Ok(false);
        }
        if !self.trusted() {
            self.scope.public_key = proof.public_key;
            save(&self.path, &self.scope, true)?;
            self.ticket = None;
        }
        self.challenges.clear();
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    use std::os::unix::fs::{PermissionsExt, symlink};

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
