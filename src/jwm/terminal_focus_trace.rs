//! Opt-in terminal focus diagnostics. The event thread only copies bounded
//! records into preallocated memory. No logging, filesystem writes, X11 queries,
//! acknowledgements or timers are added to the input/animation path. Export
//! through `get_terminal_focus_trace` after the experiment, before teardown.

use crate::backend::api::BackendEvent;
use crate::backend::common_define::WindowId;
use crate::core::animation::AnimationKind;
use crate::core::models::ClientKey;
use crate::jwm::Jwm;
use serde::Serialize;
use slotmap::Key;
use std::collections::VecDeque;
use std::time::Instant;

const CAPACITY: usize = 2048;
// The existing IPC clients reject frames over 1 MiB. Leave ample space for
// the response envelope and export a byte-bounded tail without changing that
// protocol limit. This work runs only when the diagnostic query is requested.
const EXPORT_RECORD_BYTES: usize = 512 * 1024;

#[derive(Default)]
pub(crate) struct TerminalFocusTrace {
    buffer: Option<Buffer>,
    raw_keys: bool,
}

struct Buffer {
    records: VecDeque<Record>,
    total: u64,
    overwritten: u64,
}

#[derive(Clone, Copy, Serialize)]
struct ClientState {
    // WindowId is the backend-neutral managed ID, not a native XID. The
    // producer's PID/XID record provides that mapping in the native fixture.
    window: u64,
    incarnation: u64,
    pid: Option<u32>,
    monitor: Option<i32>,
    tags: u32,
    visible: bool,
    hidden: bool,
    sticky: bool,
    above: bool,
    pip: bool,
    fullscreen: bool,
    rect: [i32; 4],
    animation: Option<&'static str>,
    animation_from: Option<[i32; 4]>,
    animation_to: Option<[i32; 4]>,
    animation_elapsed_us: Option<u64>,
    animation_duration_us: Option<u64>,
}

#[derive(Clone, Copy, Serialize)]
struct Record {
    sequence: u64,
    monotonic_ns: Option<u64>,
    event: &'static str,
    window: Option<u64>,
    detail: u64,
    selected_window: Option<u64>,
    selected_monitor: Option<i32>,
    active_tags: Option<u32>,
    config_reload_count: u64,
    mouse_guard_remaining_us: u64,
    terminal: Option<ClientState>,
    target: Option<ClientState>,
}

impl TerminalFocusTrace {
    pub(crate) fn from_env() -> Self {
        Self::new(
            std::env::var("JWM_TERMINAL_FOCUS_TRACE").as_deref() == Ok("1"),
            std::env::var("JWM_TERMINAL_FOCUS_TRACE_RAW_KEYS").as_deref() == Ok("1"),
        )
    }

    fn new(enabled: bool, raw_keys: bool) -> Self {
        Self {
            buffer: enabled.then(|| Buffer {
                records: VecDeque::with_capacity(CAPACITY),
                total: 0,
                overwritten: 0,
            }),
            raw_keys: enabled && raw_keys,
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.buffer.is_some()
    }

    fn key_event(&self, event: &BackendEvent) -> Option<(&'static str, u64)> {
        if !self.enabled() {
            return None;
        }
        match event {
            // Normal diagnostics retain only Alt chords. The private fixture
            // may explicitly request all keys to diagnose a missing modifier;
            // otherwise that very failure would be filtered out of the trace.
            // detail = repeat:bit63 | keycode:bits48..55 | state:bits32..47
            //          | server_time_ms:bits0..31.
            BackendEvent::KeyPress {
                keycode,
                state,
                time,
                repeat,
            } if self.raw_keys || state & (1 << 3) != 0 => Some((
                "key-press",
                (u64::from(*repeat) << 63)
                    | (u64::from(*keycode) << 48)
                    | (u64::from(*state) << 32)
                    | u64::from(*time),
            )),
            // X11 adapters do not expose their pre-release modifier mask as
            // state_after. Bit62 explicitly marks whether that field exists;
            // zero with bit62 clear means unknown, not "no modifiers".
            BackendEvent::KeyRelease {
                keycode,
                state_after,
                time,
            } if self.raw_keys => Some((
                "key-release",
                (u64::from(state_after.is_some()) << 62)
                    | (u64::from(*keycode) << 48)
                    | (u64::from(state_after.unwrap_or(0)) << 32)
                    | u64::from(*time),
            )),
            _ => None,
        }
    }

    fn push(&mut self, mut record: Record) {
        let Some(buffer) = self.buffer.as_mut() else {
            return;
        };
        buffer.total = buffer.total.saturating_add(1);
        record.sequence = buffer.total;
        if buffer.records.len() == CAPACITY {
            buffer.records.pop_front();
            buffer.overwritten = buffer.overwritten.saturating_add(1);
        }
        buffer.records.push_back(record);
    }

    pub(crate) fn snapshot(&self) -> serde_json::Value {
        // Formatting/allocation happens only for this explicitly requested
        // diagnostic read, never while recording an event.
        match &self.buffer {
            Some(buffer) => {
                let mut records = Vec::new();
                let mut bytes = 2; // array brackets
                for record in buffer.records.iter().rev() {
                    let value = serde_json::to_value(record)
                        .expect("trace record contains JSON primitives");
                    let size = serde_json::to_vec(&value).expect("JSON value").len() + 1;
                    if bytes + size > EXPORT_RECORD_BYTES {
                        break;
                    }
                    bytes += size;
                    records.push(value);
                }
                records.reverse();
                serde_json::json!({
                    "schema": 1, "enabled": true, "clock": "CLOCK_MONOTONIC",
                    "raw_keys": self.raw_keys,
                    "capacity": CAPACITY, "total_events": buffer.total,
                    "overwritten": buffer.overwritten,
                    "export_omitted": buffer.records.len() - records.len(),
                    "records": records,
                })
            }
            None => serde_json::json!({
                "schema": 1, "enabled": false, "clock": "CLOCK_MONOTONIC",
                "raw_keys": false,
                "capacity": CAPACITY, "total_events": 0, "overwritten": 0,
                "export_omitted": 0, "records": [],
            }),
        }
    }
}

fn monotonic_ns() -> Option<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is an initialized, writable timespec. CLOCK_MONOTONIC
    // is the same clock used by Python time.monotonic_ns() on Linux.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return None;
    }
    u64::try_from(time.tv_sec)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(time.tv_nsec).ok()?)
}

impl Jwm {
    fn trace_client_state(&self, key: ClientKey, now: Instant) -> Option<ClientState> {
        let client = self.state.clients.get(key)?;
        let animation = self.animations.active.get(&key);
        let rect = |r: crate::core::types::Rect| [r.x, r.y, r.w, r.h];
        Some(ClientState {
            window: client.win.raw(),
            incarnation: key.data().as_ffi(),
            pid: client.pid,
            monitor: client
                .mon
                .and_then(|m| self.state.monitors.get(m))
                .map(|m| m.num),
            tags: client.state.tags,
            visible: self.is_client_visible_by_key(key),
            hidden: client.state.is_hidden,
            sticky: client.state.is_sticky,
            above: client.state.is_above,
            pip: client.state.is_pip,
            fullscreen: client.state.is_fullscreen,
            rect: [
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            ],
            animation: animation.map(|a| match a.kind {
                AnimationKind::Layout => "layout",
                AnimationKind::Float => "float",
                AnimationKind::Appear => "appear",
                AnimationKind::Hide => "hide",
            }),
            animation_from: animation.map(|a| rect(a.from)),
            animation_to: animation.map(|a| rect(a.to)),
            animation_elapsed_us: animation
                .map(|a| now.saturating_duration_since(a.started_at).as_micros() as u64),
            animation_duration_us: animation.map(|a| a.duration.as_micros() as u64),
        })
    }

    pub(crate) fn trace_terminal_focus(
        &mut self,
        event: &'static str,
        window: Option<WindowId>,
        detail: u64,
    ) {
        if !self.terminal_focus_trace.enabled() {
            return;
        }
        let now = Instant::now();
        let selected = self
            .get_selected_client_key()
            .and_then(|k| self.state.clients.get(k));
        let monitor = self.state.sel_mon.and_then(|k| self.state.monitors.get(k));
        let terminal = self
            .scratchpads
            .get("term")
            .and_then(|&k| self.trace_client_state(k, now));
        let target = window
            .and_then(|w| self.wintoclient(w))
            .and_then(|k| self.trace_client_state(k, now));
        self.terminal_focus_trace.push(Record {
            sequence: 0,
            monotonic_ns: monotonic_ns(),
            event,
            window: window.map(WindowId::raw),
            detail,
            selected_window: selected.map(|c| c.win.raw()),
            selected_monitor: monitor.map(|m| m.num),
            active_tags: monitor.map(|m| m.get_active_tags()),
            config_reload_count: self.config_reload_count,
            mouse_guard_remaining_us: self.suppress_mouse_focus_until.map_or(0, |until| {
                until.saturating_duration_since(now).as_micros() as u64
            }),
            terminal,
            target,
        });
    }

    pub(crate) fn trace_terminal_backend_event(&mut self, event: &BackendEvent) {
        if !self.terminal_focus_trace.enabled() {
            return;
        }
        if let Some((name, detail)) = self.terminal_focus_trace.key_event(event) {
            self.trace_terminal_focus(name, None, detail);
            return;
        }
        match event {
            BackendEvent::MappingNotify => {
                self.trace_terminal_focus("mapping-notify", None, 0);
            }
            BackendEvent::FocusIn { window } => {
                self.trace_terminal_focus("focus-in", Some(*window), 0)
            }
            BackendEvent::FocusOut { window } => {
                self.trace_terminal_focus("focus-out", Some(*window), 0)
            }
            BackendEvent::EnterNotify { window, .. } => {
                self.trace_terminal_focus("enter-notify", Some(*window), 0)
            }
            BackendEvent::WindowDestroyed(window) => {
                self.trace_terminal_focus("window-destroyed", Some(*window), 0)
            }
            BackendEvent::WindowUnmapped { window, .. } => {
                self.trace_terminal_focus("window-unmapped", Some(*window), 0)
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Record {
        Record {
            sequence: 0,
            monotonic_ns: Some(123),
            event: "toggle-hide",
            window: Some(6),
            detail: 0,
            selected_window: Some(7),
            selected_monitor: Some(0),
            active_tags: Some(1),
            config_reload_count: 1,
            mouse_guard_remaining_us: 0,
            terminal: None,
            target: None,
        }
    }

    #[test]
    fn disabled_recorder_allocates_no_ring_and_exports_no_events() {
        let mut trace = TerminalFocusTrace::default();
        trace.push(record());
        assert!(trace.buffer.is_none());
        assert_eq!(trace.snapshot()["enabled"], false);
        assert_eq!(trace.snapshot()["total_events"], 0);
    }

    #[test]
    fn raw_key_opt_in_exposes_missing_modifiers_without_widening_default_scope() {
        let ordinary = TerminalFocusTrace::new(true, false);
        let raw = TerminalFocusTrace::new(true, true);
        let disabled = TerminalFocusTrace::new(false, true);
        assert_eq!(ordinary.snapshot()["raw_keys"], false);
        assert_eq!(raw.snapshot()["raw_keys"], true);
        assert_eq!(disabled.snapshot()["raw_keys"], false);
        for state in [0, 1, 8, 9] {
            let event = BackendEvent::KeyPress {
                keycode: 57,
                state,
                time: 1234,
                repeat: false,
            };
            let expected = Some((
                "key-press",
                (57_u64 << 48) | (u64::from(state) << 32) | 1234,
            ));
            assert_eq!(raw.key_event(&event), expected);
            assert_eq!(
                ordinary.key_event(&event),
                if state & 8 != 0 { expected } else { None }
            );
            assert_eq!(disabled.key_event(&event), None);
        }
        for state_after in [None, Some(0), Some(9)] {
            let event = BackendEvent::KeyRelease {
                keycode: 57,
                state_after,
                time: 1235,
            };
            let (name, detail) = raw.key_event(&event).unwrap();
            assert_eq!(name, "key-release");
            assert_eq!((detail >> 62) & 1, u64::from(state_after.is_some()));
            assert_eq!((detail >> 48) & 0xff, 57);
            assert_eq!((detail >> 32) & 0xffff, u64::from(state_after.unwrap_or(0)));
            assert_eq!(detail & 0xffff_ffff, 1235);
            assert_eq!(ordinary.key_event(&event), None);
            assert_eq!(disabled.key_event(&event), None);
        }
    }

    #[test]
    fn bounded_trace_retains_order_and_reports_overwrite_without_draining() {
        let mut trace = TerminalFocusTrace::new(true, false);
        let capacity = trace.buffer.as_ref().unwrap().records.capacity();
        for _ in 0..CAPACITY + 3 {
            trace.push(record());
        }
        let buffer = trace.buffer.as_ref().unwrap();
        assert_eq!(buffer.records.capacity(), capacity);
        assert_eq!(buffer.records.len(), CAPACITY);
        assert_eq!(buffer.overwritten, 3);
        assert_eq!(buffer.records.front().unwrap().sequence, 4);
        assert_eq!(
            buffer.records.back().unwrap().sequence,
            (CAPACITY + 3) as u64
        );
        let first = trace.snapshot();
        assert_eq!(first, trace.snapshot());
        assert_eq!(first["records"][0]["event"], "toggle-hide");
        assert_eq!(
            first["export_omitted"].as_u64().unwrap() as usize
                + first["records"].as_array().unwrap().len(),
            CAPACITY
        );
    }

    #[test]
    fn full_state_export_fits_existing_ipc_limit_and_discloses_omitted_tail() {
        let state = ClientState {
            window: u64::MAX,
            incarnation: u64::MAX,
            pid: Some(u32::MAX),
            monitor: Some(i32::MAX),
            tags: u32::MAX,
            visible: false,
            hidden: false,
            sticky: false,
            above: false,
            pip: false,
            fullscreen: false,
            rect: [i32::MIN; 4],
            animation: Some("appear"),
            animation_from: Some([i32::MIN; 4]),
            animation_to: Some([i32::MIN; 4]),
            animation_elapsed_us: Some(u64::MAX),
            animation_duration_us: Some(u64::MAX),
        };
        let mut trace = TerminalFocusTrace::new(true, false);
        for _ in 0..CAPACITY {
            trace.push(Record {
                terminal: Some(state),
                target: Some(state),
                ..record()
            });
        }
        let snapshot = trace.snapshot();
        let response = serde_json::json!({"success": true, "data": snapshot});
        assert!(serde_json::to_vec(&response).unwrap().len() < 1024 * 1024);
        let exported = snapshot["records"].as_array().unwrap();
        let omitted = snapshot["export_omitted"].as_u64().unwrap();
        assert!(omitted > 0);
        assert_eq!(omitted as usize + exported.len(), CAPACITY);
        assert_eq!(exported.first().unwrap()["sequence"], omitted + 1);
        assert_eq!(exported.last().unwrap()["sequence"], CAPACITY as u64);
        assert_eq!(snapshot["overwritten"], 0);
    }

    #[test]
    fn trace_clock_is_available_and_monotonic() {
        let first = monotonic_ns().expect("CLOCK_MONOTONIC");
        assert!(monotonic_ns().unwrap() >= first);
    }
}
