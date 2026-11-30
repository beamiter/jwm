//! Enrollment observations taken on the real x11rb connection, never from an X property.

use crate::backend::common_define::WindowId;
use crate::backend::error::BackendError;
use std::io::Read;
use std::os::fd::AsRawFd;
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, EventMask, MapState};
use x11rb::rust_connection::RustConnection;

fn unavailable(reason: &str) -> BackendError {
    BackendError::Message(format!("native loss guard: {reason}"))
}

pub(super) fn process_start_ticks(pid: u32) -> Result<u64, BackendError> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    stat.rsplit_once(") ")
        .and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .and_then(|field| field.parse::<u64>().ok())
        .filter(|ticks| *ticks > 0)
        .ok_or_else(|| unavailable("unavailable process identity"))
}

pub(super) fn opaque_id() -> Result<String, BackendError> {
    let mut value = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut value)?;
    Ok(value.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(super) fn server_generation(conn: &RustConnection) -> Result<String, BackendError> {
    let fd = conn.stream().as_raw_fd();
    let mut address = std::mem::MaybeUninit::<libc::sockaddr_storage>::zeroed();
    let mut length = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    if unsafe { libc::getpeername(fd, address.as_mut_ptr().cast(), &mut length) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if unsafe { address.assume_init() }.ss_family as libc::c_int != libc::AF_UNIX {
        return Err(unavailable("server connection is not local Unix"));
    }
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::zeroed();
    let expected = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let mut length = expected;
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    let pid = unsafe { credentials.assume_init() }.pid;
    if length != expected || pid <= 0 {
        return Err(unavailable("server peer credentials unavailable"));
    }
    let start = process_start_ticks(pid as u32)?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let boot = boot.trim();
    if boot.len() != 36
        || !boot
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Err(unavailable("kernel boot identity unavailable"));
    }
    Ok(format!("{boot}:{pid}:{start}"))
}

pub(super) fn supported(conn: &RustConnection) -> Result<(), BackendError> {
    let version = conn.res_query_version(1, 2)?.reply()?;
    if (version.server_major, version.server_minor) < (1, 2) {
        return Err(unavailable("XRes local client PID unavailable"));
    }
    Ok(())
}

/// Query each supplied native resource with its own request identity. XRes may
/// return the client base rather than the window XID in the response spec.
pub(super) fn unique_managed_window(
    conn: &RustConnection,
    managed: &[(WindowId, u32)],
    claimed_window: WindowId,
    claimed_pid: u32,
) -> Result<bool, BackendError> {
    if managed.is_empty() || managed.len() > 128 {
        return Ok(false);
    }
    let mut pending = Vec::with_capacity(managed.len());
    for &(window, xid) in managed {
        let spec = ClientIdSpec {
            client: xid,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        };
        pending.push((window, conn.res_query_client_ids(&[spec])?));
    }
    let mut matches = None;
    for (window, reply) in pending {
        let pid = local_owner(reply.reply()?)?;
        if pid == claimed_pid && matches.replace(window).is_some() {
            return Ok(false);
        }
    }
    Ok(matches == Some(claimed_window))
}

fn local_owner(reply: x11rb::protocol::res::QueryClientIdsReply) -> Result<u32, BackendError> {
    if let [owner] = reply.ids.as_slice()
        && owner.spec.mask == ClientIdMask::LOCAL_CLIENT_PID
        && let [pid] = owner.value.as_slice()
        && *pid > 0
    {
        return Ok(*pid);
    }
    Err(unavailable("XRes returned no exact local owner"))
}

/// Called under the short, checked server grab that fences queued lifecycle.
pub(super) fn verify_root_window(
    conn: &RustConnection,
    root: u32,
    xid: u32,
    owner: u32,
) -> Result<bool, BackendError> {
    let tree = conn.query_tree(xid)?.reply()?;
    let attrs = conn.get_window_attributes(xid)?.reply()?;
    let root_attrs = conn.get_window_attributes(root)?.reply()?;
    let spec = ClientIdSpec {
        client: xid,
        mask: ClientIdMask::LOCAL_CLIENT_PID,
    };
    Ok(xid != root
        && tree.root == root
        && tree.parent == root
        && !attrs.override_redirect
        && attrs.map_state == MapState::VIEWABLE
        && root_attrs
            .your_event_mask
            .contains(EventMask::SUBSTRUCTURE_NOTIFY)
        && local_owner(conn.res_query_client_ids(&[spec])?.reply()?)? == owner)
}

#[derive(Debug)]
pub(super) struct Watch {
    pub binding_id: String,
    pub xid: u32,
    pub window: WindowId,
    pub destruction_observed: bool,
}

impl Watch {
    pub(super) fn observe_destroy(
        &mut self,
        xid: u32,
        window: Option<WindowId>,
        native_delivery: bool,
        synthetic: bool,
    ) {
        if !synthetic && native_delivery && self.xid == xid && Some(self.window) == window {
            self.destruction_observed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_original_server_destroy_for_original_registry_generation_is_recorded() {
        let old = WindowId::from_raw(7);
        let mut watch = Watch {
            binding_id: "binding".into(),
            xid: 25,
            window: old,
            destruction_observed: false,
        };
        watch.observe_destroy(25, Some(old), true, true);
        watch.observe_destroy(25, Some(old), false, false);
        watch.observe_destroy(25, None, true, false);
        watch.observe_destroy(25, Some(WindowId::from_raw(8)), true, false);
        watch.observe_destroy(30, Some(old), true, false);
        assert!(!watch.destruction_observed);
        watch.observe_destroy(25, Some(old), true, false);
        assert!(watch.destruction_observed);
    }
}
