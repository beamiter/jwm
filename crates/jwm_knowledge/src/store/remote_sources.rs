//! Saved SFTP locations without authentication secrets.

use super::{Result, SpaceId, Store, StoreError, ensure_source_slot};
use crate::ssh_profile::Profile;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::net::Ipv6Addr;

pub(super) const SCHEMA_V13: &str = "
CREATE TABLE IF NOT EXISTS remote_sources (
    space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    uri TEXT NOT NULL CHECK (length(CAST(uri AS BLOB)) BETWEEN 1 AND 4096),
    PRIMARY KEY (space_id, uri)
) STRICT, WITHOUT ROWID;
";

pub(super) const SCHEMA_V16: &str = "
CREATE TABLE IF NOT EXISTS remote_ssh_profiles (
    space_id INTEGER NOT NULL,
    uri TEXT NOT NULL,
    alias TEXT NOT NULL CHECK(length(alias) BETWEEN 1 AND 80),
    profile TEXT NOT NULL CHECK(length(CAST(profile AS BLOB)) BETWEEN 1 AND 32768),
    PRIMARY KEY (space_id, uri),
    FOREIGN KEY (space_id, uri) REFERENCES remote_sources(space_id, uri) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS remote_ssh_profiles_alias ON remote_ssh_profiles(alias);
";

impl Store {
    pub fn remote_sources(&self, space: SpaceId) -> Result<Vec<String>> {
        let mut query = self
            .0
            .prepare("SELECT uri FROM remote_sources WHERE space_id=? ORDER BY uri")?;
        Ok(query
            .query_map([space.0], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_remote_source(&mut self, space: SpaceId, uri: &str) -> Result<()> {
        validate(uri)?;
        let server = uri
            .trim_start_matches("sftp://")
            .split('/')
            .next()
            .unwrap_or_default();
        let host = server.rsplit_once('@').map_or(server, |(_, host)| host);
        if Profile::is_alias(
            &host
                .split(':')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase(),
        ) {
            return Err(StoreError::Invalid(
                "An SSH command source requires its saved profile",
            ));
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        insert_source(&tx, space, uri)?;
        tx.commit()?;
        Ok(())
    }

    /// Save a command and its directory grant together. Authentication secrets
    /// never belong to either record.
    pub fn add_ssh_profile(&mut self, space: SpaceId, profile: &Profile) -> Result<String> {
        let uri = profile.root_uri();
        validate(&uri)?;
        let alias = profile.alias();
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        insert_source(&tx, space, &uri)?;
        tx.execute(
            "INSERT INTO remote_ssh_profiles(space_id,uri,alias,profile) VALUES (?,?,?,?)
             ON CONFLICT (space_id,uri) DO UPDATE SET alias=excluded.alias,profile=excluded.profile",
            params![space.0, uri, alias, profile.to_json()],
        )?;
        tx.commit()?;
        Ok(uri)
    }

    pub fn ssh_profiles(&self, space: SpaceId) -> Result<Vec<(String, Profile)>> {
        let mut query = self.0.prepare(
            "SELECT uri, alias, profile FROM remote_ssh_profiles WHERE space_id=? ORDER BY uri",
        )?;
        let rows = query.query_map([space.0], encoded_profile)?;
        rows.map(|record| decoded_profile(record?)).collect()
    }

    /// Resolve an opaque endpoint only while at least one source grant exists.
    pub fn ssh_profile(&self, alias: &str) -> Result<Option<Profile>> {
        if !Profile::is_alias(alias) {
            return Ok(None);
        }
        self.0
            .query_row(
                "SELECT uri, alias, profile FROM remote_ssh_profiles WHERE alias=? LIMIT 1",
                [alias],
                encoded_profile,
            )
            .optional()?
            .map(|record| decoded_profile(record).map(|(_, profile)| profile))
            .transpose()
    }

    pub fn remove_remote_source(&self, space: SpaceId, uri: &str) -> Result<()> {
        validate(uri)?;
        self.0.execute(
            "DELETE FROM remote_sources WHERE space_id=? AND uri=?",
            params![space.0, uri],
        )?;
        Ok(())
    }
}

fn insert_source(db: &Connection, space: SpaceId, uri: &str) -> Result<()> {
    let already_granted = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM remote_sources WHERE space_id=? AND uri=?)",
        params![space.0, uri],
        |row| row.get::<_, bool>(0),
    )?;
    ensure_source_slot(db, space, already_granted)?;
    db.execute(
        "INSERT INTO remote_sources(space_id,uri) VALUES (?,?) ON CONFLICT DO NOTHING",
        params![space.0, uri],
    )?;
    Ok(())
}

fn encoded_profile(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn decoded_profile((uri, alias, value): (String, String, String)) -> Result<(String, Profile)> {
    let profile = Profile::from_json(&value)
        .map_err(|_| StoreError::Invalid("Invalid saved SSH connection profile"))?;
    if profile.alias() != alias || profile.root_uri() != uri {
        return Err(StoreError::Invalid(
            "Saved SSH connection profile identity changed",
        ));
    }
    Ok((uri, profile))
}

pub(super) fn validate(uri: &str) -> Result<()> {
    valid_uri(uri).ok_or(StoreError::Invalid(
        "Use a normalized SFTP address without credentials or control characters",
    ))
}

fn valid_uri(uri: &str) -> Option<()> {
    if uri.len() > 4096
        || uri.chars().any(|c| c.is_whitespace() || c.is_control())
        || uri.contains(['?', '#', '\\'])
    {
        return None;
    }
    let rest = uri.strip_prefix("sftp://")?;
    let slash = rest.find('/')?;
    let (authority, path) = rest.split_at(slash);
    let host_port = if let Some((user, host)) = authority.split_once('@') {
        let encoded_user = user;
        let user = unescape(user)?;
        if user.is_empty()
            || user[0] == b'-'
            || !user
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-@".contains(byte))
        {
            return None;
        }
        let normalized_user = user
            .iter()
            .map(|byte| {
                if *byte == b'@' {
                    "%40".to_owned()
                } else {
                    char::from(*byte).to_string()
                }
            })
            .collect::<String>();
        if normalized_user != encoded_user {
            return None;
        }
        host
    } else {
        authority
    };
    let port = if let Some(ipv6) = host_port.strip_prefix('[') {
        let (host, suffix) = ipv6.split_once(']')?;
        host.parse::<Ipv6Addr>().ok()?;
        suffix
    } else {
        let (host, suffix) = host_port.split_at(host_port.find(':').unwrap_or(host_port.len()));
        if host.is_empty()
            || !host.as_bytes()[0].is_ascii_alphanumeric()
            || !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return None;
        }
        suffix
    };
    if !port.is_empty() {
        let encoded = port.strip_prefix(':')?;
        let number = encoded.parse::<std::num::NonZeroU16>().ok()?;
        if number.to_string() != encoded {
            return None;
        }
    }
    if path != "/" {
        for component in path.strip_prefix('/')?.split('/') {
            let decoded = unescape(component)?;
            if decoded.is_empty()
                || decoded == b"."
                || decoded == b".."
                || decoded
                    .iter()
                    .any(|byte| byte.is_ascii_control() || *byte == b'/')
            {
                return None;
            }
            let mut normalized = String::new();
            for byte in decoded {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    normalized.push(char::from(byte));
                } else {
                    use std::fmt::Write;
                    write!(normalized, "%{byte:02X}").ok()?;
                }
            }
            if normalized != component {
                return None;
            }
        }
    }
    Some(())
}

fn unescape(value: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut input = value.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = char::from(input.next()?).to_digit(16)?;
            let low = char::from(input.next()?).to_digit(16)?;
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn command_sources_migrate_and_keep_each_connection_scoped_to_its_grants() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-command-sources-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&directory).unwrap();
        let primary = store.create_space("Primary").unwrap();
        let other = store.create_space("Other").unwrap();
        let plain = "sftp://host.example/shared";
        store.add_remote_source(primary, plain).unwrap();
        store
            .0
            .execute_batch("DROP TABLE remote_ssh_profiles; PRAGMA user_version=15")
            .unwrap();
        drop(store);

        let mut store = Store::at(&directory).unwrap();
        let first = Profile::parse(
            "ssh -p 2222 -i ~/.ssh/one -J gate user@host.example",
            "/shared/中文",
        )
        .unwrap();
        let second = Profile::parse(
            "ssh -p 2222 -i ~/.ssh/two -J gate user@host.example",
            "/shared/中文",
        )
        .unwrap();
        let first_uri = store.add_ssh_profile(primary, &first).unwrap();
        assert_ne!(first_uri, second.root_uri());
        assert!(store.add_remote_source(other, &first_uri).is_err());
        store.add_ssh_profile(other, &first).unwrap();
        assert_eq!(
            store.ssh_profiles(primary).unwrap(),
            vec![(first_uri.clone(), first.clone())]
        );
        assert!(
            store
                .remote_sources(primary)
                .unwrap()
                .contains(&plain.into())
        );
        assert_eq!(
            store.ssh_profile(&first.alias()).unwrap(),
            Some(first.clone())
        );
        assert!(store.ssh_profile(&second.alias()).unwrap().is_none());
        store.remove_remote_source(primary, &first_uri).unwrap();
        assert_eq!(
            store.ssh_profile(&first.alias()).unwrap(),
            Some(first.clone())
        );
        store.remove_remote_source(other, &first_uri).unwrap();
        assert!(store.ssh_profile(&first.alias()).unwrap().is_none());
        drop(store);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn local_and_ssh_roots_share_the_source_limit_without_blocking_retries() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-source-limit-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&directory).unwrap();
        let space = store.create_space("Combined source quota").unwrap();
        let first = directory.join("local");
        store.allow_root(space, &first, b"original").unwrap();
        for i in 0..19 {
            store
                .add_remote_source(space, &format!("sftp://host.example/source{i}"))
                .unwrap();
        }
        assert!(
            store
                .allow_root(space, &directory.join("extra"), b"extra")
                .is_err()
        );
        assert!(
            store
                .add_remote_source(space, "sftp://host.example/extra")
                .is_err()
        );
        store.allow_root(space, &first, b"replaced").unwrap();
        store
            .add_remote_source(space, "sftp://host.example/source0")
            .unwrap();
        store
            .remove_remote_source(space, "sftp://host.example/source0")
            .unwrap();
        store
            .allow_root(space, &directory.join("extra"), b"extra")
            .unwrap();
        assert_eq!(store.roots(space).unwrap().len(), 2);
        assert_eq!(store.remote_sources(space).unwrap().len(), 18);
        drop(store);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn remote_sources_reopen_export_and_reject_secrets_and_unsafe_uris() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-remote-sources-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&directory).unwrap();
        let space = store.create_space("Research").unwrap();
        let uri = "sftp://ubuntu@host:2222/research/reports%20review";
        store.add_remote_source(space, uri).unwrap();
        store.add_remote_source(space, uri).unwrap();
        for bad in [
            "ssh://host/reports",
            "sftp://u:secret@host/reports",
            "sftp://u%3Asecret@host/reports",
            "sftp://host/reports?secret=x",
            "sftp://host/reports#x",
            "sftp://host/%0A",
            "sftp://host/../outside",
            "sftp://host//reports",
            "sftp://host/%2e",
            "sftp://host:00022/reports",
        ] {
            assert!(
                store.add_remote_source(space, bad).is_err(),
                "accepted {bad}"
            );
        }
        drop(store);
        let mut store = Store::at(&directory).unwrap();
        assert_eq!(store.remote_sources(space).unwrap(), vec![uri]);
        let backup = directory.join("backup");
        store
            .export_bundle(&backup, false, &jwm_file_core::Cancellation::default())
            .unwrap();
        assert!(
            fs::read_to_string(backup.join("records.jsonl"))
                .unwrap()
                .contains("remote_source")
        );
        for index in 0..19 {
            store
                .add_remote_source(space, &format!("sftp://host/project{index}"))
                .unwrap();
        }
        assert!(
            store
                .add_remote_source(space, "sftp://host/excess")
                .is_err()
        );
        store.remove_remote_source(space, uri).unwrap();
        assert_eq!(store.remote_sources(space).unwrap().len(), 19);
        drop(store);
        fs::remove_dir_all(directory).unwrap();
    }
}
