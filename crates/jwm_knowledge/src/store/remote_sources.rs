//! Saved SFTP locations without authentication secrets.

use super::{Result, SpaceId, Store, StoreError};
use rusqlite::{TransactionBehavior, params};
use std::net::Ipv6Addr;

pub(super) const SCHEMA_V13: &str = "
CREATE TABLE IF NOT EXISTS remote_sources (
    space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    uri TEXT NOT NULL CHECK (length(CAST(uri AS BLOB)) BETWEEN 1 AND 4096),
    PRIMARY KEY (space_id, uri)
) STRICT, WITHOUT ROWID;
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
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM remote_sources WHERE space_id=? AND uri=?)",
            params![space.0, uri],
            |row| row.get::<_, bool>(0),
        )? && tx.query_row(
            "SELECT count(*) FROM remote_sources WHERE space_id=?",
            [space.0],
            |row| row.get::<_, i64>(0),
        )? >= 20
        {
            return Err(StoreError::Invalid(
                "A knowledge space can have up to 20 remote sources",
            ));
        }
        tx.execute(
            "INSERT INTO remote_sources(space_id,uri) VALUES (?,?) ON CONFLICT DO NOTHING",
            params![space.0, uri],
        )?;
        tx.commit()?;
        Ok(())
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
