//! Per-user defaults and one-line enrollment for relayed desktops.
//!
//! Everything lives in one private directory, `$XDG_CONFIG_HOME/jwm/remote`
//! (mode 0700):
//!
//! | Path | Contents |
//! | --- | --- |
//! | `relay.toml` | Default relay address and, on hosts, this machine's ID. No secrets. |
//! | `relay.key` | Relay access key, also installed on the relay server. |
//! | `desktop.key` | This machine's desktop key when it shares its desktop. |
//! | `hosts/<ID>.key` | Desktop keys of hosts this machine controls. |
//!
//! An enrollment token carries one relay route and both keys. It is exactly as
//! secret as the two key files and must travel over a trusted channel. The
//! token never contains anything the relay server could use to open a desktop
//! unless the token itself leaks.

use super::RemoteResult;
use super::key::{KEY_BYTES, load_key_file, printable_key};
use super::relay::RelayTarget;
use super::usability::{canonical_address, default_key_path, normalize_address};
use base64::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use zeroize::Zeroizing;

pub const CONFIG_FILE: &str = "relay.toml";
pub const RELAY_KEY_FILE: &str = "relay.key";
pub const DESKTOP_KEY_FILE: &str = "desktop.key";
pub const HOSTS_DIR: &str = "hosts";

const TOKEN_PREFIX: &str = "jwmr1-";
const TOKEN_VERSION: u8 = 1;
const CHECKSUM_BYTES: usize = 4;
const MAX_CONFIG_BYTES: u64 = 4096;

/// `$XDG_CONFIG_HOME/jwm/remote`, next to the classic `jwm/remote.key`.
pub fn remote_dir(xdg: Option<OsString>, home: Option<OsString>) -> io::Result<PathBuf> {
    Ok(default_key_path(xdg, home)?.with_file_name("remote"))
}

/// [`remote_dir`] from the current environment.
pub fn current_remote_dir() -> io::Result<PathBuf> {
    remote_dir(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

pub fn relay_key_path(dir: &Path) -> PathBuf {
    dir.join(RELAY_KEY_FILE)
}

pub fn desktop_key_path(dir: &Path) -> PathBuf {
    dir.join(DESKTOP_KEY_FILE)
}

/// Desktop key for one controlled host. `id` must already be a valid relay ID.
pub fn peer_key_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(HOSTS_DIR).join(format!("{id}.key"))
}

/// Which side of a relayed session needs a desktop key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Host,
    Viewer,
}

/// The first conventional desktop key that exists for `role` and `id`.
///
/// A viewer prefers the per-host key written by `invite`, then the single
/// shared `desktop.key` of older two-machine setups. A host uses its own
/// `desktop.key`. Nothing is created; `None` keeps the classic default.
pub fn default_desktop_key(dir: &Path, role: Role, id: &str) -> Option<PathBuf> {
    let host_key = desktop_key_path(dir);
    let candidates = match role {
        Role::Host => vec![host_key],
        Role::Viewer => vec![peer_key_path(dir, id), host_key],
    };
    candidates
        .into_iter()
        .find(|path| fs::symlink_metadata(path).is_ok())
}

/// Validate a routing ID with the same rules the relay uses.
pub fn validate_id(id: &str) -> Result<(), String> {
    format!("{id}@localhost").parse::<RelayTarget>().map(drop)
}

/// A `--relay` value: a full `ID@HOST[:PORT]` route, or a bare ID routed
/// through the default relay in `relay.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RelayRoute {
    Target(RelayTarget),
    Id(String),
}

impl FromStr for RelayRoute {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.contains('@') {
            return value.parse().map(Self::Target);
        }
        validate_id(value).map_err(|_| {
            "use ID or ID@HOST[:PORT] for --relay; IDs are 1..48 ASCII letters, digits, '.', '-' or '_', starting with a letter or digit".to_owned()
        })?;
        Ok(Self::Id(value.to_owned()))
    }
}

impl RelayRoute {
    pub fn id(&self) -> &str {
        match self {
            Self::Target(target) => target.id(),
            Self::Id(id) => id,
        }
    }

    /// Complete a bare ID with the default relay address from `dir`.
    pub fn resolve(&self, dir: impl FnOnce() -> io::Result<PathBuf>) -> io::Result<RelayTarget> {
        let id = match self {
            Self::Target(target) => return Ok(target.clone()),
            Self::Id(id) => id,
        };
        let dir = dir()?;
        let config = load_config(&dir)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "--relay {id} needs a default relay, but {} does not exist; use --relay {id}@HOST[:PORT], or set it up with 'jwm-remote enroll' or 'jwm-remote invite --relay HOST[:PORT]'",
                    dir.join(CONFIG_FILE).display()
                ),
            )
        })?;
        config.target(id).map_err(invalid_data)
    }
}

/// The desktop key for host `id` under `hosts/`, generated if missing.
/// Returns the path, the key and whether an existing key was reused.
pub fn host_key_for_invite(
    dir: &Path,
    id: &str,
) -> RemoteResult<(PathBuf, Zeroizing<Vec<u8>>, bool)> {
    validate_id(id).map_err(invalid_data)?;
    ensure_private_dir(&dir.join(HOSTS_DIR))?;
    let path = peer_key_path(dir, id);
    if fs::symlink_metadata(&path).is_ok() {
        let key = Zeroizing::new(load_key_file(&path)?);
        return Ok((path, key, true));
    }
    let key = Zeroizing::new(rand::random::<[u8; KEY_BYTES]>().to_vec());
    install_key(&path, &key, false)?;
    Ok((path, key, false))
}

/// The default relay and, on an enrolled host, its own routing ID.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    /// Normalized `HOST:PORT` of the relay.
    pub address: String,
    /// The ID this machine registers when it shares its desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl RelayConfig {
    pub fn new(address: &str, id: Option<String>) -> Result<Self, String> {
        let config = Self {
            address: canonical_address(&normalize_address(address)?),
            id,
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), String> {
        // Reuse the full relay route validation for the address.
        format!("x@{}", self.address).parse::<RelayTarget>()?;
        if let Some(id) = &self.id {
            validate_id(id)?;
        }
        Ok(())
    }

    /// Route `id` through this relay.
    pub fn target(&self, id: &str) -> Result<RelayTarget, String> {
        format!("{id}@{}", self.address).parse()
    }
}

/// Read `relay.toml` if it exists. Unknown fields and oversized files fail.
pub fn load_config(dir: &Path) -> io::Result<Option<RelayConfig>> {
    let path = dir.join(CONFIG_FILE);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES {
        return Err(invalid_data(format!(
            "{} must be a small regular file",
            path.display()
        )));
    }
    let mut text = String::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_CONFIG_BYTES {
        return Err(invalid_data("relay configuration exceeds the size limit"));
    }
    let config: RelayConfig = toml::from_str(&text).map_err(|_| {
        // A misplaced key or invite must not be copied to terminal logs.
        invalid_data(format!(
            "{} must contain a relay address and an optional ID in TOML format",
            path.display()
        ))
    })?;
    config
        .validate()
        .map_err(|error| invalid_data(format!("{}: {error}", path.display())))?;
    Ok(Some(config))
}

/// Atomically replace `relay.toml` inside an existing private directory.
pub fn save_config(dir: &Path, config: &RelayConfig) -> io::Result<()> {
    write_config(dir, config, true)
}

/// Set a default only on a fresh machine, without racing a concurrent enrollment.
pub fn create_config(dir: &Path, config: &RelayConfig) -> io::Result<()> {
    write_config(dir, config, false)
}

fn write_config(dir: &Path, config: &RelayConfig, replace: bool) -> io::Result<()> {
    config.validate().map_err(invalid_data)?;
    let text = toml::to_string(config).map_err(io::Error::other)?;
    write_private(&dir.join(CONFIG_FILE), text.as_bytes(), replace)
}

fn write_private(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    if replace {
        temporary.persist(path)
    } else {
        temporary.persist_noclobber(path)
    }
    .map_err(|error| error.error)?;
    Ok(())
}

/// Create `path` (and missing parents) as a private directory, or check an
/// existing one. Existing permissions are never changed silently.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            // Two first-time shares may reach mkdir together. In either
            // case validate the actual entry below, including symlinks.
            if let Err(error) = DirBuilder::new().mode(0o700).create(path)
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(error);
            }
        }
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(permission_denied(format!(
            "{} must be a directory, not a symbolic link or file",
            path.display()
        )));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(permission_denied(format!(
            "{} is not owned by the current user",
            path.display()
        )));
    }
    if metadata.mode() & 0o077 != 0 {
        return Err(permission_denied(format!(
            "{} is accessible by other users; run chmod 700 on it",
            path.display()
        )));
    }
    Ok(())
}

/// What [`install_key`] did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyInstall {
    Created,
    Unchanged,
    Replaced,
}

/// Write a key file with mode 0600. An identical existing key is kept; a
/// different one is an error unless `replace` is set.
pub fn install_key(path: &Path, key: &[u8], replace: bool) -> RemoteResult<KeyInstall> {
    if key.len() != KEY_BYTES {
        return Err(invalid_data("remote key must be 32 bytes").into());
    }
    let existing = match fs::symlink_metadata(path) {
        Ok(_) => Some(Zeroizing::new(load_key_file(path)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if existing.as_deref().map(Vec::as_slice) == Some(key) {
        return Ok(KeyInstall::Unchanged);
    }
    if existing.is_some() && !replace {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} already holds a different key; pass --force to replace it",
                path.display()
            ),
        )
        .into());
    }
    let mut printable = Zeroizing::new(printable_key(key));
    printable.push('\n');
    write_private(path, printable.as_bytes(), replace)?;
    Ok(if existing.is_some() {
        KeyInstall::Replaced
    } else {
        KeyInstall::Created
    })
}

/// One relay route plus the relay and desktop keys, as a single word.
pub struct Invite {
    pub target: RelayTarget,
    pub relay_key: Zeroizing<Vec<u8>>,
    pub desktop_key: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Invite")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl Invite {
    pub fn new(target: RelayTarget, relay_key: &[u8], desktop_key: &[u8]) -> RemoteResult<Self> {
        if relay_key.len() != KEY_BYTES || desktop_key.len() != KEY_BYTES {
            return Err(invalid_data("remote keys must be 32 bytes").into());
        }
        if relay_key == desktop_key {
            return Err(invalid_data("relay and desktop keys must be different").into());
        }
        Ok(Self {
            target,
            relay_key: Zeroizing::new(relay_key.to_vec()),
            desktop_key: Zeroizing::new(desktop_key.to_vec()),
        })
    }

    /// `jwmr1-` followed by unpadded URL-safe Base64 of
    /// `version || relay key || desktop key || route || SHA-256 prefix`.
    pub fn encode(&self) -> Zeroizing<String> {
        let route = self.target.as_str().as_bytes();
        let mut payload = Zeroizing::new(Vec::with_capacity(
            1 + 2 * KEY_BYTES + route.len() + CHECKSUM_BYTES,
        ));
        payload.push(TOKEN_VERSION);
        payload.extend_from_slice(&self.relay_key);
        payload.extend_from_slice(&self.desktop_key);
        payload.extend_from_slice(route);
        let checksum = Sha256::digest(payload.as_slice());
        payload.extend_from_slice(&checksum[..CHECKSUM_BYTES]);
        let mut token = Zeroizing::new(String::from(TOKEN_PREFIX));
        BASE64_URL_SAFE_NO_PAD.encode_string(payload.as_slice(), &mut token);
        token
    }
}

impl FromStr for Invite {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let encoded = text
            .trim()
            .strip_prefix(TOKEN_PREFIX)
            .ok_or("not a JWM relay invite; it should start with jwmr1-")?;
        let payload = Zeroizing::new(
            BASE64_URL_SAFE_NO_PAD
                .decode(encoded)
                .map_err(|_| "invite is damaged; copy the whole line again")?,
        );
        let minimum = 1 + 2 * KEY_BYTES + 3 + CHECKSUM_BYTES;
        if payload.len() < minimum || payload.len() > minimum + 320 {
            return Err("invite is truncated or damaged; copy the whole line again".into());
        }
        let (body, checksum) = payload.split_at(payload.len() - CHECKSUM_BYTES);
        if Sha256::digest(body)[..CHECKSUM_BYTES] != *checksum {
            return Err("invite checksum does not match; copy the whole line again".into());
        }
        if body[0] != TOKEN_VERSION {
            return Err("invite was made by a newer jwm-remote; upgrade this machine".into());
        }
        let relay_key = &body[1..1 + KEY_BYTES];
        let desktop_key = &body[1 + KEY_BYTES..1 + 2 * KEY_BYTES];
        let route = std::str::from_utf8(&body[1 + 2 * KEY_BYTES..])
            .map_err(|_| "invite route is not valid text")?;
        let target = route.parse::<RelayTarget>()?;
        Self::new(target, relay_key, desktop_key).map_err(|error| error.to_string())
    }
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn permission_denied(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temporary_directory() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn invite() -> Invite {
        Invite::new(
            "office-pc@[2001:db8::1]:443".parse().unwrap(),
            &[1; KEY_BYTES],
            &[2; KEY_BYTES],
        )
        .unwrap()
    }

    #[test]
    fn invite_round_trips_and_rejects_damage() {
        let token = invite().encode();
        assert!(token.starts_with(TOKEN_PREFIX));
        assert!(!token.contains(char::is_whitespace));
        let decoded: Invite = format!("  {}\n", token.as_str()).parse().unwrap();
        assert_eq!(decoded.target.as_str(), "office-pc@[2001:db8::1]:443");
        assert_eq!(decoded.relay_key.as_slice(), &[1; KEY_BYTES]);
        assert_eq!(decoded.desktop_key.as_slice(), &[2; KEY_BYTES]);
        assert!(!format!("{decoded:?}").contains("relay_key"));

        let mut damaged = token.to_string();
        let index = TOKEN_PREFIX.len() + 10;
        let replacement = if &damaged[index..=index] == "A" {
            "B"
        } else {
            "A"
        };
        damaged.replace_range(index..=index, replacement);
        assert!(damaged.parse::<Invite>().unwrap_err().contains("checksum"));
        assert!(token[..token.len() - 8].parse::<Invite>().is_err());
        assert!("jwmr2-AAAA".parse::<Invite>().is_err());
        assert!(
            Invite::new(invite().target, &[3; KEY_BYTES], &[3; KEY_BYTES]).is_err(),
            "identical relay and desktop keys must be refused"
        );
    }

    #[test]
    fn config_round_trips_and_routes_ids() {
        let dir = temporary_directory();
        assert_eq!(load_config(dir.path()).unwrap(), None);
        let config = RelayConfig::new("Relay.Example.org", Some("home".into())).unwrap();
        assert_eq!(config.address, "relay.example.org:48221");
        save_config(dir.path(), &config).unwrap();
        let mode = fs::metadata(dir.path().join(CONFIG_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let loaded = load_config(dir.path()).unwrap().unwrap();
        assert_eq!(loaded, config);
        assert_eq!(
            loaded.target("desk").unwrap().as_str(),
            "desk@relay.example.org:48221"
        );
        assert!(loaded.target("bad id").is_err());
        fs::write(
            dir.path().join(CONFIG_FILE),
            "address = \"a:1\"\nextra = 1\n",
        )
        .unwrap();
        assert!(
            !load_config(dir.path())
                .unwrap_err()
                .to_string()
                .contains("extra")
        );
        assert!(RelayConfig::new("http://x", None).is_err());
    }

    #[test]
    fn keys_are_private_and_never_silently_replaced() {
        let dir = temporary_directory();
        let path = dir.path().join("k.key");
        assert_eq!(
            install_key(&path, &[7; KEY_BYTES], false).unwrap(),
            KeyInstall::Created
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(load_key_file(&path).unwrap(), vec![7; KEY_BYTES]);
        assert_eq!(
            install_key(&path, &[7; KEY_BYTES], false).unwrap(),
            KeyInstall::Unchanged
        );
        assert!(install_key(&path, &[8; KEY_BYTES], false).is_err());
        assert_eq!(load_key_file(&path).unwrap(), vec![7; KEY_BYTES]);
        assert_eq!(
            install_key(&path, &[8; KEY_BYTES], true).unwrap(),
            KeyInstall::Replaced
        );
        assert_eq!(load_key_file(&path).unwrap(), vec![8; KEY_BYTES]);
    }

    #[test]
    fn private_directory_is_created_or_refused() {
        let root = temporary_directory();
        let remote = root.path().join("jwm/remote");
        ensure_private_dir(&remote).unwrap();
        assert_eq!(
            fs::metadata(&remote).unwrap().permissions().mode() & 0o777,
            0o700
        );
        ensure_private_dir(&remote).unwrap();
        let alias = root.path().join("link");
        std::os::unix::fs::symlink(&remote, &alias).unwrap();
        assert!(ensure_private_dir(&alias).is_err());
        let file = root.path().join("file");
        fs::write(&file, b"").unwrap();
        assert!(ensure_private_dir(&file).is_err());
        fs::set_permissions(&remote, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_dir(&remote).is_err());
        assert_eq!(
            fs::metadata(&remote).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn simultaneous_first_shares_can_create_the_same_private_directory() {
        let root = temporary_directory();
        let path = root.path().join("phones");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    ensure_private_dir(&path).unwrap();
                });
            }
        });
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn bare_ids_use_the_default_relay() {
        let dir = temporary_directory();
        let path = dir.path().to_path_buf();
        let full: RelayRoute = "a@relay.example.org".parse().unwrap();
        assert_eq!(full.id(), "a");
        assert_eq!(
            full.resolve(|| unreachable!()).unwrap().as_str(),
            "a@relay.example.org:48221"
        );
        let bare: RelayRoute = "desk".parse().unwrap();
        let missing = bare.resolve(|| Ok(path.clone())).unwrap_err();
        assert!(missing.to_string().contains("desk@HOST"));
        save_config(dir.path(), &RelayConfig::new("203.0.113.10", None).unwrap()).unwrap();
        assert_eq!(
            bare.resolve(|| Ok(path.clone())).unwrap().as_str(),
            "desk@203.0.113.10:48221"
        );
        assert!("bad id".parse::<RelayRoute>().is_err());
        assert!("-x".parse::<RelayRoute>().is_err());

        let (key_path, key, reused) = host_key_for_invite(dir.path(), "desk").unwrap();
        assert!(!reused);
        assert_eq!(key_path, peer_key_path(dir.path(), "desk"));
        let (_, again, reused) = host_key_for_invite(dir.path(), "desk").unwrap();
        assert!(reused);
        assert_eq!(key, again);
        assert!(host_key_for_invite(dir.path(), "../x").is_err());
    }

    #[test]
    fn desktop_key_defaults_follow_role() {
        let dir = temporary_directory();
        assert_eq!(default_desktop_key(dir.path(), Role::Host, "a"), None);
        assert_eq!(default_desktop_key(dir.path(), Role::Viewer, "a"), None);
        fs::write(desktop_key_path(dir.path()), "x").unwrap();
        assert_eq!(
            default_desktop_key(dir.path(), Role::Viewer, "a"),
            Some(desktop_key_path(dir.path()))
        );
        fs::create_dir(dir.path().join(HOSTS_DIR)).unwrap();
        fs::write(peer_key_path(dir.path(), "a"), "x").unwrap();
        assert_eq!(
            default_desktop_key(dir.path(), Role::Viewer, "a"),
            Some(peer_key_path(dir.path(), "a"))
        );
        assert_eq!(
            default_desktop_key(dir.path(), Role::Host, "a"),
            Some(desktop_key_path(dir.path()))
        );
        assert_eq!(
            remote_dir(None, Some("/home/u".into())).unwrap(),
            Path::new("/home/u/.config/jwm/remote")
        );
    }
}
