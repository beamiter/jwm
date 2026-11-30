//! Bounded, native-byte directory completion; filesystem work stays off GTK.
use gtk4::prelude::*;
use jwm_file_core::Cancellation;
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

const LIMIT: usize = 32;

pub(super) struct Query {
    parent: PathBuf,
    prefix: OsString,
    typed_parent: String,
    uri: bool,
}

impl Query {
    pub(super) fn parent(&self) -> &Path {
        &self.parent
    }
}

pub(super) struct Matches {
    pub(super) choices: Vec<String>,
    pub(super) has_more: bool,
}

/// Parse only. In particular, resolving a symlink parent belongs to `find`.
pub(super) fn query(input: &str, base: &Path, home: &Path) -> Result<Option<Query>, &'static str> {
    if input.is_empty() {
        return Ok(None);
    }
    if input.len() > crate::native_path::ADDRESS_URI_LIMIT || input.chars().any(char::is_control) {
        return Err("路径过长或包含控制字符。");
    }
    let uri = input.starts_with("file://");
    if !uri
        && input.split_once("://").is_some_and(|(scheme, _)| {
            scheme
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic)
                && scheme
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        })
    {
        return Err("仅支持本地目录路径。");
    }
    if uri {
        // GLib accepts malformed percent text on some versions. Require every
        // escape to be complete before asking its native URI decoder.
        let bytes = input.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' {
                if i + 2 >= bytes.len()
                    || !bytes[i + 1].is_ascii_hexdigit()
                    || !bytes[i + 2].is_ascii_hexdigit()
                {
                    return Err("本地文件 URI 的百分号转义不完整。");
                }
                i += 3;
            } else {
                i += 1;
            }
        }
    }
    let expanded;
    let input = if input == "~" {
        expanded = "~/".to_owned();
        expanded.as_str()
    } else {
        input
    };
    let path = crate::native_path::resolve_location(input, base, home)
        .map_err(|_| "仅支持有效的本地文件 URI。")?;
    if !path.is_absolute() {
        return Err("需要绝对的当前目录。");
    }
    let trailing = path.as_os_str().as_bytes().ends_with(b"/");
    let (parent, prefix) = if trailing {
        (path, OsString::new())
    } else {
        let bytes = path.as_os_str().as_bytes();
        let slash = bytes
            .iter()
            .rposition(|byte| *byte == b'/')
            .ok_or("无法补全此路径。")?;
        let prefix = OsString::from_vec(bytes[slash + 1..].to_vec());
        let parent = PathBuf::from(OsString::from_vec(bytes[..=slash].to_vec()));
        (parent, prefix)
    };
    let typed_parent = if trailing {
        input.to_owned()
    } else {
        input
            .rfind('/')
            .map_or("", |slash| &input[..=slash])
            .to_owned()
    };
    Ok(Some(Query {
        parent,
        prefix,
        typed_parent,
        uri,
    }))
}

pub(super) fn find(query: Query, cancel: &Cancellation) -> Result<Matches, String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let check = || {
        cancel.check().map_err(|_| "目录补全已取消。".to_owned())?;
        if Instant::now() >= deadline {
            return Err("目录补全超时。".to_owned());
        }
        Ok(())
    };
    check()?;
    // An encoded address cannot contain "..". Resolve that route before
    // enumerating so a symlink retarget cannot redirect a raw result.
    let resolved = if query
        .parent
        .components()
        .any(|part| part == Component::ParentDir)
    {
        Some(std::fs::canonicalize(&query.parent).map_err(|_| "无法读取补全目录。".to_owned())?)
    } else {
        None
    };
    let parent = resolved.as_deref().unwrap_or(&query.parent);
    check()?;
    let entries = std::fs::read_dir(parent).map_err(|_| "无法读取补全目录。".to_owned())?;
    let prefix = query.prefix.as_bytes();
    let mut names: Vec<OsString> = Vec::with_capacity(LIMIT + 1);
    for entry in entries {
        check()?;
        let entry = entry.map_err(|_| "读取补全目录时出错。".to_owned())?;
        let name = entry.file_name();
        if !name.as_bytes().starts_with(prefix)
            || (name.as_bytes().starts_with(b".") && !prefix.starts_with(b"."))
        {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(_) => continue,
        };
        let is_directory = kind.is_dir()
            || (kind.is_symlink()
                && std::fs::metadata(entry.path()).is_ok_and(|info| info.is_dir()));
        if !is_directory {
            continue;
        }
        check()?;
        let index = names
            .binary_search_by(|existing| existing.as_bytes().cmp(name.as_bytes()))
            .unwrap_or_else(|index| index);
        if index <= LIMIT {
            names.insert(index, name);
            names.truncate(LIMIT + 1);
        }
    }
    check()?;
    let has_more = names.len() > LIMIT;
    names.truncate(LIMIT);
    let mut choices = Vec::with_capacity(names.len());
    for name in names {
        check()?;
        let safe_text = name
            .to_str()
            .filter(|name| !name.chars().any(char::is_control));
        if !query.uri
            && let Some(name) = safe_text
        {
            choices.push(format!("{}{name}/", query.typed_parent));
        } else {
            let path = parent.join(name);
            let mut text = gtk4::gio::File::for_path(path).uri().to_string();
            text.push('/');
            choices.push(text);
        }
    }
    check()?;
    Ok(Matches { choices, has_more })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jwm-path-completion-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn matches(&self, text: &str) -> Matches {
            find(
                query(text, &self.0, &self.0).unwrap().unwrap(),
                &Cancellation::default(),
            )
            .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn grammar_is_lexical_and_preserves_native_text_style() {
        let base = Path::new("/base");
        let home = Path::new("/home/test");
        assert!(query("", base, home).unwrap().is_none());
        for (text, parent, prefix, typed) in [
            ("ab", "/base/", "ab", ""),
            ("dir/a", "/base/dir/", "a", "dir/"),
            ("dir/", "/base/dir/", "", "dir/"),
            ("/dir://a", "/dir://", "a", "/dir://"),
            ("/", "/", "", "/"),
            ("~", "/home/test/", "", "~/"),
            ("~/a%20", "/home/test/", "a%20", "~/"),
            (".", "/base/", ".", ""),
        ] {
            let parsed = query(text, base, home).unwrap().unwrap();
            assert_eq!(parsed.parent, Path::new(parent), "{text}");
            assert_eq!(parsed.prefix, OsStr::new(prefix), "{text}");
            assert_eq!(parsed.typed_parent, typed, "{text}");
        }
        for text in [
            "https://example/a",
            "file://remote/a",
            "file:///a?b",
            "file:///a#b",
            "file:///a/../b",
            "file:///a%",
            "file:///a%8",
            "file:///a%zz",
            "file:///a%00",
            "a\nb",
        ] {
            assert!(query(text, base, home).is_err(), "{text:?}");
        }
        let raw = query("file://localhost/base/raw%80", base, home)
            .unwrap()
            .unwrap();
        assert!(raw.uri);
        assert_eq!(raw.prefix.as_bytes(), b"raw\x80");
        assert!(query(&"a".repeat(16 * 1024 + 1), base, home).is_err());
    }

    #[test]
    fn candidates_are_directory_only_hidden_opt_in_and_sorted_bounded() {
        let fixture = Fixture::new();
        for index in (0..40).rev() {
            std::fs::create_dir(fixture.0.join(format!("match-{index:02}"))).unwrap();
        }
        std::fs::write(fixture.0.join("match-00-file"), b"file").unwrap();
        std::fs::create_dir(fixture.0.join(".hidden")).unwrap();
        std::os::unix::fs::symlink("match-00", fixture.0.join("link-dir")).unwrap();
        std::os::unix::fs::symlink("missing", fixture.0.join("link-dangling")).unwrap();
        let matches = fixture.matches("match-");
        assert!(matches.has_more);
        assert_eq!(matches.choices.len(), LIMIT);
        assert_eq!(matches.choices.first().unwrap(), "match-00/");
        assert_eq!(matches.choices.last().unwrap(), "match-31/");
        assert_eq!(fixture.matches("link-").choices, ["link-dir/"]);
        assert_eq!(fixture.matches(".").choices, [".hidden/"]);
        assert!(
            !fixture
                .matches("./")
                .choices
                .iter()
                .any(|choice| choice.contains(".hidden"))
        );
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(
            find(
                query("match-", &fixture.0, &fixture.0).unwrap().unwrap(),
                &cancel
            )
            .is_err()
        );
    }

    #[test]
    fn raw_uri_fallback_preserves_symlink_parent_traversal() {
        let fixture = Fixture::new();
        let real = fixture.0.join("real");
        std::fs::create_dir_all(real.join("nested")).unwrap();
        std::os::unix::fs::symlink("real/nested", fixture.0.join("alias")).unwrap();
        let raw = real.join(OsStr::from_bytes(b"raw-\x80"));
        std::fs::create_dir(&raw).unwrap();
        std::fs::create_dir(real.join("raw-plain%20")).unwrap();
        let matches = fixture.matches("alias/../raw-");
        assert_eq!(matches.choices.len(), 2);
        assert_eq!(matches.choices[0], "alias/../raw-plain%20/");
        assert_eq!(
            crate::native_path::resolve_location(&matches.choices[1], &fixture.0, &fixture.0)
                .unwrap(),
            raw
        );
        let uri = gtk4::gio::File::for_path(&real).uri().to_string() + "/raw-";
        let matches = fixture.matches(&uri);
        assert!(
            matches
                .choices
                .iter()
                .all(|choice| choice.starts_with("file://"))
        );
        assert!(matches.choices[0].contains("%2520"));
        let alias = fixture.0.join("alias");
        std::fs::create_dir(alias.join("through-link")).unwrap();
        let alias_uri = gtk4::gio::File::for_path(&alias).uri().to_string();
        let matches = fixture.matches(&format!("{alias_uri}/through"));
        assert_eq!(matches.choices, [format!("{alias_uri}/through-link/")]);
        let control = real.join("line\nbreak");
        std::fs::create_dir(&control).unwrap();
        let matches = fixture.matches("alias/../line");
        assert_eq!(matches.choices.len(), 1);
        assert!(matches.choices[0].starts_with("file://"));
        assert!(!matches.choices[0].contains('\n'));
        assert_eq!(
            crate::native_path::resolve_location(&matches.choices[0], &fixture.0, &fixture.0)
                .unwrap(),
            control
        );
    }
}
