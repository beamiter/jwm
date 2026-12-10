//! Portable filter snapshots with explicit source grant validation.

use super::{Location, Preferences, model};
use crate::remote_location::RemoteLocation;
use gtk4::{gio, prelude::*};
use jwm_knowledge::store::Root;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
};

#[derive(Clone)]
enum Grant {
    Local(Root),
    Sftp(String),
}

pub(in crate::knowledge_ui) struct Saved {
    pub(in crate::knowledge_ui) location: Location,
    pub(in crate::knowledge_ui) preferences: Preferences,
    scope_grant: Option<Grant>,
}

pub(in crate::knowledge_ui) fn snapshot(
    location: &Location,
    preferences: &Preferences,
    local: &[Root],
    remote: &[String],
) -> Result<Value, String> {
    let scope_grant = match &preferences.scope {
        model::Scope::Source(key) => {
            Some(find_grant(key, local, remote).ok_or("当前查询来源已移除。")?)
        }
        _ => None,
    };
    let saved = Saved {
        location: location.clone(),
        preferences: preferences.clone(),
        scope_grant,
    };
    saved.validate(local, remote)?;
    let location = match &saved.location {
        Location::Local => json!({"kind":"local"}),
        Location::All => json!({"kind":"all"}),
        Location::Sftp(uri) => json!({"kind":"sftp","uri":uri}),
    };
    let scope = match &saved.preferences.scope {
        model::Scope::All => json!({"kind":"all"}),
        model::Scope::Local => json!({"kind":"local"}),
        model::Scope::Sftp => json!({"kind":"sftp"}),
        model::Scope::Source(key) => json!({"kind":"source","key":key}),
    };
    let grant = match saved.scope_grant {
        Some(Grant::Local(root)) => {
            json!({"kind":"local","path":root.path.as_os_str().as_bytes(),"identity":root.identity})
        }
        Some(Grant::Sftp(uri)) => json!({"kind":"sftp","uri":uri}),
        None => Value::Null,
    };
    Ok(json!({
        "location":location,
        "filters":{
            "query":saved.preferences.query,"kind":saved.preferences.kind,"scope":scope,
            "sort":sort_id(saved.preferences.sort),"mark":saved.preferences.mark.id(),
            "content":saved.preferences.content,"case":saved.preferences.exact_case,"tracked":saved.preferences.tracked,
        },
        "scope_grant":grant,
    }))
}

impl Saved {
    pub(in crate::knowledge_ui) fn parse(value: &Value) -> Option<Self> {
        let location = value.get("location")?;
        let location = match location.get("kind")?.as_str()? {
            "local" => Location::Local,
            "all" => Location::All,
            "sftp" => Location::Sftp(canonical_remote(location.get("uri")?.as_str()?)?),
            _ => return None,
        };
        let filters = value.get("filters")?;
        let query = filters.get("query")?.as_str()?.to_owned();
        if query.len() > 4096 || query.contains('\0') {
            return None;
        }
        let kind = filters.get("kind")?.as_str()?.to_owned();
        if !kind.is_empty() && !model::KINDS.iter().any(|(id, _)| *id == kind) {
            return None;
        }
        let scope = filters.get("scope")?;
        let scope = match scope.get("kind")?.as_str()? {
            "all" => model::Scope::All,
            "local" => model::Scope::Local,
            "sftp" => model::Scope::Sftp,
            "source" => {
                let key = scope.get("key")?.as_str()?;
                if key.len() > 8192 {
                    return None;
                }
                model::Scope::Source(key.into())
            }
            _ => return None,
        };
        let sort = match filters.get("sort")?.as_str()? {
            "recent" => model::Sort::Recent,
            "oldest" => model::Sort::Oldest,
            "name" => model::Sort::Name,
            "size" => model::Sort::Size,
            "priority" => model::Sort::Priority,
            _ => return None,
        };
        let mark = filters.get("mark")?.as_str()?;
        if !model::MARKS.iter().any(|(id, _)| *id == mark) {
            return None;
        }
        let preferences = Preferences {
            query,
            kind,
            scope,
            sort,
            mark: model::MarkFilter::from_id(mark),
            content: filters.get("content")?.as_bool()?,
            exact_case: filters.get("case")?.as_bool()?,
            tracked: filters.get("tracked")?.as_bool()?,
        };
        let grant = value.get("scope_grant")?;
        let scope_grant = if grant.is_null() {
            None
        } else {
            Some(match grant.get("kind")?.as_str()? {
                "local" => {
                    let raw = serde_json::from_value::<Vec<u8>>(grant.get("path")?.clone()).ok()?;
                    let identity =
                        serde_json::from_value::<Vec<u8>>(grant.get("identity")?.clone()).ok()?;
                    let path = PathBuf::from(OsString::from_vec(raw));
                    if !path.is_absolute() || identity.is_empty() || identity.len() > 256 {
                        return None;
                    }
                    Grant::Local(Root { path, identity })
                }
                "sftp" => Grant::Sftp(canonical_remote(grant.get("uri")?.as_str()?)?),
                _ => return None,
            })
        };
        match (&preferences.scope, &scope_grant) {
            (model::Scope::Source(key), Some(Grant::Local(root)))
                if key == gio::File::for_path(&root.path).uri().as_str() => {}
            (model::Scope::Source(key), Some(Grant::Sftp(uri))) if key == uri => {}
            (model::Scope::Source(_), _) => return None,
            (_, None) => {}
            _ => return None,
        }
        Some(Self {
            location,
            preferences,
            scope_grant,
        })
    }

    pub(in crate::knowledge_ui) fn validate(
        &self,
        local: &[Root],
        remote: &[String],
    ) -> Result<(), String> {
        if let Location::Sftp(uri) = &self.location {
            if canonical_remote(uri).as_ref() != Some(uri) || !remote.contains(uri) {
                return Err("此视图的 SSH 来源已移除。".into());
            }
        }
        match &self.scope_grant {
            Some(Grant::Local(root)) if !local.contains(root) => {
                Err("此视图的本地查询来源已移除或改变。".into())
            }
            Some(Grant::Sftp(uri)) if !remote.contains(uri) => {
                Err("此视图的 SSH 查询来源已移除。".into())
            }
            _ => Ok(()),
        }
    }

    pub(in crate::knowledge_ui) fn validate_local_filesystem(&self) -> Result<(), String> {
        if let Some(Grant::Local(root)) = &self.scope_grant {
            if jwm_knowledge::local_source::root_identity(&root.path)
                .map_err(|error| error.to_string())?
                .key_bytes()
                .as_slice()
                != root.identity
            {
                return Err("本地查询来源的文件夹身份已改变。".into());
            }
        }
        Ok(())
    }
}

fn find_grant(key: &str, local: &[Root], remote: &[String]) -> Option<Grant> {
    if let Some(root) = local
        .iter()
        .find(|root| gio::File::for_path(&root.path).uri() == key)
    {
        return Some(Grant::Local(root.clone()));
    }
    remote
        .iter()
        .find(|uri| uri.as_str() == key)
        .and_then(|uri| canonical_remote(uri).map(Grant::Sftp))
}
fn canonical_remote(uri: &str) -> Option<String> {
    match RemoteLocation::parse(uri)?.ok()? {
        root @ RemoteLocation::Sftp { .. } if root.uri() == uri => Some(uri.into()),
        _ => None,
    }
}
fn sort_id(sort: model::Sort) -> &'static str {
    match sort {
        model::Sort::Recent => "recent",
        model::Sort::Oldest => "oldest",
        model::Sort::Name => "name",
        model::Sort::Size => "size",
        model::Sort::Priority => "priority",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn saved_unified_filters_roundtrip_and_reject_changed_grants() {
        let root = Root {
            path: PathBuf::from(OsString::from_vec(b"/tmp/raw-\xff".to_vec())),
            identity: vec![4; 33],
        };
        let uri = "sftp://alice@host.example/reports".to_owned();
        let settings = Preferences {
            query: "calibration Δ".into(),
            kind: "canvas".into(),
            scope: model::Scope::Source(gio::File::for_path(&root.path).uri().into()),
            sort: model::Sort::Priority,
            mark: model::MarkFilter::Noted,
            content: true,
            exact_case: true,
            tracked: true,
        };
        let value = snapshot(
            &Location::All,
            &settings,
            std::slice::from_ref(&root),
            std::slice::from_ref(&uri),
        )
        .unwrap();
        let saved = Saved::parse(&value).unwrap();
        assert!(saved.location == Location::All);
        assert!(saved.preferences == settings);
        assert!(
            saved
                .validate(std::slice::from_ref(&root), std::slice::from_ref(&uri))
                .is_ok()
        );
        assert!(saved.validate(&[], std::slice::from_ref(&uri)).is_err());
        assert!(
            saved
                .validate(
                    &[Root {
                        identity: vec![5; 33],
                        ..root.clone()
                    }],
                    std::slice::from_ref(&uri)
                )
                .is_err()
        );
        let remote = snapshot(
            &Location::Sftp(uri.clone()),
            &Preferences::default(),
            &[],
            std::slice::from_ref(&uri),
        )
        .unwrap();
        assert!(Saved::parse(&remote).unwrap().validate(&[], &[]).is_err());
        let mut invalid = remote.clone();
        invalid["location"]["uri"] = "sftp://alice:password@host.example/reports".into();
        assert!(Saved::parse(&invalid).is_none());
        let mut invalid = value;
        invalid["filters"]["scope"]["key"] = "file:///unrelated".into();
        assert!(Saved::parse(&invalid).is_none());
    }
}

impl super::Pane {
    pub(in crate::knowledge_ui) fn saved_preferences(&self) -> Preferences {
        Preferences {
            query: self.query.text().trim().to_owned(),
            kind: self
                .kind
                .active_id()
                .map_or_else(|| "all".into(), |kind| kind.to_string()),
            scope: match self.scope.active_id().as_deref() {
                None | Some("all") => model::Scope::All,
                Some("local") => model::Scope::Local,
                Some("sftp") => model::Scope::Sftp,
                Some(key) => model::Scope::Source(key.into()),
            },
            sort: match self.sort.active_id().as_deref() {
                Some("oldest") => model::Sort::Oldest,
                Some("name") => model::Sort::Name,
                Some("size") => model::Sort::Size,
                Some("priority") => model::Sort::Priority,
                _ => model::Sort::Recent,
            },
            mark: model::MarkFilter::from_id(self.mark.active_id().as_deref().unwrap_or("all")),
            content: self.mode.active_id().as_deref() == Some("content"),
            exact_case: self.exact_case.is_active(),
            tracked: self.tracked.is_active(),
        }
    }
}
