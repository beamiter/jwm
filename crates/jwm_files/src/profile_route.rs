//! Route opaque Knowledge locations to their separately authenticated SFTP sessions.

mod git_metadata;
mod trust;

use crate::{
    profile_sftp,
    remote_location::{RemoteEntry, RemoteEntryKind, RemoteLocation},
};
use gtk4::{self as gtk, gio, prelude::*};
use jwm_knowledge::{ssh_profile::Profile, store::Store};
use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

const MAX_SESSIONS: usize = 16;
const MAX_PASSWORDS: usize = 64;

#[derive(Clone, Eq, Hash, PartialEq)]
struct Key {
    database: (u64, u64),
    alias: String,
}

struct Password(Vec<u8>);

impl Drop for Password {
    fn drop(&mut self) {
        for byte in self.0.iter_mut() {
            // The buffer belongs to the session and may be released on any worker.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

#[derive(Default)]
struct State {
    sessions: VecDeque<(Key, profile_sftp::Client)>,
    passwords: HashMap<Key, Arc<Password>>,
    labels: VecDeque<(String, String)>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(Mutex::default)
}

fn key(alias: &str) -> Result<Key, String> {
    Ok(Key {
        database: Store::profile_witness_from_environment().map_err(|error| error.to_string())?,
        alias: alias.to_owned(),
    })
}

pub(super) fn remember_label(profile: &Profile) {
    if let Ok(mut state) = state().lock() {
        let alias = profile.alias();
        state.labels.retain(|(saved, _)| saved != &alias);
        state.labels.push_back((alias, profile.display()));
        while state.labels.len() > MAX_PASSWORDS {
            state.labels.pop_front();
        }
    }
}

pub(super) fn label(location: &RemoteLocation) -> Option<String> {
    let alias = alias(location)?;
    let state = state().lock().ok()?;
    state
        .labels
        .iter()
        .find(|(saved, _)| saved == alias)
        .map(|(_, label)| label.clone())
}

pub(super) fn set_password(alias: &str, password: &str) -> Result<(), String> {
    if !Profile::is_alias(alias) || password.len() > 4096 || password.contains(['\0', '\r', '\n']) {
        return Err("SSH 密码格式无效。".into());
    }
    let key = key(alias)?;
    let mut state = state().lock().map_err(|_| "无法更新 SSH 会话。")?;
    let previous = state.sessions.iter().position(|(value, _)| *value == key);
    let previous = previous.and_then(|index| state.sessions.remove(index));
    if password.is_empty() {
        state.passwords.remove(&key);
    } else {
        if state.passwords.len() >= MAX_PASSWORDS && !state.passwords.contains_key(&key) {
            return Err("打开的 SSH 密码会话过多。".into());
        }
        state
            .passwords
            .insert(key, Arc::new(Password(password.as_bytes().to_vec())));
    }
    drop(state);
    drop(previous);
    Ok(())
}

pub(super) fn alias(location: &RemoteLocation) -> Option<&str> {
    let RemoteLocation::Sftp { server, .. } = location else {
        return None;
    };
    let host = server.rsplit('@').next()?.split(':').next()?;
    Profile::is_alias(&host.to_ascii_lowercase()).then_some(host)
}

pub(super) fn forget_if_removed(uri: &str) -> Result<(), String> {
    let Some(Ok(location)) = RemoteLocation::parse(uri) else {
        return Ok(());
    };
    let Some(alias) = alias(&location) else {
        return Ok(());
    };
    if Store::from_environment()
        .and_then(|store| store.ssh_profile(alias))
        .map_err(|error| error.to_string())?
        .is_none()
    {
        set_password(alias, "")?;
    }
    Ok(())
}

pub(super) fn is_profile_uri(uri: &str) -> bool {
    RemoteLocation::parse(uri)
        .is_some_and(|location| location.is_ok_and(|location| alias(&location).is_some()))
}

/// Only route inspection may look above the saved root. Reads, listings, and
/// stat requests for file names stay inside the root.
#[derive(Clone, Copy)]
enum Access {
    Data,
    Ancestor,
}

fn checked(
    location: &RemoteLocation,
    access: Access,
) -> Result<Option<(Profile, PathBuf)>, String> {
    let Some(alias) = alias(location) else {
        return Ok(None);
    };
    let RemoteLocation::Sftp { server, path } = location else {
        unreachable!()
    };
    if server != alias || !Profile::is_alias(alias) {
        return Err("此知识库 SSH 地址的身份无效。".into());
    }
    let profile = Store::from_environment()
        .and_then(|store| store.ssh_profile(alias))
        .map_err(|error| error.to_string())?
        .ok_or("此 SSH 来源已移除或缺少连接配置。")?;
    remember_label(&profile);
    let root = Path::new(profile.root());
    let within_scope =
        path.starts_with(root) || (matches!(access, Access::Ancestor) && root.starts_with(path));
    if !within_scope {
        return Err("远程资料超出已授权的 SSH 来源。".into());
    }
    Ok(Some((profile, path.clone())))
}

fn connect(
    profile: &Profile,
    cancel: &gio::Cancellable,
    shared: bool,
    trust: Option<trust::Decision>,
) -> Result<profile_sftp::Client, String> {
    let key = key(&profile.alias())?;
    let password = {
        let mut state = state().lock().map_err(|_| "无法读取 SSH 会话。")?;
        if shared && let Some(index) = state.sessions.iter().position(|(value, _)| *value == key) {
            let (saved, session) = state.sessions.remove(index).expect("known session index");
            if session.is_usable() {
                state.sessions.push_back((saved, session.clone()));
                return Ok(session);
            }
        }
        state.passwords.get(&key).cloned()
    };
    let arguments = profile.argv().into_iter().map(OsString::from).collect();
    let secret = password
        .as_deref()
        .and_then(|value| std::str::from_utf8(&value.0).ok());
    let client = match trust {
        Some(trust) => profile_sftp::Client::connect_interactive(arguments, secret, cancel, trust),
        None => profile_sftp::Client::connect(arguments, secret, cancel),
    }
    .map_err(message)?;
    if cancel.is_cancelled() {
        return Err("已取消 SSH 连接。".into());
    }
    let mut state = state().lock().map_err(|_| "无法保存 SSH 会话。")?;
    let unchanged = match (password.as_ref(), state.passwords.get(&key)) {
        (None, None) => true,
        (Some(earlier), Some(current)) => Arc::ptr_eq(earlier, current),
        _ => false,
    };
    if !unchanged {
        return Err("SSH 会话密码已更新，请重新连接。".into());
    }
    if shared {
        state
            .sessions
            .retain(|(value, session)| value != &key && session.is_usable());
        state.sessions.push_back((key, client.clone()));
        while state.sessions.len() > MAX_SESSIONS {
            state.sessions.pop_front();
        }
    }
    Ok(client)
}

fn verify_directories(
    client: &profile_sftp::Client,
    path: &Path,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    if path.components().count() > 48 {
        return Err("远程目录层级超出读取限制。".into());
    }
    client.verify_ancestors(path, cancel).map_err(message)?;
    if client.lstat(path, cancel).map_err(message)?.kind != RemoteEntryKind::Directory {
        return Err("远程来源路径包含符号链接或非目录项目。".into());
    }
    Ok(())
}

/// Internal Git index-only capability for a currently saved command-profile root.
/// This does not broaden Data reads, listings, or file opens above the grant.
pub(super) async fn git_index_for_ancestor(
    root_uri: &str,
    ancestor: &Path,
    cancel: &gio::Cancellable,
) -> Result<Option<Vec<u8>>, String> {
    struct Request<'a> {
        caller: &'a gio::Cancellable,
        child: gio::Cancellable,
        handler: Option<gio::CancelledHandlerId>,
    }
    impl Drop for Request<'_> {
        fn drop(&mut self) {
            self.child.cancel();
            if let Some(handler) = self.handler.take() {
                self.caller.disconnect_cancelled(handler);
            }
        }
    }
    let child = gio::Cancellable::new();
    let linked = child.clone();
    let handler = cancel.connect_cancelled(move |_| linked.cancel());
    let _request = Request {
        caller: cancel,
        child: child.clone(),
        handler,
    };
    if cancel.is_cancelled() {
        child.cancel();
    }
    let root_uri = root_uri.to_owned();
    let ancestor = ancestor.to_path_buf();
    gtk4::glib::future_with_timeout(
        std::time::Duration::from_secs(45),
        gio::spawn_blocking(move || git_metadata::probe(&root_uri, &ancestor, &child)),
    )
    .await
    .map_err(|_| "Git 元数据检查超时。".to_owned())?
    .map_err(|_| "Git 元数据检查任务中断。".to_owned())?
}

pub(super) fn list(uri: &str, cancel: &gio::Cancellable) -> Result<Vec<RemoteEntry>, String> {
    let location = parse(uri)?;
    let (profile, path) = checked(&location, Access::Data)?.ok_or("SSH 来源无效。")?;
    let client = connect(&profile, cancel, true, None)?;
    verify_directories(&client, &path, cancel)?;
    let entries = client.list(&path, cancel).map_err(message)?;
    verify_directories(&client, &path, cancel)?;
    checked(&location, Access::Data)?;
    Ok(entries)
}

/// Stream one checked directory without retaining its entries.
pub(super) fn visit_directory(
    uri: &str,
    cancel: &gio::Cancellable,
    visitor: impl FnMut(RemoteEntry) -> bool,
) -> Result<bool, String> {
    let location = parse(uri)?;
    let (profile, path) = checked(&location, Access::Data)?.ok_or("SSH 来源无效。")?;
    let client = connect(&profile, cancel, true, None)?;
    verify_directories(&client, &path, cancel)?;
    let complete = client
        .visit_directory(&path, cancel, visitor)
        .map_err(message)?;
    verify_directories(&client, &path, cancel)?;
    checked(&location, Access::Data)?;
    Ok(complete)
}

pub(super) fn lstat(
    uri: &str,
    cancel: &gio::Cancellable,
) -> Result<Option<RemoteEntryKind>, String> {
    let (profile, path) = checked(&parse(uri)?, Access::Data)?.ok_or("SSH 来源无效。")?;
    let client = connect(&profile, cancel, true, None)?;
    match client.lstat(&path, cancel) {
        Ok(metadata) => Ok(Some(metadata.kind)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(message(error)),
    }
}

pub(super) fn verify_directory(uri: &str, cancel: &gio::Cancellable) -> Result<(), String> {
    let location = parse(uri)?;
    let (profile, path) = checked(&location, Access::Ancestor)?.ok_or("SSH 来源无效。")?;
    let client = connect(&profile, cancel, true, None)?;
    verify_directories(&client, &path, cancel)
}

pub(super) async fn confirm_connection(
    uri: &str,
    parent: &gtk::Window,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let location = parse(uri)?;
    let permit = trust::confirmation(parent, cancel);
    let cancel = cancel.clone();
    gtk::gio::spawn_blocking(move || {
        let (profile, path) = checked(&location, Access::Data)?.ok_or("SSH 来源无效。")?;
        let client = connect(&profile, &cancel, true, Some(permit))?;
        verify_directories(&client, &path, &cancel)?;
        checked(&location, Access::Data)?;
        Ok(())
    })
    .await
    .map_err(|_| "无法核对 SSH 连接。".to_owned())?
}

pub(super) struct Reader {
    location: RemoteLocation,
    client: profile_sftp::Client,
    input: profile_sftp::Reader,
    cancel: gio::Cancellable,
}

impl Reader {
    pub(super) fn open(uri: &str, cancel: &gio::Cancellable, shared: bool) -> Result<Self, String> {
        let location = parse(uri)?;
        let (profile, path) = checked(&location, Access::Data)?.ok_or("SSH 来源无效。")?;
        let parent = path.parent().ok_or("SSH 文件路径无效。")?;
        let client = connect(&profile, cancel, shared, None)?;
        verify_directories(&client, parent, cancel)?;
        let input = client.open(&path, cancel).map_err(message)?;
        let reader = Self {
            location,
            client,
            input,
            cancel: cancel.clone(),
        };
        reader.verify()?;
        Ok(reader)
    }

    pub(super) fn len(&self) -> Result<u64, String> {
        self.input.len().map_err(message)
    }

    pub(super) fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, String> {
        let bytes = self
            .input
            .read_at(offset, buffer.len().min(64 * 1024), &self.cancel)
            .map_err(message)?;
        buffer[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }

    pub(super) fn verify(&self) -> Result<(), String> {
        let (_, path) = checked(&self.location, Access::Data)?.ok_or("SSH 来源无效。")?;
        verify_directories(
            &self.client,
            path.parent().ok_or("SSH 文件路径无效。")?,
            &self.cancel,
        )?;
        self.input.verify(&self.cancel).map_err(message)
    }

    pub(super) fn close(mut self) -> Result<(), String> {
        self.input.close(&self.cancel).map_err(message)
    }
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn parse(uri: &str) -> Result<RemoteLocation, String> {
    RemoteLocation::parse(uri)
        .and_then(Result::ok)
        .ok_or_else(|| "SSH 地址无效。".to_owned())
}
