//! Shared explicit SSH pairing and authentication contract.
use super::ReplicaIdentity;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf},
    process::Command,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pair {
    pub local_root: PathBuf,
    pub local_identity: String,
    pub peer_identity: String,
    pub peer_host: String,
    pub peer_user: String,
    pub peer_port: u16,
    pub peer_root: String,
    pub peer_helper: String,
    pub known_hosts: PathBuf,
    pub identity_file: PathBuf,
    #[serde(default)]
    pub peer_body_read: Option<PeerBodyRead>,
}

/// Presence is an explicit operator opt-in for the fixed v4 root.
/// Ordinary previews continue negotiating v3 even when this is present.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerBodyRead {
    pub device: u64,
    pub inode: u64,
}

pub fn identity(hex: &str) -> Result<ReplicaIdentity, &'static str> {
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

pub fn absolute_member(path: &Path) -> bool {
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
    if !absolute_member(Path::new(path)) || path.len() > 4096 || path.chars().any(char::is_control)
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

pub fn ssh_command(pair: &Pair, body_read: bool) -> Result<Command, &'static str> {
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

pub fn parse_pair(path: &Path, expected_sha: Option<&str>) -> Result<Pair, &'static str> {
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
    parse_pair_bytes(&data)
}

pub(super) fn parse_pair_bytes(data: &[u8]) -> Result<Pair, &'static str> {
    if data.len() > 16384 {
        return Err("Pair configuration exceeds 16 KiB");
    }
    serde_json::from_slice(data).map_err(|_| "Invalid pair configuration")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notes_sync::verify_identity_pair;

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
