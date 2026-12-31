use gtk4::glib;
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::net::Ipv6Addr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

const INVALID: &str = "请输入有效的 SSH/SFTP 或 Docker 目录地址。";
const LIMIT: usize = crate::native_path::ADDRESS_URI_LIMIT;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum RemoteLocation {
    Sftp { server: String, path: PathBuf },
    Docker(DockerLocation),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct DockerLocation {
    pub(super) context: Option<String>,
    pub(super) container: String,
    pub(super) path: PathBuf,
}

impl DockerLocation {
    fn authority(&self) -> Cow<'_, str> {
        match &self.context {
            Some(context) => Cow::Owned(format!("{context}@{}", self.container)),
            None => Cow::Borrowed(&self.container),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RemoteEntryKind {
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RemoteEntry {
    pub(super) name: OsString,
    pub(super) kind: RemoteEntryKind,
    pub(super) size: Option<u64>,
    pub(super) modified: Option<SystemTime>,
}

const MAX_VISITS: usize = 128;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RemoteTab {
    visits: Vec<RemoteLocation>,
    index: usize,
}

impl RemoteTab {
    pub(super) fn new(location: RemoteLocation) -> Self {
        Self {
            visits: vec![location],
            index: 0,
        }
    }

    pub(super) fn location(&self) -> &RemoteLocation {
        &self.visits[self.index]
    }

    pub(super) fn history(&self, back: bool) -> Option<(usize, RemoteLocation)> {
        let index = if back {
            self.index.checked_sub(1)?
        } else {
            self.index + 1
        };
        Some((index, self.visits.get(index)?.clone()))
    }

    pub(super) fn visits(&self) -> impl Iterator<Item = (usize, &RemoteLocation, bool)> {
        self.visits
            .iter()
            .enumerate()
            .map(|(index, location)| (index, location, index == self.index))
    }

    pub(super) fn history_target(&self, index: usize) -> Option<RemoteLocation> {
        self.visits
            .get(index)
            .filter(|_| index != self.index)
            .cloned()
    }

    pub(super) fn accept(&mut self, location: RemoteLocation, history: Option<usize>) {
        if let Some(index) = history {
            debug_assert_eq!(self.visits.get(index), Some(&location));
            self.index = index;
        } else if self.location() != &location {
            self.visits.truncate(self.index + 1);
            if self.visits.len() == MAX_VISITS {
                self.visits.remove(0);
            }
            self.index = self.visits.len();
            self.visits.push(location);
        }
    }
}

impl RemoteLocation {
    /// Return None for ordinary paths and the existing local file URI route.
    pub(super) fn parse(input: &str) -> Option<Result<Self, &'static str>> {
        let (scheme, rest) = input.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("ssh")
            && !scheme.eq_ignore_ascii_case("sftp")
            && !scheme.eq_ignore_ascii_case("docker")
        {
            return None;
        }
        Some(Self::parse_parts(scheme, rest, input.len()))
    }

    fn parse_parts(scheme: &str, rest: &str, len: usize) -> Result<Self, &'static str> {
        if len > LIMIT || rest.contains(['?', '#']) || rest.chars().any(char::is_control) {
            return Err(INVALID);
        }
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let mut native = PathBuf::from("/");
        for component in path.split('/').filter(|part| !part.is_empty()) {
            let name = glib::Uri::unescape_bytes(component, Some("/")).map_err(|_| INVALID)?;
            let name = OsStr::from_bytes(&name);
            if !valid_component(name) {
                return Err(INVALID);
            }
            native.push(name);
        }
        let location = if scheme.eq_ignore_ascii_case("docker") {
            let (context, container) = match authority.split_once('@') {
                Some((context, container)) if valid_docker_context(context) => {
                    (Some(context.into()), container)
                }
                Some(_) => return Err(INVALID),
                None => (None, authority),
            };
            if !valid_container(container) {
                return Err(INVALID);
            }
            Self::Docker(DockerLocation {
                context,
                container: container.into(),
                path: native,
            })
        } else {
            Self::Sftp {
                server: ssh_server(authority).ok_or(INVALID)?,
                path: native,
            }
        };
        (location.uri().len() <= LIMIT)
            .then_some(location)
            .ok_or(INVALID)
    }

    pub(super) fn uri(&self) -> String {
        let mut uri = match self {
            Self::Sftp { server, .. } => format!("sftp://{server}"),
            Self::Docker(location) => format!("docker://{}", location.authority()),
        };
        for &byte in self.path().as_os_str().as_bytes() {
            if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
                uri.push(char::from(byte));
            } else {
                use std::fmt::Write;
                let _ = write!(uri, "%{byte:02X}");
            }
        }
        uri
    }

    pub(super) fn label(&self) -> String {
        let endpoint = match self {
            Self::Sftp { server, .. } => {
                crate::profile_route::label(self).map_or(Cow::Borrowed(server.as_str()), Cow::Owned)
            }
            Self::Docker(location) => location.authority(),
        };
        match self.path().file_name() {
            Some(name) => format!("{} · {endpoint}", jwm_file_core::display_native_name(name)),
            None => endpoint.into_owned(),
        }
    }

    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Sftp { path, .. } => path,
            Self::Docker(location) => &location.path,
        }
    }

    fn with_path(&self, path: PathBuf) -> Self {
        match self {
            Self::Sftp { server, .. } => Self::Sftp {
                server: server.clone(),
                path,
            },
            Self::Docker(location) => Self::Docker(DockerLocation {
                context: location.context.clone(),
                container: location.container.clone(),
                path,
            }),
        }
    }

    pub(super) fn parent(&self) -> Option<Self> {
        Some(self.with_path(self.path().parent()?.into()))
    }

    pub(super) fn child(&self, name: &OsStr) -> Option<Self> {
        if !valid_component(name) {
            return None;
        }
        let child = self.with_path(self.path().join(name));
        (child.uri().len() <= LIMIT).then_some(child)
    }

    pub(super) fn resolve_path(&self, input: &str) -> Result<Self, &'static str> {
        let mut path = self.path().to_path_buf();
        for component in Path::new(input).components() {
            match component {
                Component::RootDir => path = PathBuf::from("/"),
                Component::CurDir => (),
                Component::ParentDir => {
                    path.pop();
                }
                Component::Normal(name) if valid_component(name) => path.push(name),
                _ => return Err(INVALID),
            }
        }
        let next = self.with_path(path);
        (next.uri().len() <= LIMIT).then_some(next).ok_or(INVALID)
    }
}

pub(super) fn valid_container(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

pub(super) fn valid_docker_context(name: &str) -> bool {
    // Docker context names allow '+' in addition to the container-name grammar.
    name.len() >= 2
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
}

fn valid_component(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    !matches!(bytes, b"" | b"." | b"..") && !bytes.contains(&0) && !bytes.contains(&b'/')
}

fn ssh_server(authority: &str) -> Option<String> {
    let (user, host_port) = match authority.split_once('@') {
        Some((user, host)) => {
            let user = glib::Uri::unescape_bytes(user, None).ok()?;
            let user = std::str::from_utf8(&user).ok()?;
            if user.is_empty()
                || user.starts_with('-')
                || !user
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-@".contains(&b))
            {
                return None;
            }
            (
                format!("{}@", glib::uri_escape_string(user, None::<&str>, false)),
                host,
            )
        }
        None => (String::new(), authority),
    };
    let (host, suffix) = if let Some(host_port) = host_port.strip_prefix('[') {
        let (ip, suffix) = host_port.split_once(']')?;
        let ip = ip.parse::<Ipv6Addr>().ok()?;
        (format!("[{ip}]"), suffix)
    } else {
        let (host, suffix) = host_port.split_at(host_port.find(':').unwrap_or(host_port.len()));
        let host = glib::hostname_to_ascii(host)?;
        if !valid_container(host.as_str()) {
            return None;
        }
        (host.to_string(), suffix)
    };
    let port = if suffix.is_empty() {
        String::new()
    } else {
        let port = suffix.strip_prefix(':')?;
        if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let port = port.parse::<std::num::NonZeroU16>().ok()?;
        format!(":{port}")
    };
    Some(format!("{user}{host}{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(input: &str) -> RemoteLocation {
        RemoteLocation::parse(input).unwrap().unwrap()
    }

    #[test]
    fn remote_addresses_round_trip_byte_exact_paths() {
        let parent = location("ssh://alice@[::1]:2222/work tree");
        let child = parent.child(OsStr::from_bytes(b"-raw%\x80\n")).unwrap();
        assert_eq!(
            child.uri(),
            "sftp://alice@[::1]:2222/work%20tree/-raw%25%80%0A"
        );
        assert_eq!(location(&child.uri()), child);
        assert_eq!(child.parent(), Some(parent));
        let root = location("docker://dev");
        assert_eq!(root.uri(), "docker://dev/");
        assert!(root.parent().is_none());
        assert_eq!(
            root.resolve_path("/test/a%20b").unwrap().uri(),
            "docker://dev/test/a%2520b"
        );
    }

    #[test]
    fn docker_context_stays_with_the_container_through_navigation() {
        let root = location("docker://Stage+east@build-agent");
        assert_eq!(root.uri(), "docker://Stage+east@build-agent/");
        assert_eq!(root.label(), "Stage+east@build-agent");
        assert_ne!(root, location("docker://build-agent/"));
        assert_ne!(root, location("docker://stage+east@build-agent/"));
        let child = root.child(OsStr::from_bytes(b"output %\xff")).unwrap();
        assert_eq!(
            child.uri(),
            "docker://Stage+east@build-agent/output%20%25%FF"
        );
        assert_eq!(location(&child.uri()), child);
        assert_eq!(child.parent(), Some(root));
        assert_eq!(
            child.resolve_path("../other").unwrap().uri(),
            "docker://Stage+east@build-agent/other"
        );
        assert_eq!(
            location("docker://default@build-agent/").uri(),
            "docker://default@build-agent/"
        );
    }

    #[test]
    fn only_supported_remote_authorities_and_components_are_accepted() {
        for bad in [
            "docker://-invalid/",
            "docker://name:1/",
            "docker://name/a%2fb",
            "docker://@dev/",
            "docker://-H@dev/",
            "docker://x@dev/",
            "docker://stage%2Beast@dev/",
            "docker://stage:secret@dev/",
            "docker://stage east@dev/",
            "docker://stage@east@dev/",
            "docker://stage@/",
            "docker://stage@dev+invalid/",
            "sftp:///",
            "sftp://alice:password@host/",
            "ssh://alice%3apass@host/",
            "sftp://-oProxyCommand/",
            "ssh://host:0/",
            "ssh://host:99999/",
            "ssh://host/path?query",
            "ssh://host/path#fragment",
            "ssh://host/%ff%00",
            "ssh://host/%2e%2e",
            "docker://name/%zz",
        ] {
            assert!(RemoteLocation::parse(bad).unwrap().is_err(), "{bad}");
        }
        assert!(RemoteLocation::parse("file:///tmp/test").is_none());
        assert!(RemoteLocation::parse("/tmp/ssh://host").is_none());
    }

    #[test]
    fn remote_history_moves_on_accept_and_retains_forward_on_refresh() {
        let root = location("docker://dev/");
        let child = root.child(OsStr::new("child")).unwrap();
        let other = root.child(OsStr::new("other")).unwrap();
        let mut tab = RemoteTab::new(root.clone());
        tab.accept(child.clone(), None);
        let (index, target) = tab.history(true).unwrap();
        assert_eq!(tab.location(), &child);
        tab.accept(target, Some(index));
        tab.accept(root.clone(), None);
        assert_eq!(tab.history_target(1), Some(child));
        tab.accept(other.clone(), None);
        assert_eq!(tab.location(), &other);
        assert!(tab.history(false).is_none());
    }
}
