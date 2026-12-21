//! Explicit text exchange. The receive-only owner never watches the desktop.
//! Read requests use the same secret-offer filtering as JWM clipboard history.
use super::RemoteResult;
use crate::backend::clipboard_offer::{ClipboardReceiptGuard, ClipboardReceiptStatus};
use crate::backend::clipboard_x11::{
    CopiedClipboard, RemoteClipboard, RemoteClipboardOptions, RemoteServe, RemoteSetter,
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct PhoneClipboard {
    owner: Option<RemoteSetter>,
}

impl PhoneClipboard {
    pub const LIMIT: usize = 32 * 1024;

    fn options(read: bool) -> RemoteClipboardOptions {
        RemoteClipboardOptions {
            send: read,
            images: false,
            files: false,
            image_bytes: 0,
            capture_existing: read,
        }
    }

    /// Keep a receive-only selection owner until the grant goes away.
    pub fn write(&mut self, text: String) -> RemoteResult<()> {
        self.offer(text, false)
    }

    /// Opt out of history and clipboard-manager handoff for a short-lived
    /// credential. Any X11 client can still explicitly request the text.
    pub fn write_private(&mut self, text: String) -> RemoteResult<()> {
        self.offer(text, true)
    }

    fn offer(&mut self, text: String, private: bool) -> RemoteResult<()> {
        if text.is_empty() || text.len() > Self::LIMIT || text.contains('\0') {
            return Err("unsupported clipboard text".into());
        }
        if self.owner.as_ref().is_none_or(|owner| !owner.is_healthy()) {
            self.owner = Some(RemoteClipboard::start(None, Self::options(false))?.1);
        }
        let (receipt, result) = ClipboardReceiptGuard::tracked();
        if !self.owner.as_ref().unwrap().send(RemoteServe::TrackedText {
            text,
            private,
            receipt,
        }) {
            return Err("clipboard unavailable".into());
        }
        let deadline = Instant::now() + Duration::from_millis(1200);
        while result.status() == ClipboardReceiptStatus::Pending && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if result.status() == ClipboardReceiptStatus::Owned {
            Ok(())
        } else {
            self.owner = None;
            Err("Could not take clipboard ownership.".into())
        }
    }

    /// This short-lived watcher runs only on user request. A slow owner
    /// blocks the requesting worker, never the sharing or input thread.
    pub fn read() -> RemoteResult<Option<String>> {
        let (reader, _setter) = RemoteClipboard::start(None, Self::options(true))?;
        match reader.recv_timeout(Duration::from_millis(1200))? {
            Some(CopiedClipboard::Text(text))
                if !text.is_empty() && text.len() <= Self::LIMIT && !text.contains('\0') =>
            {
                Ok(Some(text))
            }
            _ => Ok(None),
        }
    }
}
