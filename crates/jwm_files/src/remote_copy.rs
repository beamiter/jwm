//! Stream a regular file between remote providers with bounded backpressure.

use crate::{
    remote_docker, remote_location::RemoteLocation, remote_ssh, remote_transfer::Progress,
};
use futures_channel::oneshot;
use gtk4::{gio, glib, prelude::*};
use std::{
    io::{Cursor, Read},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    time::{Duration, Instant},
};

const CHUNK: usize = 64 * 1024;
const QUEUE_DEPTH: usize = 4;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CANCELLATION_POLL: Duration = Duration::from_millis(50);
const CANCELED: &str = "已取消远程复制。";
const SOURCE_CLOSED: &str = "远程源连接在返回完整回执前中断。";
const DESTINATION_CLOSED: &str = "远程目标已停止接收文件。";
const SIZE_CHANGED: &str = "远程源文件大小已变化，请刷新后重新复制。";

/// A source supplies a fixed-length stream and an explicit success receipt.
/// The destination keeps its private stage until `verify` succeeds.
pub(super) trait Input: Send {
    fn length(&self) -> u64;
    fn read(&mut self, buffer: &mut [u8], cancel: &gio::Cancellable) -> Result<usize, String>;
    fn verify(&mut self, cancel: &gio::Cancellable) -> Result<(), String>;
}

type Header = Result<u64, String>;

enum Packet {
    Data(Vec<u8>),
    Complete(Result<(), String>),
}

pub(super) struct RelayWriter {
    header: Option<oneshot::Sender<Header>>,
    packets: SyncSender<Packet>,
    expected: Option<u64>,
    remaining: Option<u64>,
}

impl RelayWriter {
    pub(super) fn begin(&mut self, length: u64) -> Result<(), String> {
        if self.expected.is_some_and(|expected| expected != length) {
            return Err(SIZE_CHANGED.into());
        }
        let header = self.header.take().ok_or("远程源重复发送了文件大小。")?;
        self.remaining = Some(length);
        header
            .send(Ok(length))
            .map_err(|_| DESTINATION_CLOSED.into())
    }

    pub(super) fn write(&mut self, chunk: &[u8]) -> Result<(), String> {
        let remaining = self.remaining.as_mut().ok_or("远程源未返回文件大小。")?;
        *remaining = remaining
            .checked_sub(chunk.len() as u64)
            .ok_or(SIZE_CHANGED)?;
        for chunk in chunk.chunks(CHUNK) {
            self.packets
                .send(Packet::Data(chunk.to_vec()))
                .map_err(|_| DESTINATION_CLOSED)?;
        }
        Ok(())
    }

    fn complete(self, result: Result<(), String>) {
        if let Some(header) = self.header {
            let error = result
                .err()
                .unwrap_or_else(|| "远程源未返回文件大小。".into());
            let _ = header.send(Err(error));
        } else {
            let result = result.and_then(|()| match self.remaining {
                Some(0) => Ok(()),
                _ => Err(SIZE_CHANGED.into()),
            });
            let _ = self.packets.send(Packet::Complete(result));
        }
    }
}

struct RelayInput {
    receiver: Receiver<Packet>,
    length: u64,
    pending: Cursor<Vec<u8>>,
    complete: bool,
}

impl RelayInput {
    fn receive(&self, cancel: &gio::Cancellable) -> Result<Packet, String> {
        let deadline = Instant::now() + IDLE_TIMEOUT;
        loop {
            if cancel.is_cancelled() {
                return Err(CANCELED.into());
            }
            match self.receiver.recv_timeout(CANCELLATION_POLL) {
                Ok(packet) => return Ok(packet),
                Err(RecvTimeoutError::Disconnected) => return Err(SOURCE_CLOSED.into()),
                Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    return Err("读取远程源文件超时。".into());
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Input for RelayInput {
    fn length(&self) -> u64 {
        self.length
    }

    fn read(&mut self, buffer: &mut [u8], cancel: &gio::Cancellable) -> Result<usize, String> {
        if cancel.is_cancelled() {
            return Err(CANCELED.into());
        }
        let count = self
            .pending
            .read(buffer)
            .map_err(|error| error.to_string())?;
        if count != 0 || buffer.is_empty() || self.complete {
            return Ok(count);
        }
        match self.receive(cancel)? {
            Packet::Data(bytes) => {
                self.pending = Cursor::new(bytes);
                self.pending.read(buffer).map_err(|error| error.to_string())
            }
            Packet::Complete(result) => {
                result?;
                self.complete = true;
                Ok(0)
            }
        }
    }

    fn verify(&mut self, cancel: &gio::Cancellable) -> Result<(), String> {
        if self.read(&mut [0], cancel)? != 0 {
            return Err(SIZE_CHANGED.into());
        }
        Ok(())
    }
}

fn relay(expected: Option<u64>) -> (RelayWriter, oneshot::Receiver<Header>, Receiver<Packet>) {
    let (header, started) = oneshot::channel();
    let (packets, receiver) = mpsc::sync_channel(QUEUE_DEPTH);
    (
        RelayWriter {
            header: Some(header),
            packets,
            expected,
            remaining: None,
        },
        started,
        receiver,
    )
}

struct RelayCancellation<'a> {
    caller: &'a gio::Cancellable,
    handler: Option<gio::CancelledHandlerId>,
    child: gio::Cancellable,
}

impl<'a> RelayCancellation<'a> {
    fn new(caller: &'a gio::Cancellable) -> Self {
        let child = gio::Cancellable::new();
        let handler = caller.connect_cancelled({
            let child = child.clone();
            move |_| child.cancel()
        });
        Self {
            caller,
            handler,
            child,
        }
    }
}

impl Drop for RelayCancellation<'_> {
    fn drop(&mut self) {
        self.child.cancel();
        if let Some(handler) = self.handler.take() {
            self.caller.disconnect_cancelled(handler);
        }
    }
}

pub(super) async fn copy(
    source: &RemoteLocation,
    target: &RemoteLocation,
    expected: Option<u64>,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    if source == target {
        return Err("源文件已在当前远程目录。".into());
    }
    if cancel.is_cancelled() {
        return Err(CANCELED.into());
    }
    let operation = RelayCancellation::new(cancel);
    let (mut writer, header, receiver) = relay(expected);
    let worker = gio::spawn_blocking({
        let (source, cancel) = (source.clone(), operation.child.clone());
        move || {
            let result = match &source {
                RemoteLocation::Sftp { .. } => {
                    remote_ssh::copy_source(&source.uri(), &mut writer, &cancel)
                }
                RemoteLocation::Docker(location) => {
                    remote_docker::copy_source(location, &mut writer, &cancel)
                }
            };
            writer.complete(result);
        }
    });
    // `send` drops the receiver even on destination refusal, so a producer
    // blocked by the bounded queue can exit before we join it.
    let result = send(target, header, receiver, &operation.child, progress).await;
    operation.child.cancel();
    let _ = worker.await;
    result
}

async fn send(
    target: &RemoteLocation,
    header: oneshot::Receiver<Header>,
    receiver: Receiver<Packet>,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<(), String> {
    let length = glib::future_with_timeout(IDLE_TIMEOUT, header)
        .await
        .map_err(|_| "读取远程源文件大小超时。".to_owned())?
        .map_err(|_| SOURCE_CLOSED.to_owned())??;
    let input = Box::new(RelayInput {
        receiver,
        length,
        pending: Cursor::default(),
        complete: false,
    });
    match target {
        RemoteLocation::Sftp { .. } => {
            remote_ssh::upload_stream(input, &target.uri(), cancel, progress).await
        }
        RemoteLocation::Docker(location) => {
            remote_docker::upload_stream(input, location, cancel, progress).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(receiver: Receiver<Packet>, length: u64) -> RelayInput {
        RelayInput {
            receiver,
            length,
            pending: Cursor::default(),
            complete: false,
        }
    }

    #[test]
    fn exact_body_requires_the_source_success_receipt() {
        let (mut writer, mut header, receiver) = relay(Some(3));
        writer.begin(3).unwrap();
        assert_eq!(header.try_recv().unwrap().unwrap().unwrap(), 3);
        writer.write(b"abc").unwrap();
        writer.complete(Err("source failed after sending bytes".into()));
        let cancel = gio::Cancellable::new();
        let mut input = input(receiver, 3);
        let mut bytes = [0; 3];
        assert_eq!(input.read(&mut bytes, &cancel).unwrap(), 3);
        assert_eq!(&bytes, b"abc");
        assert!(
            matches!(input.verify(&cancel), Err(error) if error == "source failed after sending bytes")
        );
    }

    #[test]
    fn relay_rejects_wrong_header_short_body_and_missing_receipt() {
        let cancel = gio::Cancellable::new();
        let (mut writer, mut header, _) = relay(Some(9));
        let error = writer.begin(2).unwrap_err();
        writer.complete(Err(error));
        assert_eq!(
            header.try_recv().unwrap().unwrap().unwrap_err(),
            SIZE_CHANGED
        );

        // Keep the header receiver alive while publishing its initial size.
        let (mut writer, _header, receiver) = relay(None);
        writer.begin(3).unwrap();
        writer.write(b"ok").unwrap();
        writer.complete(Ok(()));
        let mut short = input(receiver, 3);
        assert_eq!(short.read(&mut [0; 3], &cancel).unwrap(), 2);
        assert_eq!(short.verify(&cancel).unwrap_err(), SIZE_CHANGED);

        let (mut writer, _header, receiver) = relay(None);
        writer.begin(0).unwrap();
        drop(writer);
        assert_eq!(
            input(receiver, 0).verify(&cancel).unwrap_err(),
            SOURCE_CLOSED
        );
    }

    #[test]
    fn dropping_the_destination_unblocks_a_full_relay() {
        let (mut writer, _header, receiver) = relay(None);
        writer.begin((CHUNK * (QUEUE_DEPTH + 1)) as u64).unwrap();
        let bytes = vec![0; CHUNK];
        for _ in 0..QUEUE_DEPTH {
            writer.write(&bytes).unwrap();
        }
        let (done, result) = mpsc::channel();
        let worker = std::thread::spawn(move || done.send(writer.write(&bytes)).unwrap());
        assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(receiver);
        assert_eq!(
            result
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err(),
            DESTINATION_CLOSED
        );
        worker.join().unwrap();
    }
}
