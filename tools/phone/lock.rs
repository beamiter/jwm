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

const TIMEOUT: Duration = Duration::from_millis(500);
const QUERY: &[u8] = b"{\"query\":\"get_system_ui\"}\n";

pub(crate) struct LockGuard {
    reader: Option<BufReader<UnixStream>>,
}

impl LockGuard {
    /// Unattended access needs a live lock monitor, even during login.
    pub(crate) fn require_jwm() -> RemoteResult<Self> {
        let guard = Self::detect()?;
        if guard.reader.is_none() {
            return Err("Waiting for JWM lock monitoring".into());
        }
        Ok(guard)
    }

    pub(crate) fn detect() -> RemoteResult<Self> {
        let mut guard = Self { reader: None };
        guard.check()?;
        Ok(guard)
    }

    pub(crate) fn check(&mut self) -> RemoteResult<()> {
        let deadline = Instant::now() + TIMEOUT;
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
        write_all_with_timeout(
            reader.get_mut(),
            QUERY,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        let reply = read_frame_until(reader, 4096, deadline)?;
        check_reply(&serde_json::from_slice(&reply)?)
    }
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
