//! Exact X11 window lifetime correlation for a separately authenticated witness.
//!
//! These records do not confer the desktop observer role. A backend must bind
//! the resource to the actual host and confirm retirement on its native route.

use crate::{identifier, valid_token, Token};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum X11LossVersion {
    V1,
}

/// The coordinator obtains process identity from the authenticated host
/// socket. A front end supplies only its own native XID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct X11Enrollment {
    pub challenge: String,
    pub session_id: String,
    pub token: Token,
    pub window_xid: u32,
    pub owner_pid: u32,
    pub owner_start_ticks: u64,
}

impl X11Enrollment {
    pub fn matches(&self, binding: &X11SurfaceBinding, observer_generation: &str) -> bool {
        binding.valid()
            && binding.token == self.token
            && binding.session_id == self.session_id
            && binding.window_xid == self.window_xid
            && binding.owner_pid == self.owner_pid
            && binding.owner_start_ticks == self.owner_start_ticks
            && binding.observer_generation == observer_generation
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct X11SurfaceBinding {
    pub version: X11LossVersion,
    pub token: Token,
    pub session_id: String,
    pub binding_id: String,
    pub observer_generation: String,
    pub server_generation: String,
    pub root_xid: u32,
    pub window_xid: u32,
    pub window_generation: u64,
    pub owner_pid: u32,
    pub owner_start_ticks: u64,
    pub route_generation: u64,
    /// Observer-local event order at the closed native enrollment boundary.
    pub enrollment_serial: u64,
}

impl X11SurfaceBinding {
    pub fn valid(&self) -> bool {
        valid_token(&self.token)
            && [
                &self.session_id,
                &self.binding_id,
                &self.observer_generation,
                &self.server_generation,
            ]
            .into_iter()
            .all(|value| identifier(value))
            && self.root_xid != 0
            && self.window_xid != 0
            && self.root_xid != self.window_xid
            && self.window_generation != 0
            && self.owner_pid != 0
            && self.owner_start_ticks != 0
            && self.route_generation != 0
            && self.enrollment_serial != 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct X11LossReceipt {
    pub binding: X11SurfaceBinding,
    /// Same observer-local order as enrollment. The witness excludes SendEvent.
    pub destroy_serial: u64,
    /// All retained pixels from this exact window incarnation are purged here.
    pub purge_serial: u64,
    /// The observer ordered this full-frame capture after the purge.
    pub frame_serial: u64,
    pub submitted_sbc: u64,
    pub completed_sbc: u64,
}

impl X11LossReceipt {
    pub fn valid(&self) -> bool {
        self.binding.valid()
            && self.binding.enrollment_serial < self.destroy_serial
            && self.destroy_serial < self.purge_serial
            && self.purge_serial < self.frame_serial
            && self.submitted_sbc != 0
            && self.submitted_sbc <= self.completed_sbc
            && self.completed_sbc <= i64::MAX as u64
    }
}
