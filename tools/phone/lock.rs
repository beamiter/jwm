//! Observe JWM's own X11 lock card. The compositor's get_session_lock query
//! covers Wayland and cannot tell us that the built-in X11 lock is showing.
use jwm::ipc_server::{IpcServer, validated_socket_path};
use jwm::remote::RemoteResult;
use jwm_ipc_transport::{connect, read_frame_until, verify_same_user, write_all_with_timeout};
use serde_json::Value;
use std::io::{self, BufReader};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

// With DPMS off the X11 compositor may service IPC once a second.
// Wait for an actual reply even then. Never reuse an earlier lock state.
const TIMEOUT: Duration = Duration::from_millis(1500);
// The idle worker has no screen, audio or input to deliver. Let a sleeping
// desktop miss a second compositor tick without tearing down the relay.
// Pairing and session work still perform their own short, fresh checks.
const STANDBY_TIMEOUT: Duration = Duration::from_secs(3);
const QUERY: &[u8] = b"{\"query\":\"get_system_ui\"}\n";
const GESTURES: &[u8] = b"{\"query\":\"get_gesture\"}\n";

pub(crate) struct LockGuard {
    reader: Option<BufReader<UnixStream>>,
}

impl LockGuard {
    // A standalone X server may share the same user's IPC directory with
    // another display. Never direct its phone input to that desktop.
    pub(super) fn supports_shortcuts(&self) -> bool {
        self.reader.is_some()
            && jwm::remote::session_env::discover_single().is_ok_and(|session| {
                std::env::var("DISPLAY").is_ok_and(|d| d == session.display)
                    && jwm::remote::session_env::jwm_desktop(None)
            })
    }

    // Use the very same authenticated peer as the lock check. Transport or
    // framing failures end the share. A declined command is not retried.
    pub(super) fn shortcut(&mut self, shortcut: &super::shortcuts::Shortcut) -> RemoteResult<bool> {
        let reader = self.reader.as_mut().ok_or("JWM session unavailable")?;
        let response = exchange(reader, &shortcut.request(), Instant::now() + TIMEOUT)?;
        Ok(response["success"]
            .as_bool()
            .ok_or("Invalid JWM response")?)
    }

    // Read the live bindings from the same desktop as the shortcut channel.
    // An older WM may decline this optional query. Never guess its bindings.
    pub(super) fn swipes(&mut self) -> RemoteResult<Option<super::shortcuts::Swipes>> {
        let reader = self.reader.as_mut().ok_or("JWM session unavailable")?;
        let reply = exchange(reader, GESTURES, Instant::now() + TIMEOUT)?;
        Ok(if reply["success"] == true {
            super::shortcuts::swipes(&reply["data"])
        } else {
            None
        })
    }

    /// Unattended access needs a live lock monitor, even during login.
    pub(crate) fn require_jwm() -> RemoteResult<Self> {
        let guard = Self::detect()?;
        if guard.reader.is_none() {
            return Err("Waiting for JWM lock monitoring".into());
        }
        Ok(guard)
    }

    // A locked service gets a separate handler and never a desktop session.
    pub(super) fn for_service(allow_locked: bool) -> RemoteResult<(Self, bool)> {
        if !allow_locked {
            return Ok((Self::require_jwm()?, false));
        }
        let stream = connect(&validated_socket_path()?, STANDBY_TIMEOUT)?;
        verify_same_user(&stream)?;
        let mut guard = Self {
            reader: Some(BufReader::new(stream)),
        };
        let locked = guard.session_locked(STANDBY_TIMEOUT)?;
        Ok((guard, locked))
    }

    fn session_locked(&mut self, timeout: Duration) -> RemoteResult<bool> {
        let reader = self.reader.as_mut().ok_or("Missing JWM lock monitor")?;
        let reply = exchange(reader, QUERY, Instant::now() + timeout)?;
        if reply["success"] == true
            && reply["data"]["active"] == true
            && reply["data"]["kind"] == "lock_screen"
        {
            return Ok(true);
        }
        check_reply(&reply)?;
        Ok(false)
    }

    pub(super) fn require_session_lock(&mut self, standby: bool) -> RemoteResult<()> {
        if !self.session_locked(if standby { STANDBY_TIMEOUT } else { TIMEOUT })? {
            // systemd starts a new worker. No lock token or pending input crosses this boundary.
            return Err("JWM unlocked. Restarting in desktop mode.".into());
        }
        Ok(())
    }

    pub(super) fn peer_pid(&self) -> RemoteResult<u32> {
        use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
        let reader = self.reader.as_ref().ok_or("Missing JWM lock monitor")?;
        Ok(u32::try_from(
            getsockopt(reader.get_ref(), PeerCredentials)?.pid(),
        )?)
    }

    pub(crate) fn detect() -> RemoteResult<Self> {
        let mut guard = Self { reader: None };
        guard.check()?;
        Ok(guard)
    }

    pub(crate) fn check(&mut self) -> RemoteResult<()> {
        self.check_until(Instant::now() + TIMEOUT)
    }

    pub(super) fn check_standby(&mut self) -> RemoteResult<()> {
        if self.reader.is_none() {
            return Err("Missing automatic phone lock monitor".into());
        }
        self.check_until(Instant::now() + STANDBY_TIMEOUT)
    }

    fn check_until(&mut self, deadline: Instant) -> RemoteResult<()> {
        // Retain the same peer. A dead JWM must end sharing, never turn
        // this session into an unmonitored standalone X11 session.
        let reader = match &mut self.reader {
            Some(reader) => reader,
            slot @ None => {
                // A standalone X server can have no JWM socket. Recheck in
                // case JWM starts later, without creating a runtime directory.
                match std::fs::symlink_metadata(IpcServer::socket_path()) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => return Err(e.into()),
                    Ok(info) if !info.file_type().is_socket() => {
                        return Err("invalid JWM lock status endpoint".into());
                    }
                    Ok(_) => {}
                }
                let stream = connect(&validated_socket_path()?, TIMEOUT)?;
                verify_same_user(&stream)?;
                slot.insert(BufReader::new(stream))
            }
        };
        check_reply(&exchange(reader, QUERY, deadline)?)
    }
}

fn exchange(
    reader: &mut BufReader<UnixStream>,
    request: &[u8],
    deadline: Instant,
) -> RemoteResult<Value> {
    write_all_with_timeout(
        reader.get_mut(),
        request,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let limit = if request == GESTURES { 64 * 1024 } else { 4096 };
    let reply = read_frame_until(reader, limit, deadline)?;
    Ok(serde_json::from_slice(&reply)?)
}

fn check_reply(reply: &Value) -> RemoteResult<()> {
    let ui = &reply["data"];
    if reply["success"] == true {
        match (ui["active"].as_bool(), ui.get("kind")) {
            (_, Some(Value::String(kind)))
                if matches!(kind.as_str(), "lock_screen" | "monitor_lock") =>
            {
                return Err("JWM lock active, sharing stopped".into());
            }
            (Some(false), Some(Value::Null)) => return Ok(()),
            (Some(true), Some(Value::String(kind))) if !kind.is_empty() => return Ok(()),
            _ => {}
        }
    }
    Err("cannot verify JWM lock status".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};

    #[test]
    fn both_lock_cards_and_invalid_replies_stop_sharing() {
        for kind in ["lock_screen", "monitor_lock"] {
            assert!(
                check_reply(&json!({"success":true,"data":{"active":true,"kind":kind}})).is_err()
            );
        }
        for invalid in [
            json!({"success":false,"data":{"active":false,"kind":null}}),
            json!({"success":true,"data":{"active":false}}),
            json!({"success":true,"data":{"active":true,"kind":null}}),
            json!({"success":true,"data":{"locked":false}}),
        ] {
            assert!(check_reply(&invalid).is_err());
        }
    }

    #[test]
    fn delayed_lock_checks_require_a_fresh_unlocked_reply() {
        let (client, mut wm) = UnixStream::pair().unwrap();
        let mut guard = LockGuard {
            reader: Some(BufReader::new(client)),
        };
        let peer = std::thread::spawn(move || {
            let mut request = [0; QUERY.len()];
            wm.read_exact(&mut request).unwrap();
            assert_eq!(request, QUERY);
            std::thread::sleep(Duration::from_millis(900));
            writeln!(
                wm,
                r#"{{"success":true,"data":{{"active":false,"kind":null}}}}"#
            )
            .unwrap();
            wm.read_exact(&mut request).unwrap();
            assert_eq!(request, QUERY);
            writeln!(
                wm,
                r#"{{"success":true,"data":{{"active":true,"kind":"lock_screen"}}}}"#
            )
            .unwrap();
        });
        guard.check().unwrap();
        assert!(guard.check().is_err());
        peer.join().unwrap();
    }

    #[test]
    fn standby_tolerates_slow_jwm_and_never_grants_an_active_session() {
        let (client, mut wm) = UnixStream::pair().unwrap();
        let mut guard = LockGuard {
            reader: Some(BufReader::new(client)),
        };
        let peer = std::thread::spawn(move || {
            let mut request = [0; QUERY.len()];
            wm.read_exact(&mut request).unwrap();
            assert_eq!(request, QUERY);
            std::thread::sleep(TIMEOUT + Duration::from_millis(150));
            writeln!(
                wm,
                r#"{{"success":true,"data":{{"active":false,"kind":null}}}}"#
            )
            .unwrap();
            wm.read_exact(&mut request).unwrap();
            assert_eq!(request, QUERY);
            writeln!(
                wm,
                r#"{{"success":true,"data":{{"active":true,"kind":"monitor_lock"}}}}"#
            )
            .unwrap();
        });
        guard.check_standby().unwrap();
        assert!(guard.check().is_err());
        peer.join().unwrap();
        assert!(guard.check_standby().is_err());
        assert!(LockGuard { reader: None }.check_standby().is_err());
    }

    #[test]
    fn observing_the_same_jwm_fails_closed_when_it_exits() {
        let (client, mut wm) = UnixStream::pair().unwrap();
        let mut guard = LockGuard {
            reader: Some(BufReader::new(client)),
        };
        for kind in [None, Some("launcher")] {
            writeln!(
                wm,
                "{}",
                json!({"success":true,"data":{"active":kind.is_some(),"kind":kind}})
            )
            .unwrap();
            guard.check().unwrap();
            let mut request = [0; QUERY.len()];
            wm.read_exact(&mut request).unwrap();
            assert_eq!(request, QUERY);
        }
        drop(wm);
        assert!(guard.check().is_err());
    }
}
