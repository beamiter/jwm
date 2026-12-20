//! Own the X11 connections on one thread. A stalled TLS client must never
//! prevent an automatic button release or extend the lifetime of a grant.
use super::{
    PhoneWindow,
    device::{Device, Proof},
    http::Request,
    lock::LockGuard,
    shortcuts::{self, NativeInput},
};
use jwm::remote::{
    RemoteResult,
    key::generate_session_key,
    phone_desktop::{PhoneDesktop, PhoneInput, PhoneLayout},
};
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const PAIR_WINDOW: Duration = Duration::from_secs(120);
const SESSION_LIMIT: Duration = Duration::from_secs(30 * 60);
const IDLE: Duration = Duration::from_secs(90);
const INPUT_LEASE: Duration = Duration::from_secs(4);
const LOCK_POLL: Duration = Duration::from_millis(250);

pub(super) enum Reply {
    Status(u16),
    Json(Vec<u8>),
    Jpeg(u32, Arc<Vec<u8>>),
}

#[derive(Default)]
struct FrameCache {
    id: u32,
    last_sent: Option<Instant>,
    jpeg: Option<Arc<Vec<u8>>>,
}

impl FrameCache {
    fn reply(&mut self, now: Instant, jpeg: Option<Vec<u8>>, confirmed: Option<u32>) -> Reply {
        let changed = if let Some(image) = jpeg
            && self.jpeg.as_deref() != Some(&image)
        {
            // A remembered host may serve many sessions. Zero requests a full image.
            self.id = self.id.wrapping_add(1).max(1);
            self.jpeg = Some(Arc::new(image));
            true
        } else {
            false
        };
        let Some(current) = &self.jpeg else {
            return Reply::Status(204);
        };
        // New phones acknowledge only a decoded image. A missed response,
        // tab resume or explicit retry can recover the latest JPEG at once.
        // Keep the periodic resend for clients without frame confirmations.
        let resend = match confirmed {
            Some(id) => id != self.id,
            None => self
                .last_sent
                .is_none_or(|sent| now.duration_since(sent) >= Duration::from_secs(3)),
        };
        if !changed && !resend {
            return Reply::Status(204);
        }
        self.last_sent = Some(now);
        Reply::Jpeg(self.id, current.clone())
    }
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Pair {
    Pin { pin: String },
    Device(Proof),
}

enum Grant {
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
        until: Instant,
    },
    Closed,
}

impl Grant {
    fn new(pin: String, now: Instant) -> Self {
        Self::Waiting {
            pin: Zeroizing::new(pin),
            attempts: 5,
            until: now + PAIR_WINDOW,
        }
    }

    fn expired(&self, now: Instant) -> bool {
        match self {
            Self::Waiting { until, .. } => now >= *until,
            Self::Paired { last, until, .. } => now >= *until || now.duration_since(*last) >= IDLE,
            Self::Standby => false,
            Self::Closed => true,
        }
    }

    // The indicator follows the authorization deadline. Redrawing it never
    // counts as activity or extends the invitation.
    fn progress(&self, now: Instant) -> (bool, u64, u8) {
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

    fn pair(&mut self, supplied: &str, now: Instant) -> Result<&str, u16> {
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

    fn issue(&mut self, now: Instant) -> &str {
        *self = Self::Paired {
            token: Zeroizing::new(generate_session_key().1),
            last: now,
            until: now + SESSION_LIMIT,
        };
        let Self::Paired { token, .. } = self else {
            unreachable!()
        };
        token
    }

    fn authorize(&mut self, supplied: Option<&str>, now: Instant) -> bool {
        if self.expired(now) {
            return false;
        }
        if let Self::Paired { token, last, .. } = self
            && supplied.is_some_and(|s| bool::from(token.as_bytes().ct_eq(s.as_bytes())))
        {
            *last = now;
            return true;
        }
        false
    }
}

pub(super) struct Session {
    grant: Grant,
    device: Option<Device>,
    checked_device: Instant,
    allow_input: bool,
    jwm_shortcuts: bool,
    relayed: bool,
    window: Option<PhoneWindow>,
    desktop: PhoneDesktop,
    guard: LockGuard,
    last_lock_check: Instant,
    last_input: Option<Instant>,
    last_capture: Option<Instant>,
    cached: FrameCache,
    layout: Option<PhoneLayout>,
    checked_layout: Instant,
}

impl Session {
    pub(super) fn new(
        pin: String,
        allow_input: bool,
        desktop: PhoneDesktop,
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
            allow_input,
            jwm_shortcuts: allow_input && guard.supports_shortcuts(),
            window,
            relayed,
            desktop,
            guard,
            last_lock_check: now,
            last_input: None,
            last_capture: None,
            cached: FrameCache::default(),
            layout: None,
            checked_layout: now,
        }
    }

    fn disconnect(&mut self) -> RemoteResult<()> {
        self.desktop.release()?;
        self.last_input = None;
        self.layout = None;
        if self.automatic().is_some() {
            self.window = None;
            super::access::status("Waiting for phone");
        }
        self.grant = if self.device.as_ref().is_some_and(Device::trusted) {
            Grant::Standby
        } else {
            Grant::Closed
        };
        Ok(())
    }

    fn automatic(&self) -> Option<&super::access::Access> {
        self.device.as_ref()?.access.as_ref()
    }

    pub(super) fn active(&mut self) -> RemoteResult<bool> {
        let now = Instant::now();
        if self.grant.expired(now) {
            if !matches!(self.grant, Grant::Paired { .. }) {
                return Ok(false);
            }
            self.disconnect()?;
            if matches!(self.grant, Grant::Closed) {
                return Ok(false);
            }
        }
        // A separate local --forget also stops a currently connected phone.
        if now.duration_since(self.checked_device) >= Duration::from_secs(1)
            && let Some(device) = &self.device
            && device.trusted()
        {
            if !device.still_trusted()? {
                return Ok(false);
            }
            self.checked_device = now;
        }
        if self
            .last_input
            .is_some_and(|t| now.duration_since(t) >= INPUT_LEASE)
        {
            self.desktop.release()?;
            self.last_input = None;
        }
        if now.duration_since(self.last_lock_check) >= LOCK_POLL {
            self.check_lock()?;
        }
        // All capture and XTEST requests go through this check on the same
        // thread. Closing the window takes precedence over queued requests.
        if let Some(window) = &mut self.window {
            let (paired, seconds, attempts) = self.grant.progress(now);
            if !window.poll(paired, seconds, attempts)? {
                self.desktop.release()?;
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
        self.last_lock_check = Instant::now();
        Ok(())
    }

    pub(super) fn handle(&mut self, request: Request) -> RemoteResult<Reply> {
        let now = Instant::now();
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
            let token = match attempt {
                Pair::Pin { pin } => match self.grant.pair(&pin, now) {
                    Ok(token) => {
                        // Entering a PIN never enrolls a long-lived browser.
                        self.device = None;
                        token
                    }
                    Err(code) => return Ok(Reply::Status(code)),
                },
                Pair::Device(proof) => {
                    let Some(device) = &mut self.device else {
                        return Ok(Reply::Status(401));
                    };
                    if self.grant.expired(now) || !device.verify(proof, now)? {
                        return Ok(Reply::Status(401));
                    }
                    // Refresh or reopen takes over from the previous page.
                    // Release its input and invalidate its token immediately.
                    self.desktop.release()?;
                    self.last_input = None;
                    self.grant.issue(now)
                }
            };
            self.layout = self.desktop.layout();
            self.checked_layout = now;
            self.last_capture = None;
            let info = serde_json::json!({
                "token": token, "allow_input": self.allow_input, "relayed": self.relayed,
                "session_seconds": SESSION_LIMIT.as_secs(), "idle_seconds": IDLE.as_secs(),
                "remembered": self.device.as_ref().map(|d| d.name.as_str()),
                "automatic": self.automatic().is_some(),
                "jwm_shortcuts": self.jwm_shortcuts.then_some(shortcuts::GROUPS),
                "layout": self.layout,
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
                    self.allow_input,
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
        if !self.grant.authorize(request.bearer.as_deref(), now) {
            return Ok(Reply::Status(401));
        }
        if request.path == "/input" && !self.allow_input {
            return Ok(Reply::Status(403));
        }
        // Clients opting into local crops must discard a stale layout.
        // Check promptly on view switches and cropped input, at most once
        // a second during passive viewing. Repeated 409s cover lost replies.
        if request.check_layout {
            if self.layout.is_none() {
                return Ok(Reply::Status(409));
            }
            let interval = if request.frame_id == Some(0) || request.path == "/input" {
                Duration::from_millis(100)
            } else {
                Duration::from_secs(1)
            };
            if now.duration_since(self.checked_layout) >= interval {
                self.checked_layout = now;
                if self.desktop.layout() != self.layout {
                    self.layout = None;
                    self.desktop.release()?;
                    self.last_input = None;
                    return Ok(Reply::Status(409));
                }
            }
        }
        match request.path.as_str() {
            "/disconnect" => {
                self.disconnect()?;
                Ok(Reply::Status(204))
            }
            "/frame" => self.frame(now, request.frame_id, request.save_data),
            "/input" => {
                let Ok(input) = serde_json::from_slice::<PhoneInput>(&request.body) else {
                    return self.native_input(&request.body);
                };
                self.check_lock()?;
                if self.desktop.input(input).is_err() {
                    self.desktop.release()?;
                    return Ok(Reply::Status(422));
                }
                self.last_input = Some(Instant::now());
                Ok(Reply::Status(204))
            }
            _ => Ok(Reply::Status(404)),
        }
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
            || self.cached.jpeg.is_none()
            || self.desktop.prepare_shortcut().is_err()
        {
            return Ok(Reply::Status(422));
        }
        self.last_input = None;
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
        save_data: bool,
    ) -> RemoteResult<Reply> {
        if self
            .last_capture
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(75))
        {
            return Ok(Reply::Status(204));
        }
        self.check_lock()?;
        self.last_capture = Some(now);
        let jpeg = self.desktop.frame_with_data_saver(save_data)?;
        Ok(self.cached.reply(now, jpeg, confirmed))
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
        assert!(matches!(
            cache.reply(now, None, Some(0)),
            Reply::Status(204)
        ));
        let Reply::Jpeg(1, first) = cache.reply(now, Some(vec![1]), Some(0)) else {
            panic!("initial JPEG missing");
        };
        assert!(matches!(cache.reply(now, None, None), Reply::Status(204)));
        assert!(matches!(
            cache.reply(later, Some(vec![1]), Some(1)),
            Reply::Status(204)
        ));
        assert!(matches!(cache.reply(later, None, None), Reply::Jpeg(1, _)));
        let Reply::Jpeg(1, resent) = cache.reply(later, None, Some(0)) else {
            panic!("resumed phone did not receive a full image");
        };
        assert!(Arc::ptr_eq(&first, &resent));
        assert!(matches!(
            cache.reply(later, Some(vec![2]), Some(1)),
            Reply::Jpeg(2, _)
        ));
        assert!(matches!(
            cache.reply(later, None, Some(1)),
            Reply::Jpeg(2, _)
        ));
        assert!(matches!(
            cache.reply(later, None, Some(2)),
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
}
