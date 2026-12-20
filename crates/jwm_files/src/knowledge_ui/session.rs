//! Atomic persistence for Knowledge workspace session state across restarts.

use jwm_knowledge::store::{CollectionId, SpaceId};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const SESSION_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct KnowledgeSession {
    #[serde(default = "schema_version")]
    pub version: u32,
    #[serde(default)]
    pub space_id: Option<i64>,
    #[serde(default)]
    pub collection_id: Option<i64>,
    #[serde(default)]
    pub show_collected: bool,
    #[serde(default)]
    pub document_id: Option<String>,
    #[serde(default)]
    pub pdf_page: Option<u32>,
    #[serde(default)]
    pub prose_scale: i8,
}

fn schema_version() -> u32 {
    SESSION_SCHEMA_VERSION
}

impl KnowledgeSession {
    pub(super) fn from_state(
        space: Option<SpaceId>,
        collection: Option<CollectionId>,
        show_collected: bool,
        document: Option<String>,
        pdf_page: Option<u32>,
        prose_scale: i8,
    ) -> Self {
        Self {
            version: SESSION_SCHEMA_VERSION,
            space_id: space.map(SpaceId::as_i64),
            collection_id: collection.map(CollectionId::as_i64),
            show_collected,
            document_id: document,
            pdf_page,
            prose_scale: prose_scale.clamp(-1, 2),
        }
    }
}

fn state_dir() -> PathBuf {
    if let Some(state_home) = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from)
        && state_home.is_absolute()
    {
        return state_home;
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && home.is_absolute()
    {
        return home.join(".local").join("state");
    }
    gtk4::glib::user_data_dir()
}

fn session_path() -> PathBuf {
    state_dir().join("jwm-files").join("knowledge-session.json")
}

pub(super) fn load() -> Option<KnowledgeSession> {
    load_from(&session_path())
}

fn load_from(path: &Path) -> Option<KnowledgeSession> {
    let raw = fs::read_to_string(path).ok()?;
    let session = serde_json::from_str::<KnowledgeSession>(&raw).ok()?;
    (session.version == SESSION_SCHEMA_VERSION).then_some(session)
}

pub(super) fn save(session: &KnowledgeSession) {
    let _ = save_to(&session_path(), session);
}

fn save_to(path: &Path, session: &KnowledgeSession) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let payload = serde_json::to_vec_pretty(session).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    file.write_all(&payload)
        .and_then(|()| file.sync_all())
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_same_state_redraw_renames_once_per_render() {
        use std::{os::unix::fs::MetadataExt, time::Instant};
        let dir = std::env::temp_dir().join(format!(
            "jwm-session-redraw-{}", jwm_knowledge::markdown::new_id().unwrap()
        ));
        let path = dir.join("knowledge-session.json");
        let checkpoint = KnowledgeSession::from_state(
            Some(SpaceId::from_raw(7)), Some(CollectionId::from_raw(3)), true,
            Some("0123456789abcdef0123456789abcdef".into()), Some(4), 1,
        );
        save_to(&path, &checkpoint).unwrap();
        let mut previous = fs::metadata(&path).unwrap().ino();
        let mut ns = Vec::new();
        for _ in 0..48 {
            let at = Instant::now();
            save_to(&path, &checkpoint).unwrap();
            ns.push(at.elapsed().as_nanos());
            let next = fs::metadata(&path).unwrap().ino();
            assert_ne!(previous, next, "each redraw made a replacement inode");
            previous = next;
            assert_eq!(load_from(&path), Some(checkpoint.clone()));
        }
        let mut values = ns.clone();
        values.sort_unstable();
        println!("JWM_KNOWLEDGE_REDRAW_SAVE rows=48 p50_ns={} p95_ns={} raw_ns={ns:?}", values[23],values[45]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn knowledge_session_persists_atomically_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "jwm-kb-session-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        let path = dir.join("knowledge-session.json");
        let expected = KnowledgeSession::from_state(
            Some(SpaceId::from_raw(7)),
            Some(CollectionId::from_raw(3)),
            true,
            Some("0123456789abcdef0123456789abcdef".into()),
            Some(4),
            1,
        );
        save_to(&path, &expected).unwrap();
        assert_eq!(load_from(&path), Some(expected));
        let _ = fs::remove_dir_all(&dir);
    }
}
