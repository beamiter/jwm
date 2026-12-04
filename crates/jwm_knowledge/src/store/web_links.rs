//! Space-owned HTTP(S) references. Saving and reading these records are local operations.

use super::{Result, SpaceId, Store, StoreError};
use rusqlite::{Row, params};
use url::{Host, Url};

pub(super) const SCHEMA_V11: &str = "
CREATE TABLE IF NOT EXISTS web_links (
    space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    url TEXT NOT NULL,
    id TEXT NOT NULL UNIQUE DEFAULT (lower(hex(randomblob(16))))
        CHECK (length(id) = 32 AND id NOT GLOB '*[^0-9a-f]*'),
    description TEXT NOT NULL,
    PRIMARY KEY (space_id, url)
) STRICT, WITHOUT ROWID;";

const MAX_URL_BYTES: usize = 4096;
const MAX_DESCRIPTION_BYTES: usize = 2048;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebLink {
    pub id: String,
    url: String,
    pub description: String,
}

impl WebLink {
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Store {
    /// Keep a link in this space. Updating the same canonical URL keeps its ID.
    pub fn save_web_link(&self, space: SpaceId, input: &str, description: &str) -> Result<WebLink> {
        let url = web_url(input).ok_or(StoreError::Invalid(
            "Enter a valid HTTP or HTTPS address without credentials or control characters",
        ))?;
        if description.len() > MAX_DESCRIPTION_BYTES || description.chars().any(char::is_control) {
            return Err(StoreError::Invalid("Invalid link description"));
        }
        Ok(self.0.query_row(
            "INSERT INTO web_links(space_id, url, description) VALUES (?, ?, ?)
             ON CONFLICT(space_id, url) DO UPDATE SET description=excluded.description
             RETURNING id, url, description",
            params![space.0, url.as_str(), description.trim()],
            link,
        )?)
    }

    pub fn web_links(&self, space: SpaceId) -> Result<Vec<WebLink>> {
        let mut statement = self
            .0
            .prepare("SELECT id, url, description FROM web_links WHERE space_id=? ORDER BY url")?;
        let links = statement.query_map([space.0], link)?;
        Ok(links.collect::<rusqlite::Result<_>>()?)
    }
}

fn web_url(input: &str) -> Option<Url> {
    let input = input.trim_matches(' ');
    if input.len() > MAX_URL_BYTES
        || input.contains('\\')
        || input
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
        || input.as_bytes().windows(3).any(|bytes| {
            bytes[0] == b'%'
                && ascii_percent_byte(bytes[1], bytes[2])
                    .is_some_and(|byte| byte.is_ascii_control())
        })
    {
        return None;
    }
    let (scheme, remainder) = input.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    // URL parsers can normalize away empty userinfo or recover missing slashes.
    let authority = remainder.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let url = Url::parse(input).ok()?;
    if let Host::Domain(domain) = url.host()?
        && domain
            .strip_suffix('.')
            .unwrap_or(domain)
            .split('.')
            .any(str::is_empty)
    {
        return None;
    }
    (url.username().is_empty() && url.password().is_none() && url.as_str().len() <= MAX_URL_BYTES)
        .then_some(url)
}

fn ascii_percent_byte(high: u8, low: u8) -> Option<u8> {
    let high = char::from(high).to_digit(16)?;
    let low = char::from(low).to_digit(16)?;
    Some((high * 16 + low) as u8)
}

fn link(row: &Row<'_>) -> rusqlite::Result<WebLink> {
    let url: String = row.get(1)?;
    if web_url(&url).is_none_or(|canonical| canonical.as_str() != url) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(WebLink {
        id: row.get(0)?,
        url,
        description: row.get(2)?,
    })
}
