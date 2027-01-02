//! Browser media has its own credit window. A TLS write completing only
//! means the kernel accepted the bytes. A browser receipt, after decode,
//! releases the credit. Slow receivers cannot queue unbounded old pictures.
use super::session::Reply;
use jwm::remote::{
    RemoteResult,
    phone_desktop::{PhoneVideo, VideoCrop, VideoPreset},
};
use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

const HEARTBEAT: Duration = Duration::from_millis(450);
const RECEIPT_LIMIT: Duration = Duration::from_secs(5);
const MAX_UNCONFIRMED_BYTES: usize = 512 * 1024;
const MAX_UNCONFIRMED: usize = 18;

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    stream: u32,
    sequence: u32,
    // Milliseconds behind the fastest arrival on this stream, measured
    // using differences between clocks, never their absolute origins.
    delay: u32,
    queue: u16,
    // Recent measured picture delivery rate in kbps. A browser that only
    // receives complete records cannot observe it and reports zero.
    #[serde(default)]
    rate: u32,
}

struct Pending {
    sequence: u32,
    sent: Instant,
    size: usize,
}

// A single jitter spike shouldn't restart every promotion. Observe a full
// interval with enough real pictures and at least 3/4 healthy receipts.
struct Recovery {
    start: Instant,
    total: u32,
    clear: u32,
}

struct Budget {
    pending: VecDeque<Pending>,
    last_receipt: Instant,
    preset: VideoPreset,
    changed: Instant,
    recovery: Option<Recovery>,
    promoted: bool,
    retry: Option<(VideoPreset, Instant)>,
}

impl Budget {
    #[cfg(test)]
    fn new(now: Instant) -> Self {
        Self::with_preset(now, VideoPreset::Normal)
    }

    fn with_preset(now: Instant, preset: VideoPreset) -> Self {
        Self {
            pending: VecDeque::new(),
            last_receipt: now,
            preset,
            changed: now,
            recovery: None,
            promoted: false,
            retry: None,
        }
    }

    #[cfg(any(feature = "remote-direct", test))]
    fn reset(&mut self, now: Instant, preset: VideoPreset) {
        self.pending.clear();
        self.last_receipt = now;
        self.preset = preset;
        self.changed = now;
        self.recovery = None;
        self.promoted = false;
        self.retry = None;
    }

    fn has_credit(&self) -> bool {
        // Bound the *time* in flight as well as bytes. In particular, do
        // not fill a slow link with deltas behind an oversized IDR.
        let bytes = (self.preset.kbps() as usize * 280 / 8).min(MAX_UNCONFIRMED_BYTES);
        self.pending.len() < MAX_UNCONFIRMED
            && self.pending.iter().map(|p| p.size).sum::<usize>() < bytes
    }

    fn can_promote(&self, rate: u32) -> bool {
        use VideoPreset::*;
        // A low queue on a healthy 480 kbps stream is not evidence that
        // the next 1.4 Mbps tier will fit. Keep the receipt-based fallback
        // when the transport coalesces every frame.
        let next = match self.preset {
            Constrained => Reduced,
            Reduced => Normal,
            Normal | Smooth => Smooth,
        };
        rate == 0 || rate >= next.kbps()
    }

    fn adapt(&mut self, now: Instant, congested: bool, clear: bool) {
        use VideoPreset::*;
        let next = if congested {
            self.recovery = None;
            if now.duration_since(self.changed) < Duration::from_millis(650) {
                return;
            }
            if self.promoted && now.duration_since(self.changed) < Duration::from_secs(3) {
                // This tier just filled the connection. Don't inject another
                // large keyframe as soon as the lower rate starts working.
                self.retry = Some((self.preset, now + Duration::from_secs(8)));
            }
            match self.preset {
                Smooth => Normal,
                Normal => Reduced,
                Reduced | Constrained => Constrained,
            }
        } else {
            if self.preset == Smooth {
                return;
            }
            let window = self.recovery.get_or_insert(Recovery {
                start: now,
                total: 0,
                clear: 0,
            });
            window.total += 1;
            window.clear += u32::from(clear);
            if now.duration_since(window.start) < Duration::from_secs(3) {
                return;
            }
            let healthy = window.total >= 6 && window.clear * 4 >= window.total * 3;
            self.recovery = None;
            if !healthy {
                return;
            }
            match self.preset {
                Constrained => Reduced,
                Reduced => Normal,
                Normal | Smooth => Smooth,
            }
        };
        if !congested
            && self
                .retry
                .is_some_and(|(preset, at)| preset == next && now < at)
        {
            return;
        }
        if self.preset != next {
            self.promoted = !congested;
            self.preset = next;
            self.changed = now;
        }
    }

    fn confirm(&mut self, receipt: Receipt, now: Instant) -> bool {
        let Some(index) = self
            .pending
            .iter()
            .position(|p| p.sequence == receipt.sequence)
        else {
            return false;
        };
        let age = now.saturating_duration_since(self.pending[index].sent);
        let pictures = self.pending.drain(..=index).any(|p| p.size > HEADER);
        self.last_receipt = now;
        if !pictures {
            // Idle heartbeats release credit, but do not measure throughput.
            self.recovery = None;
            return true;
        }
        let congested =
            receipt.delay > 200 || receipt.queue > 4 || age > Duration::from_millis(420);
        // Account for browser receipt batching (85 ms) and a typical
        // 100 ms round trip in addition to decoding and scheduling jitter.
        let clear = receipt.delay < 125
            && receipt.queue <= 1
            && age < Duration::from_millis(265)
            && self.can_promote(receipt.rate);
        self.adapt(now, congested, clear);
        true
    }
}

fn next_stream_id(previous: u32) -> u32 {
    let candidate = rand::random::<u32>().max(1);
    if candidate == previous {
        previous.wrapping_add(1).max(1)
    } else {
        candidate
    }
}

// One Arc per subscriber. Only the worker holds a strong reference. A
// replacement, disconnect or revocation invalidates it on the owner thread.
pub(super) struct Subscription {
    check_layout: AtomicBool,
    id: AtomicU32,
    generation: AtomicU64,
    paused: AtomicBool,
    revoked: AtomicBool,
    crop: Mutex<Option<VideoCrop>>,
    budget: Mutex<Budget>,
}

impl Subscription {
    #[cfg(any(feature = "remote-direct", test))]
    pub(super) fn new(check_layout: bool) -> Arc<Self> {
        Self::with_options(check_layout, None, VideoPreset::Normal)
    }

    pub(super) fn with_options(
        check_layout: bool,
        crop: Option<VideoCrop>,
        preset: VideoPreset,
    ) -> Arc<Self> {
        Arc::new(Self {
            check_layout: AtomicBool::new(check_layout || crop.is_some()),
            id: AtomicU32::new(next_stream_id(0)),
            generation: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            crop: Mutex::new(crop),
            budget: Mutex::new(Budget::with_preset(Instant::now(), preset)),
        })
    }

    pub(super) fn check_layout(&self) -> bool {
        self.check_layout.load(Ordering::Acquire)
    }

    pub(super) fn crop(&self) -> Option<VideoCrop> {
        *self.crop.lock().unwrap()
    }

    pub(super) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    pub(super) fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub(super) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }

    /// Pause video frame delivery on a WebRTC direct path while keeping the
    /// DataChannel alive for low-latency input during zoomed Detail JPEG viewing.
    #[cfg(any(feature = "remote-direct", test))]
    pub(super) fn pause(&self) {
        let mut budget = self.budget.lock().unwrap();
        self.paused.store(true, Ordering::Release);
        let old = self.id.load(Ordering::Acquire);
        self.id.store(next_stream_id(old), Ordering::Release);
        budget.pending.clear();
    }

    /// Resume or switch monitor on an active WebRTC direct path: bumps stream
    /// ID & generation so the next packet starts cleanly at sequence 1 with IDR.
    #[cfg(any(feature = "remote-direct", test))]
    pub(super) fn reconfigure(
        &self,
        crop: Option<VideoCrop>,
        preset: VideoPreset,
        check_layout: bool,
    ) {
        let mut budget = self.budget.lock().unwrap();
        *self.crop.lock().unwrap() = crop;
        self.check_layout
            .store(check_layout || crop.is_some(), Ordering::Release);
        self.paused.store(false, Ordering::Release);
        let old = self.id.load(Ordering::Acquire);
        self.id.store(next_stream_id(old), Ordering::Release);
        budget.reset(Instant::now(), preset);
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn feedback(&self, receipt: Receipt) -> bool {
        let mut budget = self.budget.lock().unwrap();
        if self.revoked.load(Ordering::Acquire) || self.paused.load(Ordering::Acquire) {
            return false;
        }
        self.id.load(Ordering::Acquire) == receipt.stream && budget.confirm(receipt, Instant::now())
    }
}

// Wire record, big endian. u32 payload bytes, u32 subscription, u32 sequence,
// u32 capture milliseconds, u16 status/kind, u16 target fps, u32 target kb/s.
// Kind 0 is an idle heartbeat, 1 an Annex B IDR, 2 a delta. HTTP status
// codes inside an established stream end it without reusing stale pixels.
const HEADER: usize = 24;
const MAX_UNIT: usize = 4 * 1024 * 1024;

// Occasionally put the header in its own transport chunk. The browser
// can time the delivery of real picture bytes without padding, synthetic
// traffic or synchronized clocks. Both paths use the same record format.
pub(super) fn segments(record: &[u8]) -> impl Iterator<Item = &[u8]> {
    let split = record.len() >= HEADER + 2048
        && u16::from_be_bytes([record[18], record[19]]) < 60
        && record[11].is_multiple_of(4);
    let (a, b) = record.split_at(if split { HEADER } else { record.len() });
    [a, b].into_iter().filter(|part| !part.is_empty())
}

pub(super) struct Video {
    pub(super) subscription: Arc<Subscription>,
    encoder: Option<PhoneVideo>,
    preset: VideoPreset,
    generation: u64,
    sequence: u32,
    revision: u64,
    start: Instant,
    last_packet: Option<Instant>,
    pub(super) next: Instant,
    retry_capture: bool,
    pub(super) finished: bool,
}

impl Video {
    pub(super) fn new(subscription: Arc<Subscription>) -> Self {
        let start = Instant::now();
        let preset = subscription.budget.lock().unwrap().preset;
        let generation = subscription.generation.load(Ordering::Acquire);
        Self {
            subscription,
            encoder: None,
            preset,
            generation,
            sequence: 0,
            revision: 0,
            start,
            last_packet: None,
            next: start,
            retry_capture: false,
            finished: false,
        }
    }

    pub(super) fn poll(
        &mut self,
        sample: impl FnOnce(&Arc<Subscription>, u64) -> RemoteResult<Reply>,
    ) -> RemoteResult<Option<Vec<u8>>> {
        self.poll_at(Instant::now(), sample)
    }

    fn poll_at(
        &mut self,
        now: Instant,
        sample: impl FnOnce(&Arc<Subscription>, u64) -> RemoteResult<Reply>,
    ) -> RemoteResult<Option<Vec<u8>>> {
        if self.finished || now < self.next {
            return Ok(None);
        }
        let current_gen = self.subscription.generation.load(Ordering::Acquire);
        if current_gen != self.generation {
            self.generation = current_gen;
            self.encoder = None;
            self.sequence = 0;
            self.revision = 0;
            self.last_packet = None;
            self.retry_capture = false;
            self.start = now;
        }
        let (preset, stream_id) = {
            let mut budget = self.subscription.budget.lock().unwrap();
            let elapsed = now.duration_since(budget.last_receipt);
            if elapsed >= RECEIPT_LIMIT {
                return Err("phone video receipt timeout".into());
            }
            if !budget.has_credit() {
                if elapsed > Duration::from_millis(320) {
                    budget.adapt(now, true, false);
                }
                self.next = now + Duration::from_millis(12);
                return Ok(None);
            }
            (budget.preset, self.subscription.id.load(Ordering::Acquire))
        };
        let crop = self.subscription.crop();
        self.next = now + Duration::from_secs_f64(1.0 / f64::from(preset.fps()));
        let retrying = std::mem::take(&mut self.retry_capture);
        let mut kind = 0u16;
        let mut data = Vec::new();
        match sample(&self.subscription, self.revision)? {
            Reply::Pixels(revision, image) => {
                if self.preset != preset {
                    if !self
                        .encoder
                        .as_mut()
                        .is_some_and(|encoder| encoder.set_preset(preset))
                    {
                        self.encoder = Some(PhoneVideo::new(preset)?);
                    }
                    self.preset = preset;
                } else if self.encoder.is_none() {
                    self.encoder = Some(PhoneVideo::new(preset)?);
                }
                let encoder = self.encoder.as_mut().unwrap();
                // If rate control skipped the frame, keep requesting the
                // latest snapshot. Never lose the final change on idle.
                if let Some((key, bytes)) = encoder.encode_cropped(&image, crop)? {
                    if bytes.is_empty() || bytes.len() > MAX_UNIT {
                        return Err("invalid video unit".into());
                    }
                    kind = if key { 1 } else { 2 };
                    self.revision = revision;
                    data = bytes;
                }
            }
            Reply::VideoDeferred(due) => {
                // Dispatch jitter can put a poll just inside the shared 15 ms
                // capture interval. Wait on the subscriber thread, at most
                // once per frame even when another subscriber wins the race.
                if !retrying && due > now && due < self.next {
                    self.next = due;
                    self.retry_capture = true;
                }
            }
            Reply::Status(204) => {}
            Reply::Status(code) => {
                kind = code;
                self.finished = true;
            }
            _ => return Err("invalid phone video reply".into()),
        };
        if kind == 0
            && self
                .last_packet
                .is_some_and(|t| now.duration_since(t) < HEARTBEAT)
        {
            return Ok(None);
        }
        self.last_packet = Some(now);
        self.sequence += 1;
        let mut packet = Vec::with_capacity(HEADER + data.len());
        packet.extend_from_slice(&(data.len() as u32).to_be_bytes());
        packet.extend_from_slice(&stream_id.to_be_bytes());
        packet.extend_from_slice(&self.sequence.to_be_bytes());
        packet
            .extend_from_slice(&(now.duration_since(self.start).as_millis() as u32).to_be_bytes());
        packet.extend_from_slice(&kind.to_be_bytes());
        packet.extend_from_slice(&(preset.fps() as u16).to_be_bytes());
        packet.extend_from_slice(&preset.kbps().to_be_bytes());
        packet.extend_from_slice(&data);
        self.subscription
            .budget
            .lock()
            .unwrap()
            .pending
            .push_back(Pending {
                sequence: self.sequence,
                sent: now,
                size: packet.len(),
            });
        Ok(Some(packet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_capture_retries_once_at_the_deadline_without_spending_credit() {
        let mut video = Video::new(Subscription::new(false));
        video.subscription.budget.lock().unwrap().preset = VideoPreset::Smooth;
        let now = video.start;
        video.last_packet = Some(now);
        let due = now + Duration::from_millis(2);
        let deferred = |_: &Arc<Subscription>, _| Ok(Reply::VideoDeferred(due));
        assert!(video.poll_at(now, deferred).unwrap().is_none());
        assert_eq!(video.next, due);
        assert!(
            video
                .poll_at(now, |_, _| panic!("early capture"))
                .unwrap()
                .is_none()
        );

        // A second client sampled just before this retry. Avoid a tight loop.
        assert!(
            video
                .poll_at(due, |_, _| Ok(Reply::VideoDeferred(
                    due + Duration::from_millis(1)
                )))
                .unwrap()
                .is_none()
        );
        assert_eq!(video.next, due + Duration::from_secs_f64(1.0 / 60.0));
        assert!(video.subscription.budget.lock().unwrap().pending.is_empty());

        // A deferred sample must not suppress an idle stream heartbeat.
        let idle = now + HEARTBEAT;
        let next = idle + Duration::from_millis(3);
        let heartbeat = video
            .poll_at(idle, |_, _| Ok(Reply::VideoDeferred(next)))
            .unwrap()
            .unwrap();
        assert_eq!(heartbeat.len(), HEADER);
        assert_eq!(video.next, next);
        let mut budget = video.subscription.budget.lock().unwrap();
        assert_eq!(budget.pending.len(), 1);
        budget.pending[0].size = MAX_UNCONFIRMED_BYTES;
        drop(budget);
        assert!(
            video
                .poll_at(next, |_, _| panic!("no credit"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn only_a_real_outstanding_receipt_returns_credit() {
        let now = Instant::now();
        let mut budget = Budget::new(now);
        let receipt = Receipt {
            stream: 7,
            sequence: 2,
            delay: 0,
            queue: 0,
            rate: 0,
        };
        for sequence in 1..=2 {
            budget.pending.push_back(Pending {
                sequence,
                sent: now,
                size: MAX_UNCONFIRMED_BYTES / 2,
            });
        }
        assert!(!budget.has_credit());
        assert!(!budget.confirm(
            Receipt {
                sequence: 3,
                ..receipt
            },
            now
        ));
        assert!(!budget.has_credit());
        assert!(budget.confirm(receipt, now));
        assert!(budget.has_credit());
        assert!(!budget.confirm(receipt, now));
    }

    #[test]
    fn a_slow_link_does_not_queue_deltas_behind_a_large_keyframe() {
        let now = Instant::now();
        let mut budget = Budget::new(now);
        budget.pending.push_back(Pending {
            sequence: 1,
            sent: now,
            size: 62_000,
        });
        assert!(budget.has_credit());
        budget.preset = VideoPreset::Reduced;
        assert!(!budget.has_credit());
        budget.preset = VideoPreset::Constrained;
        assert!(!budget.has_credit());
    }

    #[test]
    fn low_delay_alone_does_not_overrun_measured_capacity() {
        let now = Instant::now();
        let mut budget = Budget::new(now);
        budget.preset = VideoPreset::Constrained;
        for sequence in 1..=34 {
            let sent = now + Duration::from_millis(u64::from(sequence) * 200);
            budget.pending.push_back(Pending {
                sequence,
                sent,
                size: 4096,
            });
            let receipt = Receipt {
                stream: 7,
                sequence,
                delay: 30,
                queue: 0,
                rate: if sequence <= 16 { 850 } else { 1700 },
            };
            assert!(budget.confirm(receipt, sent + Duration::from_millis(170)));
            if sequence <= 16 {
                assert_eq!(budget.preset, VideoPreset::Constrained);
            }
        }
        assert_eq!(budget.preset, VideoPreset::Reduced);
    }

    #[test]
    fn timing_a_sample_preserves_the_original_stream_bytes() {
        let mut record = vec![1; HEADER + 4096];
        record[8..12].copy_from_slice(&260_u32.to_be_bytes());
        record[18..20].copy_from_slice(&24_u16.to_be_bytes());
        let blocks: Vec<_> = segments(&record).collect();
        assert_eq!(blocks[0].len(), HEADER);
        assert_eq!(blocks.concat(), record);
        record[19] = 60;
        assert_eq!(segments(&record).count(), 1);
        assert_eq!(segments(&record[..HEADER]).count(), 1);
    }

    #[test]
    fn downgrade_quickly_and_wait_for_sustained_recovery() {
        let start = Instant::now();
        let mut budget = Budget::new(start);
        let at = |ms| start + Duration::from_millis(ms);
        budget.adapt(at(700), true, false);
        assert_eq!(budget.preset, VideoPreset::Reduced);
        budget.adapt(at(800), true, false);
        assert_eq!(budget.preset, VideoPreset::Reduced);
        budget.adapt(at(1400), true, false);
        assert_eq!(budget.preset, VideoPreset::Constrained);
        for i in 0..=15 {
            budget.adapt(at(1500 + i * 200), false, i % 2 == 0);
        }
        assert_eq!(budget.preset, VideoPreset::Constrained);
        for (start, expected) in [
            (4700, VideoPreset::Reduced),
            (7900, VideoPreset::Normal),
            (11100, VideoPreset::Smooth),
        ] {
            for i in 0..=15 {
                budget.adapt(at(start + i * 200), false, i % 5 != 2);
            }
            assert_eq!(budget.preset, expected);
        }
    }

    #[test]
    fn failed_upgrade_backs_off_without_blocking_a_lower_tier() {
        let start = Instant::now();
        let mut budget = Budget::new(start);
        let at = |ms| start + Duration::from_millis(ms);
        for i in 0..=15 {
            budget.adapt(at(i * 200), false, true);
        }
        assert_eq!(budget.preset, VideoPreset::Smooth);
        budget.adapt(at(4000), true, false);
        budget.adapt(at(4800), true, false);
        assert_eq!(budget.preset, VideoPreset::Reduced);
        for i in 0..=15 {
            budget.adapt(at(5000 + i * 200), false, true);
        }
        assert_eq!(budget.preset, VideoPreset::Normal);
        for i in 0..=15 {
            budget.adapt(at(8200 + i * 200), false, true);
        }
        assert_eq!(budget.preset, VideoPreset::Normal);
        for i in 0..=15 {
            budget.adapt(at(11400 + i * 200), false, true);
        }
        assert_eq!(budget.preset, VideoPreset::Smooth);
    }

    #[test]
    fn heartbeat_only_intervals_do_not_raise_the_video_rate() {
        let start = Instant::now();
        let mut budget = Budget::new(start);
        for sequence in 1..=12 {
            let sent = start + Duration::from_millis(u64::from(sequence) * 450);
            budget.pending.push_back(Pending {
                sequence,
                sent,
                size: HEADER,
            });
            assert!(budget.confirm(
                Receipt {
                    stream: 7,
                    sequence,
                    delay: 0,
                    queue: 0,
                    rate: 0,
                },
                sent + Duration::from_millis(100)
            ));
        }
        assert_eq!(budget.preset, VideoPreset::Normal);
        assert!(budget.pending.is_empty());
    }

    #[test]
    fn same_dimension_preset_switch_emits_delta_while_resolution_change_emits_idr() {
        let sub = Subscription::new(false);
        let mut video = Video::new(sub.clone());
        let mut image = image::RgbImage::from_pixel(320, 180, image::Rgb([16, 24, 32]));
        let mut now = video.start;

        let poll_frame = |video: &mut Video, now: Instant, rev: u64, img: &image::RgbImage| {
            let shared = Arc::new(img.clone());
            let packet = video
                .poll_at(now, |_, _| Ok(Reply::Pixels(rev, shared.clone())))
                .unwrap()
                .unwrap();
            let kind = u16::from_be_bytes([packet[16], packet[17]]);
            let fps = u16::from_be_bytes([packet[18], packet[19]]);
            let kbps = u32::from_be_bytes([packet[20], packet[21], packet[22], packet[23]]);
            (kind, fps, kbps)
        };

        // Initial Normal frame must be an IDR (kind 1).
        assert_eq!(poll_frame(&mut video, now, 1, &image), (1, 30, 3800));

        // Promote to Smooth (same 1280x960 max bounds): must emit a delta (kind 2).
        sub.budget.lock().unwrap().preset = VideoPreset::Smooth;
        now += Duration::from_millis(60);
        for x in 10..30 {
            for y in 10..30 {
                image.put_pixel(x, y, image::Rgb([220, 200, 180]));
            }
        }
        assert_eq!(poll_frame(&mut video, now, 2, &image), (2, 60, 6000));

        // Downgrade back to Normal (same bounds): must still emit a delta (kind 2).
        sub.budget.lock().unwrap().preset = VideoPreset::Normal;
        now += Duration::from_millis(60);
        for x in 40..60 {
            for y in 10..30 {
                image.put_pixel(x, y, image::Rgb([40, 200, 120]));
            }
        }
        assert_eq!(poll_frame(&mut video, now, 3, &image), (2, 30, 3800));

        // Downgrade to Reduced (different bounds): must recreate encoder and emit IDR (kind 1).
        sub.budget.lock().unwrap().preset = VideoPreset::Reduced;
        now += Duration::from_millis(60);
        for x in 70..90 {
            for y in 10..30 {
                image.put_pixel(x, y, image::Rgb([200, 60, 80]));
            }
        }
        assert_eq!(poll_frame(&mut video, now, 4, &image), (1, 24, 1400));
    }

    #[test]
    fn seeded_preset_starts_at_requested_tier_instead_of_normal() {
        let sub = Subscription::with_options(false, None, VideoPreset::Reduced);
        let mut video = Video::new(sub);
        let image = Arc::new(image::RgbImage::from_pixel(
            320,
            180,
            image::Rgb([20, 40, 60]),
        ));
        let packet = video
            .poll_at(video.start, |_, _| Ok(Reply::Pixels(1, image.clone())))
            .unwrap()
            .unwrap();
        let kind = u16::from_be_bytes([packet[16], packet[17]]);
        let fps = u16::from_be_bytes([packet[18], packet[19]]);
        let kbps = u32::from_be_bytes([packet[20], packet[21], packet[22], packet[23]]);
        assert_eq!((kind, fps, kbps), (1, 24, 1400));
    }

    #[test]
    fn pause_and_reconfigure_bump_stream_id_reset_sequence_and_fail_closed_on_stale_feedback() {
        let left = VideoCrop {
            layout_width: 640,
            layout_height: 180,
            x: 0,
            y: 0,
            width: 320,
            height: 180,
        };
        let right = VideoCrop {
            layout_width: 640,
            layout_height: 180,
            x: 320,
            y: 0,
            width: 320,
            height: 180,
        };
        let sub = Subscription::with_options(true, Some(left), VideoPreset::Normal);
        let mut video = Video::new(sub.clone());
        let image = Arc::new(image::RgbImage::from_pixel(
            640,
            180,
            image::Rgb([30, 50, 70]),
        ));
        let first = video
            .poll_at(video.start, |_, _| Ok(Reply::Pixels(1, image.clone())))
            .unwrap()
            .unwrap();
        let first_stream = u32::from_be_bytes([first[4], first[5], first[6], first[7]]);
        let first_seq = u32::from_be_bytes([first[8], first[9], first[10], first[11]]);
        assert_eq!(first_seq, 1);

        // Pausing invalidates late receipts from the pre-pause stream.
        sub.pause();
        assert!(sub.is_paused());
        assert!(!sub.feedback(Receipt {
            stream: first_stream,
            sequence: 1,
            delay: 0,
            queue: 0,
            rate: 0,
        }));

        // Reconfiguring resumes on a new monitor crop with a fresh stream ID,
        // sequence 1, and an IDR frame.
        sub.reconfigure(Some(right), VideoPreset::Constrained, true);
        assert!(!sub.is_paused());
        assert_eq!(sub.crop(), Some(right));
        let resumed_at = video.next + Duration::from_millis(50);
        let resumed = video
            .poll_at(resumed_at, |_, _| Ok(Reply::Pixels(1, image.clone())))
            .unwrap()
            .unwrap();
        let resumed_stream = u32::from_be_bytes([resumed[4], resumed[5], resumed[6], resumed[7]]);
        let resumed_seq = u32::from_be_bytes([resumed[8], resumed[9], resumed[10], resumed[11]]);
        let resumed_kind = u16::from_be_bytes([resumed[16], resumed[17]]);
        let resumed_kbps = u32::from_be_bytes([resumed[20], resumed[21], resumed[22], resumed[23]]);
        assert_ne!(resumed_stream, first_stream);
        assert_eq!((resumed_seq, resumed_kind, resumed_kbps), (1, 1, 480));

        // Valid feedback on the resumed stream succeeds, then revocation rejects it.
        assert!(sub.feedback(Receipt {
            stream: resumed_stream,
            sequence: 1,
            delay: 10,
            queue: 0,
            rate: 0,
        }));
        sub.revoke();
        assert!(!sub.feedback(Receipt {
            stream: resumed_stream,
            sequence: 1,
            delay: 10,
            queue: 0,
            rate: 0,
        }));
    }
}
