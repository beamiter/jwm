//! Authoritative JWM lock/resume facts, independent of compositor body mode.
//! Same-UID is not a hostile-process sandbox; the daemon additionally binds
//! this role to its explicitly configured JWM executable and kernel peer PID.
use companion_client::Client;
use companion_protocol::x11_loss::{X11Enrollment, X11LossReceipt, X11SurfaceBinding};
use companion_protocol::{OwnerLocation, Reply, Request};
use std::{
    collections::VecDeque,
    io::Read,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(feature = "backend-wayland-udev")]
#[path = "companion_wayland_owner.rs"]
pub(crate) mod wayland_owner;

pub(crate) enum NativeLossCommand {
    Enroll(X11Enrollment),
    Retain(Option<String>),
    Disarm(String),
    Locate(LocatePreviousOwner),
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct LocatePreviousOwner {
    pub request_id: String,
    pub binding_id: String,
}

struct LocationLookup {
    query: LocatePreviousOwner,
    started: bool,
    result: Option<Option<OwnerLocation>>,
}

#[derive(Default)]
struct NativeCommands {
    lifecycle: VecDeque<NativeLossCommand>,
    location: Option<LocationLookup>,
}

impl NativeCommands {
    fn has_pending(&self) -> bool {
        !self.lifecycle.is_empty() || self.location.as_ref().is_some_and(|entry| !entry.started)
    }

    fn drain(&mut self) -> Vec<NativeLossCommand> {
        let mut commands: Vec<_> = self.lifecycle.drain(..).collect();
        if let Some(entry) = self.location.as_mut().filter(|entry| !entry.started) {
            entry.started = true;
            commands.push(NativeLossCommand::Locate(entry.query.clone()));
        }
        commands
    }

    fn locate(&mut self, query: LocatePreviousOwner) {
        if self
            .location
            .as_ref()
            .is_none_or(|entry| entry.query != query)
        {
            self.location = Some(LocationLookup {
                query,
                started: false,
                result: None,
            });
        }
    }

    fn complete(&mut self, query: LocatePreviousOwner, location: Option<OwnerLocation>) {
        if let Some(entry) = self
            .location
            .as_mut()
            .filter(|entry| entry.started && entry.query == query && entry.result.is_none())
        {
            entry.result = Some(location.filter(OwnerLocation::valid));
        }
    }

    fn take_location(&mut self, unlocked: bool) -> Option<Request> {
        let entry = self.location.take_if(|entry| entry.result.is_some())?;
        Some(Request::X11PreviousOwnerLocated {
            request_id: entry.query.request_id,
            binding_id: entry.query.binding_id,
            location: entry.result.flatten().filter(|_| unlocked),
        })
    }
}

struct NativeLoss {
    generation: String,
    notify: crate::backend::update_notifier::AsyncUpdateNotifier,
    commands: Mutex<NativeCommands>,
    enrollments: Mutex<VecDeque<Request>>,
    receipt: Mutex<Option<X11LossReceipt>>,
}

static NATIVE_LOSS: OnceLock<NativeLoss> = OnceLock::new();

fn native_loss_generation() -> Option<String> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let ticks = stat
        .rsplit_once(") ")?
        .1
        .split_whitespace()
        .nth(19)?
        .parse::<u64>()
        .ok()?;
    if ticks == 0 {
        return None;
    }
    let mut random = [0; 16];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut random)
        .ok()?;
    let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("{}:{ticks}:{nonce}", std::process::id()))
}

pub(crate) fn native_loss_commands_pending() -> bool {
    NATIVE_LOSS
        .get()
        .is_some_and(|native| native.commands.lock().unwrap().has_pending())
}

pub(crate) fn native_loss_commands() -> Vec<NativeLossCommand> {
    NATIVE_LOSS
        .get()
        .map(|native| native.commands.lock().unwrap().drain())
        .unwrap_or_default()
}

pub(crate) fn observer_generation() -> Option<&'static str> {
    NATIVE_LOSS.get().map(|native| native.generation.as_str())
}

pub(crate) fn complete_native_enrollment(challenge: String, binding: Option<X11SurfaceBinding>) {
    if let Some(native) = NATIVE_LOSS.get() {
        let mut queue = native.enrollments.lock().unwrap();
        if queue.len() < 4 {
            queue.push_back(Request::X11LossEnrollment { challenge, binding });
        }
    }
}

pub(crate) fn complete_previous_owner_location(
    query: LocatePreviousOwner,
    location: Option<OwnerLocation>,
) {
    if let Some(native) = NATIVE_LOSS.get() {
        native.commands.lock().unwrap().complete(query, location);
    }
}

pub(crate) fn publish_native_loss_receipt(receipt: X11LossReceipt) {
    if let Some(native) = NATIVE_LOSS.get() {
        let mut stored = native.receipt.lock().unwrap();
        if stored.as_ref() != Some(&receipt) {
            *stored = Some(receipt);
        }
    }
}

impl NativeLoss {
    fn queue(&self, command: NativeLossCommand) {
        match &command {
            NativeLossCommand::Retain(binding) => {
                let mut receipt = self.receipt.lock().unwrap();
                if receipt
                    .as_ref()
                    .is_some_and(|r| binding.as_ref() != Some(&r.binding.binding_id))
                {
                    *receipt = None;
                }
            }
            NativeLossCommand::Disarm(binding) => {
                let mut receipt = self.receipt.lock().unwrap();
                if receipt
                    .as_ref()
                    .is_some_and(|r| &r.binding.binding_id == binding)
                {
                    *receipt = None;
                }
            }
            NativeLossCommand::Enroll(_) => {}
            NativeLossCommand::Locate(_) => unreachable!("location has a separate bounded slot"),
        }
        let mut commands = self.commands.lock().unwrap();
        if commands.lifecycle.len() < 4 {
            commands.lifecycle.push_back(command);
            self.notify.notify();
        }
    }
}
static CONNECTED: AtomicBool = AtomicBool::new(false);
pub(crate) fn connected() -> bool {
    CONNECTED.load(Ordering::Acquire)
}
static ENABLED: AtomicBool = AtomicBool::new(false);
static HAVE_STATE: AtomicBool = AtomicBool::new(false);
static LOCKED: AtomicBool = AtomicBool::new(true);
pub(crate) fn publish_locked(locked: bool) {
    LOCKED.store(locked, Ordering::Release);
    HAVE_STATE.store(true, Ordering::Release);
}

pub(crate) fn owner_location_allowed() -> bool {
    HAVE_STATE.load(Ordering::Acquire) && !LOCKED.load(Ordering::Acquire)
}

#[derive(Default, PartialEq, Eq)]
enum NativeHandshake {
    #[default]
    Waiting,
    Offered,
    Registering,
    Registered,
}

impl NativeHandshake {
    fn retain(&mut self, binding_id: &Option<String>) -> bool {
        match self {
            Self::Waiting if binding_id.is_none() => {
                *self = Self::Offered;
                false
            }
            Self::Registering => {
                *self = Self::Registered;
                true
            }
            Self::Registered => true,
            _ => false,
        }
    }
}

#[derive(PartialEq, Eq)]
enum DesktopDialect {
    Legacy,
    X11V1,
    X11V2,
    #[cfg(feature = "backend-wayland-udev")]
    WaylandV1,
}

impl DesktopDialect {
    fn source(&self, pid: u32) -> String {
        match self {
            Self::Legacy => format!("jwm-desktop-{pid}"),
            Self::X11V1 => format!("jwm-desktop-x11-loss-v1-{pid}"),
            Self::X11V2 => format!("jwm-desktop-x11-loss-v2-{pid}"),
            #[cfg(feature = "backend-wayland-udev")]
            Self::WaylandV1 => format!("jwm-desktop-wayland-owner-v1-{pid}"),
        }
    }

    fn fallback(
        &mut self,
        handshake: &NativeHandshake,
        deadline: Option<Instant>,
        now: Instant,
    ) -> bool {
        if *self == Self::X11V2
            && *handshake == NativeHandshake::Waiting
            && deadline.is_some_and(|deadline| now >= deadline)
        {
            *self = Self::X11V1;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod native_handshake_tests {
    use super::*;

    #[test]
    fn legacy_acceptance_cannot_enable_native_messages() {
        let mut handshake = NativeHandshake::default();
        assert!(!handshake.retain(&Some("unsolicited-binding".into())));
        assert!(handshake == NativeHandshake::Waiting);
    }

    #[test]
    fn offers_and_registration_acknowledgements_are_separate() {
        let mut handshake = NativeHandshake::default();
        assert!(!handshake.retain(&None));
        assert!(handshake == NativeHandshake::Offered);
        handshake = NativeHandshake::Registering;
        assert!(handshake.retain(&Some("durable-binding".into())));
        assert!(handshake == NativeHandshake::Registered);
    }

    #[test]
    fn v2_falls_back_once_only_if_the_native_offer_is_missing() {
        let now = Instant::now();
        let mut dialect = DesktopDialect::X11V2;
        assert_eq!(dialect.source(123), "jwm-desktop-x11-loss-v2-123");
        assert!(!dialect.fallback(&NativeHandshake::Waiting, None, now));
        for handshake in [NativeHandshake::Offered, NativeHandshake::Registered] {
            assert!(!dialect.fallback(&handshake, Some(now), now));
        }
        assert!(dialect.fallback(&NativeHandshake::Waiting, Some(now), now));
        assert_eq!(dialect.source(123), "jwm-desktop-x11-loss-v1-123");
        assert!(!dialect.fallback(&NativeHandshake::Waiting, Some(now), now));
    }

    #[test]
    fn locator_preserves_lifecycle_order_discards_stale_results_and_respects_lock() {
        let request = |id: &str| LocatePreviousOwner {
            request_id: id.into(),
            binding_id: "old-binding".into(),
        };
        let location = OwnerLocation {
            workspaces: vec![1, 3],
            output: Some("DP-2".into()),
        };
        let mut commands = NativeCommands::default();
        commands.locate(request("first"));
        commands
            .lifecycle
            .push_back(NativeLossCommand::Disarm("displaced".into()));
        assert!(matches!(
            commands.drain().as_slice(),
            [NativeLossCommand::Disarm(_), NativeLossCommand::Locate(_)]
        ));

        commands.locate(request("newer"));
        commands.complete(request("first"), Some(location.clone()));
        assert!(commands.take_location(true).is_none());
        assert!(matches!(
            commands.drain().as_slice(),
            [NativeLossCommand::Locate(_)]
        ));
        commands.complete(request("newer"), Some(location.clone()));
        assert!(
            matches!(commands.take_location(false), Some(Request::X11PreviousOwnerLocated {
            request_id, location: None, ..
        }) if request_id == "newer")
        );
        assert!(!commands.has_pending());

        commands.locate(request("unlocked"));
        commands.drain();
        commands.complete(request("unlocked"), Some(location.clone()));
        assert!(
            matches!(commands.take_location(true), Some(Request::X11PreviousOwnerLocated {
            request_id, location: Some(found), ..
        }) if request_id == "unlocked" && found == location)
        );
    }
}

pub(crate) fn start(
    default_enabled: bool,
    notifier: Option<crate::backend::update_notifier::AsyncUpdateNotifier>,
    #[cfg(feature = "backend-wayland-udev")] native_wayland: bool,
) {
    #[cfg(not(feature = "backend-wayland-udev"))]
    let native_wayland = false;
    let native_requested =
        !native_wayland && std::env::var("JWM_COMPANION_X11_LOSS").as_deref() == Ok("1");
    if !(default_enabled
        || native_requested
        || [
            "JWM_COMPANION_OBSERVER",
            "JWM_COMPANION_SCENE",
            "JWM_EVA_COMPANION",
        ]
        .iter()
        .any(|key| std::env::var(key).as_deref() == Ok("1")))
        || std::env::var_os("SSH_CONNECTION").is_some()
    {
        return;
    }
    let (Ok(session), Some(runtime)) = (
        std::env::var("XDG_SESSION_ID"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    ) else {
        return;
    };
    if ENABLED.swap(true, Ordering::AcqRel) {
        return;
    }
    #[cfg(feature = "backend-wayland-udev")]
    if native_wayland && let Some(notify) = notifier.clone() {
        wayland_owner::start(notify);
    }
    if native_requested {
        if let (Some(generation), Some(notify)) = (native_loss_generation(), notifier) {
            let _ = NATIVE_LOSS.set(NativeLoss {
                generation,
                notify,
                commands: Default::default(),
                enrollments: Default::default(),
                receipt: Default::default(),
            });
        } else {
            log::warn!(
                "Native X11 loss observer unavailable: process identity or event readiness missing"
            );
        }
    }
    let path = std::env::var_os("EVA_COMPANION_SOCKET")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(runtime).join("jcompanion/eva.sock"));
    let _ = std::thread::Builder::new()
        .name("jwm-companion-desktop".into())
        .spawn(move || {
            let mut dialect = if NATIVE_LOSS.get().is_some() {
                DesktopDialect::X11V2
            } else {
                DesktopDialect::Legacy
            };
            #[cfg(feature = "backend-wayland-udev")]
            if wayland_owner::enabled() {
                dialect = DesktopDialect::WaylandV1;
            }
            let mut desktop_offer_deadline = None;
            let mut connection: Option<Client> = None;
            let mut accepted = false;
            let mut retry = Instant::now();
            let mut sent = None;
            let mut offset = suspend_offset_ns();
            let mut resume_pending = false;
            let mut native_handshake = NativeHandshake::default();
            let mut native_resend_at = Instant::now();
            loop {
                if let Some(now) = suspend_offset_ns() {
                    if offset.is_some_and(|old| resume_observed(old, now)) {
                        resume_pending = true;
                    }
                    offset = Some(now);
                }
                if connection.is_none() && Instant::now() >= retry {
                    let source = dialect.source(std::process::id());
                    match Client::connect_desktop(&path, session.clone(), source) {
                        Ok(c) => connection = Some(c),
                        Err(_) => retry = Instant::now() + Duration::from_secs(2),
                    }
                }
                let mut lost = false;
                if let Some(client) = connection.as_mut() {
                    match client.poll() {
                        Ok(replies) => {
                            for reply in replies {
                                match reply {
                                    Reply::Accepted { .. } => {
                                        if !accepted && dialect == DesktopDialect::X11V2 {
                                            desktop_offer_deadline =
                                                Some(Instant::now() + Duration::from_secs(1));
                                        }
                                        accepted = true;
                                        CONNECTED.store(true, Ordering::Release);
                                        sent = None;
                                    }
                                    Reply::Rejected { .. } => lost = true,
                                    Reply::X11LossEnroll { offer } => {
                                        if let Some(native) = NATIVE_LOSS.get().filter(|_| {
                                            native_handshake == NativeHandshake::Registered
                                        }) {
                                            native.queue(NativeLossCommand::Enroll(offer));
                                        }
                                    }
                                    Reply::X11LossRetain { binding_id } => {
                                        if let Some(native) = NATIVE_LOSS
                                            .get()
                                            .filter(|_| native_handshake.retain(&binding_id))
                                        {
                                            native.queue(NativeLossCommand::Retain(binding_id));
                                        }
                                    }
                                    Reply::X11LossDisarm { binding_id } => {
                                        if let Some(native) = NATIVE_LOSS.get().filter(|_| {
                                            native_handshake == NativeHandshake::Registered
                                        }) {
                                            native.queue(NativeLossCommand::Disarm(binding_id));
                                        }
                                    }
                                    Reply::X11LocatePreviousOwner {
                                        request_id,
                                        binding_id,
                                    } => {
                                        if let Some(native) = NATIVE_LOSS.get().filter(|_| {
                                            native_handshake == NativeHandshake::Registered
                                                && dialect == DesktopDialect::X11V2
                                                && companion_protocol::identifier(&request_id)
                                                && companion_protocol::identifier(&binding_id)
                                        }) {
                                            native.commands.lock().unwrap().locate(
                                                LocatePreviousOwner {
                                                    request_id,
                                                    binding_id,
                                                },
                                            );
                                            native.notify.notify();
                                        }
                                    }
                                    #[cfg(feature = "backend-wayland-udev")]
                                    Reply::WaylandOwnerExpect {
                                        challenge,
                                        uid,
                                        pid,
                                        start_ticks,
                                        expires_at_ns,
                                    } if accepted && dialect == DesktopDialect::WaylandV1 => {
                                        wayland_owner::expect(
                                            challenge,
                                            uid,
                                            pid,
                                            start_ticks,
                                            expires_at_ns,
                                        );
                                    }
                                    #[cfg(feature = "backend-wayland-udev")]
                                    Reply::WaylandLocatePreviousOwner {
                                        request_id,
                                        binding_id,
                                    } if accepted && dialect == DesktopDialect::WaylandV1 => {
                                        wayland_owner::locate(request_id, binding_id);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Err(_) => lost = true,
                    }
                    // A legacy coordinator recognizes only the v1 native
                    // marker. This reconnect negotiates a dialect only.
                    if !lost
                        && dialect.fallback(
                            &native_handshake,
                            desktop_offer_deadline,
                            Instant::now(),
                        )
                    {
                        lost = true;
                    }
                    if accepted && !lost && HAVE_STATE.load(Ordering::Acquire) {
                        let locked = LOCKED.load(Ordering::Acquire);
                        // On reconnection lock state precedes resume. An unknown
                        // connection is never treated as evidence of unlock.
                        if sent != Some(locked) {
                            if client.send(Request::SessionLock { locked }).is_ok() {
                                sent = Some(locked);
                            } else {
                                lost = true;
                            }
                        }
                        if !lost && resume_pending {
                            if client.send(Request::Resume).is_ok() {
                                resume_pending = false;
                            } else {
                                lost = true;
                            }
                        }
                    }
                    if accepted && !lost {
                        #[cfg(feature = "backend-wayland-udev")]
                        if dialect == DesktopDialect::WaylandV1 {
                            for mut reply in wayland_owner::replies() {
                                if !owner_location_allowed() {
                                    match &mut reply {
                                        Request::WaylandOwnerBound { .. } => continue,
                                        Request::WaylandPreviousOwnerLocated {
                                            location, ..
                                        } => {
                                            *location = None;
                                        }
                                        _ => {}
                                    }
                                }
                                if client.send(reply).is_err() {
                                    lost = true;
                                    break;
                                }
                            }
                        }
                        if let Some(native) = NATIVE_LOSS.get() {
                            // A legacy coordinator accepts the marked DesktopHello
                            // and gives no offer. Keep ordinary lock/resume on that
                            // connection without sending a newer request.
                            if native_handshake == NativeHandshake::Offered {
                                let registration = Request::X11LossObserver {
                                    observer_generation: native.generation.clone(),
                                };
                                lost = client.send(registration).is_err();
                                native_handshake = NativeHandshake::Registering;
                            }
                            if !lost && native_handshake == NativeHandshake::Registered {
                                let enrollment: Vec<_> =
                                    native.enrollments.lock().unwrap().drain(..).collect();
                                for message in enrollment {
                                    if client.send(message).is_err() {
                                        lost = true;
                                        break;
                                    }
                                }
                            }
                            if !lost
                                && native_handshake == NativeHandshake::Registered
                                && dialect == DesktopDialect::X11V2
                            {
                                let location = native
                                    .commands
                                    .lock()
                                    .unwrap()
                                    .take_location(owner_location_allowed());
                                if let Some(location) = location {
                                    lost = client.send(location).is_err();
                                }
                            }
                            if !lost
                                && native_handshake == NativeHandshake::Registered
                                && Instant::now() >= native_resend_at
                            {
                                let receipt = native.receipt.lock().unwrap().clone();
                                if let Some(receipt) = receipt {
                                    lost = client
                                        .send(Request::X11LossConfirmation { receipt })
                                        .is_err();
                                    native_resend_at = Instant::now() + Duration::from_millis(500);
                                }
                            }
                        }
                    }
                }
                if lost {
                    CONNECTED.store(false, Ordering::Release);
                    #[cfg(feature = "backend-wayland-udev")]
                    if dialect == DesktopDialect::WaylandV1 {
                        wayland_owner::disconnected();
                    }
                    if let Some(native) = NATIVE_LOSS.get() {
                        native.commands.lock().unwrap().location = None;
                    }
                    connection = None;
                    accepted = false;
                    native_handshake = NativeHandshake::default();
                    desktop_offer_deadline = None;
                    sent = None;
                    retry = Instant::now() + Duration::from_secs(2);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
}
fn clock_ns(clock: libc::clockid_t) -> Option<u64> {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(clock, &mut value) } != 0
        || value.tv_sec < 0
        || value.tv_nsec < 0
    {
        return None;
    }
    (value.tv_sec as u64)
        .checked_mul(1_000_000_000)?
        .checked_add(value.tv_nsec as u64)
}

#[cfg(feature = "backend-wayland-udev")]
pub(crate) fn boottime_ns() -> Option<u64> {
    clock_ns(libc::CLOCK_BOOTTIME)
}
/// BOOTTIME includes suspended time; MONOTONIC excludes it. Reject a sampled
/// pair spanning scheduler delay instead of mistaking a slow loop for resume.
fn suspend_offset_ns() -> Option<u64> {
    let before = clock_ns(libc::CLOCK_MONOTONIC)?;
    let boot = clock_ns(libc::CLOCK_BOOTTIME)?;
    let after = clock_ns(libc::CLOCK_MONOTONIC)?;
    if after.checked_sub(before)? > 1_000_000 {
        return None;
    }
    boot.checked_sub(before + (after - before) / 2)
}
fn resume_observed(old: u64, new: u64) -> bool {
    new.saturating_sub(old) >= 2_000_000
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_kernel_suspend_offset_not_loop_elapsed_causes_resume() {
        assert!(!resume_observed(100, 100));
        assert!(!resume_observed(100, 900));
        assert!(resume_observed(100, 2_000_100));
        assert!(!resume_observed(1000, 100));
    }
}
