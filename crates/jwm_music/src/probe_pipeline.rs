//! One scan owns the workers. Only the traversal thread touches SQLite.
//! A slow first file may delay ordered staging, but cannot grow the backlog.
use super::{PendingProbe, Result, Scan, ScanExtractor, Track};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::Scope;

type Input = (usize, PendingProbe);
type Output = (PendingProbe, Result<Track>);
type Reply = (usize, usize, Result<Output>);

pub(super) struct Pipeline<'scope, 'env, 'a: 'scope> {
    scope: &'scope Scope<'scope, 'env>,
    cancelled: &'a AtomicBool,
    extractor: ScanExtractor<'a>,
    workers: Vec<mpsc::SyncSender<Input>>,
    idle: Vec<usize>,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
    next: usize,
    ordered: VecDeque<Option<Output>>,
}

impl<'scope, 'env, 'a: 'scope> Pipeline<'scope, 'env, 'a> {
    pub(super) fn new(
        scope: &'scope Scope<'scope, 'env>,
        cancelled: &'a AtomicBool,
        extractor: ScanExtractor<'a>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            scope,
            cancelled,
            extractor,
            workers: Vec::new(),
            idle: Vec::new(),
            tx,
            rx,
            next: 0,
            ordered: VecDeque::new(),
        }
    }

    pub(super) fn push(&mut self, scan: &mut Scan<'_>, job: PendingProbe) -> Result<()> {
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err("Music scan cancelled".into());
            }
            let (extract, width) = match &mut self.extractor {
                #[cfg(test)]
                ScanExtractor::Serial(extract) => {
                    let result = extract(&job.path, &job.file, self.cancelled);
                    return scan.finish_probe(job, result);
                }
                ScanExtractor::Parallel(extract, width) => (*extract, width().clamp(1, 4)),
            };
            // Re-evaluate after every wait. Playback can start while a slow
            // probe runs. No prefilled work queue bypasses the new budget.
            if self.workers.len() - self.idle.len() >= width || self.ordered.len() >= 2 * width {
                self.receive(scan)?;
                continue;
            }
            let slot = if let Some(id) = self.idle.pop() {
                id
            } else {
                let id = self.workers.len();
                let (send, work) = mpsc::sync_channel::<Input>(1);
                let replies = self.tx.clone();
                let cancelled = self.cancelled;
                std::thread::Builder::new()
                    .name("jwm-music-metadata".into())
                    .spawn_scoped(self.scope, move || {
                        for (seq, job) in work {
                            // Always return the slot, even on unwind. The
                            // coordinator must never wait for a lost reply.
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if cancelled.load(Ordering::Relaxed) {
                                        return Err("Music scan cancelled".into());
                                    }
                                    job.validate()?;
                                    let track = extract(&job.path, &job.file, cancelled);
                                    Ok((job, track))
                                }))
                                .unwrap_or_else(|_| Err("Audio metadata worker panicked".into()));
                            if replies.send((id, seq, result)).is_err() {
                                break;
                            }
                        }
                    })?;
                self.workers.push(send);
                id
            };
            let seq = self.next + self.ordered.len();
            self.workers[slot]
                .send((seq, job))
                .map_err(|_| "Metadata worker stopped")?;
            self.ordered.push_back(None);
            return Ok(());
        }
    }

    fn receive(&mut self, scan: &mut Scan<'_>) -> Result<()> {
        let (slot, seq, result) = self.rx.recv()?;
        self.idle.push(slot);
        if self.cancelled.load(Ordering::Relaxed) {
            return Err("Music scan cancelled".into());
        }
        self.ordered[seq - self.next] = Some(result?);
        while let Some((job, track)) = self.ordered.front_mut().and_then(Option::take) {
            self.ordered.pop_front();
            scan.finish_probe(job, track)?;
            self.next += 1;
        }
        Ok(())
    }

    pub(super) fn drain(&mut self, scan: &mut Scan<'_>) -> Result<()> {
        while !self.ordered.is_empty() {
            self.receive(scan)?;
        }
        Ok(())
    }
}
