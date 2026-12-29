//! Remote-only bounded transport between the X watcher and session workers.
use super::{CopiedClipboard, RemoteServe, RuntimeClipboardPolicy};
use crate::backend::clipboard_offer::{MAX_FILE_LIST_ITEMS, MAX_TEXT_BYTES, file_uri_literal};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub(super) const SERVE_BUDGET: usize = 8;
const MAX_COMMANDS: usize = 32;
pub(super) const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_RETAINED_BYTES: usize = MAX_IMAGE_BYTES + 1024 * 1024;
const MAX_FILE_BYTES: usize = MAX_TEXT_BYTES;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Count retained allocation, not merely initialized length. A caller can
/// otherwise hide arbitrarily large allocations in short strings/vectors.
pub(super) fn paths_bytes(paths: &Vec<std::path::PathBuf>) -> Option<usize> {
    if paths.len() > MAX_FILE_LIST_ITEMS || paths.capacity() > MAX_FILE_LIST_ITEMS {
        return None;
    }
    let mut retained = paths
        .capacity()
        .checked_mul(std::mem::size_of::<std::path::PathBuf>())?;
    // GNOME's "copy" plus separators between the plain-text paths.
    let mut encoded = 4 + paths.len().saturating_sub(1);
    for path in paths {
        retained = retained.checked_add(path.capacity())?;
        if retained > MAX_FILE_BYTES {
            return None;
        }
        let bytes = path.as_os_str().as_encoded_bytes();
        let escaped = bytes.iter().filter(|&&b| !file_uri_literal(b)).count();
        // Keep the per-path worst-case guard. The retained bound above
        // also bounds the arithmetic here, including lossy replacement.
        let uri = bytes.len() + 2 * escaped;
        if 4 + 3 * uri + 18 > MAX_FILE_BYTES {
            return None;
        }
        // Two file:// prefixes, GNOME's LF and the URI list's CRLF.
        // Only the URI representations escape ordinary UTF-8. Count the
        // same replacement characters as to_string_lossy without allocating.
        let text: usize = bytes
            .utf8_chunks()
            .map(|chunk| chunk.valid().len() + 3 * usize::from(!chunk.invalid().is_empty()))
            .sum();
        encoded += 17 + 2 * uri + text;
        if encoded > MAX_FILE_BYTES {
            return None;
        }
    }
    (retained <= MAX_FILE_BYTES).then_some(retained)
}
pub(super) fn copied_bytes(value: &CopiedClipboard) -> Option<usize> {
    match value {
        CopiedClipboard::Text(v) => (v.capacity() <= MAX_TEXT_BYTES).then_some(v.capacity()),
        CopiedClipboard::Png(v) => (v.capacity() <= MAX_IMAGE_BYTES).then_some(v.capacity()),
        CopiedClipboard::Files(v) => paths_bytes(v),
        CopiedClipboard::FilesTooLarge => Some(0),
    }
}
pub(super) fn request_bytes(value: &RemoteServe) -> Option<usize> {
    match value {
        RemoteServe::Text(v) | RemoteServe::TrackedText { text: v, .. } => {
            (v.capacity() <= MAX_TEXT_BYTES).then_some(v.capacity())
        }
        RemoteServe::FulfilPng { png, .. } => {
            (png.capacity() <= MAX_IMAGE_BYTES).then_some(png.capacity())
        }
        RemoteServe::FulfilFiles { paths, .. } => paths_bytes(paths),
        RemoteServe::Announce { .. } | RemoteServe::Abandon { .. } => Some(0),
    }
}

#[derive(Default)]
struct LatestState {
    value: Option<CopiedClipboard>,
    closed: bool,
}
#[derive(Default)]
struct Latest {
    policy: Option<RuntimeClipboardPolicy>,
    state: Mutex<LatestState>,
    changed: Condvar,
}
pub(super) struct CaptureSender(Arc<Latest>);
pub(super) struct CaptureReceiver(Arc<Latest>);
#[cfg(test)]
pub(super) fn capture_channel() -> (CaptureSender, CaptureReceiver) {
    capture_channel_with_policy(RuntimeClipboardPolicy::new(7))
}
pub(super) fn capture_channel_with_policy(
    policy: RuntimeClipboardPolicy,
) -> (CaptureSender, CaptureReceiver) {
    let state = Arc::new(Latest {
        policy: Some(policy),
        ..Latest::default()
    });
    (CaptureSender(state.clone()), CaptureReceiver(state))
}
impl CaptureSender {
    pub(super) fn send(&self, value: CopiedClipboard) -> bool {
        let mut state = lock(&self.0.state);
        if state.closed {
            return false;
        }
        if self
            .0
            .policy
            .as_ref()
            .is_some_and(|policy| !policy.allows(value.content_bit()))
        {
            return true;
        }
        if copied_bytes(&value).is_none() {
            state.value = None;
            state.closed = true;
            self.0.changed.notify_all();
            return false;
        }
        state.value = Some(value);
        self.0.changed.notify_one();
        true
    }
}
impl Drop for CaptureSender {
    fn drop(&mut self) {
        lock(&self.0.state).closed = true;
        self.0.changed.notify_all();
    }
}
impl Drop for CaptureReceiver {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.closed = true;
        state.value = None;
        self.0.changed.notify_all();
    }
}
impl CaptureReceiver {
    pub(super) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Option<CopiedClipboard>, std::sync::mpsc::RecvError> {
        let state = lock(&self.0.state);
        let (mut state, _) = self
            .0
            .changed
            .wait_timeout_while(state, timeout, |s| s.value.is_none() && !s.closed)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(value) = state.value.take() {
            if self
                .0
                .policy
                .as_ref()
                .is_some_and(|policy| !policy.allows(value.content_bit()))
            {
                Ok(None)
            } else {
                Ok(Some(value))
            }
        } else if state.closed {
            Err(std::sync::mpsc::RecvError)
        } else {
            Ok(None)
        }
    }
}

#[derive(Default)]
struct QueueState {
    queue: VecDeque<(RemoteServe, usize)>,
    bytes: usize,
    aborted: bool,
    closed: bool,
    finished: bool,
    restriction: Option<(u8, std::sync::mpsc::SyncSender<()>)>,
}
pub(super) struct ServeQueue(Mutex<QueueState>, RuntimeClipboardPolicy);
impl Default for ServeQueue {
    fn default() -> Self {
        Self::with_policy(RuntimeClipboardPolicy::new(7))
    }
}
impl ServeQueue {
    pub(super) fn with_policy(policy: RuntimeClipboardPolicy) -> Self {
        Self(Mutex::new(QueueState::default()), policy)
    }
    pub(super) fn policy(&self) -> RuntimeClipboardPolicy {
        self.1.clone()
    }
    pub(super) fn restrict(&self, content: u8) -> Result<std::sync::mpsc::Receiver<()>, String> {
        let mut state = lock(&self.0);
        if state.closed || state.aborted || state.restriction.is_some() {
            return Err("clipboard backend fence unavailable or already pending".into());
        }
        self.1.narrow(content)?;
        let mut removed = 0;
        state.queue.retain(|(request, bytes)| {
            if !self.1.allows(request.content_bit()) {
                request.reject_unpublished();
                removed += bytes;
                false
            } else {
                true
            }
        });
        state.bytes -= removed;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        state.restriction = Some((content, tx));
        Ok(rx)
    }
    pub(super) fn take_restriction(&self) -> Option<(u8, std::sync::mpsc::SyncSender<()>)> {
        lock(&self.0).restriction.take()
    }
    pub(super) fn send(&self, value: RemoteServe) -> bool {
        let bytes = request_bytes(&value);
        let mut state = lock(&self.0);
        if state.closed || state.aborted {
            value.reject_unpublished();
            return false;
        }
        if !self.1.allows(value.content_bit()) {
            value.reject_unpublished();
            return true;
        }
        // The display thread may still be doing a selection conversion.
        // Coalesce only consecutive public text snapshots. Private phone
        // offers and transfer controls retain independent completion order.
        if matches!(value, RemoteServe::TrackedText { private: false, .. })
            && state.restriction.is_none()
            && matches!(
                state.queue.back(),
                Some((RemoteServe::TrackedText { private: false, .. }, _))
            )
            && let Some((_, previous)) = state.queue.pop_back()
        {
            state.bytes -= previous;
        }
        let Some(bytes) = bytes.filter(|bytes| {
            state.queue.len() < MAX_COMMANDS && *bytes <= MAX_RETAINED_BYTES - state.bytes
        }) else {
            Self::abort_locked(&mut state);
            value.reject_unpublished();
            return false;
        };
        state.bytes += bytes;
        state.queue.push_back((value, bytes));
        true
    }
    fn abort_locked(state: &mut QueueState) {
        state.aborted = true;
        state.restriction = None;
        for (request, _) in state.queue.drain(..) {
            request.reject_unpublished();
        }
        state.bytes = 0;
    }
    pub(super) fn abort(&self) {
        Self::abort_locked(&mut lock(&self.0));
    }
    pub(super) fn aborted(&self) -> bool {
        lock(&self.0).aborted
    }
    pub(super) fn pop(&self) -> Option<RemoteServe> {
        let mut state = lock(&self.0);
        let (value, bytes) = state.queue.pop_front()?;
        state.bytes -= bytes;
        Some(value)
    }
    pub(super) fn has_backlog(&self) -> bool {
        let state = lock(&self.0);
        !state.queue.is_empty() || state.restriction.is_some()
    }
    pub(super) fn close(&self) {
        let mut state = lock(&self.0);
        if !state.finished {
            Self::abort_locked(&mut state);
        }
        state.closed = true;
    }
    pub(super) fn close_sender(&self) {
        lock(&self.0).closed = true;
    }
    pub(super) fn close_normally(&self) -> bool {
        let mut state = lock(&self.0);
        state.restriction = None;
        for (request, _) in state.queue.drain(..) {
            request.reject_unpublished();
        }
        state.bytes = 0;
        state.closed = true;
        state.finished = !state.aborted;
        state.finished
    }
}

pub(super) struct ServeReceiver(pub(super) Arc<ServeQueue>);
impl Drop for ServeReceiver {
    fn drop(&mut self) {
        self.0.close();
    }
}
pub(super) struct ServeProducer {
    pub(super) queue: Arc<ServeQueue>,
    pub(super) wake: crate::backend::update_notifier::AsyncUpdateNotifier,
}
impl Drop for ServeProducer {
    fn drop(&mut self) {
        // Normal sync-worker exit drops the last setter before explicit
        // shutdown. Preserve admitted work for the final bounded drain.
        self.queue.close_sender();
        self.wake.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_receipts_reject_only_never_dequeued_commands_and_balance_bytes() {
        use super::super::FileFulfilReceipt;
        let queue = ServeQueue::default();
        let first = FileFulfilReceipt::default();
        let queued = FileFulfilReceipt::default();
        let command = |receipt| RemoteServe::FulfilFiles {
            ownership: None,
            token: 1,
            paths: vec!["/test".into()],
            receipt,
        };
        assert!(queue.send(command(first.clone())));
        assert!(queue.send(command(queued.clone())));
        let applied = queue.pop().unwrap();
        first.accepted_or_may_publish();
        queue.abort();
        assert!(queued.rejected_unpublished());
        assert!(!first.rejected_unpublished());
        assert_eq!(lock(&queue.0).bytes, 0);
        assert!(queue.pop().is_none());
        let rejected = FileFulfilReceipt::default();
        assert!(!queue.send(command(rejected.clone())));
        assert!(rejected.rejected_unpublished());
        drop(applied);
        assert!(!first.rejected_unpublished());
        let normal = ServeQueue::default();
        let undrained = FileFulfilReceipt::default();
        assert!(normal.send(command(undrained.clone())));
        assert!(normal.close_normally());
        assert!(undrained.rejected_unpublished());
        assert_eq!(lock(&normal.0).bytes, 0);
    }

    #[test]
    fn latest_replaces_and_closes_after_last_value() {
        let (sender, receiver) = capture_channel();
        for i in 0..1000 {
            assert!(sender.send(CopiedClipboard::Text(i.to_string())));
        }
        drop(sender);
        assert_eq!(
            receiver.recv_timeout(Duration::ZERO).unwrap(),
            Some(CopiedClipboard::Text("999".into()))
        );
        assert!(receiver.recv_timeout(Duration::ZERO).is_err());
    }
    #[test]
    fn dropping_capture_consumer_rejects_producer() {
        let (sender, receiver) = capture_channel();
        drop(receiver);
        assert!(!sender.send(CopiedClipboard::Text("gone".into())));
    }
    #[test]
    fn adjacent_remote_text_releases_superseded_receipts_without_crossing_other_offers() {
        use crate::backend::clipboard_offer::{ClipboardReceiptGuard, ClipboardReceiptStatus};
        let queue = ServeQueue::default();
        let send = |n: usize, private| {
            let (receipt, result) = ClipboardReceiptGuard::tracked();
            assert!(queue.send(RemoteServe::TrackedText {
                text: n.to_string(),
                private,
                receipt
            }));
            result
        };
        let private = send(0, true);
        let first = send(1, false);
        assert!(queue.send(RemoteServe::Abandon { token: 3 }));
        let mut previous = send(2, false);
        for n in 3..1000 {
            let receipt = send(n, false);
            assert_eq!(previous.status(), ClipboardReceiptStatus::Failed);
            previous = receipt;
        }
        assert_eq!(first.status(), ClipboardReceiptStatus::Pending);
        assert_eq!(private.status(), ClipboardReceiptStatus::Pending);
        assert!(matches!(
            queue.pop(),
            Some(RemoteServe::TrackedText { private: true, .. })
        ));
        assert!(matches!(queue.pop(), Some(RemoteServe::TrackedText {text, ..}) if text == "1"));
        assert!(matches!(
            queue.pop(),
            Some(RemoteServe::Abandon { token: 3 })
        ));
        assert!(matches!(queue.pop(), Some(RemoteServe::TrackedText {text, ..}) if text == "999"));
        assert_eq!(lock(&queue.0).bytes, 0);
        assert!(!queue.aborted());
    }

    #[test]
    fn full_queue_reserves_sticky_abort_and_drops_all_payloads() {
        let queue = ServeQueue::default();
        for token in 0..MAX_COMMANDS {
            assert!(queue.send(RemoteServe::Abandon {
                token: token as u64
            }));
        }
        assert!(!queue.send(RemoteServe::Abandon { token: 100 }));
        assert!(queue.aborted());
        assert!(queue.pop().is_none());
        assert_eq!(lock(&queue.0).bytes, 0);
        assert!(!queue.send(RemoteServe::Text("never revive".into())));
    }
    #[test]
    fn fifo_budget_leaves_backlog_for_next_pass() {
        let queue = ServeQueue::default();
        for token in 0..(SERVE_BUDGET + 1) {
            assert!(queue.send(RemoteServe::Abandon {
                token: token as u64
            }));
        }
        for token in 0..SERVE_BUDGET {
            assert!(
                matches!(queue.pop(), Some(RemoteServe::Abandon { token: got }) if got == token as u64)
            );
        }
        assert!(queue.has_backlog());
        assert!(
            matches!(queue.pop(), Some(RemoteServe::Abandon { token }) if token == SERVE_BUDGET as u64)
        );
        assert!(!queue.has_backlog());
    }
    #[test]
    fn large_file_selections_replace_old_copies_without_closing_capture() {
        use crate::backend::clipboard_offer::{URI_LIST_MIME, file_list_payloads};
        let (sender, receiver) = capture_channel();
        for count in [500, 1750, MAX_FILE_LIST_ITEMS + 1] {
            let paths: Vec<std::path::PathBuf> = (0..count)
                .map(|i| {
                    if count > MAX_FILE_LIST_ITEMS {
                        format!("/dir/{i}").into()
                    } else {
                        format!("/work/print/annual-report-2026/page-{i:05}-photographs-and-comments.jpg").into()
                    }
                })
                .collect();
            let data = file_list_payloads(&paths);
            assert!(data.uri_list.len() <= MAX_FILE_BYTES);
            let copy = CopiedClipboard::file_selection(URI_LIST_MIME, &data.uri_list).unwrap();
            assert!(sender.send(CopiedClipboard::Text("older".into())));
            assert!(sender.send(copy));
            let expected = if count == 500 {
                assert!(paths_bytes(&paths).is_some());
                CopiedClipboard::Files(paths)
            } else {
                CopiedClipboard::FilesTooLarge
            };
            assert_eq!(
                receiver.recv_timeout(Duration::ZERO).unwrap(),
                Some(expected)
            );
        }
        let text = CopiedClipboard::Text("next".into());
        assert!(sender.send(text.clone()));
        assert_eq!(receiver.recv_timeout(Duration::ZERO).unwrap(), Some(text));
    }

    #[test]
    fn file_list_budget_matches_both_uris_and_lossy_text_at_the_boundary() {
        use crate::backend::clipboard_offer::file_list_payloads;
        use std::os::unix::ffi::OsStringExt as _;
        use std::path::PathBuf;

        assert_eq!(paths_bytes(&Vec::new()), Some(0));
        // Shorten one path by one byte (-3), then escape one more space
        // in both URIs (+4) to cross the limit by exactly one byte.
        for (long, spaces, extra) in [(367, 1, 0), (366, 2, 1)] {
            let paths: Vec<PathBuf> = (0..500)
                .map(|i| {
                    let mut raw = format!("/tmp/{i:03}/").into_bytes();
                    raw.resize(168 + usize::from(i < long), b'x');
                    if i == 0 {
                        raw[10..10 + spaces].fill(b' ');
                        raw.extend_from_slice("照".as_bytes());
                        raw.extend_from_slice(&[0xe2, 0x82]); // one replacement character
                    }
                    std::ffi::OsString::from_vec(raw).into()
                })
                .collect();
            let data = file_list_payloads(&paths);
            let bytes = data.uri_list.len() + data.gnome.len() + data.text.len();
            assert_eq!(bytes, MAX_FILE_BYTES + extra);
            assert_eq!(paths_bytes(&paths).is_some(), extra == 0);
        }
    }

    #[test]
    fn allocation_capacity_and_encoded_paths_are_bounded() {
        let queue = ServeQueue::default();
        assert!(!queue.send(RemoteServe::Text(String::with_capacity(MAX_TEXT_BYTES + 1))));
        let paths = vec![std::path::PathBuf::from(format!(
            "/{}",
            " ".repeat(MAX_FILE_BYTES / 8)
        ))];
        assert!(paths_bytes(&paths).is_none());
        let mut paths = Vec::with_capacity(MAX_FILE_LIST_ITEMS + 1);
        paths.push(std::path::PathBuf::from("/a"));
        assert!(paths_bytes(&paths).is_none());
    }
    #[test]
    fn byte_saturation_and_receiver_drop_close_queue() {
        let queue = Arc::new(ServeQueue::default());
        // Exercise the byte boundary without allocating half a gigabyte.
        lock(&queue.0).bytes = MAX_RETAINED_BYTES;
        assert!(!queue.send(RemoteServe::Text("x".into())));
        assert!(queue.aborted());
        let queue = Arc::new(ServeQueue::default());
        drop(ServeReceiver(queue.clone()));
        assert!(!queue.send(RemoteServe::Abandon { token: 1 }));
    }
    #[test]
    fn producer_panic_wakes_capture_waiter() {
        let (sender, receiver) = capture_channel();
        let worker = std::thread::spawn(move || {
            let _sender = sender;
            panic!("simulated watcher panic");
        });
        assert!(receiver.recv_timeout(Duration::from_secs(2)).is_err());
        assert!(worker.join().is_err());
    }
    #[test]
    fn normal_close_is_not_reported_as_abnormal_failure() {
        let queue = Arc::new(ServeQueue::default());
        let receiver = ServeReceiver(queue.clone());
        queue.close_normally();
        drop(receiver);
        assert!(!queue.aborted());
        assert!(!queue.send(RemoteServe::Abandon { token: 1 }));
    }
    #[test]
    fn normal_producer_drop_preserves_admitted_commands_for_shutdown() {
        let queue = Arc::new(ServeQueue::default());
        let producer = ServeProducer {
            queue: queue.clone(),
            wake: crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap(),
        };
        assert!(queue.send(RemoteServe::Announce {
            token: 1,
            kind: super::super::PendingKind::Png
        }));
        assert!(queue.send(RemoteServe::FulfilPng {
            ownership: None,
            token: 1,
            png: vec![1, 2, 3]
        }));
        drop(producer);
        assert!(!queue.aborted());
        assert!(!queue.send(RemoteServe::Abandon { token: 1 }));
        assert!(matches!(
            queue.pop(),
            Some(RemoteServe::Announce { token: 1, .. })
        ));
        assert!(matches!(
            queue.pop(),
            Some(RemoteServe::FulfilPng { token: 1, .. })
        ));
        assert!(!queue.has_backlog());
    }
    #[test]
    fn abort_during_handoff_cannot_be_marked_clean() {
        let queue = Arc::new(ServeQueue::default());
        let receiver = ServeReceiver(queue.clone());
        queue.close_sender();
        queue.abort();
        assert!(!queue.close_normally());
        drop(receiver);
        assert!(queue.aborted());
        assert!(lock(&queue.0).closed);
        assert!(!lock(&queue.0).finished);
    }
}

#[cfg(test)]
mod restriction_tests {
    use super::*;
    use crate::backend::clipboard_x11::{FileFulfilReceipt, PendingKind};

    #[test]
    fn restriction_reserved_fence_survives_full_queue_and_rejects_unpublished_files() {
        let queue = ServeQueue::default();
        let receipt = FileFulfilReceipt::default();
        assert!(queue.send(RemoteServe::FulfilFiles {
            ownership: None,
            token: 1,
            paths: vec!["/tmp/restriction-never-published".into()],
            receipt: receipt.clone()
        }));
        for token in 1..MAX_COMMANDS {
            assert!(queue.send(RemoteServe::Abandon {
                token: token as u64
            }));
        }
        let completed = queue.restrict(3).unwrap();
        assert!(!queue.aborted());
        assert!(receipt.rejected_unpublished());
        assert!(matches!(
            completed.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert!(queue.restrict(1).is_err());
        let (mask, acknowledged) = queue.take_restriction().unwrap();
        assert_eq!(mask, 3);
        assert!(matches!(
            completed.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        acknowledged.try_send(()).unwrap();
        completed.try_recv().unwrap();
        while let Some(request) = queue.pop() {
            assert!(matches!(request, RemoteServe::Abandon { .. }));
        }
        let late = FileFulfilReceipt::default();
        assert!(queue.send(RemoteServe::FulfilFiles {
            ownership: None,
            token: 1,
            paths: vec![],
            receipt: late.clone()
        }));
        assert!(late.rejected_unpublished());
        assert!(queue.pop().is_none());
        assert!(queue.restrict(7).is_err());
    }

    #[test]
    fn capture_gate_filters_queued_and_concurrent_old_generation_content() {
        let policy = RuntimeClipboardPolicy::new(7);
        let (sender, receiver) = capture_channel_with_policy(policy.clone());
        assert!(sender.send(CopiedClipboard::Files(vec![])));
        policy.narrow(3).unwrap();
        assert!(receiver.recv_timeout(Duration::ZERO).unwrap().is_none());
        let thread = std::thread::spawn(move || {
            for _ in 0..1000 {
                assert!(sender.send(CopiedClipboard::Files(vec![])));
            }
            assert!(sender.send(CopiedClipboard::Text("permitted".into())));
        });
        thread.join().unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::ZERO).unwrap(),
            Some(CopiedClipboard::Text("permitted".into()))
        );
    }

    #[test]
    fn narrowing_is_monotonic_and_aborted_fence_never_confirms() {
        let queue = ServeQueue::default();
        for mask in [3, 1, 0] {
            let ack = queue.restrict(mask).unwrap();
            assert_eq!(queue.policy().content(), mask);
            let (_, tx) = queue.take_restriction().unwrap();
            drop(tx);
            assert!(matches!(
                ack.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            ));
        }
        assert!(queue.restrict(1).is_err());
        assert!(queue.restrict(2).is_err());
        assert!(queue.send(RemoteServe::Announce {
            token: 3,
            kind: PendingKind::Png
        }));
        assert!(queue.pop().is_none());
        let ack = queue.restrict(0).unwrap();
        queue.abort();
        assert!(matches!(
            ack.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }
}
