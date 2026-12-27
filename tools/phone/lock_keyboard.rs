//! Restricted keyboard for a single, explicitly selected browser. This worker
//! has no desktop, capture stream, invitation, service grants or XTEST injector.
//! Only JWM's existing lock screen can submit to PAM or release the lock.
use super::{
    device::{Device, Proof},
    http::Request,
    lock::LockGuard,
    session::Reply,
};
use jwm::remote::{RemoteResult, key::generate_session_key, session_env};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use x11rb::connection::Connection;
use x11rb::protocol::{
    res::{ClientIdMask, ClientIdSpec, ConnectionExt as _},
    xproto::{
        AtomEnum, ConnectionExt as _, EventMask, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyButMask,
        KeyPressEvent,
    },
};
use xkbcommon::xkb::keysyms;
use zeroize::Zeroizing;

pub(super) struct Keyboard {
    device: Device,
    guard: LockGuard,
    pid: u32,
    checked: Instant,
    ticket: Option<(Zeroizing<String>, Instant)>,
    next_input: Instant,
}

impl Keyboard {
    pub fn new(device: Device, mut guard: LockGuard) -> RemoteResult<Self> {
        guard.require_session_lock(true)?;
        let pid = guard.peer_pid()?;
        let session = session_env::discover_single()?;
        if session.pid != pid
            || std::env::var("DISPLAY")? != session.display
            || !device.trusted()
            || device.ticket().is_some()
            || device.join.is_some()
        {
            return Err("Cannot verify the locked JWM session.".into());
        }
        if std::fs::read(format!("/proc/{pid}/environ"))?
            .split(|b| *b == 0)
            .any(|s| s == b"JWM_DEBUG_KEYS=1" || s.eq_ignore_ascii_case(b"JWM_DEBUG_KEYS=true"))
        {
            return Err("Lock keyboard unavailable while key logging is enabled.".into());
        }
        let now = Instant::now();
        let keyboard = Self {
            device,
            guard,
            pid,
            checked: now,
            ticket: None,
            next_input: now,
        };
        keyboard.authorized_id()?;
        Ok(keyboard)
    }

    fn authorized_id(&self) -> RemoteResult<&str> {
        let fingerprint = self
            .device
            .access
            .as_ref()
            .filter(|a| a.control)
            .and_then(|a| a.lock_keyboard.as_deref())
            .ok_or("No lock keyboard grant")?;
        let id = fingerprint.get(..10).ok_or("Invalid browser identity")?;
        if !self
            .device
            .member(id)
            .is_some_and(|b| b.control && b.fingerprint() == fingerprint)
        {
            return Err("Lock keyboard permission changed.".into());
        }
        Ok(id)
    }

    pub fn active(&mut self) -> RemoteResult<bool> {
        if self.checked.elapsed() >= Duration::from_millis(500) {
            self.guard.require_session_lock(true)?;
            if !self.device.refresh()? {
                return Err("Phone pairing or permission changed.".into());
            }
            self.authorized_id()?;
            self.checked = Instant::now();
        }
        Ok(true)
    }

    pub fn handle(&mut self, request: Request) -> RemoteResult<Reply> {
        let now = Instant::now();
        let body = Zeroizing::new(request.body);
        match request.path.as_str() {
            "/challenge" => {
                let mut info = self.device.challenge(now);
                info["browser_codes"] = false.into();
                Ok(Reply::Json(serde_json::to_vec(&info)?))
            }
            "/pair" => {
                let Ok(proof) = serde_json::from_slice::<Proof>(&body) else {
                    return Ok(Reply::Status(401));
                };
                if proof.id() != self.authorized_id()? || !self.device.verify(proof, now)? {
                    return Ok(Reply::Status(401));
                }
                self.authorized_id()?;
                self.guard.require_session_lock(false)?;
                let token = Zeroizing::new(generate_session_key().1);
                let response = serde_json::to_vec(&serde_json::json!({
                    "lock_keyboard": token.as_str(), "remembered": self.device.name,
                }))?;
                self.ticket = Some((token, Instant::now() + Duration::from_secs(120)));
                Ok(Reply::Json(response))
            }
            "/lock-keys" => {
                let valid = self.ticket.as_ref().is_some_and(|(token, until)| {
                    now < *until
                        && request
                            .bearer
                            .as_deref()
                            .is_some_and(|s| bool::from(s.as_bytes().ct_eq(token.as_bytes())))
                });
                if !valid {
                    return Ok(Reply::Status(401));
                }
                self.ticket = None;
                if now < self.next_input {
                    return Ok(Reply::Status(429));
                }
                let Ok(bytes) = serde_json::from_slice::<Vec<u8>>(&body) else {
                    return Ok(Reply::Status(400));
                };
                let keys = Zeroizing::new(bytes);
                if !(1..=128).contains(&keys.len())
                    || !keys.iter().all(|b| matches!(b, b' '..=b'~'))
                {
                    return Ok(Reply::Status(422));
                }
                if !self.device.refresh()? {
                    return Ok(Reply::Status(403));
                }
                self.authorized_id()?;
                self.next_input = now + Duration::from_secs(5);
                if !send_keys(&mut self.guard, self.pid, &keys)? {
                    return Ok(Reply::Status(422));
                }
                // This acknowledges delivery only. A new challenge and a new
                // desktop session are required once JWM reports an unlock.
                Ok(Reply::Json(b"{}".to_vec()))
            }
            _ => Ok(Reply::Status(403)),
        }
    }
}

// Resolve and validate the whole line before touching the lock. No arbitrary
// key codes, clipboard, modifier chords, remaps or focus-directed fallback.
fn send_keys(guard: &mut LockGuard, pid: u32, keys: &[u8]) -> RemoteResult<bool> {
    let (conn, screen) = xbar_core::x11_connection::connect(None)?;
    let setup = conn.setup();
    let root = setup.roots[screen].root;
    let atom = conn
        .intern_atom(true, b"_NET_SUPPORTING_WM_CHECK")?
        .reply()?
        .atom;
    let prop = |w| -> RemoteResult<u32> {
        let reply = conn
            .get_property(false, w, atom, AtomEnum::WINDOW, 0, 1)?
            .reply()?;
        if reply.type_ != u32::from(AtomEnum::WINDOW)
            || reply.value_len != 1
            || reply.bytes_after != 0
        {
            return Err("Missing JWM window".into());
        }
        reply
            .value32()
            .and_then(|mut v| v.next())
            .ok_or_else(|| "Invalid JWM window".into())
    };
    let window = prop(root)?;
    let min = setup.min_keycode;
    let map = conn
        .get_keyboard_mapping(min, setup.max_keycode - min + 1)?
        .reply()?;
    let width = usize::from(map.keysyms_per_keycode);
    if width < 2 {
        return Ok(false);
    }
    let caps = conn
        .query_pointer(root)?
        .reply()?
        .mask
        .contains(KeyButMask::LOCK);
    let mut batch = Zeroizing::new(Vec::<(u8, bool)>::with_capacity(keys.len() + 2));
    for sym in std::iter::once(keysyms::KEY_Escape)
        .chain(keys.iter().copied().map(u32::from))
        .chain([keysyms::KEY_Return])
    {
        let rows = || map.keysyms.chunks_exact(width).enumerate();
        let Some((index, row)) = rows()
            .find(|(_, r)| r[0] == sym)
            .or_else(|| rows().find(|(_, r)| r[1] == sym))
        else {
            return Ok(false);
        };
        let letter = (keysyms::KEY_a..=keysyms::KEY_z).contains(&row[0]);
        batch.push((
            min + u8::try_from(index)?,
            (row[0] != sym) ^ (caps && letter),
        ));
    }

    guard.require_session_lock(false)?;
    // Fence owner verification and delivery against XID reuse. The connection
    // is private to this call and drops on any error. Never wait for IPC, PAM
    // or the network while holding the X server.
    conn.grab_server()?.check()?;
    if window == root || window <= 1 || prop(root)? != window || prop(window)? != window {
        return Err("JWM window changed".into());
    }
    let spec = ClientIdSpec {
        client: window,
        mask: ClientIdMask::LOCAL_CLIENT_PID,
    };
    let owners = conn.res_query_client_ids(&[spec])?.reply()?;
    if !matches!(owners.ids.as_slice(), [owner] if owner.spec.mask == spec.mask && owner.value.as_slice() == [pid])
    {
        return Err("Cannot verify JWM window owner".into());
    }
    // Empty mask targets the creator of the verified WM window only.
    // X11R7.6 Xlib spec, Sending Events to Other Applications.
    for &(detail, shift) in batch.iter() {
        for response_type in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            let event = KeyPressEvent {
                response_type,
                detail,
                root,
                event: window,
                same_screen: true,
                state: if shift {
                    KeyButMask::SHIFT
                } else {
                    KeyButMask::default()
                },
                ..Default::default()
            };
            conn.send_event(false, window, EventMask::NO_EVENT, event)?
                .check()?;
        }
    }
    conn.ungrab_server()?.check()?;
    Ok(true)
}
