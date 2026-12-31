//! Keep the compositor out of file writes and rotation. A slow disk can
//! stall even a small append while the filesystem commits a transaction.

use std::io::{self, Write};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle, ThreadId};

use flexi_logger::{DeferredNow, writers::LogWriter};

const QUEUE_LINES: usize = 512;
const LARGE_RECORD: usize = 8192;

enum Message {
    Line(Vec<u8>),
    Flush(SyncSender<io::Result<()>>),
    Stop,
}

pub(super) struct QueuedFile {
    sender: SyncSender<Message>,
    thread_id: ThreadId,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl QueuedFile {
    pub(super) fn new(
        file: impl Write + Send + 'static,
        handle: impl Send + 'static,
    ) -> io::Result<Self> {
        // A bounded queue applies backpressure during sustained debug floods.
        // Keep the file handle on this worker through the last write.
        let (sender, receiver) = sync_channel(QUEUE_LINES);
        let worker = thread::Builder::new()
            .name("jwm-log-writer".into())
            .spawn(move || {
                write_lines(file, receiver);
                drop(handle);
            })?;
        Ok(Self {
            sender,
            thread_id: worker.thread().id(),
            worker: Mutex::new(Some(worker)),
        })
    }

    fn send(&self, message: Message) -> io::Result<()> {
        // Never block the writer on its own queue, even in a panic hook.
        if thread::current().id() == self.thread_id {
            return Err(io::Error::other("recursive log file write"));
        }
        self.sender.send(message).map_err(|_| disconnected())
    }
}

fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "log file writer stopped")
}

impl LogWriter for QueuedFile {
    fn write(&self, now: &mut DeferredNow, record: &log::Record<'_>) -> io::Result<()> {
        // Preserve the producer's timestamp, source and borrowed arguments.
        let mut line = Vec::with_capacity(256);
        flexi_logger::detailed_format(&mut line, now, record)?;
        line.push(b'\n');
        let large = line.len() > LARGE_RECORD;
        self.send(Message::Line(line))?;
        if large {
            // Keep at most one oversized record outstanding per producer.
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        let (sender, reply) = sync_channel(1);
        self.send(Message::Flush(sender))?;
        reply.recv().map_err(|_| disconnected())?
    }

    fn shutdown(&self) {
        let Some(worker) = self.worker.lock().unwrap().take() else {
            return;
        };
        let _ = self.send(Message::Stop);
        let _ = worker.join();
    }
}

fn write_lines(mut file: impl Write, receiver: Receiver<Message>) {
    let mut error = None;
    for message in receiver {
        match message {
            Message::Line(line) => {
                if let Err(err) = file.write_all(&line)
                    && error.is_none()
                {
                    let _ = writeln!(io::stderr(), "JWM log write failed: {err}");
                    error = Some(err);
                }
            }
            Message::Flush(reply) => {
                let result = file.flush();
                let _ = reply.send(error.take().map_or(result, Err));
            }
            Message::Stop => break,
        }
    }
    if let Err(err) = file.flush() {
        let _ = writeln!(io::stderr(), "JWM log flush failed: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    struct SlowFile {
        entered: Option<SyncSender<()>>,
        resume: Receiver<()>,
        data: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for SlowFile {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
                self.resume.recv_timeout(Duration::from_secs(15)).unwrap();
            }
            // Exercise short writes as well.
            let len = bytes.len().min(17);
            self.data.lock().unwrap().extend_from_slice(&bytes[..len]);
            Ok(len)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn log(file: &QueuedFile, text: &str) -> io::Result<()> {
        file.write(
            &mut DeferredNow::new(),
            &log::Record::builder()
                .level(log::Level::Info)
                .module_path(Some("test"))
                .file(Some("file.rs"))
                .line(Some(12))
                .args(format_args!("{text}"))
                .build(),
        )
    }

    #[test]
    fn concurrent_producers_keep_complete_lines_and_per_thread_order() {
        let data = Arc::new(Mutex::new(Vec::new()));
        let sink = SlowFile {
            entered: None,
            resume: sync_channel(1).1,
            data: data.clone(),
        };
        let file = QueuedFile::new(sink, ()).unwrap();
        // More than one full queue, including short writes at the sink.
        thread::scope(|scope| {
            let file = &file;
            for producer in 0..4 {
                scope.spawn(move || {
                    for n in 0..QUEUE_LINES / 2 {
                        log(file, &format!("{producer}/{n}")).unwrap();
                    }
                });
            }
        });
        file.shutdown();
        let written = String::from_utf8(data.lock().unwrap().clone()).unwrap();
        let mut expected = [0; 4];
        for line in written.lines() {
            let (_, message) = line.split_once("INFO [test] file.rs:12: ").unwrap();
            let (producer, n) = message.split_once('/').unwrap();
            let next = &mut expected[producer.parse::<usize>().unwrap()];
            assert_eq!(n.parse::<usize>().unwrap(), *next);
            *next += 1;
        }
        assert_eq!(expected, [QUEUE_LINES / 2; 4]);
    }

    #[test]
    fn stalled_append_keeps_event_loop_free_and_flush_preserves_order() {
        let (entered, first) = sync_channel(1);
        let (resume, paused) = sync_channel(1);
        let data = Arc::new(Mutex::new(Vec::new()));
        let sink = SlowFile {
            entered: Some(entered),
            resume: paused,
            data: data.clone(),
        };
        let file = QueuedFile::new(sink, ()).unwrap();
        log(&file, "first").unwrap();
        first.recv_timeout(Duration::from_secs(5)).unwrap();
        // Production must be able to log the entire burst while the first
        // append is blocked. Only an explicit flush waits for that append.
        for i in 0..QUEUE_LINES {
            log(&file, &format!("窗口 {i}")).unwrap();
        }
        assert!(data.lock().unwrap().is_empty());
        resume.send(()).unwrap();
        file.flush().unwrap();
        let saved = String::from_utf8(data.lock().unwrap().clone()).unwrap();
        let mut lines = saved.lines();
        assert!(
            lines
                .next()
                .unwrap()
                .ends_with("INFO [test] file.rs:12: first")
        );
        for i in 0..QUEUE_LINES {
            assert!(lines.next().unwrap().ends_with(&format!("窗口 {i}")));
        }
        assert!(lines.next().is_none());
        let large = "界".repeat(LARGE_RECORD);
        log(&file, &large).unwrap();
        assert!(
            data.lock()
                .unwrap()
                .ends_with(format!("{large}\n").as_bytes())
        );
        log(&file, "exit").unwrap();
        file.shutdown();
        assert!(data.lock().unwrap().ends_with(b": exit\n"));
        assert_eq!(file.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        file.shutdown();
    }
}
