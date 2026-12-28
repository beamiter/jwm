//! Portable controller backups and single-desktop invitations. An authenticated
//! file type keeps an invitation from being restored as a controller or vice versa.

use super::RemoteResult;
use super::key::KEY_BYTES;
use super::profiles::{MAX_PROFILES, Viewer, validate_name};
use super::relay_setup::{Invite, RelayConfig};
use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use zeroize::Zeroizing;

// V1: magic || salt || nonce || authenticated ciphertext (including tag).
// The file cannot choose Argon2 costs or cause unbounded allocations.
const BACKUP_MAGIC: &[u8; 8] = b"JWMRBK01";
const INVITE_MAGIC: &[u8; 8] = b"JWMRIN01";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const HEADER: usize = BACKUP_MAGIC.len() + SALT_LEN + NONCE_LEN;
const MAX_FILE: usize = 1024 * 1024;
const MAX_INVITE: usize = 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    pub address: String,
    pub relay_key: Zeroizing<Vec<u8>>,
    pub desktops: Vec<Desktop>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Desktop {
    pub name: String,
    pub id: String,
    pub key: Zeroizing<Vec<u8>>,
    pub viewer: Viewer,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn check_password(password: &str) -> io::Result<()> {
    if password.trim().chars().count() < 12
        || password.len() > 1024
        || password.chars().any(char::is_control)
    {
        return Err(invalid(
            "Use a passphrase of at least 12 characters (up to 1024 bytes).",
        ));
    }
    Ok(())
}

fn cipher(password: &str, salt: &[u8]) -> io::Result<XChaCha20Poly1305> {
    check_password(password)?;
    // RFC 9106 section 7.4, second recommended option.
    let params = Params::new(64 * 1024, 3, 4, Some(32)).expect("fixed Argon2id parameters");
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, key.as_mut())
        .map_err(|_| io::Error::other("Could not derive the file key."))?;
    Ok(XChaCha20Poly1305::new((&*key).into()))
}

impl Backup {
    /// Check all identities before resolving any destination paths. Multiple
    /// viewing modes for one desktop must agree on its credential.
    pub fn validate(&self) -> RemoteResult<()> {
        let config = RelayConfig::new(&self.address, None).map_err(|e| invalid(&e))?;
        if config.address != self.address
            || self.relay_key.len() != KEY_BYTES
            || !(1..=MAX_PROFILES).contains(&self.desktops.len())
        {
            return Err(invalid("Invalid relay or number of connections in backup.").into());
        }
        let mut names = HashSet::new();
        let mut keys = HashMap::new();
        for desktop in &self.desktops {
            validate_name(&desktop.name)?;
            config.target(&desktop.id).map_err(|e| invalid(&e))?;
            if !names.insert(&desktop.name)
                || desktop.key.len() != KEY_BYTES
                || desktop.key == self.relay_key
                || keys
                    .insert(&desktop.id, &desktop.key)
                    .is_some_and(|k| k != &desktop.key)
            {
                return Err(invalid("Conflicting profile names or desktop keys in backup.").into());
            }
            if desktop.viewer.clipboard
                || desktop.viewer.display.is_some()
                || desktop.viewer.desktop_backend.is_some()
            {
                return Err(invalid(
                    "Backups cannot grant clipboard access or select a local display or backend.",
                )
                .into());
            }
        }
        Ok(())
    }

    pub fn write(&self, path: &Path, password: &str) -> RemoteResult<()> {
        self.validate()?;
        let mut plain = Zeroizing::new(Vec::with_capacity(MAX_FILE));
        serde_json::to_writer(&mut *plain, self)?;
        seal(path, password, BACKUP_MAGIC, &plain)
    }

    pub fn read(path: &Path, password: &str) -> RemoteResult<Self> {
        let plain = unseal(path, password, BACKUP_MAGIC, MAX_FILE)?;
        // Never echo serde errors containing decrypted input.
        let backup: Self =
            serde_json::from_slice(&plain).map_err(|_| invalid("Invalid backup contents."))?;
        backup.validate()?;
        Ok(backup)
    }
}

impl Invite {
    /// Reusable by design, like the existing invitation. Neither file
    /// deletion nor a local time limit can revoke keys already transferred.
    pub fn write(&self, path: &Path, password: &str) -> RemoteResult<()> {
        let valid = Self::new(self.target.clone(), &self.relay_key, &self.desktop_key)?;
        let token = valid.encode();
        if token.len() > MAX_INVITE - HEADER - 16 {
            return Err(invalid("Invitation too large.").into());
        }
        seal(path, password, INVITE_MAGIC, token.as_bytes())
    }

    pub fn read(path: &Path, password: &str) -> RemoteResult<Self> {
        let plain = unseal(path, password, INVITE_MAGIC, MAX_INVITE)?;
        std::str::from_utf8(&plain)
            .ok()
            .and_then(|line| line.parse().ok())
            .ok_or_else(|| invalid("Invalid desktop invitation.").into())
    }
}

fn seal(path: &Path, password: &str, magic: &[u8; 8], plain: &[u8]) -> RemoteResult<()> {
    if plain.len() > MAX_FILE - HEADER - 16 {
        return Err(invalid("JWM Remote file too large.").into());
    }
    let salt = rand::random::<[u8; SALT_LEN]>();
    let nonce = rand::random::<[u8; NONCE_LEN]>();
    let encrypted = cipher(password, &salt)?
        .encrypt(
            (&nonce).into(),
            Payload {
                msg: plain,
                aad: magic,
            },
        )
        .map_err(|_| io::Error::other("Could not encrypt the file."))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    for part in [magic.as_slice(), &salt, &nonce, &encrypted] {
        file.write_all(part)?;
    }
    file.as_file().sync_all()?;
    file.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

fn unseal(
    path: &Path,
    password: &str,
    magic: &[u8; 8],
    max: usize,
) -> RemoteResult<Zeroizing<Vec<u8>>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("Choose a regular JWM Remote file.").into());
    }
    let mut sealed = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut sealed)?;
    if !(HEADER + 16..=max).contains(&sealed.len()) || !sealed.starts_with(magic) {
        let message = if sealed.starts_with(INVITE_MAGIC) && magic == BACKUP_MAGIC {
            "This is a desktop invite. Use Join as a desktop or jwm-remote enroll --file."
        } else if sealed.starts_with(BACKUP_MAGIC) && magic == INVITE_MAGIC {
            "This is a controller backup. Use Restore connections or jwm-remote restore."
        } else {
            "Invalid or unsupported JWM Remote file."
        };
        return Err(invalid(message).into());
    }
    let (salt, rest) = sealed[magic.len()..].split_at(SALT_LEN);
    let (nonce, encrypted) = rest.split_at(NONCE_LEN);
    let nonce: &[u8; NONCE_LEN] = nonce.try_into().expect("fixed nonce size");
    let plain = cipher(password, salt)?
        .decrypt(
            nonce.into(),
            Payload {
                msg: encrypted,
                aad: magic,
            },
        )
        .map_err(|_| invalid("Wrong passphrase or damaged file."))?;
    Ok(Zeroizing::new(plain))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn encrypted_invitation_has_authenticated_type_no_cleartext_and_no_clobber() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("invite");
        let target = "private.desktop@127.0.0.1:48221".parse().unwrap();
        let invite = Invite::new(target, &[7; 32], &[15; 32]).unwrap();
        let phrase = "test phrase in a private fixture";
        let invalid = "too-short";
        assert!(invite.write(&file, invalid).is_err());
        assert!(!file.exists());
        invite.write(&file, phrase).unwrap();
        let mut bytes = fs::read(&file).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        assert!(bytes.starts_with(INVITE_MAGIC));
        for secret in [phrase, "jwmr1-", "private.desktop"] {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|part| part == secret.as_bytes())
            );
        }
        let link = temp.path().join("link");
        symlink(&file, &link).unwrap();
        assert!(Invite::read(&link, phrase).is_err());
        assert!(Backup::read(&file, phrase).is_err());
        assert!(invite.write(&file, phrase).is_err());
        assert_eq!(bytes, fs::read(&file).unwrap());
        let decoded = Invite::read(&file, phrase).unwrap();
        assert_eq!(decoded.target, invite.target);
        assert!(invite.relay_key == decoded.relay_key);
        assert!(invite.desktop_key == decoded.desktop_key);
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&file, &bytes).unwrap();
        assert!(Invite::read(&file, phrase).is_err());
        fs::write(&file, vec![0; 1025]).unwrap();
        assert!(Invite::read(&file, phrase).is_err());
    }
}
