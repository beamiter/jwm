//! Run user-requested I/O on the requesting TLS worker. The X11 owner
//! validates each operation first and can revoke a running task without
//! ever waiting for its file or clipboard lock.
use super::{files, permissions::Permissions, session::Reply};
use jwm::remote::{RemoteResult, phone_desktop::PhoneClipboard};
use serde::Deserialize;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Clipboard {
    Read {},
    Write { text: String },
}

pub(super) struct Services {
    permissions: Permissions,
    revoked: AtomicBool,
    files: Mutex<files::Files>,
    clipboard: Mutex<PhoneClipboard>,
}

impl Services {
    #[cfg(test)]
    pub fn new(permissions: Permissions) -> Arc<Self> {
        Self::with_clipboard(permissions, PhoneClipboard::default())
    }

    pub fn with_clipboard(permissions: Permissions, clipboard: PhoneClipboard) -> Arc<Self> {
        Arc::new(Self {
            permissions,
            revoked: AtomicBool::new(false),
            files: Mutex::default(),
            clipboard: Mutex::new(clipboard),
        })
    }

    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }

    pub fn active(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
    }

    pub fn handle(&self, path: &str, body: &[u8]) -> Reply {
        if !self.active() {
            return Reply::Status(401);
        }
        let reply = self.run(path, body).unwrap_or(Reply::Status(503));
        if self.active() {
            reply
        } else {
            Reply::Status(401)
        }
    }

    fn run(&self, path: &str, body: &[u8]) -> RemoteResult<Reply> {
        match path {
            "/wake" if self.permissions.wake => super::wake::request(body),
            "/files" if self.permissions.files => {
                let Ok(action) = serde_json::from_slice::<files::Action>(body) else {
                    return Ok(Reply::Status(400));
                };
                let Ok(mut files) = self.files.try_lock() else {
                    return Ok(Reply::Status(429));
                };
                Ok(files.handle(action, &self.revoked)?)
            }
            "/clipboard" if self.permissions.clipboard => {
                let Ok(action) = serde_json::from_slice::<Clipboard>(body) else {
                    return Ok(Reply::Status(400));
                };
                let Ok(mut clipboard) = self.clipboard.try_lock() else {
                    return Ok(Reply::Status(429));
                };
                match action {
                    Clipboard::Read {} => Ok(match clipboard.read_text()? {
                        Some(text) => {
                            Reply::Json(serde_json::to_vec(&serde_json::json!({"text": text}))?)
                        }
                        None => Reply::Status(204),
                    }),
                    Clipboard::Write { text } => {
                        if text.len() > PhoneClipboard::LIMIT {
                            return Ok(Reply::Status(413));
                        }
                        if text.is_empty() || text.contains('\0') {
                            return Ok(Reply::Status(422));
                        }
                        clipboard.write(text)?;
                        Ok(Reply::Status(204))
                    }
                }
            }
            _ => Ok(Reply::Status(403)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extras_fail_closed_before_parsing_or_starting_x11() {
        let services = Services::new(Permissions::default());
        for path in ["/clipboard", "/files", "/wake"] {
            assert!(matches!(services.handle(path, b"{}"), Reply::Status(403)));
        }
        let services = Services::new(Permissions {
            clipboard: true,
            ..Default::default()
        });
        assert!(matches!(
            services.handle("/clipboard", br#"{"op":"read","extra":1}"#),
            Reply::Status(400)
        ));
        assert!(matches!(
            services.handle("/files", br#"{"op":"list"}"#),
            Reply::Status(403)
        ));
        services.revoke();
        assert!(matches!(
            services.handle("/clipboard", br#"{"op":"read"}"#),
            Reply::Status(401)
        ));
    }
}
