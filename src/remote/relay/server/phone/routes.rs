//! Only an administrator can map IDs to public listeners. Parse the complete
//! replacement off-lock and keep active registrations intact across reloads.
use super::*;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;

const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_FILE_ROUTES: usize = 256;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    phones: BTreeMap<String, SocketAddr>,
}

fn read_file(path: &Path) -> RemoteResult<Vec<(SocketAddr, String)>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err("expected a regular TOML file".into());
    }
    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err("phone routes file exceeds 64 KiB".into());
    }
    let config: File = toml::from_str(&text).map_err(|error| {
        // An operator may have provided a key file by mistake. Do not copy
        // any file contents (including TOML diagnostics) into the journal.
        let line = error.span().map_or(1, |s| {
            1 + text.as_bytes()[..s.start.min(text.len())].iter().filter(|&&b| b == b'\n').count()
        });
        format!("invalid phone routes near line {line}, expected [phones] with quoted ID = \"IP:PORT\" entries")
    })?;
    if config.phones.len() > MAX_FILE_ROUTES {
        return Err("too many phone routes (maximum 256 in the file)".into());
    }
    if config.phones.values().any(|addr| addr.port() == 0) {
        return Err("every phone route in the file needs a fixed, nonzero port".into());
    }
    Ok(config
        .phones
        .into_iter()
        .map(|(id, addr)| (addr, id))
        .collect())
}

pub(in super::super) struct Routes<'a> {
    main: Vec<SocketAddr>,
    fixed: &'a [(SocketAddr, String)],
    path: Option<&'a Path>,
    current: Mutex<Vec<Port>>,
    pub(in super::super) reload: Arc<AtomicBool>,
}

impl<'a> Routes<'a> {
    pub(in super::super) fn new(
        main: impl IntoIterator<Item = SocketAddr>,
        fixed: &'a [(SocketAddr, String)],
        path: Option<&'a Path>,
    ) -> RemoteResult<Self> {
        let routes = Self {
            main: main.into_iter().collect(),
            fixed,
            path,
            current: Mutex::default(),
            reload: Arc::default(),
        };
        routes.load()?;
        Ok(routes)
    }

    pub(in super::super) fn configured(&self) -> bool {
        self.path.is_some() || !self.fixed.is_empty()
    }

    pub(in super::super) fn len(&self) -> usize {
        self.current.lock().unwrap().len()
    }

    pub(in super::super) fn reload_if_requested(&self) {
        if !self.reload.swap(false, Ordering::AcqRel) {
            return;
        }
        if self.path.is_none() {
            eprintln!("jwm-remote: no --phone-routes-file to reload, keeping configured routes");
            return;
        }
        match self.load() {
            Ok(()) => eprintln!("jwm-remote: reloaded {} phone routes", self.len()),
            Err(error) => {
                eprintln!("jwm-remote: phone reload rejected, previous routes kept: {error}")
            }
        }
    }

    fn load(&self) -> RemoteResult<()> {
        let mut routes = self.fixed.to_vec();
        if let Some(path) = self.path {
            routes.extend(read_file(path).map_err(|error| {
                format!(
                    "cannot read --phone-routes-file {}: {error}",
                    path.display()
                )
            })?);
        }
        let mut replacement = ports(&routes)?;
        let mut current = self.current.lock().unwrap();
        for old in current.iter() {
            if let Some(same) = replacement
                .iter_mut()
                .find(|p| p.id == old.id && p.configured == old.configured)
            {
                // In particular preserve the assigned port of a CLI :0 route.
                *same = old.clone();
            } else if old.active.strong_count() > 0 {
                return Err(
                    format!("stop phone sharing on {} before changing its route", old.id).into(),
                );
            }
        }
        for (i, port) in replacement.iter().enumerate() {
            if self.main.iter().any(|&main| overlaps(main, port.address)) {
                return Err(format!(
                    "phone route {} conflicts with the relay --listen address",
                    port.id
                )
                .into());
            }
            if replacement[..i]
                .iter()
                .any(|p| overlaps(p.address, port.address))
            {
                return Err("phone route conflicts with an assigned listener".into());
            }
        }
        *current = replacement;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn is_active(&self, id: &str) -> bool {
        self.current
            .lock()
            .unwrap()
            .iter()
            .any(|port| port.id == id && port.active.strong_count() > 0)
    }

    pub(super) fn claim(&self, id: &str, tag: SessionId) -> Result<Arc<Session>, &'static [u8]> {
        // Serialize only admission and swapping. No lock during a handshake,
        // heartbeat, accept, reply or forwarding.
        let mut current = self.current.lock().unwrap();
        let index = current
            .iter()
            .position(|port| port.id == id)
            .ok_or(OFFLINE)?;
        // One strong reference per waiting or forwarding registration.
        // New claims are serialized, concurrent drops only free capacity.
        if current
            .iter()
            .map(|p| p.active.strong_count())
            .sum::<usize>()
            >= MAX_PHONE_SOCKETS
        {
            return Err(FULL);
        }
        current[index].claim(tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn file_entries_must_be_explicit_unique_and_stable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("phones.toml");
        let main = Some("0.0.0.0:48221".parse().unwrap());
        let fixed = [("0.0.0.0:8443".parse().unwrap(), "home".into())];
        let load = || Routes::new(main, &fixed, Some(&file));
        assert!(load().is_err());
        for body in [
            "",
            "[other]",
            "[phones]\ninvalid = 'localhost:8445'",
            "[phones]\n'bad id' = '0.0.0.0:8445'",
            "[phones]\nmobile = '0.0.0.0:0'",
            "[phones]\nmobile = '127.0.0.1:48221'",
            "[phones]\nmobile = '127.0.0.1:8443'",
            "[phones]\nhome = '127.0.0.1:8445'",
            "[phones]\na = '0.0.0.0:8445'\nb = '0.0.0.0:8445'",
            "[phones]\na = '127.0.0.1:8445'\nb = '[::ffff:127.0.0.1]:8445'",
            "[phones]\na = '127.0.0.1:8445'\na = '127.0.0.1:8446'",
        ] {
            fs::write(&file, body).unwrap();
            assert!(load().is_err(), "{body}");
        }
        fs::write(&file, "[phones]\n'pc.home' = '0.0.0.0:8444'").unwrap();
        assert_eq!(load().unwrap().len(), 2);
        fs::write(&file, "[phones]\n").unwrap();
        assert_eq!(load().unwrap().len(), 1);
    }

    #[test]
    fn invalid_files_never_copy_their_contents_into_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phones.toml");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let marker = "unexpected-private-information";
        fs::write(&path, format!("[phones]\n{marker}")).unwrap();
        let message = read_file(&path).unwrap_err().to_string();
        assert!(!message.contains(marker));
        assert!(message.contains("line 2"));
        fs::write(&path, "[phones]\n").unwrap();
        assert!(read_file(&link).is_err());
        assert!(read_file(dir.path()).is_err());
        fs::write(&path, " ".repeat(MAX_FILE_BYTES as usize + 1)).unwrap();
        assert!(read_file(&path).unwrap_err().to_string().contains("64 KiB"));
        let mut too_many = "[phones]\n".to_string();
        for n in 0..=MAX_FILE_ROUTES {
            too_many.push_str(&format!("pc{n} = '0.0.0.0:{}'\n", n + 8100));
        }
        fs::write(&path, too_many).unwrap();
        assert!(
            read_file(&path)
                .unwrap_err()
                .to_string()
                .contains("maximum")
        );
    }

    #[test]
    fn reload_preserves_sessions_and_rejects_changes_to_active_routes_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phones.toml");
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap();
        let body = format!("[phones]\noffice = '{addr}'\n");
        fs::write(&path, &body).unwrap();
        let fixed = [("127.0.0.1:0".parse().unwrap(), "fixed".into())];
        let routes = Routes::new(None, &fixed, Some(&path)).unwrap();
        let cli = routes.claim("fixed", [1; 16]).unwrap();
        let cli_addr = cli.listener.local_addr().unwrap();
        // Loading the configuration never opens the public port.
        drop(free);
        let occupied = routes.claim("office", [1; 16]).unwrap();
        let extra = "extra = '127.0.0.1:8045'\n";
        fs::write(&path, format!("{body}{extra}")).unwrap();
        routes.load().unwrap();
        assert_eq!(routes.len(), 3);
        assert!(Arc::ptr_eq(
            &occupied,
            &routes.claim("office", [1; 16]).unwrap()
        ));
        assert_eq!(routes.claim("office", [2; 16]).err(), Some(DUPLICATE));
        fs::write(&path, "[phones]\n").unwrap();
        assert!(routes.load().is_err());
        assert_eq!(routes.len(), 3);
        fs::write(&path, "malformed").unwrap();
        assert!(routes.load().is_err());
        assert_eq!(routes.len(), 3);
        drop(occupied);
        fs::write(&path, "[phones]\n").unwrap();
        routes.load().unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes.claim("office", [1; 16]).err(), Some(OFFLINE));
        drop(cli);
        let new_cli = routes.claim("fixed", [2; 16]).unwrap();
        assert_eq!(new_cli.listener.local_addr().unwrap(), cli_addr);
    }
}
