//! Own the X11 connections on one thread. A stalled TLS client must never
//! prevent an automatic button release or extend the lifetime of a grant.
use super::{http::Request, lock::LockGuard};
use jwm::remote::{
    RemoteResult,
    key::generate_session_key,
    phone_desktop::{PhoneDesktop, PhoneInput},
};
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

const PAIR_WINDOW: Duration = Duration::from_secs(120);
const SESSION_LIMIT: Duration = Duration::from_secs(30 * 60);
const IDLE: Duration = Duration::from_secs(90);
const INPUT_LEASE: Duration = Duration::from_secs(4);
const LOCK_POLL: Duration = Duration::from_millis(250);

pub(super) enum Reply {
    Status(u16),
    Json(Vec<u8>),
    Jpeg(Arc<Vec<u8>>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    pin: String,
}

enum Grant {
    Waiting {
        pin: String,
        attempts: u8,
        until: Instant,
    },
    Paired {
        token: String,
        last: Instant,
        until: Instant,
    },
    Closed,
}

impl Grant {
    fn new(pin: String, now: Instant) -> Self {
        Self::Waiting {
            pin,
            attempts: 5,
            until: now + PAIR_WINDOW,
        }
    }

    fn expired(&self, now: Instant) -> bool {
        match self {
            Self::Waiting { until, .. } => now >= *until,
            Self::Paired { last, until, .. } => now >= *until || now.duration_since(*last) >= IDLE,
            Self::Closed => true,
        }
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
        *self = Self::Paired {
            token: generate_session_key().1,
            last: now,
            until: now + SESSION_LIMIT,
        };
        let Self::Paired { token, .. } = self else {
            unreachable!()
        };
        Ok(token)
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
    allow_input: bool,
    desktop: PhoneDesktop,
    guard: LockGuard,
    last_lock_check: Instant,
    last_input: Option<Instant>,
    last_capture: Option<Instant>,
    cached: Option<(Instant, Arc<Vec<u8>>)>,
}

impl Session {
    pub(super) fn new(
        pin: String,
        allow_input: bool,
        desktop: PhoneDesktop,
        guard: LockGuard,
    ) -> Self {
        let now = Instant::now();
        Self {
            grant: Grant::new(pin, now),
            allow_input,
            desktop,
            guard,
            last_lock_check: now,
            last_input: None,
            last_capture: None,
            cached: None,
        }
    }

    pub(super) fn active(&mut self) -> RemoteResult<bool> {
        let now = Instant::now();
        if self.grant.expired(now) {
            return Ok(false);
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
        Ok(true)
    }

    fn check_lock(&mut self) -> RemoteResult<()> {
        self.guard.check()?;
        self.last_lock_check = Instant::now();
        Ok(())
    }

    pub(super) fn handle(&mut self, request: Request) -> RemoteResult<Reply> {
        let now = Instant::now();
        if request.path == "/pair" {
            let Ok(attempt) = serde_json::from_slice::<Pair>(&request.body) else {
                return Ok(Reply::Status(400));
            };
            let token = match self.grant.pair(&attempt.pin, now) {
                Ok(token) => token,
                Err(code) => return Ok(Reply::Status(code)),
            };
            eprintln!("Phone paired. Ctrl+C stops sharing.");
            let info = serde_json::json!({"token":token, "allow_input": self.allow_input});
            return Ok(Reply::Json(serde_json::to_vec(&info)?));
        }
        if !self.grant.authorize(request.bearer.as_deref(), now) {
            return Ok(Reply::Status(401));
        }
        match request.path.as_str() {
            "/disconnect" => {
                self.grant = Grant::Closed;
                self.desktop.release()?;
                Ok(Reply::Status(204))
            }
            "/frame" => self.frame(now),
            "/input" if !self.allow_input => Ok(Reply::Status(403)),
            "/input" => {
                let Ok(input) = serde_json::from_slice::<PhoneInput>(&request.body) else {
                    return Ok(Reply::Status(400));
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

    fn frame(&mut self, now: Instant) -> RemoteResult<Reply> {
        if self
            .last_capture
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(75))
        {
            return Ok(Reply::Status(204));
        }
        self.check_lock()?;
        self.last_capture = Some(now);
        if let Some(jpeg) = self.desktop.frame()? {
            let frame = Arc::new(jpeg);
            self.cached = Some((now, frame.clone()));
            return Ok(Reply::Jpeg(frame));
        }
        // The phone may have lost the response to a changed frame. Reuse
        // the JPEG periodically without another encoding pass.
        if let Some((sent, frame)) = &mut self.cached
            && now.duration_since(*sent) >= Duration::from_secs(3)
        {
            *sent = now;
            return Ok(Reply::Jpeg(frame.clone()));
        }
        Ok(Reply::Status(204))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
