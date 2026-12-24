//! Backend-neutral native-gesture capability snapshots.
//!
//! Input providers publish lifecycle and device capability changes here. Policy
//! reads only these data, without depending on a concrete input implementation.

#[cfg(feature = "x11-backends")]
use std::sync::{LazyLock, Mutex};

#[derive(Default)]
pub(crate) struct RuntimeStatus {
    pub(crate) available: bool,
    pub(crate) server_version: Option<(u16, u16)>,
    pub(crate) gesture_devices: usize,
    pub(crate) native_gesture_devices: usize,
    pub(crate) fallback_gesture_devices: usize,
    pub(crate) provider: String,
    pub(crate) session_active: Option<bool>,
    pub(crate) active: bool,
    pub(crate) state: String,
    pub(crate) reason: Option<String>,
}

#[cfg(feature = "x11-backends")]
static RUNTIME_STATUS: LazyLock<Mutex<RuntimeStatus>> = LazyLock::new(|| {
    Mutex::new(RuntimeStatus {
        state: "not_initialized".into(),
        ..RuntimeStatus::default()
    })
});

impl RuntimeStatus {
    /// All providers use the same capability definition. Bindings and
    /// temporary application grabs still determine actual delivery.
    pub(crate) fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "available": self.available,
            "server_version": self.server_version.map(|(major, minor)| format!("{major}.{minor}")),
            "gesture_devices": self.gesture_devices,
            "native_gesture_devices": self.native_gesture_devices,
            "fallback_gesture_devices": self.fallback_gesture_devices,
            "provider": self.provider,
            "session_active": self.session_active,
            "device_supported": self.gesture_devices > 0,
            "active": self.active,
            "operational": self.available && self.active && self.gesture_devices > 0,
            "state": self.state,
            "reason": self.reason,
        })
    }
}

#[cfg(feature = "x11-backends")]
pub(crate) fn runtime_status() -> serde_json::Value {
    RUNTIME_STATUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .snapshot()
}

#[cfg(feature = "x11-backends")]
pub(crate) fn change_status(update: impl FnOnce(&mut RuntimeStatus)) {
    let mut status = RUNTIME_STATUS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    update(&mut status);
}
