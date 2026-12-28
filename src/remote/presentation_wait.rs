//! Inactive desktop viewers can stop receiving presentation feedback even
//! though the compositor and the connection are responsive. A wait names
//! one outstanding frame. It cannot retire a frame or authorize any input.
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub(super) epoch: u64,
    pub(super) sequence: u64,
    pub(super) serial: u64,
}

impl Request {
    pub(super) const LEN: usize = 24;

    #[cfg(any(feature = "remote-wayland", test))]
    fn encode(self) -> [u8; Self::LEN] {
        let mut bytes = [0; Self::LEN];
        bytes[..8].copy_from_slice(&self.epoch.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.sequence.to_be_bytes());
        bytes[16..].copy_from_slice(&self.serial.to_be_bytes());
        bytes
    }

    pub(super) fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() != Self::LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid presentation wait size",
            ));
        }
        let value = Self {
            epoch: u64::from_be_bytes(bytes[..8].try_into().unwrap()),
            sequence: u64::from_be_bytes(bytes[8..16].try_into().unwrap()),
            serial: u64::from_be_bytes(bytes[16..].try_into().unwrap()),
        };
        if value.epoch == 0 || value.serial == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid presentation wait identity",
            ));
        }
        Ok(value)
    }
}

/// Exactly one response can refresh the receiver's idle deadline. Even a
/// matching response leaves the normal frame sequence and decoder untouched.
#[derive(Default)]
pub(super) struct ViewerWait {
    #[cfg(any(feature = "remote-wayland", test))]
    serial: u64,
    #[cfg(any(feature = "remote-wayland", test))]
    sent: Option<std::time::Instant>,
    outstanding: Option<Request>,
}

impl ViewerWait {
    #[cfg(any(feature = "remote-wayland", test))]
    pub(super) fn request(
        &mut self,
        epoch: u64,
        sequence: u64,
        now: std::time::Instant,
    ) -> io::Result<Option<[u8; Request::LEN]>> {
        if self.outstanding.is_some()
            || self.sent.is_some_and(|sent| {
                now.saturating_duration_since(sent) < std::time::Duration::from_secs(2)
            })
        {
            return Ok(None);
        }
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or_else(|| io::Error::other("presentation wait serial exhausted"))?;
        let wait = Request {
            epoch,
            sequence,
            serial: self.serial,
        };
        self.outstanding = Some(wait);
        self.sent = Some(now);
        Ok(Some(wait.encode()))
    }

    pub(super) fn confirm(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.outstanding != Some(Request::decode(bytes)?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected presentation wait reply",
            ));
        }
        self.outstanding = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_wait_requires_one_echo_for_the_exact_outstanding_frame() {
        let mut waits = ViewerWait::default();
        let now = std::time::Instant::now();
        let later = now + std::time::Duration::from_secs(3);
        let first = waits.request(3, 94, now).unwrap().unwrap();
        assert!(waits.request(3, 95, later).unwrap().is_none());
        for offset in [7, 15, 23] {
            let mut wrong = first;
            wrong[offset] += 1;
            assert!(waits.confirm(&wrong).is_err());
        }
        assert!(waits.confirm(&first[..23]).is_err());
        waits.confirm(&first).unwrap();
        assert!(waits.confirm(&first).is_err());
        assert!(waits.request(3, 94, now).unwrap().is_none());
        let second = waits.request(3, 94, later).unwrap().unwrap();
        assert!(waits.confirm(&first).is_err());
        waits.confirm(&second).unwrap();
        assert!(Request::decode(&[0; Request::LEN]).is_err());
    }
}
