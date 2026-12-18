//! Portable controller credentials for one relay. The encrypted document only
//! contains routes, viewer preferences and keys, never local paths or host setup.

use super::RemoteResult;
use super::key::KEY_BYTES;
use super::profiles::{MAX_PROFILES, Viewer, validate_name};
use super::relay_setup::RelayConfig;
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
const MAGIC: &[u8; 8] = b"JWMRBK01";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const HEADER: usize = MAGIC.len() + SALT_LEN + NONCE_LEN;
const MAX_FILE: usize = 1024 * 1024;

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
        .map_err(|_| io::Error::other("Could not derive the backup key."))?;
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
            if desktop.viewer.clipboard || desktop.viewer.display.is_some() {
                return Err(invalid(
                    "Backups cannot grant clipboard access or select a local display.",
                )
                .into());
            }
        }
        Ok(())
    }

    pub fn write(&self, path: &Path, password: &str) -> RemoteResult<()> {
        self.validate()?;
        let salt = rand::random::<[u8; SALT_LEN]>();
        let nonce = rand::random::<[u8; NONCE_LEN]>();
        let mut plain = Zeroizing::new(Vec::with_capacity(MAX_FILE));
        serde_json::to_writer(&mut *plain, self)?;
        if plain.len() > MAX_FILE - HEADER - 16 {
            return Err(invalid("Backup too large.").into());
        }
        let encrypted = cipher(password, &salt)?
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: &plain,
                    aad: MAGIC,
                },
            )
            .map_err(|_| io::Error::other("Could not encrypt backup."))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        for part in [MAGIC.as_slice(), &salt, &nonce, &encrypted] {
            file.write_all(part)?;
        }
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn read(path: &Path, password: &str) -> RemoteResult<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("Choose a regular JWM backup file.").into());
        }
        let mut sealed = Vec::new();
        file.take(MAX_FILE as u64 + 1).read_to_end(&mut sealed)?;
        if !(HEADER + 16..=MAX_FILE).contains(&sealed.len()) || !sealed.starts_with(MAGIC) {
            return Err(invalid("Invalid or unsupported JWM Remote backup.").into());
        }
        let (salt, rest) = sealed[MAGIC.len()..].split_at(SALT_LEN);
        let (nonce, encrypted) = rest.split_at(NONCE_LEN);
        let nonce: &[u8; NONCE_LEN] = nonce.try_into().expect("fixed nonce size");
        let plain = Zeroizing::new(
            cipher(password, salt)?
                .decrypt(
                    nonce.into(),
                    Payload {
                        msg: encrypted,
                        aad: MAGIC,
                    },
                )
                .map_err(|_| invalid("Wrong passphrase or damaged backup."))?,
        );
        // Never echo serde errors containing decrypted input.
        let backup: Self =
            serde_json::from_slice(&plain).map_err(|_| invalid("Invalid backup contents."))?;
        backup.validate()?;
        Ok(backup)
    }
}
