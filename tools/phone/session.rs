//! Own the desktop connections on one thread. A stalled TLS client must never
//! prevent an automatic button release or extend the lifetime of a grant.
use super::{
    PhoneWindow,
    device::{Device, Proof},
    http::Request,
    lock::LockGuard,
    media::{Receipt, Subscription},
    permissions::Permissions,
    services::Services,
    shortcuts::{self, NativeInput},
};
#[cfg(test)]
use jwm::remote::phone_desktop::PhoneFrames;
use jwm::remote::{
    RemoteResult,
    key::generate_session_key,
    phone_desktop::{
        MAX_PHONE_TEXT_CHARS, PhoneDesktop, PhoneInput, PhoneLayout, PhoneQuality, PhoneViews,
        VideoCrop, VideoPreset, encode_phone_jpeg,
    },
};
use serde::Deserialize;
use std::sync::{
    Arc, Mutex, RwLock, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub(super) const PAIR_WINDOW: Duration = Duration::from_secs(120);
pub(super) const SESSION_LIMIT: Duration = Duration::from_secs(30 * 60);
pub(super) const IDLE: Duration = Duration::from_secs(90);
const INPUT_LEASE: Duration = Duration::from_secs(4);
const LOCK_POLL: Duration = Duration::from_millis(250);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StreamOptions {
    #[serde(default)]
    pub(super) monitor: Option<usize>,
    #[serde(default)]
    pub(super) rtt_ms: Option<u32>,
    #[serde(default)]
    pub(super) save_data: bool,
}

/// Off-thread JPEG compression task executed on a transport worker thread so
/// 2560×1920 Q92 encoding never stalls the session owner thread.
pub(super) struct JpegJob {
    image: Arc<image::RgbImage>,
    source_revision: u64,
    quality: PhoneQuality,
    confirmed: Option<u32>,
    now: Instant,
    cache: Arc<Mutex<FrameCache>>,
}

impl JpegJob {
    pub(super) fn finish(self) -> RemoteResult<Reply> {
        let bytes = encode_phone_jpeg(&self.image, self.quality)?;
        Ok(self.cache.lock().unwrap().commit_encoded(
            self.now,
            self.source_revision,
            self.quality,
            bytes,
            self.confirmed,
        ))
    }
}

pub(super) enum Reply {
    Status(u16),
    Json(Vec<u8>),
    Jpeg(u32, Arc<Vec<u8>>),
    EncodeJpeg(JpegJob),
    Stream(Arc<Subscription>),
    #[cfg(feature = "remote-direct")]
    Direct(Arc<Subscription>, std::net::Ipv4Addr, Vec<u8>),
    Pixels(u64, Arc<image::RgbImage>),
    VideoDeferred(Instant),
    Service(Arc<Services>, String, Vec<u8>),
    Audio(Arc<Services>, Arc<()>),
    Claim(std::os::unix::net::UnixStream),
}

#[derive(Default)]
struct FrameCache {
    revision: u32,
    overview: Option<CachedJpeg>,
    detail: Option<CachedJpeg>,
}

struct CachedJpeg {
    id: u32,
    source_revision: u64,
    quality: PhoneQuality,
    last_sent: Option<Instant>,
    jpeg: Arc<Vec<u8>>,
}

fn quality_satisfies(cached: PhoneQuality, requested: PhoneQuality) -> bool {
    matches!(
        (cached, requested),
        (PhoneQuality::Detail, PhoneQuality::Detail)
            | (
                PhoneQuality::Standard,
                PhoneQuality::Standard | PhoneQuality::DataSaver
            )
            | (PhoneQuality::DataSaver, PhoneQuality::DataSaver)
    )
}

impl FrameCache {
    fn with_revision(revision: u32) -> Self {
        Self {
            revision,
            overview: None,
            detail: None,
        }
    }

    fn serve_slot(slot: &mut Option<CachedJpeg>, now: Instant, confirmed: Option<u32>) -> Reply {
        let Some(current) = slot else {
            return Reply::Status(204);
        };
        // New phones acknowledge only a decoded image. Keep the periodic
        // resend for clients without frame confirmations.
        let resend = match confirmed {
            Some(id) => id != current.id,
            None => current
                .last_sent
                .is_none_or(|sent| now.duration_since(sent) >= Duration::from_secs(3)),
        };
        if current.last_sent.is_some() && !resend {
            return Reply::Status(204);
        }
        current.last_sent = Some(now);
        Reply::Jpeg(current.id, current.jpeg.clone())
    }

    /// Return a cached JPEG (or 204 if unchanged) without encoding when the
    /// requested `(source_revision, quality)` is already available.
    fn lookup_cached(
        &mut self,
        now: Instant,
        source_revision: u64,
        quality: PhoneQuality,
        confirmed: Option<u32>,
    ) -> Option<Reply> {
        let slot = if quality == PhoneQuality::Detail {
            &mut self.detail
        } else {
            &mut self.overview
        };
        let ready = slot.as_ref().is_some_and(|cached| {
            cached.source_revision == source_revision && quality_satisfies(cached.quality, quality)
        });
        ready.then(|| Self::serve_slot(slot, now, confirmed))
    }

    /// Commit an off-thread encoded JPEG, preserving monotonic frame IDs and
    /// never overwriting a newer source revision with an older worker's output.
    fn commit_encoded(
        &mut self,
        now: Instant,
        source_revision: u64,
        quality: PhoneQuality,
        image: Vec<u8>,
        confirmed: Option<u32>,
    ) -> Reply {
        let slot = if quality == PhoneQuality::Detail {
            &mut self.detail
        } else {
            &mut self.overview
        };
        if let Some(existing) = slot.as_mut() {
            if existing.source_revision > source_revision {
                return Self::serve_slot(slot, now, confirmed);
            }
            if existing.source_revision == source_revision
                && quality_satisfies(existing.quality, quality)
            {
                return Self::serve_slot(slot, now, confirmed);
            }
            if *existing.jpeg == image {
                existing.source_revision = source_revision;
                existing.quality = quality;
                return Self::serve_slot(slot, now, confirmed);
            }
        }
        self.revision = self.revision.wrapping_add(1).max(1);
        *slot = Some(CachedJpeg {
            id: self.revision,
            source_revision,
            quality,
            last_sent: None,
            jpeg: Arc::new(image),
        });
        Self::serve_slot(slot, now, confirmed)
    }

    #[cfg(test)]
    fn update(
        slot: &mut Option<CachedJpeg>,
        revision: &mut u32,
        quality: PhoneQuality,
        image: Option<Vec<u8>>,
    ) {
        let Some(image) = image else {
            // The desktop changed while nobody was watching this rendition.
            *slot = None;
            return;
        };
        if slot.as_ref().is_some_and(|old| *old.jpeg == image) {
            return;
        }
        // Both views share one sequence. An overview confirmation must never
        // suppress a sharper JPEG, even on a completely static desktop.
        *revision = revision.wrapping_add(1).max(1);
        *slot = Some(CachedJpeg {
            id: *revision,
            source_revision: u64::from(*revision),
            quality,
            last_sent: None,
            jpeg: Arc::new(image),
        });
    }

    #[cfg(test)]
    fn reply(
        &mut self,
        now: Instant,
        frames: PhoneFrames,
        detail: bool,
        confirmed: Option<u32>,
    ) -> Reply {
        if frames.overview.is_some() || frames.detail.is_some() {
            Self::update(
                &mut self.overview,
                &mut self.revision,
                PhoneQuality::Standard,
                frames.overview,
            );
            Self::update(
                &mut self.detail,
                &mut self.revision,
                PhoneQuality::Detail,
                frames.detail,
            );
        }
        let slot = if detail {
            &mut self.detail
        } else {
            &mut self.overview
        };
        Self::serve_slot(slot, now, confirmed)
    }
}

/// Lightweight shared registry routing video `/feedback` receipts directly to
/// active subscriptions off the owner `mpsc` queue. Fails closed to the owner
/// thread whenever a session is blocked, expired, revoked, or unauthenticated.
pub(super) struct FeedbackRegistry {
    blocked: AtomicBool,
    entries: RwLock<Vec<FeedbackEntry>>,
}

struct FeedbackEntry {
    token: Zeroizing<String>,
    epoch: Instant,
    last_ms: Arc<AtomicU64>,
    until: Instant,
    subscription: Weak<Subscription>,
    #[cfg(feature = "remote-direct")]
    direct_allowed: bool,
}

impl FeedbackEntry {
    fn is_expired(&self, now: Instant) -> bool {
        if now >= self.until {
            return true;
        }
        let last = self.epoch + Duration::from_millis(self.last_ms.load(Ordering::Acquire));
        now.saturating_duration_since(last) >= IDLE
    }

    fn touch(&self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.epoch)
            .as_millis()
            .min(u64::MAX as u128) as u64;
        self.last_ms.fetch_max(elapsed, Ordering::AcqRel);
    }
}

impl FeedbackRegistry {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            blocked: AtomicBool::new(false),
            entries: RwLock::new(Vec::new()),
        })
    }

    #[cfg(test)]
    pub(super) fn register_test(&self, token: &str, sub: &Arc<Subscription>) {
        let now = Instant::now();
        self.entries.write().unwrap().push(FeedbackEntry {
            token: Zeroizing::new(token.to_owned()),
            epoch: now,
            last_ms: Arc::new(AtomicU64::new(0)),
            until: now + SESSION_LIMIT,
            subscription: Arc::downgrade(sub),
            #[cfg(feature = "remote-direct")]
            direct_allowed: true,
        });
    }

    fn is_blocked(&self) -> bool {
        self.blocked.load(Ordering::Acquire)
    }

    fn sync(&self, blocked: bool, clients: &[Client]) {
        self.blocked.store(blocked, Ordering::Release);
        let mut list = Vec::with_capacity(clients.len());
        for client in clients {
            if client.video.upgrade().is_none() {
                continue;
            }
            if let Grant::Paired {
                token,
                epoch,
                last_ms,
                until,
                ..
            } = &client.grant
            {
                list.push(FeedbackEntry {
                    token: token.clone(),
                    epoch: *epoch,
                    last_ms: last_ms.clone(),
                    until: *until,
                    subscription: client.video.clone(),
                    #[cfg(feature = "remote-direct")]
                    direct_allowed: client.control
                        && client.received_frame
                        && client.permissions.direct.is_some(),
                });
            }
        }
        *self.entries.write().unwrap() = list;
    }

    fn close(&self) {
        self.blocked.store(true, Ordering::Release);
        let mut entries = self.entries.write().unwrap();
        for entry in entries.drain(..) {
            if let Some(sub) = entry.subscription.upgrade() {
                sub.revoke();
            }
        }
    }

    /// Fast-path for HTTP `POST /feedback`. Returns `Some(status)` only when
    /// the bearer matches an active, non-expired, non-blocked video subscriber;
    /// otherwise returns `None` so the caller falls back to the owner thread.
    pub(super) fn handle_http(&self, bearer: Option<&str>, body: &[u8]) -> Option<u16> {
        if self.blocked.load(Ordering::Acquire) {
            return None;
        }
        let supplied = bearer?;
        let now = Instant::now();
        let entries = self.entries.read().unwrap();
        let entry = entries
            .iter()
            .find(|e| bool::from(e.token.as_bytes().ct_eq(supplied.as_bytes())))?;
        if entry.is_expired(now) {
            return None;
        }
        let sub = entry.subscription.upgrade()?;
        if sub.is_revoked() {
            return None;
        }
        let Ok(receipt) = serde_json::from_slice::<Receipt>(body) else {
            return Some(400);
        };
        if sub.feedback(receipt) {
            entry.touch(now);
            Some(204)
        } else {
            Some(409)
        }
    }

    /// Fast-path for WebRTC DataChannel `op: "feedback"`. Returns `None` if
    /// blocked, revoked, or expired so the caller falls back to the owner thread.
    #[cfg(feature = "remote-direct")]
    pub(super) fn handle_direct(&self, sub: &Arc<Subscription>, body: &[u8]) -> Option<u16> {
        if self.blocked.load(Ordering::Acquire) || sub.is_revoked() {
            return None;
        }
        let now = Instant::now();
        let target = Arc::downgrade(sub);
        let entries = self.entries.read().unwrap();
        let entry = entries
            .iter()
            .find(|e| e.direct_allowed && e.subscription.ptr_eq(&target))?;
        if entry.is_expired(now) {
            return None;
        }
        let Ok(receipt) = serde_json::from_slice::<Receipt>(body) else {
            return Some(400);
        };
        if sub.feedback(receipt) {
            entry.touch(now);
            Some(204)
        } else {
            Some(409)
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Pair {
    Pin { pin: String },
    Device(Proof),
}

pub(super) enum Grant {
    // No browser can access the desktop until it proves possession again.
    Standby,
    Waiting {
        pin: Zeroizing<String>,
        attempts: u8,
        until: Instant,
    },
    Paired {
        token: Zeroizing<String>,
        last: Instant,
        epoch: Instant,
        last_ms: Arc<AtomicU64>,
        until: Instant,
    },
    Closed,
}

impl Grant {
    pub(super) fn new(pin: String, now: Instant) -> Self {
        Self::Waiting {
            pin: Zeroizing::new(pin),
            attempts: 5,
            until: now + PAIR_WINDOW,
        }
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        match self {
            Self::Waiting { until, .. } => now >= *until,
            Self::Paired {
                last,
                epoch,
                last_ms,
                until,
                ..
            } => {
                let effective_last =
                    (*last).max(*epoch + Duration::from_millis(last_ms.load(Ordering::Acquire)));
                now >= *until || now.saturating_duration_since(effective_last) >= IDLE
            }
            Self::Standby => false,
            Self::Closed => true,
        }
    }

    // The indicator follows the authorization deadline. Redrawing it never
    // counts as activity or extends the invitation.
    pub(super) fn progress(&self, now: Instant) -> (bool, u64, u8) {
        let (paired, deadline, attempts) = match self {
            Self::Waiting {
                until, attempts, ..
            } => (false, *until, *attempts),
            Self::Paired { until, .. } => (true, *until, 0),
            Self::Standby => return (true, 0, 0),
            Self::Closed => return (false, 0, 0),
        };
        let left = deadline.saturating_duration_since(now);
        (
            paired,
            left.as_secs() + u64::from(left.subsec_nanos() != 0),
            attempts,
        )
    }

    pub(super) fn pair(&mut self, supplied: &str, now: Instant) -> Result<&str, u16> {
        if self.expired(now) {
            return Err(429);
        }
        let Self::Waiting { pin, attempts, .. } = self else {
            return Err(409);
        };
        if !bool::from(pin.as_bytes().ct_eq(supplied.as_bytes())) {
            *attempts -= 1;
            if *attempts == 0 {
                *self = Self::Closed;
                return Err(429);
            }
            return Err(401);
        }
        Ok(self.issue(now))
    }

    pub(super) fn issue(&mut self, now: Instant) -> &str {
        *self = Self::Paired {
            token: Zeroizing::new(generate_session_key().1),
            last: now,
            epoch: now,
            last_ms: Arc::new(AtomicU64::new(0)),
            until: now + SESSION_LIMIT,
        };
        let Self::Paired { token, .. } = self else {
            unreachable!()
        };
        token
    }

    pub(super) fn authorize(&mut self, supplied: Option<&str>, now: Instant) -> bool {
        if self.expired(now) {
            return false;
        }
        if let Self::Paired {
            token,
            last,
            epoch,
            last_ms,
            ..
        } = self
            && supplied.is_some_and(|s| bool::from(token.as_bytes().ct_eq(s.as_bytes())))
        {
            *last = now;
            let elapsed = now
                .saturating_duration_since(*epoch)
                .as_millis()
                .min(u64::MAX as u128) as u64;
            last_ms.fetch_max(elapsed, Ordering::AcqRel);
            return true;
        }
        false
    }

    #[cfg(feature = "remote-direct")]
    fn touch(&mut self, now: Instant) -> bool {
        if let Self::Paired {
            last,
            epoch,
            last_ms,
            ..
        } = self
        {
            *last = now;
            let elapsed = now
                .saturating_duration_since(*epoch)
                .as_millis()
                .min(u64::MAX as u128) as u64;
            last_ms.fetch_max(elapsed, Ordering::AcqRel);
            true
        } else {
            false
        }
    }
}

struct Client {
    browser: Option<String>,
    grant: Grant,
    control: bool,
    layout: Option<PhoneLayout>,
    checked_layout: Instant,
    received_frame: bool,
    quality: PhoneQuality,
    reading: bool,
    video: Weak<Subscription>,
    #[cfg(feature = "remote-direct")]
    probe: Weak<Subscription>,
    permissions: Permissions,
    services: Arc<Services>,
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(sub) = self.video.upgrade() {
            sub.revoke();
        }
        #[cfg(feature = "remote-direct")]
        if let Some(sub) = self.probe.upgrade() {
            sub.revoke();
        }
        self.services.revoke();
    }
}

// X11Capture owns the screen-wide capture inhibitor. An idle automatic
// phone service must not prevent a native viewer using this same screen.
// Acquire before displaying secrets or issuing grants, never on a public
// GET, challenge, or failed proof. Keep the approved monitor across opens.
pub(super) struct Desktop {
    monitor: Option<String>,
    allow_input: bool,
    current: Option<PhoneDesktop>,
    wayland_services: Option<(bool, bool)>,
}

impl Desktop {
    pub(super) fn new(monitor: Option<String>, allow_input: bool) -> Self {
        Self {
            monitor,
            allow_input,
            current: None,
            wayland_services: None,
        }
    }

    pub(super) fn native_services(&mut self, clipboard: bool, audio: bool) {
        self.wayland_services = Some((self.allow_input && clipboard, self.allow_input && audio));
    }

    // A persistent browser permission can be edited while a foreground
    // invitation is open. Never expand what was approved at the console.
    fn approved_permissions(&self, mut permissions: Permissions) -> Permissions {
        if let Some((clipboard, audio)) = self.wayland_services {
            permissions.clipboard &= clipboard;
            permissions.audio &= audio;
        }
        permissions
    }

    fn shortcuts(&self, guard: &LockGuard) -> bool {
        if self.wayland_services.is_some() {
            return self.allow_input
                && self
                    .current
                    .as_ref()
                    .and_then(PhoneDesktop::wayland_peer)
                    .is_some_and(|peer| guard.peer_pid().ok() == Some(peer));
        }
        self.allow_input && guard.supports_shortcuts()
    }

    pub(super) fn acquire(&mut self) -> RemoteResult<()> {
        if self.current.is_none() {
            self.current = Some(match self.wayland_services {
                None => PhoneDesktop::connect(None, self.monitor.as_deref(), self.allow_input)?,
                #[cfg(feature = "remote-wayland")]
                Some((clipboard, audio)) => PhoneDesktop::connect_wayland(
                    self.monitor.as_deref(),
                    self.allow_input,
                    clipboard,
                    audio,
                )?,
                #[cfg(not(feature = "remote-wayland"))]
                Some(_) => {
                    return Err("Build jwm-remote with remote-wayland for phone access".into());
                }
            });
        }
        Ok(())
    }

    fn active(&mut self) -> RemoteResult<&mut PhoneDesktop> {
        self.current
            .as_mut()
            .ok_or_else(|| "No active phone capture.".into())
    }
}

pub(super) struct Session {
    grant: Grant,
    clients: Vec<Client>,
    invitation: Option<(PhoneWindow, Instant)>,
    drag: Option<(Option<String>, Instant)>,
    device: Option<Device>,
    checked_device: Instant,
    temporary_permissions: Permissions,
    jwm_shortcuts: bool,
    relayed: bool,
    window: Option<PhoneWindow>,
    desktop: Desktop,
    guard: LockGuard,
    last_lock_check: Instant,
    last_capture: Option<Instant>,
    last_video: Option<Instant>,
    audio: Weak<()>,
    cached: Arc<Mutex<FrameCache>>,
    feedback: Arc<FeedbackRegistry>,
    source_generation: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.feedback.close();
    }
}

impl Session {
    pub(super) fn new(
        pin: String,
        desktop: Desktop,
        guard: LockGuard,
        window: Option<PhoneWindow>,
        relayed: bool,
        device: Option<Device>,
    ) -> Self {
        let now = Instant::now();
        let grant = if device.as_ref().is_some_and(Device::trusted) {
            Grant::Standby
        } else {
            Grant::new(pin, now)
        };
        Self {
            grant,
            device,
            checked_device: now,
            temporary_permissions: Permissions::default(),
            jwm_shortcuts: desktop.shortcuts(&guard),
            window,
            relayed,
            desktop,
            guard,
            last_lock_check: now,
            drag: None,
            clients: vec![],
            invitation: None,
            last_capture: None,
            last_video: None,
            audio: Weak::new(),
            cached: Arc::new(Mutex::new(FrameCache::default())),
            feedback: FeedbackRegistry::new(),
            source_generation: 0,
        }
    }

    pub(super) fn feedback_registry(&self) -> Arc<FeedbackRegistry> {
        self.feedback.clone()
    }

    pub(super) fn temporary_permissions(mut self, permissions: Permissions) -> Self {
        self.temporary_permissions = permissions;
        self
    }

    fn join_occupied(&self) -> bool {
        self.device
            .as_ref()
            .and_then(|d| d.join.as_ref())
            .is_some_and(|g| g.occupied())
    }

    fn sync_feedback(&self) {
        let blocked = self.invitation.is_some() || self.join_occupied();
        self.feedback.sync(blocked, &self.clients);
    }

    fn clear_client_video(&mut self, index: usize) {
        let client = &mut self.clients[index];
        if let Some(sub) = client.video.upgrade() {
            sub.revoke();
        }
        client.video = Weak::new();
        #[cfg(feature = "remote-direct")]
        {
            if let Some(sub) = client.probe.upgrade() {
                sub.revoke();
            }
            client.probe = Weak::new();
        }
        self.sync_feedback();
    }

    fn release(&mut self) -> RemoteResult<()> {
        self.drag = None;
        if let Some(desktop) = &mut self.desktop.current {
            desktop.release()?;
        }
        Ok(())
    }

    fn standby(&mut self) {
        if self.clients.is_empty()
            && self.invitation.is_none()
            && self.automatic().is_some()
            && self.desktop.current.take().is_some()
        {
            self.cached = Arc::new(Mutex::new(FrameCache::default()));
            self.source_generation = 0;
            self.last_capture = None;
            self.last_video = None;
        }
    }

    fn remove_client(&mut self, index: usize) -> RemoteResult<()> {
        let client = self.clients.swap_remove(index);
        drop(client.video.upgrade().inspect(|s| s.revoke()));
        #[cfg(feature = "remote-direct")]
        drop(client.probe.upgrade().inspect(|s| s.revoke()));
        if self
            .drag
            .as_ref()
            .is_some_and(|(owner, _)| *owner == client.browser)
        {
            self.release()?;
        }
        self.sync_feedback();
        Ok(())
    }

    fn disconnect(&mut self, index: usize) -> RemoteResult<()> {
        self.remove_client(index)?;
        if self.clients.is_empty() {
            if self.automatic().is_some() {
                self.window = None;
                self.standby();
                super::access::status("Waiting for phone");
            }
            if self.device.is_none() {
                self.grant = Grant::Closed;
            }
        }
        Ok(())
    }

    fn close_invitation(&mut self) -> RemoteResult<()> {
        if let Some((mut window, _)) = self.invitation.take() {
            let dismissed = window.dismiss_invitation();
            self.device.as_mut().unwrap().cancel_invite();
            self.sync_feedback();
            dismissed?;
        }
        Ok(())
    }

    fn invitations(&mut self, now: Instant) -> RemoteResult<()> {
        let Some(device) = &mut self.device else {
            return Ok(());
        };
        let requested = device.requested()?;
        if let Some((window, deadline)) = &mut self.invitation {
            let left = deadline.saturating_duration_since(now);
            if left.is_zero()
                || !window.poll(
                    false,
                    left.as_millis().div_ceil(1000) as u64,
                    device.attempts(),
                )?
            {
                self.close_invitation()?;
            }
        } else if requested {
            self.check_lock()?;
            if self.desktop.acquire().is_err() {
                self.device.as_mut().unwrap().refuse_invite();
                return Ok(());
            }
            self.release()?;
            for client in &mut self.clients {
                client.services.revoke();
                client.services = Services::with_clipboard(
                    client.permissions,
                    self.desktop.active()?.clipboard(),
                );
            }
            let device = self.device.as_mut().unwrap();
            if let Some(url) = device.invite() {
                let mut window = PhoneWindow::new(
                    &url,
                    crate::picker_ui::PhoneCode::Browser(
                        device.code().ok_or("Missing browser code")?,
                    ),
                    &device.fingerprint,
                    self.desktop.allow_input,
                    Some(&device.name),
                    false,
                )?;
                let keep = window.poll(false, PAIR_WINDOW.as_secs(), device.attempts())?;
                self.invitation = Some((window, now + PAIR_WINDOW));
                self.sync_feedback();
                if !keep {
                    self.close_invitation()?;
                }
            }
        }
        Ok(())
    }

    fn automatic(&self) -> Option<&super::access::Access> {
        self.device.as_ref()?.access.as_ref()
    }

    pub(super) fn active(&mut self) -> RemoteResult<bool> {
        let now = Instant::now();
        if self.grant.expired(now) {
            return Ok(false);
        }
        // Check the route and its individual members even during idle periods.
        let refresh = now.duration_since(self.checked_device) >= Duration::from_secs(1);
        if refresh
            && let Some(device) = &mut self.device
            && device.trusted()
        {
            if !device.refresh()? {
                return Ok(false);
            }
            self.checked_device = now;
        }
        for index in (0..self.clients.len()).rev() {
            let client = &self.clients[index];
            if client.grant.expired(now)
                || refresh
                    && client.browser.as_deref().is_some_and(|id| {
                        self.device
                            .as_ref()
                            .and_then(|d| d.member(id))
                            .is_none_or(|m| {
                                client.control
                                    && (!m.control
                                        || client.permissions
                                            != self.desktop.approved_permissions(m.permissions))
                            })
                    })
            {
                self.disconnect(index)?;
            }
        }
        if matches!(self.grant, Grant::Closed) {
            return Ok(false);
        }
        if self
            .drag
            .as_ref()
            .is_some_and(|(_, t)| now.duration_since(*t) >= INPUT_LEASE)
        {
            self.release()?;
        }
        if now.duration_since(self.last_lock_check) >= LOCK_POLL {
            if self.clients.is_empty() && self.invitation.is_none() && self.automatic().is_some() {
                self.guard.check_standby()?;
                self.last_lock_check = Instant::now();
            } else {
                self.check_lock()?;
            }
        }
        let mut joining = false;
        if let Some(gate) = self.device.as_mut().and_then(|d| d.join.as_mut()) {
            gate.poll(self.clients.is_empty() && self.invitation.is_none(), || {
                self.desktop.acquire().is_ok()
            })?;
            joining = gate.occupied();
        }
        if !joining {
            self.invitations(now)?;
            self.standby();
        }
        let blocked = self.invitation.is_some() || joining;
        if self.feedback.is_blocked() != blocked {
            self.sync_feedback();
        }
        // All capture and XTEST requests go through this check on the same
        // thread. Closing the window takes precedence over queued requests.
        if let Some(window) = &mut self.window {
            let (paired, seconds, attempts) = self
                .clients
                .iter()
                .map(|c| c.grant.progress(now))
                .max_by_key(|(_, seconds, _)| *seconds)
                .unwrap_or_else(|| self.grant.progress(now));
            let control = self.desktop.allow_input
                && (self.clients.is_empty() || self.clients.iter().any(|c| c.control));
            window.phone_clients(self.clients.len(), control);
            if !window.poll(paired, seconds, attempts)? {
                self.release()?;
                if let Some(grant) = self.automatic() {
                    super::access::disable(grant, true)?;
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn check_lock(&mut self) -> RemoteResult<()> {
        self.guard.check()?;
        if let Some(desktop) = &mut self.desktop.current {
            desktop.check_live()?;
        }
        self.last_lock_check = Instant::now();
        Ok(())
    }

    fn sync_source_generation(&mut self) -> RemoteResult<()> {
        let Some(desktop) = &self.desktop.current else {
            return Ok(());
        };
        let current = desktop.source_generation();
        if current == self.source_generation {
            return Ok(());
        }
        self.source_generation = current;
        self.release()?;
        let prev_revision = self.cached.lock().unwrap().revision;
        self.cached = Arc::new(Mutex::new(FrameCache::with_revision(prev_revision)));
        let fresh_layout = self.desktop.active()?.layout();
        for client in &mut self.clients {
            if client.layout != fresh_layout {
                client.layout = None;
            }
        }
        Ok(())
    }

    fn resolve_monitor_crop(
        &mut self,
        index: usize,
        now: Instant,
        monitor: usize,
    ) -> RemoteResult<Option<VideoCrop>> {
        if !self.layout_valid(index, now, true)? {
            return Ok(None);
        }
        Ok(self.clients[index]
            .layout
            .as_ref()
            .and_then(|layout| layout.monitor_crop(monitor)))
    }

    pub(super) fn handle(
        &mut self,
        request: Request,
        terminal_available: impl FnOnce() -> bool,
    ) -> RemoteResult<Reply> {
        let now = Instant::now();
        if request.path == "/lock-keys" {
            drop(Zeroizing::new(request.body));
            return Ok(Reply::Status(403));
        }
        if request.path == "/join" {
            let Some(claim) = self
                .device
                .as_mut()
                .and_then(|d| d.join.as_mut())
                .and_then(|gate| gate.claim(request.bearer.as_deref()))
            else {
                return Ok(Reply::Status(401));
            };
            self.check_lock()?;
            return Ok(Reply::Claim(claim));
        }
        if self.join_occupied() {
            return Ok(Reply::Status(423));
        }
        if request.path == "/challenge" {
            let Some(device) = &mut self.device else {
                return Ok(Reply::Status(404));
            };
            return Ok(Reply::Json(serde_json::to_vec(&device.challenge(now))?));
        }
        if request.path == "/pair" {
            let Ok(attempt) = serde_json::from_slice::<Pair>(&request.body) else {
                return Ok(Reply::Status(400));
            };
            self.check_lock()?;
            let (browser, control, grant) = match attempt {
                Pair::Pin { pin } => {
                    if let Err(code) = self.grant.pair(&pin, now) {
                        return Ok(Reply::Status(code));
                    }
                    // PIN sessions are still single use and never enroll.
                    self.device = None;
                    (
                        None,
                        self.desktop.allow_input,
                        std::mem::replace(&mut self.grant, Grant::Standby),
                    )
                }
                Pair::Device(proof) => {
                    let Some(device) = &mut self.device else {
                        return Ok(Reply::Status(401));
                    };
                    let id = proof.id();
                    let by_code = proof.browser_code.is_some();
                    if self.grant.expired(now) || !device.verify(proof, now)? {
                        if by_code && device.code().is_some() && device.attempts() == 0 {
                            return Ok(Reply::Status(429));
                        }
                        return Ok(Reply::Status(401));
                    }
                    let control =
                        self.desktop.allow_input && device.member(&id).is_some_and(|m| m.control);
                    if device.ticket().is_none() {
                        self.close_invitation()?;
                    }
                    // Only a reload of this browser replaces its previous token.
                    if let Some(index) = self
                        .clients
                        .iter()
                        .position(|c| c.browser.as_ref() == Some(&id))
                    {
                        self.remove_client(index)?;
                    }
                    self.grant = Grant::Standby;
                    let mut grant = Grant::Standby;
                    grant.issue(now);
                    (Some(id), control, grant)
                }
            };
            let Grant::Paired { token, .. } = &grant else {
                unreachable!()
            };
            if let Err(error) = self.desktop.acquire() {
                // A saved browser stays paired when a desktop viewer owns
                // the screen. Do not disturb the native viewer or the relay.
                let busy = error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists);
                return Ok(Reply::Status(if busy { 409 } else { 503 }));
            }
            let layout = self.desktop.active()?.layout();
            let permissions = match (&browser, control) {
                (_, false) => Permissions::default(),
                (Some(id), true) => self
                    .device
                    .as_ref()
                    .and_then(|d| d.member(id))
                    .map(|m| m.permissions)
                    .unwrap_or_default(),
                (None, true) => self.temporary_permissions,
            };
            let permissions = self.desktop.approved_permissions(permissions);
            let shortcuts = control && self.jwm_shortcuts;
            let mut info = serde_json::json!({
                "token": token, "browser_id": browser, "allow_input": control, "relayed": self.relayed,
                "session_seconds": SESSION_LIMIT.as_secs(), "idle_seconds": IDLE.as_secs(),
                "remembered": self.device.as_ref().map(|d| d.name.as_str()),
                "automatic": self.automatic().is_some(),
                "can_unlock": control && self.automatic().and_then(|a| a.lock_keyboard.as_ref())
                    .is_some_and(|key| browser.as_deref().and_then(|id| self.device.as_ref()?.member(id))
                        .is_some_and(|b| b.fingerprint() == *key)),
                "jwm_shortcuts": shortcuts.then_some(shortcuts::GROUPS),
                "jwm_swipes": if shortcuts { self.guard.swipes()? } else { None },
                "horizontal_scroll": control,
                "text_limit": MAX_PHONE_TEXT_CHARS,
                "unicode_input": control,
                "input_batch": control,
                "middle_click": control,
                "monitor_video": true,
                "direct_video_pause": cfg!(feature = "remote-direct"),
                "zoom_detail": true,
                "cursorless_reading": self.desktop.active()?.cursorless_reading(),
                "video": "avc1.42C02A",
                "services": permissions.advertised(),
                "layout": layout,
            });
            // Only advertise an active sibling app to an authenticated
            // desktop browser. It needs its own pairing and session token.
            if browser.is_some() && terminal_available() {
                info["terminal_available"] = true.into();
            }
            self.clients.push(Client {
                browser,
                grant,
                control,
                layout,
                checked_layout: now,
                received_frame: false,
                quality: PhoneQuality::Standard,
                reading: false,
                video: Weak::new(),
                #[cfg(feature = "remote-direct")]
                probe: Weak::new(),
                permissions,
                services: Services::with_clipboard(permissions, self.desktop.active()?.clipboard()),
            });
            // A lock could have appeared since the last periodic check.
            // Do not hand out the bearer or restore focus over a lock screen.
            self.check_lock()?;
            // Retire the invitation before the browser can fetch any pixels.
            if self.window.is_none()
                && let Some(device) = &self.device
                && device.access.is_some()
            {
                self.window = Some(PhoneWindow::automatic_phone(
                    &device.name,
                    self.desktop.allow_input,
                )?);
                super::access::status("Phone connected");
            }
            if self.window.is_none() {
                eprintln!("Phone paired. Ctrl+C stops sharing.");
            } else if !self.active()? {
                self.grant = Grant::Closed;
                return Ok(Reply::Status(409));
            }
            return Ok(Reply::Json(serde_json::to_vec(&info)?));
        }
        let Some(index) = self
            .clients
            .iter_mut()
            .position(|c| c.grant.authorize(request.bearer.as_deref(), now))
        else {
            return Ok(Reply::Status(401));
        };
        self.handle_client(index, request, now)
    }

    // The local path is tied to one HTTPS-authorized offer. No token, target
    // address or general HTTP request is accepted over the data channel.
    #[cfg(feature = "remote-direct")]
    pub(super) fn channel(
        &mut self,
        sub: &Arc<Subscription>,
        op: super::direct::Operation,
    ) -> RemoteResult<Reply> {
        use super::direct::Operation;
        if self.invitation.is_some() {
            return Ok(Reply::Status(423));
        }
        let current = Arc::downgrade(sub);
        let start = matches!(op, Operation::Start(_));
        let Some(index) = self.clients.iter().position(|c| {
            if start {
                c.probe.ptr_eq(&current)
            } else {
                c.video.ptr_eq(&current)
            }
        }) else {
            return Ok(Reply::Status(410));
        };
        let now = Instant::now();
        {
            let client = &mut self.clients[index];
            if client.grant.expired(now)
                || !client.control
                || !client.received_frame
                || client.permissions.direct.is_none()
            {
                return Ok(Reply::Status(401));
            }
            if !client.grant.touch(now) {
                return Ok(Reply::Status(401));
            }
        }
        let (path, body) = match op {
            Operation::Start(opts) => {
                self.check_lock()?;
                let crop = match opts.monitor {
                    Some(mon) => {
                        let Some(crop) = self.resolve_monitor_crop(index, now, mon)? else {
                            return Ok(Reply::Status(409));
                        };
                        Some(crop)
                    }
                    None => None,
                };
                let preset = VideoPreset::initial(opts.save_data, opts.rtt_ms);
                sub.reconfigure(crop, preset, sub.check_layout() || crop.is_some());
                if let Some(old) = self.clients[index].video.upgrade()
                    && !Arc::ptr_eq(&old, sub)
                {
                    old.revoke();
                }
                let client = &mut self.clients[index];
                client.probe = Weak::new();
                client.video = current;
                client.quality = if crop.is_some() {
                    PhoneQuality::Detail
                } else {
                    PhoneQuality::Standard
                };
                self.sync_feedback();
                return Ok(Reply::Status(204));
            }
            Operation::Video(ctrl) => {
                self.check_lock()?;
                if ctrl.paused {
                    sub.pause();
                    return Ok(Reply::Status(204));
                }
                let crop = match ctrl.monitor {
                    Some(mon) => {
                        let Some(crop) = self.resolve_monitor_crop(index, now, mon)? else {
                            return Ok(Reply::Status(409));
                        };
                        Some(crop)
                    }
                    None => None,
                };
                let preset = VideoPreset::initial(ctrl.save_data, ctrl.rtt_ms);
                let check_layout = self.clients[index].layout.is_some() || crop.is_some();
                sub.reconfigure(crop, preset, check_layout);
                self.clients[index].quality = if crop.is_some() {
                    PhoneQuality::Detail
                } else {
                    PhoneQuality::Standard
                };
                self.sync_feedback();
                return Ok(Reply::Status(204));
            }
            Operation::Input(body) => ("/input", body),
            Operation::Feedback(body) => ("/feedback", body),
        };
        self.handle_client(
            index,
            Request {
                method: "POST".into(),
                path: path.into(),
                bearer: None,
                frame_id: None,
                catalog: None,
                save_data: false,
                detail: false,
                reading: false,
                check_layout: sub.check_layout(),
                body,
                keep_alive: false,
                accept_gzip: false,
            },
            now,
        )
    }

    fn handle_client(
        &mut self,
        index: usize,
        request: Request,
        now: Instant,
    ) -> RemoteResult<Reply> {
        // Never capture the local QR or let remote input operate the dialog.
        if self.invitation.is_some() && request.path != "/disconnect" {
            return Ok(Reply::Status(423));
        }
        let client = &mut self.clients[index];
        if request.path == "/input" && !client.control {
            return Ok(Reply::Status(403));
        }
        // Clients opting into local crops must discard a stale layout.
        // Check promptly on view switches and cropped input, at most once
        // a second during passive viewing. Repeated 409s cover lost replies.
        if request.check_layout
            && !self.layout_valid(
                index,
                now,
                request.frame_id == Some(0) || request.path == "/input",
            )?
        {
            return Ok(Reply::Status(409));
        }
        match request.path.as_str() {
            "/disconnect" => {
                self.disconnect(index)?;
                Ok(Reply::Status(204))
            }
            "/frame" => {
                let keep_direct = self.clients[index]
                    .video
                    .upgrade()
                    .is_some_and(|sub| sub.is_paused());
                if !keep_direct {
                    self.clear_client_video(index);
                }
                let quality = if request.detail {
                    PhoneQuality::Detail
                } else if request.save_data {
                    PhoneQuality::DataSaver
                } else {
                    PhoneQuality::Standard
                };
                {
                    let client = &mut self.clients[index];
                    client.reading = request.reading;
                    client.quality = quality;
                }
                let reply = self.frame(now, request.frame_id, quality)?;
                if request.check_layout && self.clients[index].layout.is_none() {
                    return Ok(Reply::Status(409));
                }
                if matches!(reply, Reply::Jpeg(..) | Reply::EncodeJpeg(..)) {
                    self.clients[index].received_frame = true;
                }
                Ok(reply)
            }
            #[cfg(feature = "remote-direct")]
            "/direct" => {
                let client = &mut self.clients[index];
                let Some(ip) = client.permissions.direct else {
                    return Ok(Reply::Status(403));
                };
                if !client.control || !client.received_frame || client.video.upgrade().is_none() {
                    return Ok(Reply::Status(403));
                }
                if client.probe.upgrade().is_some() {
                    return Ok(Reply::Status(429));
                }
                let sub = Subscription::new(request.check_layout);
                client.probe = Arc::downgrade(&sub);
                Ok(Reply::Direct(sub, ip, request.body))
            }
            "/stream" => {
                if !self.clients[index].received_frame {
                    return Ok(Reply::Status(422));
                }
                let opts = if request.body.is_empty() {
                    StreamOptions::default()
                } else {
                    let Ok(opts) = serde_json::from_slice::<StreamOptions>(&request.body) else {
                        return Ok(Reply::Status(400));
                    };
                    opts
                };
                let crop = match opts.monitor {
                    Some(mon) => {
                        let Some(crop) = self.resolve_monitor_crop(index, now, mon)? else {
                            return Ok(Reply::Status(409));
                        };
                        Some(crop)
                    }
                    None => None,
                };
                let save_data = request.save_data || opts.save_data;
                let preset = VideoPreset::initial(save_data, opts.rtt_ms);
                self.clear_client_video(index);
                let subscription = Subscription::with_options(
                    request.check_layout || crop.is_some(),
                    crop,
                    preset,
                );
                let client = &mut self.clients[index];
                client.video = Arc::downgrade(&subscription);
                client.quality = if crop.is_some() {
                    PhoneQuality::Detail
                } else {
                    PhoneQuality::Standard
                };
                self.sync_feedback();
                Ok(Reply::Stream(subscription))
            }
            "/feedback" => {
                let Ok(receipt) = serde_json::from_slice::<Receipt>(&request.body) else {
                    return Ok(Reply::Status(400));
                };
                let accepted = self.clients[index]
                    .video
                    .upgrade()
                    .is_some_and(|s| s.feedback(receipt));
                Ok(Reply::Status(if accepted { 204 } else { 409 }))
            }
            "/audio" => {
                let client = &self.clients[index];
                if !client.permissions.audio || !client.control || !client.received_frame {
                    return Ok(Reply::Status(403));
                }
                let services = client.services.clone();
                if self.audio.upgrade().is_some() {
                    return Ok(Reply::Status(429));
                }
                self.check_lock()?;
                let slot = Arc::new(());
                self.audio = Arc::downgrade(&slot);
                Ok(Reply::Audio(services, slot))
            }
            "/clipboard" | "/files" | "/wake" => {
                let client = &self.clients[index];
                if !client.control || !client.received_frame {
                    return Ok(Reply::Status(403));
                }
                let services = client.services.clone();
                self.check_lock()?;
                Ok(Reply::Service(services, request.path, request.body))
            }
            "/input" => {
                if !self.clients[index].received_frame {
                    return Ok(Reply::Status(422));
                }
                let browser = self.clients[index].browser.clone();
                if self
                    .drag
                    .as_ref()
                    .is_some_and(|(owner, _)| *owner != browser)
                {
                    return Ok(Reply::Status(429));
                }
                let Ok(input) = serde_json::from_slice::<PhoneInput>(&request.body) else {
                    return self.native_input(&request.body);
                };
                if !input.validate_batch() {
                    return Ok(Reply::Status(400));
                }
                let (release_before, next_drag) =
                    next_drag_state(self.drag.clone(), &input, &browser, now);
                if release_before {
                    self.release()?;
                }
                self.drag = next_drag;
                self.check_lock()?;
                let mut unlocked = Ok(());
                let result = self.desktop.active()?.input(input, || {
                    unlocked = self.guard.check();
                    unlocked.is_ok()
                });
                unlocked?;
                if result.is_err() {
                    self.release()?;
                    return Ok(Reply::Status(422));
                }
                Ok(Reply::Status(204))
            }
            _ => Ok(Reply::Status(404)),
        }
    }

    fn layout_valid(&mut self, index: usize, now: Instant, urgent: bool) -> RemoteResult<bool> {
        let client = &mut self.clients[index];
        if client.layout.is_none() {
            return Ok(false);
        }
        let interval = Duration::from_millis(if urgent { 100 } else { 1000 });
        if now.duration_since(client.checked_layout) >= interval {
            client.checked_layout = now;
            if self.desktop.active()?.layout() != client.layout {
                client.layout = None;
                if self
                    .drag
                    .as_ref()
                    .is_some_and(|(owner, _)| *owner == client.browser)
                {
                    self.release()?;
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn capture_views(&mut self) -> RemoteResult<PhoneViews> {
        // Every JPEG and video subscriber shares the same authorized
        // readback. Keep the pointer if even one viewer still needs it.
        let show_cursor = self.clients.iter().any(|client| !client.reading);
        self.desktop.active()?.set_cursor_overlay(show_cursor);
        Ok(PhoneViews::requested_by(
            self.clients.iter().map(|client| client.quality),
        ))
    }

    // Called only by the owner after active(). An internal timer is never
    // browser activity. A real receipt or input must refresh the idle lease.
    pub(super) fn video(
        &mut self,
        subscription: &Arc<Subscription>,
        since: u64,
    ) -> RemoteResult<Reply> {
        let current = Arc::downgrade(subscription);
        let Some(index) = self.clients.iter().position(|c| c.video.ptr_eq(&current)) else {
            return Ok(Reply::Status(401));
        };
        if self.invitation.is_some() {
            return Ok(Reply::Status(423));
        }
        let now = Instant::now();
        if subscription.check_layout() && !self.layout_valid(index, now, false)? {
            return Ok(Reply::Status(409));
        }
        let deferred_until = self
            .last_video
            .map(|t| t + Duration::from_millis(15))
            .filter(|&due| now < due);
        let sample = deferred_until.is_none();
        if sample {
            self.check_lock()?;
            self.last_video = Some(now);
        }
        let views = self.capture_views()?;
        let frame = self.desktop.active()?.video_frame(views, since, sample)?;
        self.sync_source_generation()?;
        if subscription.check_layout() && self.clients[index].layout.is_none() {
            return Ok(Reply::Status(409));
        }
        Ok(match frame {
            Some((revision, image)) => Reply::Pixels(revision, image),
            None => deferred_until.map_or(Reply::Status(204), Reply::VideoDeferred),
        })
    }

    fn native_input(&mut self, body: &[u8]) -> RemoteResult<Reply> {
        let Ok(NativeInput::Jwm { action }) = serde_json::from_slice(body) else {
            return Ok(Reply::Status(400));
        };
        let Some(shortcut) = shortcuts::find(&action) else {
            return Ok(Reply::Status(422));
        };
        if !self.jwm_shortcuts
            || self.last_capture.is_none()
            || self.cached.lock().unwrap().revision == 0
            || self.desktop.active()?.prepare_shortcut().is_err()
        {
            return Ok(Reply::Status(422));
        }
        self.drag = None;
        self.check_lock()?;
        Ok(Reply::Status(if self.guard.shortcut(shortcut)? {
            204
        } else {
            422
        }))
    }

    fn frame(
        &mut self,
        now: Instant,
        confirmed: Option<u32>,
        quality: PhoneQuality,
    ) -> RemoteResult<Reply> {
        let detail = quality == PhoneQuality::Detail;
        let views = self.capture_views()?;
        let need_detail = detail && !self.desktop.active()?.captured_detail();
        let sample = need_detail
            || self
                .last_capture
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(75));
        if sample {
            self.check_lock()?;
            self.last_capture = Some(now);
        }
        let snapshot = self.desktop.active()?.snapshot(views, sample)?;
        self.sync_source_generation()?;
        let Some((source_revision, image)) = snapshot else {
            return Ok(Reply::Status(204));
        };
        if let Some(cached) =
            self.cached
                .lock()
                .unwrap()
                .lookup_cached(now, source_revision, quality, confirmed)
        {
            return Ok(cached);
        }
        Ok(Reply::EncodeJpeg(JpegJob {
            image,
            source_revision,
            quality,
            confirmed,
            now,
            cache: self.cached.clone(),
        }))
    }
}

fn next_drag_state(
    drag: Option<(Option<String>, Instant)>,
    input: &PhoneInput,
    browser: &Option<String>,
    now: Instant,
) -> (bool, Option<(Option<String>, Instant)>) {
    match input {
        PhoneInput::Down { .. } => (false, Some((browser.clone(), now))),
        PhoneInput::Move { .. } => (false, drag.map(|(owner, _)| (owner, now))),
        PhoneInput::Up { .. } | PhoneInput::Release {} => (false, None),
        PhoneInput::Batch { events } => {
            let release_before = drag.is_some()
                && !matches!(
                    events.first(),
                    Some(
                        PhoneInput::Down { .. }
                            | PhoneInput::Move { .. }
                            | PhoneInput::Up { .. }
                            | PhoneInput::Release {}
                    )
                );
            let mut current = if release_before { None } else { drag };
            for item in events {
                match item {
                    PhoneInput::Down { .. } => current = Some((browser.clone(), now)),
                    PhoneInput::Move { .. } => {
                        if let Some((_, last)) = &mut current {
                            *last = now;
                        }
                    }
                    PhoneInput::Up { .. } | PhoneInput::Release {} => current = None,
                    _ => current = None,
                }
            }
            (release_before, current)
        }
        _ => (drag.is_some(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_confirmed_images_can_skip_the_periodic_resend() {
        let now = Instant::now();
        let later = now + Duration::from_secs(4);
        let mut cache = FrameCache::default();
        let mut overview = |now, overview, confirmed| {
            cache.reply(
                now,
                PhoneFrames {
                    overview,
                    detail: None,
                },
                false,
                confirmed,
            )
        };
        assert!(matches!(overview(now, None, Some(0)), Reply::Status(204)));
        let Reply::Jpeg(1, first) = overview(now, Some(vec![1]), Some(0)) else {
            panic!("initial JPEG missing");
        };
        assert!(matches!(overview(now, None, None), Reply::Status(204)));
        assert!(matches!(
            overview(later, Some(vec![1]), Some(1)),
            Reply::Status(204)
        ));
        assert!(matches!(overview(later, None, None), Reply::Jpeg(1, _)));
        let Reply::Jpeg(1, resent) = overview(later, None, Some(0)) else {
            panic!("resumed phone did not receive a full image");
        };
        assert!(Arc::ptr_eq(&first, &resent));
        assert!(matches!(
            overview(later, Some(vec![2]), Some(1)),
            Reply::Jpeg(2, _)
        ));
        assert!(matches!(overview(later, None, Some(1)), Reply::Jpeg(2, _)));
        assert!(matches!(overview(later, None, Some(2)), Reply::Status(204)));
    }

    #[test]
    fn zoom_and_overview_never_share_confirmations_or_stale_pixels() {
        let mut cache = FrameCache::default();
        let now = Instant::now();
        let both = PhoneFrames {
            overview: Some(vec![1]),
            detail: Some(vec![2]),
        };
        let Reply::Jpeg(1, _) = cache.reply(now, both, false, Some(0)) else {
            panic!()
        };
        let Reply::Jpeg(2, sharp) = cache.reply(now, PhoneFrames::default(), true, Some(1)) else {
            panic!()
        };
        assert_eq!(*sharp, vec![2]);
        assert!(matches!(
            cache.reply(now, PhoneFrames::default(), true, Some(2)),
            Reply::Status(204)
        ));
        assert!(matches!(
            cache.reply(now, PhoneFrames::default(), false, Some(2)),
            Reply::Jpeg(1, _)
        ));
        let only = PhoneFrames {
            overview: Some(vec![3]),
            detail: None,
        };
        assert!(matches!(
            cache.reply(now, only, false, Some(1)),
            Reply::Jpeg(3, _)
        ));
        assert!(matches!(
            cache.reply(now, PhoneFrames::default(), true, Some(0)),
            Reply::Status(204)
        ));
    }

    #[test]
    fn panel_tracks_the_real_invitation_and_does_not_renew_the_session() {
        let now = Instant::now();
        let mut grant = Grant::new("00123456".into(), now);
        assert_eq!(grant.progress(now), (false, 120, 5));
        assert_eq!(grant.pair("00123457", now), Err(401));
        let last_second = now + PAIR_WINDOW - Duration::from_millis(20);
        assert_eq!(grant.progress(last_second), (false, 1, 4));
        grant.pair("00123456", last_second).unwrap();
        assert_eq!(grant.progress(last_second), (true, 1800, 0));
        assert_eq!(grant.progress(last_second + IDLE), (true, 1710, 0));
        assert!(grant.expired(last_second + IDLE));
    }

    #[test]
    fn pairing_is_single_use_and_failures_do_not_keep_it_alive() {
        let now = Instant::now();
        let mut grant = Grant::new("01234567".into(), now);
        assert!(!grant.authorize(Some("01234567"), now));
        assert_eq!(grant.pair("1234567", now), Err(401));
        let token = grant.pair("01234567", now).unwrap().to_owned();
        assert_eq!(grant.pair("01234567", now), Err(409));
        assert!(grant.authorize(Some(&token), now));
        assert!(!grant.authorize(None, now));
        assert!(!grant.authorize(Some("bogus"), now + IDLE / 2));
        assert!(!grant.authorize(Some(&token), now + IDLE));
    }

    #[test]
    fn fifth_failure_or_expiry_destroys_invitation() {
        let now = Instant::now();
        let mut grant = Grant::new("12345678".into(), now);
        for _ in 0..4 {
            assert_eq!(grant.pair("00000000", now), Err(401));
        }
        assert_eq!(grant.pair("00000000", now), Err(429));
        assert!(grant.expired(now));
        assert!(grant.pair("12345678", now).is_err());
        let mut grant = Grant::new("12345678".into(), now);
        assert!(grant.pair("12345678", now + PAIR_WINDOW).is_err());
    }

    #[test]
    fn even_an_active_phone_cannot_extend_the_hard_limit() {
        let now = Instant::now();
        let mut grant = Grant::new("01234567".into(), now);
        let token = grant.pair("01234567", now).unwrap().to_owned();
        for minute in 1..30 {
            assert!(grant.authorize(Some(&token), now + Duration::from_secs(60 * minute)));
        }
        assert!(!grant.authorize(Some(&token), now + SESSION_LIMIT));
    }

    #[test]
    fn off_thread_jpeg_job_encodes_caches_upgrades_and_ignores_stale_revisions() {
        let now = Instant::now();
        let cache = Arc::new(Mutex::new(FrameCache::default()));
        let img1 = Arc::new(image::RgbImage::from_pixel(
            320,
            180,
            image::Rgb([20, 40, 60]),
        ));
        let img2 = Arc::new(image::RgbImage::from_pixel(
            320,
            180,
            image::Rgb([180, 120, 60]),
        ));

        // 1. Encode DataSaver off-thread and cache it.
        let job = JpegJob {
            image: img1.clone(),
            source_revision: 1,
            quality: PhoneQuality::DataSaver,
            confirmed: Some(0),
            now,
            cache: cache.clone(),
        };
        let Reply::Jpeg(id1, saver_bytes) = job.finish().unwrap() else {
            panic!("expected JPEG reply");
        };
        assert_eq!(id1, 1);
        assert!(saver_bytes.starts_with(&[0xff, 0xd8]));

        // 2. Cache hit for DataSaver on same source revision returns 204 when confirmed.
        assert!(matches!(
            cache
                .lock()
                .unwrap()
                .lookup_cached(now, 1, PhoneQuality::DataSaver, Some(1)),
            Some(Reply::Status(204))
        ));

        // 3. Switching DataSaver -> Standard on same revision is a cache miss (upgrades quality).
        assert!(
            cache
                .lock()
                .unwrap()
                .lookup_cached(now, 1, PhoneQuality::Standard, Some(1))
                .is_none()
        );
        let Reply::Jpeg(id2, std_bytes) = (JpegJob {
            image: img1.clone(),
            source_revision: 1,
            quality: PhoneQuality::Standard,
            confirmed: Some(1),
            now,
            cache: cache.clone(),
        })
        .finish()
        .unwrap() else {
            panic!("expected upgraded Standard JPEG");
        };
        assert_eq!(id2, 2);

        // 4. Standard satisfies DataSaver cache lookup without re-encoding.
        let Some(Reply::Jpeg(id_reuse, reused)) =
            cache
                .lock()
                .unwrap()
                .lookup_cached(now, 1, PhoneQuality::DataSaver, Some(0))
        else {
            panic!("expected cached Standard JPEG reuse");
        };
        assert_eq!(id_reuse, 2);
        assert!(Arc::ptr_eq(&std_bytes, &reused));

        // 5. Commit revision 2, then ensure an out-of-order revision 1 job cannot overwrite it.
        let Reply::Jpeg(id3, rev2_bytes) = (JpegJob {
            image: img2,
            source_revision: 2,
            quality: PhoneQuality::Standard,
            confirmed: Some(2),
            now,
            cache: cache.clone(),
        })
        .finish()
        .unwrap() else {
            panic!("expected revision 2 JPEG");
        };
        assert_eq!(id3, 3);
        let Reply::Jpeg(id_still_latest, still_rev2) = (JpegJob {
            image: img1,
            source_revision: 1,
            quality: PhoneQuality::Standard,
            confirmed: Some(0),
            now,
            cache: cache.clone(),
        })
        .finish()
        .unwrap() else {
            panic!("expected latest JPEG");
        };
        assert_eq!(id_still_latest, 3);
        assert!(Arc::ptr_eq(&rev2_bytes, &still_rev2));
    }

    #[test]
    fn feedback_registry_routes_valid_receipts_and_fails_closed_when_blocked_or_revoked() {
        // Start grant slightly in the past so any touch() is observable on last_ms.
        let past = Instant::now() - Duration::from_secs(5);
        let mut grant = Grant::Standby;
        let token = grant.issue(past).to_owned();
        let last_ms = match &grant {
            Grant::Paired { last_ms, .. } => last_ms.clone(),
            _ => unreachable!(),
        };
        let sub = Subscription::new(false);
        let mut video = super::super::media::Video::new(sub.clone());
        let img = Arc::new(image::RgbImage::from_pixel(
            64,
            64,
            image::Rgb([10, 20, 30]),
        ));
        let packet = video
            .poll(|_, _| Ok(Reply::Pixels(1, img.clone())))
            .unwrap()
            .unwrap();
        let stream_id = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);

        let registry = FeedbackRegistry::new();
        let client = Client {
            browser: Some("b1".into()),
            grant,
            control: true,
            layout: None,
            checked_layout: past,
            received_frame: true,
            quality: PhoneQuality::Standard,
            reading: false,
            video: Arc::downgrade(&sub),
            #[cfg(feature = "remote-direct")]
            probe: Weak::new(),
            permissions: Permissions::default(),
            services: Services::with_clipboard(
                Permissions::default(),
                jwm::remote::phone_desktop::PhoneClipboard::default(),
            ),
        };
        let clients = [client];
        registry.sync(false, &clients);

        // Bad JSON (400) and wrong-stream/stale receipt (409) must NOT extend idle lease.
        assert_eq!(registry.handle_http(Some(&token), b"{"), Some(400));
        assert_eq!(last_ms.load(Ordering::Acquire), 0);
        let wrong_stream = format!(
            r#"{{"stream":{},"sequence":1,"delay":12,"queue":0,"rate":4000}}"#,
            stream_id.wrapping_add(1).max(1)
        );
        assert_eq!(
            registry.handle_http(Some(&token), wrong_stream.as_bytes()),
            Some(409)
        );
        assert_eq!(last_ms.load(Ordering::Acquire), 0);
        // Wrong bearer fails closed (None -> owner fallback -> 401).
        assert_eq!(registry.handle_http(Some("wrong"), b"{}"), None);
        assert_eq!(registry.handle_http(None, b"{}"), None);
        // Valid receipt returns 204 immediately on fast path and refreshes idle lease.
        let body =
            format!(r#"{{"stream":{stream_id},"sequence":1,"delay":12,"queue":0,"rate":4000}}"#);
        assert_eq!(
            registry.handle_http(Some(&token), body.as_bytes()),
            Some(204)
        );
        assert!(last_ms.load(Ordering::Acquire) >= 4000);
        // Duplicate receipt returns 409.
        assert_eq!(
            registry.handle_http(Some(&token), body.as_bytes()),
            Some(409)
        );

        // Blocking (invitation/join) fails closed to owner thread.
        registry.blocked.store(true, Ordering::Release);
        assert_eq!(registry.handle_http(Some(&token), body.as_bytes()), None);
        registry.blocked.store(false, Ordering::Release);

        // Dropping the client revokes its subscription and fails closed.
        drop(clients);
        assert!(sub.is_revoked());
        assert_eq!(registry.handle_http(Some(&token), body.as_bytes()), None);
    }

    #[test]
    fn frame_cache_resize_reset_preserves_monotonic_non_zero_revision() {
        let now = Instant::now();
        let mut before = FrameCache::default();
        let Reply::Jpeg(id1, _) =
            before.commit_encoded(now, 1, PhoneQuality::Standard, vec![1, 2], Some(0))
        else {
            panic!("expected pre-resize JPEG");
        };
        assert_eq!(id1, 1);

        // Resize clears cached JPEGs while preserving monotonic revision so
        // shortcuts remain enabled and post-resize IDs never alias id1 == 1.
        let mut after = FrameCache::with_revision(before.revision);
        assert_eq!(after.revision, 1);
        assert!(
            after
                .lookup_cached(now, 1, PhoneQuality::Standard, Some(1))
                .is_none()
        );
        let Reply::Jpeg(id2, _) =
            after.commit_encoded(now, 2, PhoneQuality::Standard, vec![3, 4], Some(1))
        else {
            panic!("expected post-resize JPEG even when client confirmed pre-resize id 1");
        };
        assert_eq!(id2, 2);
    }

    #[test]
    fn batch_drag_state_tracks_ownership_and_releases_before_non_drag_events() {
        let now = Instant::now();
        let later = now + Duration::from_millis(50);
        let browser = Some("phone-1".to_owned());

        let batch_drag = PhoneInput::Batch {
            events: vec![
                PhoneInput::Down { x: 0.1, y: 0.1 },
                PhoneInput::Move { x: 0.2, y: 0.2 },
            ],
        };
        let (rel, drag) = next_drag_state(None, &batch_drag, &browser, now);
        assert!(!rel);
        assert_eq!(drag, Some((browser.clone(), now)));

        // Non-drag batch while drag is held releases existing drag before injection.
        let tap_batch = PhoneInput::Batch {
            events: vec![PhoneInput::Middle { x: 0.5, y: 0.5 }],
        };
        let (rel, drag_after) = next_drag_state(drag.clone(), &tap_batch, &browser, later);
        assert!(rel);
        assert!(drag_after.is_none());

        // Move + Up clears drag cleanly without pre-release.
        let finish_drag = PhoneInput::Batch {
            events: vec![
                PhoneInput::Move { x: 0.4, y: 0.4 },
                PhoneInput::Up { x: 0.4, y: 0.4 },
            ],
        };
        let (rel, drag_after) = next_drag_state(drag, &finish_drag, &browser, later);
        assert!(!rel);
        assert!(drag_after.is_none());
    }
}
