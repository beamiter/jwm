//! The picker may show a cancellable wait surface until the viewer takes over.
//! No UI worker, shortcut owner or managed session survives the handoff.

use super::{ClientMedia, ClientOptions, ClientStage, ConnectToggle, RemoteResult};
use std::io;
use std::net::TcpStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

/// Run an ordinary desktop connection. The observer returns false on Cancel,
/// true when its channel closes. Close the wait surface before returning.
/// A cancelled startup returns false without opening a viewer or retrying.
pub fn run_client_with_progress(
    options: ClientOptions,
    attempts: u8,
    preferred: ClientMedia,
    observe: impl FnOnce(Receiver<ClientStage>) -> RemoteResult<bool> + Send + 'static,
) -> RemoteResult<bool> {
    let mut startup = Startup::new(observe)?;
    let result = super::reconnect_with_startup(
        options,
        attempts,
        preferred,
        None,
        false,
        Some(&mut startup),
    );
    if !startup.finish()? {
        return Ok(false);
    }
    result.map(|()| true)
}

pub(super) struct Startup {
    control: ConnectToggle,
    cancelled: bool,
    sender: Option<Sender<ClientStage>>,
    worker: Option<JoinHandle<RemoteResult<bool>>>,
}

impl Startup {
    fn new(
        observe: impl FnOnce(Receiver<ClientStage>) -> RemoteResult<bool> + Send + 'static,
    ) -> io::Result<Self> {
        let (control, cancel) = ConnectToggle::local();
        let (sender, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("jwm-remote-progress".into())
            .spawn(move || {
                let result = observe(receiver);
                if !matches!(result, Ok(true)) {
                    // Use the same atomic close/watch race as the session engine.
                    cancel.close();
                }
                result
            })?;
        Ok(Self {
            control,
            cancelled: false,
            sender: Some(sender),
            worker: Some(worker),
        })
    }

    pub(super) fn update(&self, stage: ClientStage) -> bool {
        if let Some(sender) = &self.sender {
            if stage == ClientStage::Setup && !self.control.begin_attempt() {
                return false;
            }
            let _ = sender.send(stage);
        }
        !self.control.close_requested()
    }

    pub(super) fn pending(&self) -> bool {
        self.sender.is_some()
    }

    pub(super) fn check_cancelled(&self) -> io::Result<()> {
        if self.control.close_requested() {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "connection cancelled",
            ))
        } else {
            Ok(())
        }
    }

    pub(super) fn watch(&self, stream: &TcpStream) -> io::Result<bool> {
        if self.sender.is_none() {
            return Ok(true);
        }
        self.control.watch_startup(stream)
    }

    pub(super) fn finish(&mut self) -> RemoteResult<bool> {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let result = worker
                .join()
                .map_err(|_| io::Error::other("connection dialog failed"))?;
            // Drop the cloned socket before handing over. Only a deliberate
            // Cancel should suppress errors when the caller collects the result.
            self.control.begin_attempt();
            self.cancelled = !result?;
        }
        Ok(!self.cancelled)
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::client::connect::connect_for_viewer;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(2);

    #[test]
    fn cancelling_during_negotiation_interrupts_io_and_blocks_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let mut progress = Startup::new(|updates| {
            assert_eq!(updates.recv().unwrap(), ClientStage::Negotiate);
            Ok(false)
        })
        .unwrap();
        let stream = connect_for_viewer(&address, TIMEOUT, Some(&progress)).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(TIMEOUT)).unwrap();
        assert!(progress.watch(&stream).unwrap());
        progress.update(ClientStage::Negotiate);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert!(!progress.update(ClientStage::Setup));
        assert!(connect_for_viewer(&address, TIMEOUT, Some(&progress)).is_err());
        assert!(!progress.finish().unwrap());
        assert!(!progress.finish().unwrap());
    }

    #[test]
    fn fallback_drops_old_socket_and_handoff_leaves_new_socket_live() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let mut progress = Startup::new(|updates| {
            assert_eq!(
                updates.into_iter().collect::<Vec<_>>(),
                [ClientStage::Setup, ClientStage::FirstFrame]
            );
            Ok(true)
        })
        .unwrap();
        let first = connect_for_viewer(&address, TIMEOUT, Some(&progress)).unwrap();
        let (mut old, _) = listener.accept().unwrap();
        old.set_read_timeout(Some(TIMEOUT)).unwrap();
        assert!(progress.watch(&first).unwrap());
        drop(first);
        assert!(progress.update(ClientStage::Setup));
        assert_eq!(old.read(&mut [0]).unwrap(), 0);

        let mut second = connect_for_viewer(&address, TIMEOUT, Some(&progress)).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(TIMEOUT)).unwrap();
        assert!(progress.watch(&second).unwrap());
        assert!(progress.update(ClientStage::FirstFrame));
        assert!(progress.finish().unwrap());
        assert!(!progress.pending());
        second.write_all(&[7]).unwrap();
        let mut received = [0];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, [7]);
        drop(second);
        assert_eq!(peer.read(&mut received).unwrap(), 0);
    }

    #[test]
    fn failed_dialog_is_not_mistaken_for_cancel_during_cleanup() {
        let mut progress =
            Startup::new(|_| Err(io::Error::other("surface unavailable").into())).unwrap();
        assert_eq!(
            progress.finish().unwrap_err().to_string(),
            "surface unavailable"
        );
        assert!(progress.finish().unwrap());
    }
}
