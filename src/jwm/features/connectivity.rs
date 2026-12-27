//! Wi-Fi and Bluetooth state for the control center.
//!
//! Same shape as [`system_controls`](super::system_controls) and
//! [`power`](super::power): shell out to whatever the session actually runs —
//! `nmcli` then `rfkill` for the wireless radio, `bluetoothctl` then `rfkill`
//! for Bluetooth — cache the tool that answered, and keep every parser pure so
//! the output formats are pinned by tests on machines that have neither.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const CONNECTIVITY_QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECTIVITY_ACTION_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONNECTIVITY_OUTPUT_BYTES: usize = 1024 * 1024;

#[cfg(test)]
pub(crate) mod test_commands;

fn connectivity_output(
    cmd: &str,
    args: &[&str],
    timeout: Duration,
    output_limit: usize,
) -> std::io::Result<std::process::Output> {
    // Unit tests must never control the developer's network. Only explicit
    // shell fixtures exercise the real bounded-process implementation.
    #[cfg(test)]
    if !test_commands::is_shell_fixture(cmd, args) {
        return test_commands::output(cmd, args);
    }
    super::external_command::output_with_limits(cmd, args, timeout, output_limit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkKind {
    Wireless,
    Wired,
    #[default]
    None,
}

impl LinkKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wireless => "wireless",
            Self::Wired => "wired",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkState {
    /// Whether the Wi-Fi radio is switched on.
    pub wifi_enabled: bool,
    /// Name of the active connection, when there is one.
    pub connection: Option<String>,
    pub kind: LinkKind,
    /// Signal strength 0..=100 for a wireless link.
    pub signal: Option<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BluetoothState {
    /// Whether a controller exists at all; without one the row is hidden.
    pub present: bool,
    pub powered: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectivityState {
    /// `None` when this machine has no wireless radio.
    pub network: Option<NetworkState>,
    pub bluetooth: BluetoothState,
}

// ---------------------------------------------------------------------------
// Parsers (pure, unit-tested)
// ---------------------------------------------------------------------------

/// Split one `nmcli -t` record. Fields are colon-separated, and nmcli escapes
/// a literal colon or backslash inside a field with a backslash — an SSID
/// containing `:` would otherwise split into two fields.
#[must_use]
pub fn split_nmcli_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            ':' => fields.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    fields.push(current);
    fields
}

/// `nmcli -t radio wifi` → `enabled` / `disabled`. Only terse mode prints
/// these keywords untranslated; see `NMCLI_RADIO_QUERY`.
#[must_use]
pub fn parse_radio(output: &str) -> Option<bool> {
    match output.trim() {
        "enabled" => Some(true),
        "disabled" => Some(false),
        _ => None,
    }
}

/// Pick the interesting active connection from
/// `nmcli -t -f NAME,TYPE,DEVICE connection show --active`.
///
/// A wireless link wins over a wired one; virtual plumbing (bridges, tunnels,
/// loopback) is never what the user means by "connected".
#[must_use]
pub fn parse_active_connection(output: &str) -> Option<(String, LinkKind)> {
    let mut wired = None;
    for line in output.lines() {
        let fields = split_nmcli_fields(line);
        let (Some(name), Some(kind)) = (fields.first(), fields.get(1)) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if kind.contains("wireless") {
            return Some((name.clone(), LinkKind::Wireless));
        }
        if kind == "802-3-ethernet" && wired.is_none() {
            wired = Some((name.clone(), LinkKind::Wired));
        }
    }
    wired
}

/// Signal strength of the connected network from
/// `nmcli -t -f active,ssid,signal dev wifi`.
#[must_use]
pub fn parse_active_signal(output: &str) -> Option<u8> {
    output.lines().find_map(|line| {
        let fields = split_nmcli_fields(line);
        (fields.first().map(String::as_str) == Some("yes"))
            .then(|| fields.get(2)?.parse::<u8>().ok().map(|s| s.min(100)))
            .flatten()
    })
}

/// `bluetoothctl show` → whether the controller is powered. Returns `None`
/// when the output describes no controller at all.
#[must_use]
pub fn parse_bluetooth_show(output: &str) -> Option<bool> {
    if output.trim().is_empty() || output.contains("No default controller") {
        return None;
    }
    output.lines().find_map(|line| match line.trim() {
        "Powered: yes" => Some(true),
        "Powered: no" => Some(false),
        _ => None,
    })
}

/// `rfkill list <type>` → whether the radio is soft- or hard-blocked.
/// `None` means no device of that type exists.
#[must_use]
pub fn parse_rfkill_blocked(output: &str) -> Option<bool> {
    let mut seen_device = false;
    let mut blocked = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with("Bluetooth") || trimmed.ends_with("Wireless LAN") {
            seen_device = true;
        } else if trimmed == "Soft blocked: yes" || trimmed == "Hard blocked: yes" {
            blocked = true;
        }
    }
    seen_device.then_some(blocked)
}

/// Icon for the link, so the row reads at a glance.
///
/// A wired link is checked first: an Ethernet cable is still the connection
/// even when the wireless radio is switched off.
#[must_use]
pub fn wifi_icon(state: &NetworkState) -> &'static str {
    match state.kind {
        // fa-sitemap: fa-network-wired is an f6xx codepoint many fonts lack.
        LinkKind::Wired => "\u{f0e8}",
        _ if !state.wifi_enabled => "\u{f05e}", // fa-ban
        _ => "\u{f1eb}",                        // fa-wifi
    }
}

/// The Wi-Fi control-center row.
#[must_use]
pub fn network_row(state: &NetworkState) -> String {
    let detail = if !state.wifi_enabled && state.kind != LinkKind::Wired {
        "[ off ]".to_string()
    } else {
        match (&state.connection, state.signal) {
            (Some(name), Some(signal)) => format!("{name}  {signal}%"),
            (Some(name), None) => name.clone(),
            (None, _) => "not connected".to_string(),
        }
    };
    format!("{}  Network{:>24}", wifi_icon(state), detail)
}

/// The Bluetooth control-center row.
#[must_use]
pub fn bluetooth_row(state: &BluetoothState) -> String {
    format!(
        "\u{f293}  Bluetooth{:>24}",
        if state.powered { "[ on ]" } else { "[ off ]" }
    )
}

/// The reading a Wi-Fi radio flip asks for, rendered ahead of the worker's
/// re-read so the row acknowledges the press at once. Only the fields the
/// flip itself decides are written; the re-read lands the rest within a tick
/// or two. A wired link is untouched: Ethernet does not go down with the
/// wireless radio, so its row keeps the connection it still has.
#[must_use]
pub fn optimistic_network_state(state: &NetworkState, enabled: bool) -> NetworkState {
    let mut optimistic = state.clone();
    optimistic.wifi_enabled = enabled;
    if !enabled && optimistic.kind != LinkKind::Wired {
        // A radio that is going off drops its link: drawing the old SSID
        // beside "[ off ]" would claim a connection that is already gone.
        optimistic.connection = None;
        optimistic.signal = None;
        optimistic.kind = LinkKind::None;
    }
    optimistic
}

// ---------------------------------------------------------------------------
// Tool detection and queries
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WifiTool {
    Nmcli,
    Rfkill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BluetoothTool {
    Bluetoothctl,
    Rfkill,
}

static WIFI_TOOL: OnceLock<Option<WifiTool>> = OnceLock::new();
static BLUETOOTH_TOOL: OnceLock<Option<BluetoothTool>> = OnceLock::new();

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let output = connectivity_output(
        cmd,
        args,
        CONNECTIVITY_QUERY_TIMEOUT,
        MAX_CONNECTIVITY_OUTPUT_BYTES,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `nmcli radio wifi`, asked in terse mode.
///
/// Pretty mode runs the answer through gettext — a German session reads
/// `aktiviert` — while terse mode prints the untranslated keyword
/// [`parse_radio`] matches. The detection that parses this is cached for the
/// whole session, so one translated answer used to cost the session nmcli
/// (the picker, the SSID, joining) until logout.
const NMCLI_RADIO_QUERY: [&str; 3] = ["-t", "radio", "wifi"];

/// [`run`] under the C locale, for a helper whose output is matched against
/// English text.
///
/// util-linux translates the very lines [`parse_rfkill_blocked`] looks for
/// (`Soft blocked: yes`, the `Wireless LAN` device type), so a localized
/// session read every radio as absent. The bounded helper passes no
/// environment of its own, hence `env`. Kept to rfkill on purpose: its output
/// is ASCII, whereas nmcli's carries UTF-8 SSIDs — the join key — that a C
/// locale would mangle; nmcli asks for terse output instead.
fn run_untranslated(cmd: &str, args: &[&str]) -> Option<String> {
    let mut argv = Vec::with_capacity(args.len() + 2);
    argv.push("LC_ALL=C");
    argv.push(cmd);
    argv.extend_from_slice(args);
    run("env", &argv)
}

/// `rfkill list <kind>`, readable whatever the session's language.
fn rfkill_list(kind: &str) -> Option<String> {
    run_untranslated("rfkill", &["list", kind])
}

fn wifi_tool() -> Option<WifiTool> {
    *WIFI_TOOL.get_or_init(|| {
        if run("nmcli", &NMCLI_RADIO_QUERY)
            .and_then(|o| parse_radio(&o))
            .is_some()
        {
            return Some(WifiTool::Nmcli);
        }
        rfkill_list("wifi")
            .and_then(|o| parse_rfkill_blocked(&o))
            .map(|_| WifiTool::Rfkill)
    })
}

fn bluetooth_tool() -> Option<BluetoothTool> {
    *BLUETOOTH_TOOL.get_or_init(|| {
        if run("bluetoothctl", &["show"])
            .and_then(|o| parse_bluetooth_show(&o))
            .is_some()
        {
            return Some(BluetoothTool::Bluetoothctl);
        }
        rfkill_list("bluetooth")
            .and_then(|o| parse_rfkill_blocked(&o))
            .map(|_| BluetoothTool::Rfkill)
    })
}

/// Peek, without initialising, whether the detected Bluetooth tool is
/// bluetoothctl: `Some(true)`/`Some(false)` once detection has run, `None`
/// before it has. The scan starters use this so their frame-thread gate never
/// triggers [`bluetooth_tool`]'s `get_or_init`, which execs `bluetoothctl
/// show` (and possibly `rfkill`) — precisely the fork a worker exists to keep
/// off the compositor.
///
/// `None` therefore errs toward spawning, and the worker it spawns is what
/// initialises the lock: the periodic state read primes it too, but nothing
/// guarantees one has run before the first picker opens, and a gate that
/// peeked and a worker that never looked would leave such a session reporting
/// an empty list instead of "no tool" on every open.
fn peek_bluetoothctl() -> Option<bool> {
    BLUETOOTH_TOOL
        .get()
        .map(|tool| *tool == Some(BluetoothTool::Bluetoothctl))
}

/// The Wi-Fi counterpart of [`peek_bluetoothctl`].
fn peek_nmcli() -> Option<bool> {
    WIFI_TOOL.get().map(|tool| *tool == Some(WifiTool::Nmcli))
}

/// Peek, without initialising, whether detection already concluded that no
/// Wi-Fi tool works at all (neither nmcli nor rfkill): `Some(true)`/`Some(false)`
/// once detection has run, `None` before it has. The radio toggle's gate reads
/// this on the frame thread for the same reason [`peek_nmcli`] exists —
/// initialising the lock execs nmcli/rfkill, the fork a worker exists to keep
/// off the compositor.
fn peek_wifi_tool_absent() -> Option<bool> {
    WIFI_TOOL.get().map(|tool| tool.is_none())
}

/// The Bluetooth counterpart of [`peek_wifi_tool_absent`]. Unlike
/// [`peek_bluetoothctl`] this does not distinguish bluetoothctl from rfkill:
/// either one can switch the radio, so "no tool" is the only answer the
/// toggle's gate needs.
fn peek_bluetooth_tool_absent() -> Option<bool> {
    BLUETOOTH_TOOL.get().map(|tool| tool.is_none())
}

/// Read the current network state, or `None` when this machine has no
/// wireless radio to report on.
#[must_use]
pub fn network_state() -> Option<NetworkState> {
    match wifi_tool()? {
        WifiTool::Nmcli => {
            let wifi_enabled = run("nmcli", &NMCLI_RADIO_QUERY).and_then(|o| parse_radio(&o))?;
            let active = run(
                "nmcli",
                &[
                    "-t",
                    "-f",
                    "NAME,TYPE,DEVICE",
                    "connection",
                    "show",
                    "--active",
                ],
            )
            .and_then(|o| parse_active_connection(&o));
            let (connection, kind) = match active {
                Some((name, kind)) => (Some(name), kind),
                None => (None, LinkKind::None),
            };
            let signal = (kind == LinkKind::Wireless)
                .then(|| run("nmcli", &["-t", "-f", "active,ssid,signal", "dev", "wifi"]))
                .flatten()
                .and_then(|o| parse_active_signal(&o));
            Some(NetworkState {
                wifi_enabled,
                connection,
                kind,
                signal,
            })
        }
        // Without NetworkManager only the radio switch is visible; the row
        // then reports on/off without claiming to know the network.
        WifiTool::Rfkill => {
            let blocked = rfkill_list("wifi").and_then(|o| parse_rfkill_blocked(&o))?;
            Some(NetworkState {
                wifi_enabled: !blocked,
                connection: None,
                kind: LinkKind::None,
                signal: None,
            })
        }
    }
}

#[must_use]
pub fn bluetooth_state() -> BluetoothState {
    match bluetooth_tool() {
        Some(BluetoothTool::Bluetoothctl) => {
            let powered = run("bluetoothctl", &["show"])
                .and_then(|o| parse_bluetooth_show(&o))
                .unwrap_or(false);
            BluetoothState {
                present: true,
                powered,
            }
        }
        Some(BluetoothTool::Rfkill) => {
            let blocked = rfkill_list("bluetooth")
                .and_then(|o| parse_rfkill_blocked(&o))
                .unwrap_or(true);
            BluetoothState {
                present: true,
                powered: !blocked,
            }
        }
        None => BluetoothState::default(),
    }
}

#[must_use]
pub fn read_state() -> ConnectivityState {
    ConnectivityState {
        network: network_state(),
        bluetooth: bluetooth_state(),
    }
}

/// Switch the Wi-Fi radio. Returns false when no tool would do it.
#[must_use]
pub fn set_wifi(enabled: bool) -> bool {
    match wifi_tool() {
        Some(WifiTool::Nmcli) => run(
            "nmcli",
            &["radio", "wifi", if enabled { "on" } else { "off" }],
        )
        .is_some(),
        Some(WifiTool::Rfkill) => run(
            "rfkill",
            &[if enabled { "unblock" } else { "block" }, "wifi"],
        )
        .is_some(),
        None => false,
    }
}

/// Switch the Bluetooth controller. Returns false when no tool would do it.
#[must_use]
pub fn set_bluetooth(enabled: bool) -> bool {
    match bluetooth_tool() {
        Some(BluetoothTool::Bluetoothctl) => run(
            "bluetoothctl",
            &["power", if enabled { "on" } else { "off" }],
        )
        .is_some(),
        Some(BluetoothTool::Rfkill) => run(
            "rfkill",
            &[if enabled { "unblock" } else { "block" }, "bluetooth"],
        )
        .is_some(),
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Scanning and joining
// ---------------------------------------------------------------------------

/// One access point from a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiNetwork {
    pub ssid: String,
    pub signal: u8,
    /// Empty for an open network; otherwise the flags nmcli reports, e.g.
    /// `WPA2` or `WPA1 WPA2`.
    pub security: String,
    /// Whether this is the network currently in use.
    pub in_use: bool,
}

const MAX_WIFI_SCAN_LINES: usize = 1024;
const MAX_WIFI_SCAN_LINE_BYTES: usize = 1024;
const MAX_WIFI_NETWORKS: usize = 256;
// IEEE 802.11 SSIDs contain at most 32 octets.
const MAX_WIFI_SSID_BYTES: usize = 32;
const MAX_WIFI_SECURITY_BYTES: usize = 128;

fn utf8_prefix(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

impl WifiNetwork {
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.security.trim().is_empty()
    }
}

/// Work handed to a worker thread, because doing it inline would freeze the
/// compositor: nmcli's first `dev wifi list` after boot triggers a scan and
/// takes seconds, and joining a network takes seconds more.
///
/// The result is picked up by polling from the frame tick — jwm's event loop
/// owns all state, so nothing but the finished value crosses the boundary.
#[derive(Debug)]
pub struct BackgroundJob<T> {
    slot: std::sync::Arc<std::sync::Mutex<BackgroundJobState<T>>>,
    /// Whether the OS actually gave this job a thread. See [`Self::started`].
    started: bool,
}

#[derive(Debug)]
struct BackgroundJobState<T> {
    result: Option<T>,
    notifier: Option<crate::backend::update_notifier::AsyncUpdateNotifier>,
}

impl<T: Send + 'static> BackgroundJob<T> {
    pub(crate) fn eva_identity(&self) -> u64 {
        std::sync::Arc::as_ptr(&self.slot) as usize as u64
    }
    pub(crate) fn eva_keepalive(&self) -> std::sync::Arc<dyn std::any::Any + Send + Sync> {
        self.slot.clone()
    }
    /// Construct an already-completed job without spawning a worker thread.
    /// When attached via [`Self::with_notifier`], it wakes the event loop at once.
    pub fn ready(value: T) -> Self {
        Self {
            slot: std::sync::Arc::new(std::sync::Mutex::new(BackgroundJobState {
                result: Some(value),
                notifier: None,
            })),
            started: true,
        }
    }

    pub fn spawn(work: impl FnOnce() -> T + Send + 'static) -> Self {
        #[cfg(test)]
        let test_commands = test_commands::capture();
        let slot = std::sync::Arc::new(std::sync::Mutex::new(BackgroundJobState {
            result: None,
            notifier: None,
        }));
        let handle = std::sync::Arc::clone(&slot);
        // `std::thread::spawn` panics if the OS refuses a thread (a pids
        // cgroup limit, RLIMIT_NPROC, memory pressure). On the compositor
        // thread that panic would take the whole session down — every window
        // — for what is at worst one stale picker. A named `Builder` turns
        // the failure into a logged warning; the slot then simply never
        // fills, and a coalesced job's caller retries on its next tick.
        let spawned = std::thread::Builder::new()
            .name("jwm-background-job".into())
            .spawn(move || {
                #[cfg(test)]
                test_commands::install(test_commands);
                let value = work();
                let notifier = {
                    let mut guard = handle
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    // Publish the result while holding the mutex, then clone
                    // the notifier and release the mutex before signalling. A
                    // handler woken by the eventfd can take the value at once.
                    guard.result = Some(value);
                    guard.notifier.clone()
                };
                if let Some(notifier) = notifier {
                    notifier.notify();
                }
            });
        // A refused thread is remembered rather than only logged: the slot
        // this returns will never fill, and every caller that coalesces on
        // "a handle exists" would otherwise hold that guard shut for the
        // rest of the session.
        let started = match spawned {
            Ok(_) => true,
            Err(error) => {
                log::warn!("could not spawn a background job thread: {error}");
                false
            }
        };
        Self { slot, started }
    }

    /// Attach this job to one JWM event loop.
    ///
    /// Attachment is race-safe when a very short job finishes first: seeing
    /// an already-published result emits the wake here instead of waiting for
    /// the old 20 ms polling cadence.
    #[must_use]
    pub(crate) fn with_notifier(
        self,
        notifier: Option<crate::backend::update_notifier::AsyncUpdateNotifier>,
    ) -> Self {
        let notify_now = {
            let mut guard = self
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.notifier = notifier;
            guard
                .result
                .is_some()
                .then(|| guard.notifier.clone())
                .flatten()
        };
        if let Some(notifier) = notify_now {
            notifier.notify();
        }
        self
    }

    /// The finished value, once. Returns `None` while the work is still
    /// running, and never blocks the caller: a contended lock simply reads as
    /// "not ready yet" and is retried on the next frame.
    #[must_use]
    pub fn take(&self) -> Option<T> {
        self.slot.try_lock().ok()?.result.take()
    }

    /// Whether dropping the idle poll is safe while this job is in flight.
    /// Lock contention is treated conservatively as uncovered for one
    /// scheduling decision.
    #[must_use]
    pub(crate) fn readiness_is_covered(&self) -> bool {
        self.slot.try_lock().ok().is_some_and(|guard| {
            guard
                .notifier
                .as_ref()
                .is_some_and(crate::backend::update_notifier::AsyncUpdateNotifier::is_healthy)
        })
    }
}

impl<T> BackgroundJob<T> {
    /// Whether the worker thread actually started.
    ///
    /// `false` means the OS refused it (a pids cgroup limit, `RLIMIT_NPROC`,
    /// memory pressure) and [`Self::take`] will therefore never yield a
    /// value. Any guard that treats "the slot holds a handle" as "work is in
    /// flight" — the `s`/`r` picker keys, the periodic connectivity read, the
    /// post-action re-reads — has to read this too, or one refused thread
    /// freezes that feature until the session ends. The frame tick's poll
    /// helpers drop such a handle so the guards recover on their own.
    #[must_use]
    pub fn started(&self) -> bool {
        self.started
    }

    /// A pending worker whose result can be released in a deterministic test.
    /// The returned publisher fills the real result slot without a host thread.
    #[cfg(test)]
    pub(crate) fn controlled_for_test() -> (Self, impl FnOnce(T)) {
        let slot = std::sync::Arc::new(std::sync::Mutex::new(BackgroundJobState {
            result: None,
            notifier: None,
        }));
        let publisher = std::sync::Arc::clone(&slot);
        (
            Self {
                slot,
                started: true,
            },
            move |result| publisher.lock().unwrap().result = Some(result),
        )
    }

    /// A deterministically completed worker, without a host thread or device.
    #[cfg(test)]
    pub(crate) fn completed_for_test(result: T) -> Self {
        let (job, publish) = Self::controlled_for_test();
        publish(result);
        job
    }

    /// A handle whose thread the OS refused, for tests that pin how the
    /// guards behave around one. There is no other way to build it: a real
    /// spawn failure needs the process to be out of threads. Crate-visible
    /// so sibling feature tests can drive a real refused handle through
    /// their `Jwm` paths — or park one in a coalesced slot so the path under
    /// test cannot start a real read of the host's tools.
    #[cfg(test)]
    pub(crate) fn refused() -> Self {
        Self {
            slot: std::sync::Arc::new(std::sync::Mutex::new(BackgroundJobState {
                result: None,
                notifier: None,
            })),
            started: false,
        }
    }
}

/// Whether a slot holding a background job counts as work in flight.
///
/// Every picker and poll coalesces on "is there already a handle here?", and
/// the answer has to be no for a handle whose thread the OS refused: that job
/// never publishes anything, so treating it as running holds the guard shut
/// and the feature frozen for the rest of the session.
#[must_use]
pub fn job_in_flight<T>(job: Option<&BackgroundJob<T>>) -> bool {
    job.is_some_and(BackgroundJob::started)
}

impl<T> Drop for BackgroundJob<T> {
    fn drop(&mut self) {
        // A closed picker deliberately detaches its in-flight worker. Avoid a
        // needless event-loop wake when that discarded result later arrives.
        if let Ok(mut guard) = self.slot.try_lock() {
            guard.notifier = None;
        }
    }
}

/// Parse `nmcli -t -f IN-USE,SSID,SIGNAL,SECURITY dev wifi list`.
///
/// The same SSID appears once per access point and band; the strongest
/// reading wins so the list is one row per network. Hidden networks report an
/// empty SSID and are dropped — there is nothing to show or select.
#[must_use]
pub fn parse_networks(output: &str) -> Vec<WifiNetwork> {
    let mut networks: Vec<WifiNetwork> = Vec::new();
    for line in output.lines().take(MAX_WIFI_SCAN_LINES) {
        if line.len() > MAX_WIFI_SCAN_LINE_BYTES {
            continue;
        }
        let fields = split_nmcli_fields(line);
        let (Some(in_use), Some(ssid), Some(signal)) =
            (fields.first(), fields.get(1), fields.get(2))
        else {
            continue;
        };
        // SSIDs are opaque identities, including leading/trailing spaces.
        // Only a truly empty field denotes a hidden network.
        if ssid.is_empty() || ssid.len() > MAX_WIFI_SSID_BYTES {
            continue;
        }
        // The SSID is kept byte-exact: unlike a Bluetooth name, which is a
        // label beside an address, this string *is* the identity — it is what
        // `has_saved_profile` looks up and what `nmcli … connect` is handed,
        // and two SSIDs differing only in a control byte are two networks.
        // Control bytes are dropped where the string is painted instead; see
        // [`display_ssid`]. The same goes for `security`, which never reaches
        // a row at all: its only reader is `is_open`, and stripping a control
        // byte out of it could empty it and turn a secured network into one
        // jwm tries to join without asking for a passphrase.
        let signal = signal.trim().parse::<u8>().unwrap_or(0).min(100);
        let security = fields.get(3).map_or("", String::as_str).trim();
        let network = WifiNetwork {
            ssid: ssid.to_string(),
            signal,
            security: utf8_prefix(security, MAX_WIFI_SECURITY_BYTES).to_string(),
            in_use: in_use.trim() == "*",
        };
        if let Some(existing) = networks.iter_mut().find(|other| other.ssid == network.ssid) {
            // Keep the strongest reading, but never lose the fact that one of
            // this network's access points is the one in use.
            existing.in_use |= network.in_use;
            if network.signal > existing.signal {
                existing.signal = network.signal;
                existing.security = network.security;
            }
            continue;
        }
        if networks.len() < MAX_WIFI_NETWORKS {
            networks.push(network);
        }
    }
    networks.sort_by(|a, b| b.signal.cmp(&a.signal).then_with(|| a.ssid.cmp(&b.ssid)));
    networks
}

/// Signal glyph.
///
/// Two tiers, not four: the per-level `fa-signal-N` glyphs are
/// FontAwesome-5-era `f6xx` codepoints that common Nerd Font builds do not
/// carry, and a missing glyph renders as a hollow box. Everything the shell
/// draws sticks to the FontAwesome-4 range for that reason; the exact
/// strength is on the row as a percentage anyway.
#[must_use]
pub fn signal_icon(signal: u8) -> &'static str {
    if signal >= 50 {
        "\u{f1eb}" // fa-wifi
    } else {
        "\u{f012}" // fa-signal
    }
}

/// An SSID as it may be drawn.
///
/// The stored SSID stays byte-exact — it is the join key, so mutating it there
/// would make a legal network unreachable and merge two that differ only in a
/// control byte. But an access point's owner chooses those bytes, and the row
/// below pads by character count, so a tab or an ESC would draw as tofu and
/// shift the lock and signal columns off their row. Strip them here, at the
/// one boundary where the string becomes pixels rather than an identity.
#[must_use]
pub fn display_ssid(ssid: &str) -> String {
    ssid.chars().filter(|ch| !ch.is_control()).collect()
}

/// One picker row: signal, SSID, a lock for secured networks, and a marker
/// for the network already in use.
#[must_use]
pub fn picker_row(network: &WifiNetwork) -> String {
    let lock = if network.is_open() {
        " "
    } else {
        "\u{f023}" // fa-lock
    };
    let marker = if network.in_use { "\u{f00c}" } else { " " };
    format!(
        "{} {marker} {:<32} {lock}  {:>3}%",
        signal_icon(network.signal),
        display_ssid(&network.ssid),
        network.signal
    )
}

/// What joining a network requires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectPlan {
    /// `NetworkManager` already has a profile: bring it up, no passphrase.
    UseSaved,
    /// Open network, nothing to ask for.
    Open,
    /// Secured and unknown: the picker must prompt before it can proceed.
    NeedsPassphrase,
    /// Secured, with the passphrase the user just typed.
    WithPassphrase,
}

/// Decide how to join `network`. Pure so the branch that decides whether to
/// prompt is testable without `NetworkManager`.
#[must_use]
pub fn plan_connect(network: &WifiNetwork, saved: bool, passphrase: Option<&str>) -> ConnectPlan {
    if let Some(passphrase) = passphrase
        && !passphrase.is_empty()
    {
        return ConnectPlan::WithPassphrase;
    }
    if saved {
        return ConnectPlan::UseSaved;
    }
    if network.is_open() {
        return ConnectPlan::Open;
    }
    ConnectPlan::NeedsPassphrase
}

// ---------------------------------------------------------------------------
// Bluetooth devices
// ---------------------------------------------------------------------------

/// One known Bluetooth device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDevice {
    /// Controller address, `AA:BB:CC:DD:EE:FF`, used for every command.
    pub address: String,
    pub name: String,
    pub connected: bool,
    pub paired: bool,
    /// Signal strength in dBm, when the controller is hearing the device
    /// right now. `None` for a remembered device out of range, and for every
    /// device on the `bluetoothctl` path, which never reported it.
    ///
    /// A discovery scan in a populated room returns dozens of nameless
    /// beacons; sorting those by name is sorting by MAC address. Proximity is
    /// the only ordering that helps someone find the headset in their hand.
    pub rssi: Option<i16>,
    /// Charge percentage when the device publishes one. Only the D-Bus helper
    /// reports it (`org.bluez.Battery1` rides the same `GetManagedObjects`
    /// reply); the `bluetoothctl` path never had it, and an old bridge has
    /// no `battery` key — both read as `None`, as does a value outside
    /// 0..=100, which is dropped rather than saturated like an out-of-range
    /// RSSI.
    pub battery: Option<u8>,
}

/// A remembered-device list should be tiny. These bounds keep malformed or
/// unexpected bluetoothctl output from turning one picker refresh into an
/// arbitrary number of `bluetoothctl info` child processes.
const MAX_BLUETOOTH_DEVICES: usize = 64;
const MAX_BLUETOOTH_DEVICE_LINES: usize = 1024;
const MAX_BLUETOOTH_DEVICE_NAME_CHARS: usize = 248;

/// Bound and sanitize a device name for the picker.
///
/// A name is chosen by the device, i.e. by a stranger in radio range. The
/// picker draws its rows by joining them with newlines and splitting them
/// back into lines, while the selection pill and the pointer hit-map are
/// computed from the *item* count — so one embedded newline draws an extra
/// line, shifts every row below it off its own highlight, and makes `Enter`
/// act on a device other than the one that looks selected. Control
/// characters are dropped rather than escaped: there is nothing a device
/// needs them for. `parse_prompt_command` has applied the same rule to the
/// name on the pairing wire from the start.
fn sanitize_device_name(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_BLUETOOTH_DEVICE_NAME_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

pub(crate) fn is_bluetooth_address(address: &str) -> bool {
    let mut count = 0;
    for octet in address.split(':') {
        if octet.len() != 2 || !octet.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        count += 1;
    }
    count == 6
}

/// Parse `bluetoothctl devices`: one `Device <address> <name>` line each.
///
/// Names may contain spaces, so only the first two fields are split off. A
/// device whose name is unknown reports its address again, which is left as
/// is — it is still the only handle the user has.
#[must_use]
pub fn parse_devices(output: &str) -> Vec<BluetoothDevice> {
    let mut devices: Vec<BluetoothDevice> = Vec::new();
    for line in output.lines().take(MAX_BLUETOOTH_DEVICE_LINES) {
        if devices.len() >= MAX_BLUETOOTH_DEVICES {
            break;
        }
        let mut parts = line.trim().splitn(3, ' ');
        if parts.next() != Some("Device") {
            continue;
        }
        let Some(address) = parts.next().filter(|address| is_bluetooth_address(address)) else {
            continue;
        };
        if devices
            .iter()
            .any(|device| device.address.eq_ignore_ascii_case(address))
        {
            continue;
        }
        let name = sanitize_device_name(parts.next().unwrap_or(address));
        devices.push(BluetoothDevice {
            address: address.to_string(),
            name: if name.is_empty() {
                address.to_string()
            } else {
                name
            },
            connected: false,
            paired: false,
            // The text path never reported either; only the D-Bus helper does.
            rssi: None,
            battery: None,
        });
    }
    devices
}

/// Parse `bluetoothctl --timeout N scan on` output into newly heard devices.
///
/// Discovery prints `[NEW] Device <address> <name>` on first sighting and
/// `[CHG] Device <address> <property>: <value>` as advertisements update. Only
/// `Name:` changes carry something worth listing; RSSI/TxPower churn is
/// ignored. A device heard about only through property lines still gets a row
/// under its address.
#[must_use]
pub fn parse_scan_output(output: &str) -> Vec<BluetoothDevice> {
    let mut devices: Vec<BluetoothDevice> = Vec::new();
    for line in output.lines().take(MAX_BLUETOOTH_DEVICE_LINES) {
        let line = line.trim();
        let (changed, rest) = if let Some(rest) = line.strip_prefix("[NEW] Device ") {
            (false, rest)
        } else if let Some(rest) = line.strip_prefix("[CHG] Device ") {
            (true, rest)
        } else {
            continue;
        };
        let mut parts = rest.splitn(2, ' ');
        let Some(address) = parts.next().filter(|address| is_bluetooth_address(address)) else {
            continue;
        };
        let remainder = parts.next().unwrap_or("").trim();
        // [CHG] lines are property updates; a plain remainder only names a
        // device on the [NEW] line. `Alias:` mirrors `Name:` and is skipped.
        let name = if changed {
            match remainder.strip_prefix("Name:") {
                Some(name) => name.trim(),
                None => continue,
            }
        } else {
            remainder
        };
        if let Some(existing) = devices
            .iter_mut()
            .find(|device| device.address.eq_ignore_ascii_case(address))
        {
            // A later Name: change can fill in a device first heard unnamed.
            let name = sanitize_device_name(name);
            if !name.is_empty() && existing.name == existing.address {
                existing.name = name;
            }
            continue;
        }
        if devices.len() >= MAX_BLUETOOTH_DEVICES {
            break;
        }
        let name = sanitize_device_name(name);
        devices.push(BluetoothDevice {
            address: address.to_string(),
            name: if name.is_empty() {
                address.to_string()
            } else {
                name
            },
            connected: false,
            paired: false,
            // The text path never reported either; only the D-Bus helper does.
            rssi: None,
            battery: None,
        });
    }
    devices
}

/// Read `Connected:`/`Paired:` out of `bluetoothctl info <address>`.
#[must_use]
pub fn parse_device_info(output: &str) -> (bool, bool) {
    let mut connected = false;
    let mut paired = false;
    for line in output.lines() {
        match line.trim() {
            "Connected: yes" => connected = true,
            "Paired: yes" | "Bonded: yes" => paired = true,
            _ => {}
        }
    }
    (connected, paired)
}

/// Parse `jwm-bridge discover`: a JSON array of
/// `{address, name, paired, connected, rssi, battery}`.
///
/// One `GetManagedObjects` round trip answers what the text path needed one
/// `bluetoothctl info` child per device to learn, so a list parsed here needs
/// no follow-up sweep. The payload comes from a helper reading remote-peer
/// advertisements, so it is bounded exactly like the text path: the same
/// device cap, the same name cap, addresses validated before they can become
/// a command argument. New fields are append-only on the wire: a missing key
/// — an older bridge — reads as `None`, never as a parse failure.
#[must_use]
pub fn parse_bridge_devices(output: &str) -> Vec<BluetoothDevice> {
    let Ok(serde_json::Value::Array(entries)) = serde_json::from_str(output.trim()) else {
        return Vec::new();
    };
    let mut devices: Vec<BluetoothDevice> = Vec::new();
    for entry in entries.iter().take(MAX_BLUETOOTH_DEVICE_LINES) {
        let Some(address) = entry.get("address").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let address = address.to_uppercase();
        if !is_bluetooth_address(&address) {
            continue;
        }
        if devices
            .iter()
            .any(|device| device.address.eq_ignore_ascii_case(&address))
        {
            continue;
        }
        let name = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(sanitize_device_name)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| address.clone());
        devices.push(BluetoothDevice {
            address,
            name,
            connected: entry
                .get("connected")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            paired: entry
                .get("paired")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            rssi: entry
                .get("rssi")
                .and_then(serde_json::Value::as_i64)
                .and_then(|rssi| i16::try_from(rssi).ok()),
            // A percentage has a defined range; outside it the value is
            // dropped, not saturated — a wrong number would mislead where an
            // absent one only omits. Absent (old bridge) reads the same way.
            battery: entry
                .get("battery")
                .and_then(serde_json::Value::as_u64)
                .and_then(|battery| u8::try_from(battery).ok())
                .filter(|battery| *battery <= 100),
        });
    }
    // Sort *before* the cap, so what survives it is what the user most likely
    // wants. Truncating in wire order — which is object-path, i.e. MAC order
    // — would drop a connected headset at `F0:…` behind sixty-four nameless
    // beacons in a busy room, which is exactly the room the cap exists for.
    // The `bluetoothctl` path could not do that: it listed remembered
    // devices first and merged sightings into whatever room was left.
    sort_devices(&mut devices);
    devices.truncate(MAX_BLUETOOTH_DEVICES);
    devices
}

/// Sort devices the way the picker lists them: connected first, then paired,
/// then — among devices in the same state — the strongest signal, then by
/// name.
///
/// Signal comes before name because a discovery scan in a populated room
/// returns dozens of nameless beacons whose "name" is their MAC address;
/// alphabetical order over those is noise, while the device in the user's
/// hand is reliably the loudest. Devices with no reading (everything on the
/// `bluetoothctl` path, and remembered devices out of range) sort after the
/// ones that were heard, and fall back to name among themselves — which is
/// exactly the old ordering.
pub fn sort_devices(devices: &mut [BluetoothDevice]) {
    devices.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.paired.cmp(&a.paired))
            .then_with(|| b.rssi.is_some().cmp(&a.rssi.is_some()))
            .then_with(|| b.rssi.cmp(&a.rssi))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

/// One Bluetooth picker row.
#[must_use]
pub fn device_row(device: &BluetoothDevice) -> String {
    let marker = if device.connected {
        "\u{f00c}" // fa-check
    } else {
        " "
    };
    // The trailing column says what the row is: its bond state, or — for a
    // device that has neither, which is every row a discovery scan adds —
    // how strongly the controller is hearing it. dBm is a negative number
    // where closer to zero is nearer; it is printed raw because there is no
    // honest way to turn one advertisement's RSSI into a percentage.
    let state = if device.connected {
        // The charge joins the live state, and only the live state: a
        // percentage read while the device was last connected is stale noise
        // on a row that says nothing else about now.
        match device.battery {
            Some(battery) => format!("connected · {battery}%"),
            None => "connected".to_string(),
        }
    } else if device.paired {
        "paired".to_string()
    } else {
        device
            .rssi
            .map(|rssi| format!("{rssi} dBm"))
            .unwrap_or_default()
    };
    format!(
        "\u{f293} {marker} {:<34} {state}",
        device.name.chars().take(34).collect::<String>()
    )
}

/// Whether activating a device pairs, connects, or disconnects it. A device
/// the controller has never bonded must be paired before connecting is even
/// meaningful, and pairing goes through the `jwm-bridge pair` helper because
/// bluez wants an interactive agent.
#[must_use]
pub fn device_action(device: &BluetoothDevice) -> &'static str {
    if device.connected {
        "disconnect"
    } else if device.paired {
        "connect"
    } else {
        "pair"
    }
}

/// Read the live `Connected:`/`Paired:` flags into every listed device.
/// `bluetoothctl info` is one process per device, which is why callers run on
/// a worker thread: a handful of devices would otherwise stall a frame.
fn read_device_states(devices: &mut [BluetoothDevice]) {
    for device in devices {
        if let Some(info) = run("bluetoothctl", &["info", &device.address]) {
            let (connected, paired) = parse_device_info(&info);
            device.connected = connected;
            device.paired = paired;
        }
    }
}

/// Fold freshly discovered devices into the remembered list, keeping the
/// remembered entry's live flags. Bounded like the remembered list itself.
fn merge_discovered(devices: &mut Vec<BluetoothDevice>, discovered: Vec<BluetoothDevice>) {
    for device in discovered {
        if devices.len() >= MAX_BLUETOOTH_DEVICES {
            break;
        }
        if devices
            .iter()
            .any(|known| known.address.eq_ignore_ascii_case(&device.address))
        {
            continue;
        }
        devices.push(device);
    }
}

/// How long `jwm-bridge discover` scans for a picker refresh. The helper
/// clamps anything larger; this is the number jwm asks for.
const BRIDGE_DISCOVERY_SECONDS: u64 = 10;
/// Deadline for the helper process, leaving room above its own scan window
/// for process startup and the two bus round trips around it.
const BRIDGE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(25);

/// Whether `jwm-bridge` is installed at all.
///
/// A `PATH` walk, not an exec. `start_device_scan` and `start_discovery_scan`
/// have to answer this *before* they spawn their worker — that is what
/// decides whether there is a job to run — so it happens on the frame
/// thread. Running the helper there would block the compositor for up to the
/// query timeout on any session that has jwm-bridge but not `bluetoothctl`,
/// which is precisely the stall the "jwm stays D-Bus-free so a wedged bus
/// cannot hold a frame" rule exists to prevent. Whether the helper can
/// actually answer is decided inside the worker, where it costs nothing.
fn bridge_discovery_installed() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&path).any(|dir| dir.join("jwm-bridge").is_file())
    })
}

/// Ask `jwm-bridge` for the device list, scanning for `seconds` first.
/// `None` when the helper is absent or failed, so the caller falls back.
fn bridge_devices(seconds: u64) -> Option<Vec<BluetoothDevice>> {
    if !bridge_discovery_installed() {
        return None;
    }
    let seconds = seconds.to_string();
    let output = connectivity_output(
        "jwm-bridge",
        &["discover", &seconds],
        BRIDGE_DISCOVERY_TIMEOUT,
        MAX_CONNECTIVITY_OUTPUT_BYTES,
    )
    .ok()
    .filter(|output| output.status.success())?;
    Some(parse_bridge_devices(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// List known devices with their live state, on a worker thread.
///
/// The helper answers the whole list — names and live Paired/Connected — in
/// one bus round trip. The `bluetoothctl` fallback needs `devices` plus one
/// `info` child per device, which is why this has always run off the frame
/// thread.
#[must_use]
pub fn start_device_scan() -> Option<BackgroundJob<Vec<BluetoothDevice>>> {
    // Peek, never initialise, on the frame thread: initialising the tool lock
    // execs `bluetoothctl show`/`rfkill`, and a wedged bus must not stall a
    // frame. `bridge_discovery_installed` is a cheap PATH walk; a not-yet-
    // detected tool errs toward spawning so the worker decides off-thread.
    if peek_bluetoothctl() == Some(false) && !bridge_discovery_installed() {
        return None;
    }
    Some(BackgroundJob::spawn(|| {
        // Decide off-thread what the gate could not. Without this the tool
        // lock is never initialised from this path at all, so a session whose
        // first picker predates the periodic state read would keep showing an
        // empty list instead of "bluetoothctl is not available" — forever.
        // The `PATH` walk comes first: with the helper installed the answer is
        // yes whatever the lock says, and there is no reason to exec for it.
        if !bridge_discovery_installed() && bluetooth_tool() != Some(BluetoothTool::Bluetoothctl) {
            return Vec::new();
        }
        // Zero seconds: list what bluez remembers without powering up a scan.
        if let Some(mut devices) = bridge_devices(0) {
            sort_devices(&mut devices);
            return devices;
        }
        let mut devices = run("bluetoothctl", &["devices"])
            .map(|output| parse_devices(&output))
            .unwrap_or_default();
        read_device_states(&mut devices);
        sort_devices(&mut devices);
        devices
    }))
}

/// Run a bounded discovery and merge what it hears into the remembered list,
/// on a worker thread.
///
/// `jwm-bridge discover` drives `Adapter1.StartDiscovery` and reads the whole
/// object tree back — one list, with live Paired/Connected and the signal
/// strength the text path parsed and threw away, and no per-device `info`
/// children. Without the helper this falls back to
/// `bluetoothctl --timeout 15 scan on`, whose sightings are merged into the
/// remembered list and then swept for state.
///
/// Either way the scan window is fixed and the worker deadline leaves
/// headroom for process startup and the follow-up work.
#[must_use]
pub fn start_discovery_scan() -> Option<BackgroundJob<Vec<BluetoothDevice>>> {
    // Peek, never initialise, on the frame thread: initialising the tool lock
    // execs `bluetoothctl show`/`rfkill`, and a wedged bus must not stall a
    // frame. `bridge_discovery_installed` is a cheap PATH walk; a not-yet-
    // detected tool errs toward spawning so the worker decides off-thread.
    if peek_bluetoothctl() == Some(false) && !bridge_discovery_installed() {
        return None;
    }
    Some(BackgroundJob::spawn(|| {
        // As in `start_device_scan`: the frame-thread gate could only peek, so
        // the worker is where the tool lock is actually initialised.
        if !bridge_discovery_installed() && bluetooth_tool() != Some(BluetoothTool::Bluetoothctl) {
            return Vec::new();
        }
        if let Some(mut devices) = bridge_devices(BRIDGE_DISCOVERY_SECONDS) {
            sort_devices(&mut devices);
            return devices;
        }
        let discovered = connectivity_output(
            "bluetoothctl",
            &["--timeout", "15", "scan", "on"],
            Duration::from_secs(25),
            MAX_CONNECTIVITY_OUTPUT_BYTES,
        )
        .map(|output| parse_scan_output(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or_default();
        let mut devices = run("bluetoothctl", &["devices"])
            .map(|output| parse_devices(&output))
            .unwrap_or_default();
        merge_discovered(&mut devices, discovered);
        read_device_states(&mut devices);
        sort_devices(&mut devices);
        devices
    }))
}

/// Connect or disconnect one device on a worker thread.
#[must_use]
pub fn start_device_action(
    address: &str,
    action: &'static str,
) -> BackgroundJob<Result<String, String>> {
    let address = address.to_string();
    BackgroundJob::spawn(move || {
        match connectivity_output(
            "bluetoothctl",
            &[action, &address],
            CONNECTIVITY_ACTION_TIMEOUT,
            MAX_CONNECTIVITY_OUTPUT_BYTES,
        ) {
            // bluetoothctl exits 0 even when the attempt failed, so the
            // outcome has to be read out of what it printed.
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout);
                if text.contains("Failed to") || text.contains("not available") {
                    Err(summarize_bluetoothctl_error(&text))
                } else {
                    Ok(address)
                }
            }
            Err(error) => Err(format!("could not run bluetoothctl: {error}")),
        }
    })
}

/// Which radio a [`start_radio_set`] job switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioKind {
    Wifi,
    Bluetooth,
}

impl RadioKind {
    /// The blocking switch, run on the worker. Returns false when no tool
    /// would do it; the re-read after it is what the row believes anyway.
    fn set(self, enabled: bool) -> bool {
        match self {
            Self::Wifi => set_wifi(enabled),
            Self::Bluetooth => set_bluetooth(enabled),
        }
    }
}

/// Whether a radio flip is still being applied off-thread. The control-center
/// rows and the key-bound toggles coalesce on it the way the pickers' `s`/`r`
/// keys coalesce on their scan slot: two concurrent nmcli/bluetoothctl writes
/// race, and the radio would end wherever the slower one left it rather than
/// where the user last asked.
static RADIO_SET_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Whether a requested radio flip has not finished applying yet.
#[must_use]
pub fn radio_set_in_flight() -> bool {
    RADIO_SET_IN_FLIGHT.load(Ordering::Acquire)
}

/// Whether detection already concluded that no tool can switch this radio —
/// the one answer the event thread may read without spawning, so the key
/// binding keeps its old error path instead of queueing work that only
/// reports the same thing a tick later. The counterpart of
/// [`super::system_controls::volume_tool_known_absent`].
#[must_use]
pub fn radio_tool_known_absent(kind: RadioKind) -> bool {
    match kind {
        RadioKind::Wifi => peek_wifi_tool_absent() == Some(true),
        RadioKind::Bluetooth => peek_bluetooth_tool_absent() == Some(true),
    }
}

/// Switch a radio on a worker thread, then re-read both radios so the result
/// the frame tick adopts is the state that actually took — a hard-blocked
/// radio refuses to come back on, and the row must land on the truth.
///
/// The job rides the same slot and poll as a plain [`start_state_read`]:
/// `refresh_connectivity` after a toggle used to spawn exactly this re-read,
/// just after blocking the event thread on the set itself. `None` when
/// detection already concluded there is no tool to switch with, matching the
/// synchronous path's refusal.
#[must_use]
pub fn start_radio_set(kind: RadioKind, enabled: bool) -> Option<BackgroundJob<ConnectivityState>> {
    // Peek, never initialise, on the frame thread: initialising the tool lock
    // execs nmcli/bluetoothctl/rfkill, which must not stall a frame. A
    // not-yet-detected tool errs toward spawning so the worker decides
    // off-thread.
    if radio_tool_known_absent(kind) {
        return None;
    }
    // Only the event thread submits, so this load/store pair cannot race a
    // second claim; callers still test `radio_set_in_flight` first so a press
    // while a flip runs is a coalesced no-op rather than a replaced handle.
    RADIO_SET_IN_FLIGHT.store(true, Ordering::Release);
    let job = BackgroundJob::spawn(move || {
        // The set's own answer is not evidence: bluetoothctl exits 0 on
        // failure and rfkill cannot override a hard block. The re-read the
        // job returns is what the panel adopts. Either way the lock is
        // initialised here, off-thread, where the gate could not look.
        let _ = kind.set(enabled);
        let state = read_state();
        RADIO_SET_IN_FLIGHT.store(false, Ordering::Release);
        state
    });
    if !job.started() {
        // A thread the OS refused never runs the closure, so it never clears
        // the flag either; reset it here or every later flip coalesces into a
        // job that does not exist for the rest of the session.
        RADIO_SET_IN_FLIGHT.store(false, Ordering::Release);
    }
    Some(job)
}

/// Condense bluetoothctl's chatter into the one line that matters.
#[must_use]
pub fn summarize_bluetoothctl_error(output: &str) -> String {
    let line = output
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("Failed to") || line.contains("not available"))
        .unwrap_or("the device did not respond");
    line.chars()
        .filter(|ch| !ch.is_control())
        .take(72)
        .collect()
}

/// What activating the control center's Network row should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkRowAction {
    /// Show the list of networks in range.
    OpenPicker,
    /// Switch the radio on; there is nothing to pick while it is off.
    EnableRadio,
    /// Switch the radio the other way (explicit Left/Right).
    SetRadio(bool),
    Nothing,
}

/// Decide what the Network row does, given the radio state and which key was
/// pressed.
///
/// `Enter` must never switch a working radio *off*: the row is the way into
/// the picker, and an accidental keypress that drops the user's network — and
/// with it anything running over it — is not an acceptable cost for a
/// shortcut. Turning the radio off is only ever explicit, via Left/Right or
/// the `toggle_wifi` action.
#[must_use]
pub fn plan_network_row(radio_on: bool, activate: bool, adjust: bool) -> NetworkRowAction {
    if adjust {
        return NetworkRowAction::SetRadio(!radio_on);
    }
    if !activate {
        return NetworkRowAction::Nothing;
    }
    if radio_on {
        NetworkRowAction::OpenPicker
    } else {
        NetworkRowAction::EnableRadio
    }
}

/// What activating the control center's Bluetooth row should do. Mirrors
/// [`NetworkRowAction`] so the two connectivity rows behave the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BluetoothRowAction {
    /// Show the remembered devices.
    OpenPicker,
    /// Power the controller on; there is nothing to list while it is off.
    PowerOn,
    /// Power it the other way (explicit Left/Right).
    SetPower(bool),
    Nothing,
}

/// Decide what the Bluetooth row does. As with Wi-Fi, `Enter` never switches a
/// working controller *off* — that can take a Bluetooth keyboard with it —
/// so powering down is explicit via Left/Right, and confirmed separately.
#[must_use]
pub fn plan_bluetooth_row(powered: bool, activate: bool, adjust: bool) -> BluetoothRowAction {
    if adjust {
        return BluetoothRowAction::SetPower(!powered);
    }
    if !activate {
        return BluetoothRowAction::Nothing;
    }
    if powered {
        BluetoothRowAction::OpenPicker
    } else {
        BluetoothRowAction::PowerOn
    }
}

/// Whether `NetworkManager` stores a profile named `ssid`, as the picker's
/// workers last saw it.
///
/// Called on the frame thread — Enter in the picker decides between joining
/// and asking for a passphrase — so this never runs nmcli: asking there froze
/// the compositor for as long as `NetworkManager` took to answer, which is
/// seconds while it is mid-scan, and the picker has just started a scan. The
/// answer comes from the inventory `refresh_saved_profiles` keeps. The scan
/// that produced the rows refreshes it before the rows exist, and every join
/// and forget — the picker's own ways of changing it — refresh it again, so
/// it is never older than the row Enter was pressed on.
#[must_use]
pub fn has_saved_profile(ssid: &str) -> bool {
    SAVED_WIFI_PROFILES.contains(ssid)
}

/// Saved-profile names, as the last worker to ask `NetworkManager` saw them.
/// See [`has_saved_profile`].
static SAVED_WIFI_PROFILES: SavedProfileNames = SavedProfileNames::new();

/// A profile inventory the frame thread can read without waiting on nmcli.
/// Writers swap a finished reading in; the lock is never held across a
/// command.
#[derive(Debug)]
struct SavedProfileNames {
    names: std::sync::Mutex<Vec<String>>,
}

impl SavedProfileNames {
    const fn new() -> Self {
        Self {
            names: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn replace(&self, names: Vec<String>) {
        *self
            .names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
    }

    /// The exact-name test the inline nmcli lookup used to make: a profile
    /// named after a prefix of the SSID is another network's.
    fn contains(&self, ssid: &str) -> bool {
        self.names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|name| name == ssid)
    }
}

/// How many `connection show` lines the inventory reads. Far beyond any real
/// profile list; the bound only keeps malformed output from growing it.
const MAX_SAVED_PROFILE_LINES: usize = 4096;

/// The profile names in `nmcli -t -f NAME connection show` that could be an
/// SSID — the one thing the inventory is ever asked about — so a name longer
/// than an SSID can be is not kept.
#[must_use]
pub fn parse_profile_names(output: &str) -> Vec<String> {
    output
        .lines()
        .take(MAX_SAVED_PROFILE_LINES)
        .filter_map(|line| {
            let name = split_nmcli_fields(line).into_iter().next()?;
            (!name.is_empty() && name.len() <= MAX_WIFI_SSID_BYTES).then_some(name)
        })
        .collect()
}

/// Re-read the saved-profile inventory [`has_saved_profile`] answers from.
/// Runs nmcli, so worker threads only. An unreadable inventory is stored as
/// empty: the inline lookup answered "not saved" then too, and a secured
/// network still joins through the passphrase prompt.
fn refresh_saved_profiles() {
    let names = run("nmcli", &["-t", "-f", "NAME", "connection", "show"])
        .map(|output| parse_profile_names(&output))
        .unwrap_or_default();
    SAVED_WIFI_PROFILES.replace(names);
}

/// The UUID of the profile `nmcli -t -f NAME,UUID connection show` lists
/// under `name`, or `None` when no saved profile carries it.
///
/// The name match is exact, the same test [`has_saved_profile`] makes: a
/// profile named after a prefix of the SSID is a different network's. Two
/// profiles may share a name; the first is the answer, so the delete below
/// removes one deterministic profile rather than whichever nmcli happened to
/// pick for an ambiguous `id`.
#[must_use]
pub fn profile_uuid_for(output: &str, name: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let fields = split_nmcli_fields(line);
        (fields.first().map(String::as_str) == Some(name))
            .then(|| fields.get(1).cloned())
            .flatten()
    })
}

/// [`profile_uuid_for`] against the live `NetworkManager` inventory. Runs on
/// a worker thread like every other nmcli call.
fn saved_profile_uuid(name: &str) -> Option<String> {
    let output = run("nmcli", &["-t", "-f", "NAME,UUID", "connection", "show"])?;
    profile_uuid_for(&output, name)
}

/// Delete the saved profile behind a network, on a worker thread.
///
/// The picker's rows are scan results; whether a profile backs the
/// highlighted one is knowable only by asking `NetworkManager`, and asking
/// blocks. So the saved-only scope is enforced here, in the worker: no
/// profile is the honest error on the status line, never a key the picker
/// silently refused. Deleting the profile the link is running on drops the
/// link with it — allowed; the re-read the completion kicks off lands the
/// truth on the control-center row.
#[must_use]
pub fn start_forget_profile(ssid: &str) -> BackgroundJob<Result<String, String>> {
    let ssid = ssid.to_string();
    BackgroundJob::spawn(move || {
        let result = match saved_profile_uuid(&ssid) {
            // The SSID is an access point's chosen bytes; the status line is
            // a place they are *read*, so the display form is what shows.
            None => Err(format!("no saved profile for {}", display_ssid(&ssid))),
            Some(uuid) => match connectivity_output(
                "nmcli",
                &["connection", "delete", "uuid", &uuid],
                CONNECTIVITY_ACTION_TIMEOUT,
                MAX_CONNECTIVITY_OUTPUT_BYTES,
            ) {
                Ok(output) if output.status.success() => Ok(ssid),
                Ok(output) => Err(summarize_nmcli_error(&String::from_utf8_lossy(
                    &output.stderr,
                ))),
                Err(error) => Err(format!("could not run nmcli: {error}")),
            },
        };
        // Whatever came of it, Enter on this row next must see the profile
        // list as it now is: a forgotten network asks for its passphrase.
        refresh_saved_profiles();
        result
    })
}

/// Start a scan on a worker thread. `None` when there is no nmcli to scan
/// with — the picker then reports that instead of showing an empty list.
#[must_use]
pub fn start_scan() -> Option<BackgroundJob<Vec<WifiNetwork>>> {
    // Peek, never initialise, on the frame thread: initialising the tool lock
    // execs `nmcli radio wifi`/`rfkill`, which must not stall a frame. A
    // not-yet-detected tool errs toward spawning so the worker decides
    // off-thread.
    if peek_nmcli() == Some(false) {
        return None;
    }
    Some(BackgroundJob::spawn(|| {
        // Decide off-thread what the gate could not, and initialise the tool
        // lock while doing it: this path is otherwise the only one that can
        // reach the picker on a session whose periodic state read has not run
        // yet, and it would then report an empty list rather than "nmcli is
        // not available" on every open.
        if wifi_tool() != Some(WifiTool::Nmcli) {
            return Vec::new();
        }
        let networks = run(
            "nmcli",
            &[
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY",
                "dev",
                "wifi",
                "list",
            ],
        )
        .map(|output| parse_networks(&output))
        .unwrap_or_default();
        // These rows are what Enter acts on, and whether Enter prompts turns
        // on the profile list: read it here, off the frame thread, before the
        // rows exist.
        refresh_saved_profiles();
        networks
    }))
}

/// The picker can move or rescan while a join runs. Only offer a password
/// retry for the network whose connection actually failed.
#[derive(Debug)]
pub struct WifiJoinError {
    pub ssid: String,
    pub message: String,
}

pub type WifiJoinJob = BackgroundJob<Result<String, WifiJoinError>>;

/// Join a network on a worker thread, reporting what happened.
///
/// The passphrase is moved into the thread, reaches nmcli on its stdin rather
/// than its argv (see `connect_args`), and is wiped there; it is never stored
/// in the panel once this is called.
#[must_use]
pub fn start_connect(ssid: &str, plan: &ConnectPlan, passphrase: Option<String>) -> WifiJoinJob {
    let ssid = ssid.to_string();
    let plan = plan.clone();
    // Arm the wipe before spawning, including when the OS refuses the thread.
    let secret = super::system_ui::ZeroizingPassword(passphrase.unwrap_or_default());
    BackgroundJob::spawn(move || {
        let result = match join_network(NMCLI, &ssid, &plan, &secret.0) {
            Ok(()) => Ok(ssid),
            Err(message) => Err(WifiJoinError { ssid, message }),
        };
        drop(secret);
        // A join can create a profile (a first connect saves one) and a
        // failed one can leave one behind; the next Enter must see which.
        refresh_saved_profiles();
        result
    })
}

/// The command [`start_connect`] joins with.
const NMCLI: &[&str] = &["nmcli"];

/// The nmcli arguments that join `ssid` under `plan`.
///
/// The passphrase is deliberately not a parameter. Arguments are readable by
/// every local user through `/proc/<pid>/cmdline` and `ps` for as long as
/// nmcli is associating — up to [`CONNECTIVITY_ACTION_TIMEOUT`] — so
/// `WithPassphrase` asks nmcli to prompt for it instead (`--ask`, the form
/// `nmcli-examples(7)` gives for exactly this join) and the secret goes to
/// its stdin: see [`output_with_secret_line`]. Every other plan is unchanged.
fn connect_args<'a>(ssid: &'a str, plan: &ConnectPlan) -> Vec<&'a str> {
    match plan {
        ConnectPlan::UseSaved => vec!["connection", "up", "id", ssid],
        ConnectPlan::Open | ConnectPlan::NeedsPassphrase => {
            vec!["device", "wifi", "connect", ssid]
        }
        ConnectPlan::WithPassphrase => vec!["--ask", "device", "wifi", "connect", ssid],
    }
}

/// Longest passphrase handed to nmcli. WPA caps one at 63 characters (64 hex
/// digits for a raw key); the bound is what lets [`output_with_secret_line`]
/// write the whole line before nmcli starts, well inside the smallest pipe
/// buffer the kernel hands out (one page).
const MAX_WIFI_PASSPHRASE_BYTES: usize = 1024;

/// Whether `passphrase` can be typed into nmcli's prompt as it stands.
///
/// nmcli reads the answer through readline, which treats a control character
/// as an editing key — a newline ends the answer early, Tab completes, DEL
/// erases — rather than as text. No Wi-Fi passphrase contains one (WPA's are
/// printable ASCII), so such input is refused with a reason rather than
/// handed over altered.
pub(super) fn check_passphrase(passphrase: &str) -> Result<(), String> {
    if passphrase.is_empty() {
        return Err("Enter a password to connect.".to_string());
    }
    if passphrase.len() > MAX_WIFI_PASSPHRASE_BYTES {
        return Err("The password is too long.".to_string());
    }
    if passphrase.chars().any(char::is_control) {
        return Err("the passphrase contains a control character".to_string());
    }
    Ok(())
}

/// Run one join attempt and condense a failure to the line the picker shows.
///
/// `command` is nmcli and any arguments ahead of the join's own — [`NMCLI`]
/// outside tests, which stand a shell script in for nmcli to see exactly what
/// it would be handed.
fn join_network(
    command: &[&str],
    ssid: &str,
    plan: &ConnectPlan,
    secret: &str,
) -> Result<(), String> {
    let Some((program, leading)) = command.split_first() else {
        return Err("no command to join with".to_string());
    };
    let mut args = leading.to_vec();
    args.extend(connect_args(ssid, plan));
    let output = if *plan == ConnectPlan::WithPassphrase {
        check_passphrase(secret)?;
        output_with_secret_line(program, &args, secret)
    } else {
        connectivity_output(
            program,
            &args,
            CONNECTIVITY_ACTION_TIMEOUT,
            MAX_CONNECTIVITY_OUTPUT_BYTES,
        )
    };
    match output {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Never display or log an echoed answer, even truncated.
            if !secret.is_empty() && stderr.contains(secret) {
                Err("Connection failed. Check the password and try again.".into())
            } else {
                Err(summarize_nmcli_error(&stderr))
            }
        }
        Err(error) => Err(format!("could not run nmcli: {error}")),
    }
}

/// Run `cmd` with `secret` and a newline as its entire stdin, under the same
/// deadline and stderr bound as every other join.
///
/// The line is written in full before the child starts — [`check_passphrase`]
/// keeps it far below a pipe buffer, so this never waits on a reader — and
/// the write end is closed at once, so a prompt that asks again reads end of
/// file instead of hanging until the deadline. The runner is the synchronous
/// one: nothing nmcli might fork outlives the join.
fn output_with_secret_line(
    cmd: &str,
    args: &[&str],
    secret: &str,
) -> std::io::Result<std::process::Output> {
    // Password-based joins bypass connectivity_output, but must use the same
    // test boundary before creating a pipe or spawning a real nmcli.
    #[cfg(test)]
    if !test_commands::is_shell_fixture(cmd, args) {
        return test_commands::output(cmd, args);
    }
    use std::io::Write as _;
    let (reader, mut writer) = std::io::pipe()?;
    writer.write_all(secret.as_bytes())?;
    writer.write_all(b"\n")?;
    drop(writer);
    crate::external_command::output_with_input_and_limits(
        cmd,
        args,
        std::process::Stdio::from(reader),
        CONNECTIVITY_ACTION_TIMEOUT,
        MAX_CONNECTIVITY_OUTPUT_BYTES,
    )
}

/// Condense nmcli's stderr into one line the panel can show.
///
/// The `Error:` line wins when there is one: a join that asks nmcli to
/// prompt (`--ask`) also has it register a polkit agent, and a session it
/// cannot register one for gets a `Warning:` line ahead of the real reason.
#[must_use]
pub fn summarize_nmcli_error(stderr: &str) -> String {
    let line = stderr
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("Error:"))
        .or_else(|| stderr.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("connection failed");
    let line = line.strip_prefix("Error:").map_or(line, str::trim);
    line.chars()
        .filter(|ch| !ch.is_control())
        .take(72)
        .collect()
}

/// Read Wi-Fi and Bluetooth state on a worker thread.
///
/// `read_state` shells out to nmcli/bluetoothctl, and nmcli can block for
/// seconds while NetworkManager is mid-scan. Run on the event loop that wait
/// froze the entire desktop (compositing and input both stop; only the
/// hardware cursor keeps moving), so the read must never happen inline.
#[must_use]
pub fn start_state_read() -> BackgroundJob<ConnectivityState> {
    BackgroundJob::spawn(read_state)
}

/// The finished delete parked in `FeatureStates::wifi_forget`, once. A
/// handle whose thread the OS refused never publishes; it is dropped here
/// rather than holding the picker's `d`-key coalescing guard shut — the
/// same recovery `poll_connectivity_job` gives the state-read slot.
fn take_finished_wifi_forget(
    slot: &mut Option<BackgroundJob<Result<String, String>>>,
) -> Option<Result<String, String>> {
    let job = slot.as_ref()?;
    if !job.started() {
        *slot = None;
        return None;
    }
    let result = job.take()?;
    *slot = None;
    Some(result)
}

impl crate::jwm::Jwm {
    /// Bind a worker's completion to this handler's readiness fd. When the fd
    /// could not be created or aggregated, `None` leaves the job on the
    /// conservative timer fallback.
    pub(crate) fn track_background_job<T: Send + 'static>(
        &self,
        job: BackgroundJob<T>,
    ) -> BackgroundJob<T> {
        job.with_notifier(self.async_update_notifier.clone())
    }

    /// Start a read only when none is already in flight. Passive UI openings
    /// coalesce here so rapid close/reopen cycles do not detach a trail of
    /// still-running nmcli workers.
    ///
    /// "In flight" means a handle whose thread actually started: a job the OS
    /// refused a thread for never fills its slot, so keying the guard on the
    /// handle alone would freeze connectivity for the rest of the session.
    pub(crate) fn ensure_connectivity_refresh(&mut self) {
        if !job_in_flight(self.features.connectivity_poll.as_ref()) {
            self.features.connectivity_poll = Some(self.track_background_job(start_state_read()));
        }
    }

    /// Kick off a background re-read of Wi-Fi and Bluetooth. The result is
    /// adopted from the frame tick by [`Self::poll_connectivity_job`].
    /// Called after a state-changing action whose effects the cache has not
    /// seen — a joined network, a connected device, a finished pairing.
    /// (Radio flips use [`Self::request_radio_set`] instead: its job already
    /// returns the post-set re-read.)
    ///
    /// The caller wants the post-action state, so a still-running read is
    /// replaced; its thread finishes on its own and the stale result is
    /// dropped with the handle.
    pub(crate) fn refresh_connectivity(&mut self) {
        self.features.connectivity_poll = Some(self.track_background_job(start_state_read()));
    }

    /// Ask the worker to flip a radio, drawing the requested state at once.
    /// The job's post-set re-read is adopted by [`Self::poll_connectivity_job`]
    /// like any other read, so the row lands on the truth — including "the
    /// radio refused", which no estimate may survive.
    ///
    /// The estimate follows the round-13 convention: it is written into the
    /// cached reading, so the rebuilt row and the `network/status` broadcast
    /// all carry it immediately, and the re-read then confirms it (the poll
    /// finds nothing new and stays quiet) or takes it back (the read differs,
    /// so the row reverts and a second broadcast corrects subscribers).
    ///
    /// Coalesces the way the pickers' `s`/`r` keys do: while a flip is still
    /// being applied another press is a no-op, because the requested state is
    /// already what the row shows — the cached reading cannot have moved yet,
    /// so a repeated press can only be asking for the same target.
    pub(crate) fn request_radio_set(&mut self, kind: RadioKind, enabled: bool) {
        if radio_set_in_flight() {
            return;
        }
        let Some(job) = start_radio_set(kind, enabled) else {
            log::debug!("connectivity: no tool to switch {kind:?}");
            return;
        };
        match kind {
            RadioKind::Wifi => {
                if let Some(state) = self.features.connectivity.network.as_mut() {
                    *state = optimistic_network_state(state, enabled);
                }
            }
            RadioKind::Bluetooth => {
                self.features.connectivity.bluetooth.powered = enabled;
            }
        }
        self.eva_note_radio_sequence(job.eva_identity(), job.eva_keepalive());
        // No-op when the control center is not on screen; the estimate still
        // stands in the cache for the next opening. The OSD acknowledges the
        // press from both the key-bound toggle and the Hub row before this
        // call, so a silent Hub flip is no longer the shape.
        self.refresh_open_control_center();
        let payload = self.connectivity_json();
        self.broadcast_ipc_event("network/status", payload);
        self.features.connectivity_poll = Some(self.track_background_job(job));
    }

    /// Adopt a finished background connectivity read and refresh an open
    /// control center. Called from the frame tick; does nothing while the
    /// read is still running. Also adopts a finished profile forget — the
    /// tick already polls here, so the delete needs no poll site of its own.
    pub(crate) fn poll_connectivity_job(&mut self) {
        // A finished forget lands beside the reads. Success re-reads the
        // radios: deleting the profile the link runs on drops the link with
        // it, and the control-center row must show that truth rather than
        // the connection the cache still claims. Either outcome reaches an
        // open picker's status line; a picker closed mid-delete simply never
        // gets the message, and the periodic read covers the row instead.
        if let Some(result) = take_finished_wifi_forget(&mut self.features.wifi_forget) {
            let picker_open = self.features.system_ui.is_wifi_picker();
            match result {
                Ok(ssid) => {
                    log::info!("Wi-Fi: forgot profile for {}", display_ssid(&ssid));
                    self.refresh_connectivity();
                    self.features
                        .system_ui
                        .set_wifi_message(format!("Forgot {}", display_ssid(&ssid)));
                }
                Err(error) => {
                    log::warn!("Wi-Fi: {error}");
                    self.features.system_ui.set_wifi_message(error);
                }
            }
            if picker_open {
                // Rebuilt in memory only; the frame tick's flush pushes it,
                // exactly as `refresh_open_control_center` arranges.
                self.mark_system_ui_dirty();
            }
        }
        // A job whose thread the OS refused will never publish anything, and
        // the periodic re-read in the frame tick coalesces on this slot being
        // empty. Drop the dead handle here so that guard — and every other
        // one keyed on the slot — recovers on the next tick instead of
        // leaving the session with frozen Wi-Fi and Bluetooth state.
        if let Some(job) = &self.features.connectivity_poll
            && !job.started()
        {
            self.features.connectivity_poll = None;
            return;
        }
        let completion_id = self
            .features
            .connectivity_poll
            .as_ref()
            .map(BackgroundJob::eva_identity);
        let Some(state) = self
            .features
            .connectivity_poll
            .as_ref()
            .and_then(BackgroundJob::take)
        else {
            return;
        };
        self.features.connectivity_poll = None;
        if let Some(id) = completion_id {
            self.eva_radio_completion(id, &state);
        }
        if state == self.features.connectivity {
            return;
        }
        self.features.connectivity = state;
        self.refresh_open_control_center();
        self.broadcast_ipc_event("network/status", self.connectivity_json());
    }

    /// JSON snapshot for the `get_connectivity` query and the event payload.
    pub(crate) fn connectivity_json(&self) -> serde_json::Value {
        let bluetooth = self.features.connectivity.bluetooth;
        let wifi_scanning =
            crate::jwm::features::connectivity::job_in_flight(self.features.wifi_scan.as_ref());
        let bluetooth_scanning = crate::jwm::features::connectivity::job_in_flight(
            self.features.bluetooth_scan.as_ref(),
        );
        let network = match &self.features.connectivity.network {
            Some(state) => serde_json::json!({
                "present": true,
                "wifi_enabled": state.wifi_enabled,
                "connection": state.connection,
                "kind": state.kind.as_str(),
                "signal": state.signal,
                "scanning": wifi_scanning,
            }),
            None => serde_json::json!({ "present": false, "scanning": wifi_scanning }),
        };
        serde_json::json!({
            "network": network,
            "bluetooth": {
                "present": bluetooth.present,
                "powered": bluetooth.powered,
                "scanning": bluetooth_scanning,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radio_workers_share_fake_state_without_affecting_other_tests() {
        let job = BackgroundJob::spawn(|| {
            assert!(set_wifi(false));
            assert!(set_bluetooth(false));
            read_state()
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let state = loop {
            if let Some(state) = job.take() {
                break state;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "radio worker finished"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(!state.network.unwrap().wifi_enabled);
        assert!(!state.bluetooth.powered);
        // A worker updates its owning test's radios, while an independent
        // thread (like another parallel test) starts with its own radios.
        assert!(!read_state().network.unwrap().wifi_enabled);
        let other = std::thread::spawn(read_state).join().unwrap();
        assert!(other.network.unwrap().wifi_enabled);
        assert!(other.bluetooth.powered);
        assert!(set_wifi(true));
        assert!(read_state().network.unwrap().wifi_enabled);
    }

    #[test]
    fn unmocked_network_mutations_never_fall_through_to_host_commands() {
        for (cmd, args) in [
            ("rfkill", vec!["block", "wifi"]),
            ("env", vec!["LC_ALL=C", "rfkill", "block", "wifi"]),
            ("/usr/bin/nmcli", vec!["radio", "wifi", "off"]),
            ("nmcli", vec!["connection", "delete", "id", "Test"]),
            ("bluetoothctl", vec!["disconnect", "00:00:00:00:00:00"]),
        ] {
            let error = connectivity_output(cmd, &args, CONNECTIVITY_ACTION_TIMEOUT, 1024)
                .expect_err("unmocked commands must fail closed");
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        }
        for plan in [
            ConnectPlan::Open,
            ConnectPlan::UseSaved,
            ConnectPlan::WithPassphrase,
        ] {
            let error = join_network(NMCLI, "Test", &plan, "test-password")
                .expect_err("both ordinary and stdin-based joins must stay isolated");
            assert!(error.contains("disabled in unit tests"));
        }
    }

    #[test]
    fn legal_ssid_whitespace_is_preserved_as_identity() {
        let rows = parse_networks(
            ":Cafe:60:WPA2\n: Cafe:70:WPA2\n:Cafe :80:WPA2\n: :90:WPA2\n::100:WPA2\n",
        );
        assert_eq!(rows.len(), 4);
        for name in ["Cafe", " Cafe", "Cafe ", " "] {
            assert!(rows.iter().any(|row| row.ssid == name), "missing {name:?}");
        }
    }

    #[test]
    fn radio_state_parses_both_words() {
        assert_eq!(parse_radio("enabled\n"), Some(true));
        assert_eq!(parse_radio("disabled"), Some(false));
        assert_eq!(parse_radio("missing"), None);
    }

    #[test]
    fn nmcli_records_split_on_unescaped_colons() {
        assert_eq!(
            split_nmcli_fields("ENGINEAI 1:802-11-wireless:wlp3s0"),
            ["ENGINEAI 1", "802-11-wireless", "wlp3s0"]
        );
    }

    #[test]
    fn an_escaped_colon_stays_inside_the_field() {
        // An SSID containing a colon must not split the record.
        assert_eq!(
            split_nmcli_fields(r"net\:work:802-11-wireless:wlp3s0"),
            ["net:work", "802-11-wireless", "wlp3s0"]
        );
        assert_eq!(split_nmcli_fields(r"back\\slash:x"), [r"back\slash", "x"]);
    }

    #[test]
    fn the_wireless_connection_wins_over_wired_and_virtual() {
        // Real `nmcli connection show --active` output from a laptop.
        let output = "ENGINEAI 1:802-11-wireless:wlp3s0\ntun0:tun:tun0\ndocker0:bridge:docker0\n";
        assert_eq!(
            parse_active_connection(output),
            Some(("ENGINEAI 1".to_string(), LinkKind::Wireless))
        );
    }

    #[test]
    fn a_wired_link_is_reported_when_there_is_no_wireless_one() {
        let output = "docker0:bridge:docker0\nWired connection 1:802-3-ethernet:enp0s31f6\n";
        assert_eq!(
            parse_active_connection(output),
            Some(("Wired connection 1".to_string(), LinkKind::Wired))
        );
    }

    #[test]
    fn virtual_plumbing_alone_counts_as_not_connected() {
        let output = "tun0:tun:tun0\ndocker0:bridge:docker0\nlo:loopback:lo\n";
        assert_eq!(parse_active_connection(output), None);
        assert_eq!(parse_active_connection(""), None);
    }

    #[test]
    fn the_signal_comes_from_the_active_network() {
        let output = "no:ENGINEAI-Guest:85\nyes:ENGINEAI:72\nno:IO_2.4G:70\n";
        assert_eq!(parse_active_signal(output), Some(72));
    }

    #[test]
    fn no_active_network_reports_no_signal() {
        assert_eq!(parse_active_signal("no:A:85\nno:B:70\n"), None);
        assert_eq!(parse_active_signal(""), None);
    }

    #[test]
    fn bluetooth_power_is_read_from_the_controller_block() {
        // Real `bluetoothctl show` output.
        let output = "Controller F0:68:E3:7B:9E:05 (public)\n\tName: host\n\tPowered: yes\n\tDiscoverable: no\n";
        assert_eq!(parse_bluetooth_show(output), Some(true));

        let off = "Controller F0:68:E3:7B:9E:05 (public)\n\tPowered: no\n";
        assert_eq!(parse_bluetooth_show(off), Some(false));
    }

    #[test]
    fn no_controller_means_no_bluetooth_row() {
        assert_eq!(parse_bluetooth_show(""), None);
        assert_eq!(
            parse_bluetooth_show("No default controller available\n"),
            None
        );
    }

    /// `nmcli radio wifi` in pretty mode is translated (`aktiviert`), and the
    /// detection that reads it is cached for the session, so one translated
    /// answer cost a localized session nmcli until logout. Every radio query
    /// asks for the untranslated terse keyword instead. The needle is
    /// assembled at runtime so this cannot match its own source.
    #[test]
    fn the_radio_query_asks_for_the_untranslated_keyword() {
        assert_eq!(NMCLI_RADIO_QUERY, ["-t", "radio", "wifi"]);
        assert_eq!(parse_radio("enabled\n"), Some(true));
        assert_eq!(parse_radio("disabled\n"), Some(false));
        assert_eq!(
            parse_radio("aktiviert\n"),
            None,
            "a translated answer is unreadable, which is what -t is for"
        );
        const SOURCE: &str = include_str!("connectivity.rs");
        let pretty = format!("&[{:?}, {:?}]", "radio", "wifi");
        assert!(
            !SOURCE.contains(&pretty),
            "a pretty-mode radio query is back ({pretty})"
        );
    }

    /// rfkill's `Soft blocked: yes` and `Wireless LAN` lines are translated
    /// too, and nothing but English is parsed; its queries run under the C
    /// locale. Checked on the wrapper itself — a shell stands in for rfkill
    /// and reports the locale it was given — and by pinning that no rfkill
    /// listing bypasses it.
    #[test]
    fn rfkill_is_read_under_the_c_locale() {
        assert_eq!(
            run_untranslated("sh", &["-c", "printf '%s' \"$LC_ALL\""]).as_deref(),
            Some("C")
        );
        const SOURCE: &str = include_str!("connectivity.rs");
        let direct = format!("run({:?}, &[{:?}", "rfkill", "list");
        assert!(
            !SOURCE.contains(&direct),
            "an rfkill listing skips the C locale ({direct})"
        );
    }

    #[test]
    fn rfkill_reports_blocked_state_per_device() {
        let unblocked = "1: phy0: Wireless LAN\n\tSoft blocked: no\n\tHard blocked: no\n";
        assert_eq!(parse_rfkill_blocked(unblocked), Some(false));

        let soft = "1: phy0: Wireless LAN\n\tSoft blocked: yes\n\tHard blocked: no\n";
        assert_eq!(parse_rfkill_blocked(soft), Some(true));

        let hard = "0: hci0: Bluetooth\n\tSoft blocked: no\n\tHard blocked: yes\n";
        assert_eq!(parse_rfkill_blocked(hard), Some(true));

        // No device of that type at all.
        assert_eq!(parse_rfkill_blocked(""), None);
    }

    #[test]
    fn the_network_row_shows_the_connection_and_signal() {
        let state = NetworkState {
            wifi_enabled: true,
            connection: Some("ENGINEAI".to_string()),
            kind: LinkKind::Wireless,
            signal: Some(72),
        };
        let row = network_row(&state);
        assert!(row.contains("ENGINEAI"));
        assert!(row.contains("72%"));
        assert!(row.contains('\u{f1eb}'));
    }

    #[test]
    fn a_disabled_radio_reads_as_off() {
        let state = NetworkState::default();
        let row = network_row(&state);
        assert!(row.contains("[ off ]"));
        assert!(row.contains('\u{f05e}'));
    }

    #[test]
    fn an_enabled_but_unconnected_radio_says_so() {
        let state = NetworkState {
            wifi_enabled: true,
            ..Default::default()
        };
        assert!(network_row(&state).contains("not connected"));
    }

    #[test]
    fn a_wired_link_shows_even_with_the_radio_off() {
        let state = NetworkState {
            wifi_enabled: false,
            connection: Some("Wired connection 1".to_string()),
            kind: LinkKind::Wired,
            signal: None,
        };
        let row = network_row(&state);
        assert!(row.contains("Wired connection 1"));
        assert!(row.contains('\u{f0e8}'));
    }

    fn network(ssid: &str, signal: u8, security: &str) -> WifiNetwork {
        WifiNetwork {
            ssid: ssid.to_string(),
            signal,
            security: security.to_string(),
            in_use: false,
        }
    }

    #[test]
    fn a_scan_collapses_access_points_to_one_row_per_network() {
        // Real output: the same SSID appears once per AP and band.
        let output = " :ENGINEAI:80:WPA2\n :ENGINEAI-Guest:79:WPA2\n*:ENGINEAI:72:WPA2\n :ENGINEAI:64:WPA2\n";
        let networks = parse_networks(output);

        assert_eq!(networks.len(), 2);
        assert_eq!(networks[0].ssid, "ENGINEAI");
        assert_eq!(networks[0].signal, 80, "strongest reading wins");
        assert!(
            networks[0].in_use,
            "a weaker access point being in use must not be lost"
        );
        assert_eq!(networks[1].ssid, "ENGINEAI-Guest");
    }

    #[test]
    fn scans_sort_by_signal_then_name() {
        let output = " :Bravo:40:WPA2\n :Alpha:90:WPA2\n :Charlie:40:WPA2\n";
        let names: Vec<String> = parse_networks(output)
            .into_iter()
            .map(|network| network.ssid)
            .collect();
        assert_eq!(names, ["Alpha", "Bravo", "Charlie"]);
    }

    #[test]
    fn hidden_networks_are_dropped() {
        // A hidden AP reports an empty SSID; there is nothing to select.
        assert!(parse_networks(" ::70:WPA2\n").is_empty());
        assert!(parse_networks("").is_empty());
    }

    #[test]
    fn open_networks_are_recognized() {
        let output = " :FreeWifi:55:\n :Secured:60:WPA2\n";
        let networks = parse_networks(output);
        assert!(
            networks
                .iter()
                .find(|n| n.ssid == "FreeWifi")
                .unwrap()
                .is_open()
        );
        assert!(
            !networks
                .iter()
                .find(|n| n.ssid == "Secured")
                .unwrap()
                .is_open()
        );
    }

    #[test]
    fn multi_word_security_flags_survive() {
        let networks = parse_networks(" :Mixed:70:WPA1 WPA2\n");
        assert_eq!(networks[0].security, "WPA1 WPA2");
        assert!(!networks[0].is_open());
    }

    #[test]
    fn scans_bound_unique_networks_and_input_lines() {
        let output = (0..MAX_WIFI_NETWORKS + 20)
            .map(|index| format!(" :net{index}:50:WPA2\n"))
            .collect::<String>();
        assert_eq!(parse_networks(&output).len(), MAX_WIFI_NETWORKS);

        let chatter = "not a network\n".repeat(MAX_WIFI_SCAN_LINES);
        let after_budget = format!("{chatter} :TooLate:80:WPA2\n");
        assert!(parse_networks(&after_budget).is_empty());
    }

    #[test]
    fn scans_reject_impossible_ssids_and_bound_retained_fields() {
        let valid_ssid = "s".repeat(MAX_WIFI_SSID_BYTES);
        let invalid_ssid = "s".repeat(MAX_WIFI_SSID_BYTES + 1);
        let security = "W".repeat(MAX_WIFI_SECURITY_BYTES + 20);
        let oversized_line = format!(" :oversized:50:{}\n", "W".repeat(MAX_WIFI_SCAN_LINE_BYTES));
        let output =
            format!(" :{valid_ssid}:70:{security}\n :{invalid_ssid}:80:WPA2\n{oversized_line}");
        let networks = parse_networks(&output);

        assert_eq!(networks.len(), 1);
        assert_eq!(networks[0].ssid, valid_ssid);
        assert_eq!(networks[0].security.len(), MAX_WIFI_SECURITY_BYTES);
    }

    #[test]
    fn control_bytes_leave_the_row_without_rewriting_the_join_key() {
        // A legal 802.11 SSID (<=32 octets) carrying a tab: it would draw as
        // tofu and shift the padded lock/signal columns off the row, so the
        // row drops it — but the parsed SSID keeps it, because that string is
        // what `has_saved_profile` looks up and what `nmcli … connect` is
        // handed. Sanitising it here would leave the network on screen and
        // unjoinable.
        let networks = parse_networks(" :Cafe\tWiFi:60:WPA2\n");
        assert_eq!(networks.len(), 1);
        assert_eq!(networks[0].ssid, "Cafe\tWiFi", "the join key stays exact");
        assert!(!picker_row(&networks[0]).chars().any(char::is_control));
        assert_eq!(display_ssid(&networks[0].ssid), "CafeWiFi");

        // Two SSIDs that differ only by a control byte are two networks, not
        // one: merging them would leave one of them unreachable behind a row
        // that joins the other.
        let both = parse_networks(" :CafeWiFi:60:WPA2\n :Cafe\tWiFi:40:WPA2\n");
        assert_eq!(both.len(), 2, "{both:?}");

        // `security` never reaches a row — `is_open` is its only reader — so
        // it is not filtered either: emptying it would turn a secured network
        // into one jwm tries to join without asking for a passphrase.
        let secured = parse_networks(" :Guest:60:WPA\u{1b}2\n");
        assert_eq!(secured.len(), 1);
        assert!(!secured[0].is_open(), "a secured network stays secured");
    }

    #[test]
    fn the_scan_starters_peek_the_tool_lock_and_leave_initialising_to_the_worker() {
        // The gate that decides whether there is a job runs on the frame
        // thread, so it must peek the OnceLock, never `get_or_init` it:
        // initialisation execs bluetoothctl/nmcli/rfkill, the very fork a
        // worker exists to keep off the compositor. But *something* has to
        // initialise it, or a session whose periodic state read has not run
        // yet reports an empty list forever instead of "no tool" — so the
        // worker the gate spawns has to make the call the gate could not.
        // Assert both halves: absent before the spawn, present after it. The
        // needles are assembled at runtime so this test cannot match its own
        // source, and each haystack is one function's body.
        const SOURCE: &str = include_str!("connectivity.rs");
        let bt_needle = format!("{}{}", "bluetooth_tool", "()");
        let wifi_needle = format!("{}{}", "wifi_tool", "()");
        for (starter, next_item, needle) in [
            (
                "fn start_device_scan",
                "fn start_discovery_scan",
                bt_needle.as_str(),
            ),
            (
                "fn start_discovery_scan",
                "fn start_device_action",
                bt_needle.as_str(),
            ),
            ("fn start_scan", "fn start_connect", wifi_needle.as_str()),
        ] {
            let body = SOURCE
                .split_once(starter)
                .unwrap_or_else(|| panic!("{starter} not found"))
                .1
                .split_once(next_item)
                .unwrap_or_else(|| panic!("{starter} is no longer followed by {next_item}"))
                .0;
            let (gate, worker) = body
                .split_once("BackgroundJob::spawn")
                .unwrap_or_else(|| panic!("{starter} has no worker spawn"));
            assert!(
                !gate.contains(needle),
                "{starter} initialises the tool lock on the frame thread ({needle})"
            );
            assert!(
                worker.contains(needle),
                "{starter}'s worker never initialises the tool lock ({needle})"
            );
        }
    }

    /// The radio toggle's starter follows the same rule as the scan starters
    /// above: the frame-thread gate only peeks the tool lock, and the worker
    /// is what runs the set and the re-read behind it. Same construction as
    /// the scan-starter pin.
    #[test]
    fn the_radio_set_starter_peeks_and_lets_the_worker_set() {
        const SOURCE: &str = include_str!("connectivity.rs");
        let body = SOURCE
            .split_once("fn start_radio_set")
            .expect("start_radio_set not found")
            .1
            .split_once("fn summarize_bluetoothctl_error")
            .expect("start_radio_set is no longer followed by summarize_bluetoothctl_error")
            .0;
        let (gate, worker) = body
            .split_once("BackgroundJob::spawn")
            .expect("start_radio_set has no worker spawn");
        for needle in [
            format!("{}{}", "wifi_tool", "()"),
            format!("{}{}", "bluetooth_tool", "()"),
            format!("{}(", "set_wifi"),
            format!("{}(", "set_bluetooth"),
        ] {
            assert!(
                !gate.contains(&needle),
                "start_radio_set's gate runs {needle} on the frame thread"
            );
        }
        let set = format!("kind.{}(", "set");
        let reread = format!("{}()", "read_state");
        assert!(
            worker.contains(&set),
            "start_radio_set's worker never switches the radio ({set})"
        );
        let set_at = worker.find(&set).expect("the set");
        let reread_at = worker.find(&reread).expect("the re-read");
        assert!(
            set_at < reread_at,
            "the worker must re-read after the set so the row lands on the truth"
        );
    }

    /// A flip already being applied owns the radio: `request_radio_set` must
    /// test the in-flight flag before submitting, the way the pickers' `s`/`r`
    /// keys coalesce on a running scan. The needles are assembled at runtime
    /// and the haystack is one function's body, so this cannot match its own
    /// source.
    #[test]
    fn the_radio_set_request_coalesces_before_submitting() {
        const SOURCE: &str = include_str!("connectivity.rs");
        let body = SOURCE
            .split_once(&format!("fn {}(", "request_radio_set"))
            .expect("request_radio_set not found")
            .1
            .split_once(&format!("fn {}(", "poll_connectivity_job"))
            .expect("request_radio_set is no longer followed by poll_connectivity_job")
            .0;
        let guard = format!("{}()", "radio_set_in_flight");
        let submit = format!("{}(", "start_radio_set");
        let guard_at = body.find(&guard).expect("the request is guarded");
        let submit_at = body.find(&submit).expect("the job is still started");
        assert!(
            guard_at < submit_at,
            "request_radio_set must test for a running flip before starting another"
        );
    }

    /// Enter in the picker asks `has_saved_profile` on the frame thread, so
    /// it must never run nmcli there: `NetworkManager` can take seconds to
    /// answer mid-scan, and the picker has just started one. It answers from
    /// the inventory the workers keep, and each worker that shows or changes
    /// what Enter acts on — the scan, the join, the forget — refreshes it.
    /// Needles are assembled at runtime; each haystack is one function body.
    #[test]
    fn the_saved_profile_check_never_runs_nmcli_on_the_frame_thread() {
        const SOURCE: &str = include_str!("connectivity.rs");
        let body = |start: &str, end: &str| -> &'static str {
            SOURCE
                .split_once(&format!("fn {start}("))
                .unwrap_or_else(|| panic!("{start} not found"))
                .1
                .split_once(end)
                .unwrap_or_else(|| panic!("{start} is no longer followed by {end}"))
                .0
        };
        let lookup = body("has_saved_profile", "static SAVED_WIFI_PROFILES");
        for needle in [
            format!("{}(", "run"),
            format!("{}(", "connectivity_output"),
            format!("{:?}", "nmcli"),
        ] {
            assert!(
                !lookup.contains(&needle),
                "has_saved_profile runs a command on the frame thread ({needle})"
            );
        }
        let refresh = format!("{}()", "refresh_saved_profiles");
        for (starter, next) in [
            ("start_scan", "fn start_connect"),
            ("start_connect", "fn connect_args"),
            ("start_forget_profile", "fn start_scan"),
        ] {
            let (_, worker) = body(starter, next)
                .split_once("BackgroundJob::spawn")
                .unwrap_or_else(|| panic!("{starter} has no worker"));
            assert!(
                worker.contains(&refresh),
                "{starter}'s worker leaves the saved-profile inventory stale"
            );
        }
    }

    #[test]
    fn the_saved_profile_inventory_matches_names_exactly() {
        let output = "Home:x\nHome 5G\nWired connection 1\nnet\\:work\n\n";
        let names = parse_profile_names(output);
        assert_eq!(names, ["Home", "Home 5G", "Wired connection 1", "net:work"]);

        let inventory = SavedProfileNames::new();
        assert!(!inventory.contains("Home"), "empty until a worker reads it");
        inventory.replace(names);
        assert!(inventory.contains("Home"));
        assert!(inventory.contains("net:work"));
        // A prefix is another network's profile.
        assert!(!inventory.contains("Hom"));
        assert!(!inventory.contains("Home 5"));
        inventory.replace(Vec::new());
        assert!(!inventory.contains("Home"), "a forget is seen at once");

        // A name longer than any SSID can never be asked about, so it is not
        // kept.
        let long = "x".repeat(MAX_WIFI_SSID_BYTES + 1);
        assert!(parse_profile_names(&long).is_empty());
    }

    /// argv is world-readable (`/proc/<pid>/cmdline`, `ps`) for as long as
    /// nmcli is associating, so the passphrase must never be in it. A shell
    /// script stands in for nmcli: it fails if the secret reaches its
    /// arguments, and succeeds only if the secret arrives as its stdin line.
    #[test]
    fn the_passphrase_reaches_nmcli_on_stdin_and_never_in_argv() {
        const FAKE_NMCLI: &str = r#"
            for arg in "$@"; do
                [ "$arg" = hunter22 ] && { echo "Error: the passphrase is in argv" >&2; exit 3; }
            done
            [ "$1" = --ask ] || { echo "Error: nmcli was not asked to prompt" >&2; exit 4; }
            IFS= read -r line || { echo "Error: no passphrase on stdin" >&2; exit 5; }
            [ "$line" = hunter22 ] || { echo "Error: stdin carried something else" >&2; exit 6; }
            if IFS= read -r extra; then echo "Error: more than one line" >&2; exit 7; fi
            exit 0
        "#;
        let fake = ["sh", "-c", FAKE_NMCLI, "nmcli"];

        assert_eq!(
            join_network(&fake, "Home", &ConnectPlan::WithPassphrase, "hunter22"),
            Ok(())
        );
        // The same script catches what the join used to run.
        let mut leaked = fake[1..].to_vec();
        leaked.extend(["device", "wifi", "connect", "Home", "password", "hunter22"]);
        let output = connectivity_output(
            "sh",
            &leaked,
            CONNECTIVITY_ACTION_TIMEOUT,
            MAX_CONNECTIVITY_OUTPUT_BYTES,
        )
        .expect("the fake nmcli runs");
        assert!(
            !output.status.success(),
            "the stand-in detects an argv leak"
        );

        for plan in [
            ConnectPlan::UseSaved,
            ConnectPlan::Open,
            ConnectPlan::NeedsPassphrase,
            ConnectPlan::WithPassphrase,
        ] {
            let args = connect_args("Home", &plan);
            assert!(
                !args.contains(&"password"),
                "{plan:?} hands nmcli a password argument"
            );
            assert_eq!(args.last(), Some(&"Home"), "{plan:?} names the network");
        }
    }

    #[test]
    fn wifi_password_echo_never_reaches_the_picker_error() {
        let fake = [
            "sh",
            "-c",
            r#"IFS= read -r line; echo "Error: rejected $line" >&2; exit 4"#,
            "nmcli",
        ];
        let result = join_network(&fake, "Cafe", &ConnectPlan::WithPassphrase, "fixture-value");
        assert!(!result.unwrap_err().contains("fixture-value"));
    }

    /// nmcli reads the passphrase through readline, where a control character
    /// is an editing key: a newline would end the answer early and feed the
    /// rest to whatever nmcli asks next. Such input is refused with a reason,
    /// before anything runs.
    #[test]
    fn a_passphrase_readline_would_rewrite_is_refused() {
        assert_eq!(check_passphrase("correct horse"), Ok(()));
        assert!(check_passphrase("").is_err());
        assert!(check_passphrase("line\nbreak").is_err());
        assert!(check_passphrase("tab\there").is_err());
        assert!(check_passphrase(&"x".repeat(MAX_WIFI_PASSPHRASE_BYTES + 1)).is_err());
        // Nothing is run for a refused passphrase: `false` would fail the join
        // with nmcli's reason rather than this one.
        assert_eq!(
            join_network(&["false"], "Home", &ConnectPlan::WithPassphrase, "a\nb"),
            Err("the passphrase contains a control character".to_string())
        );
    }

    #[test]
    fn the_saved_profile_uuid_matches_the_profile_name_exactly() {
        let output = "ENGINEAI 1:6f3d2c10-0000-0000-0000-000000000001\n\
                      Wired connection 1:6f3d2c10-0000-0000-0000-000000000002\n";
        assert_eq!(
            profile_uuid_for(output, "ENGINEAI 1").as_deref(),
            Some("6f3d2c10-0000-0000-0000-000000000001")
        );
        // A prefix is not the network: deleting by a looser match could
        // remove another network's profile.
        assert_eq!(profile_uuid_for(output, "ENGINEAI"), None);
        assert_eq!(profile_uuid_for("", "ENGINEAI 1"), None);
        // A profile named with a colon arrives escaped, exactly as the
        // active-connection parse sees it.
        assert_eq!(
            profile_uuid_for(r"net\:work:uuid-3", "net:work").as_deref(),
            Some("uuid-3")
        );
        // Duplicate names exist; the first is the deterministic answer.
        assert_eq!(
            profile_uuid_for("Home:uuid-a\nHome:uuid-b", "Home").as_deref(),
            Some("uuid-a")
        );
    }

    /// The profile delete must never run on the frame thread: `nmcli
    /// connection delete` waits on `NetworkManager` behind the same possibly
    /// wedged bus the scan starters exist to avoid — and so does the profile
    /// lookup ahead of it. Same construction as the scan-starter pin: the
    /// needles are assembled at runtime and the haystack is one function's
    /// body, so this test cannot match its own source.
    #[test]
    fn the_forget_starter_runs_lookup_and_delete_inside_the_worker() {
        const SOURCE: &str = include_str!("connectivity.rs");
        let body = SOURCE
            .split_once("fn start_forget_profile")
            .expect("start_forget_profile not found")
            .1
            .split_once("fn start_scan")
            .expect("start_forget_profile is no longer followed by the scan starter")
            .0;
        let (gate, worker) = body
            .split_once("BackgroundJob::spawn")
            .expect("start_forget_profile has no worker spawn");
        for needle in [
            format!("{}(", "saved_profile_uuid"),
            format!("{:?}", "delete"),
            format!("{}(", "connectivity_output"),
        ] {
            assert!(
                !gate.contains(&needle),
                "start_forget_profile's frame-thread half runs {needle}"
            );
            assert!(
                worker.contains(&needle),
                "start_forget_profile's worker never runs {needle}"
            );
        }
    }

    /// A finished forget is adopted by the connectivity poll — the tick that
    /// already adopts the state reads — so the delete needs no poll site of
    /// its own. Success re-reads the radios: deleting the live profile drops
    /// the link, and the control-center row must land on that truth.
    #[test]
    fn the_connectivity_poll_adopts_a_finished_forget() {
        const SOURCE: &str = include_str!("connectivity.rs");
        let body = SOURCE
            .split_once(&format!("fn {}(", "poll_connectivity_job"))
            .expect("poll_connectivity_job not found")
            .1
            .split_once(&format!("fn {}(", "connectivity_json"))
            .expect("poll_connectivity_job is no longer followed by connectivity_json")
            .0;
        let adopt = format!(
            "{}(&mut self.features.wifi_forget)",
            "take_finished_wifi_forget"
        );
        let reread = format!("self.{}()", "refresh_connectivity");
        let adopt_at = body.find(&adopt).expect("the poll adopts the forget");
        let reread_at = body
            .find(&reread)
            .expect("a successful forget re-reads the radios");
        assert!(
            adopt_at < reread_at,
            "the forget is adopted ahead of the re-read its success kicks off"
        );
        assert!(
            body.contains(&format!("self.features.system_ui.{}(", "set_wifi_message")),
            "the forget's outcome no longer reaches the picker's status line"
        );
    }

    #[test]
    fn a_refused_forget_thread_never_holds_the_slot_shut() {
        // The `d` key coalesces on the forget slot; a handle the OS refused
        // a thread for publishes nothing, ever, so it must read as "no work
        // in flight" and be dropped on the next poll — the same recovery the
        // state-read slot gets.
        let mut slot = Some(BackgroundJob::<Result<String, String>>::refused());
        assert!(!job_in_flight(slot.as_ref()));
        assert_eq!(take_finished_wifi_forget(&mut slot), None);
        assert!(
            !job_in_flight(slot.as_ref()),
            "the dead handle was dropped, so the guard recovers"
        );
    }

    #[test]
    fn the_optimistic_network_state_writes_only_what_the_flip_decides() {
        let wireless = NetworkState {
            wifi_enabled: true,
            connection: Some("ENGINEAI 1".to_string()),
            kind: LinkKind::Wireless,
            signal: Some(72),
        };
        // Going off drops the link fields: the old SSID beside "[ off ]"
        // would claim a connection that is already gone.
        let off = optimistic_network_state(&wireless, false);
        assert_eq!(
            off,
            NetworkState {
                wifi_enabled: false,
                connection: None,
                kind: LinkKind::None,
                signal: None,
            }
        );
        // Going on changes the switch and nothing else; the re-read owns the
        // rest.
        let on = optimistic_network_state(&off, true);
        assert_eq!(
            on,
            NetworkState {
                wifi_enabled: true,
                ..off
            }
        );

        // A wired link does not go down with the wireless radio, so its row
        // keeps the connection it still has.
        let wired = NetworkState {
            wifi_enabled: true,
            connection: Some("Wired connection 1".to_string()),
            kind: LinkKind::Wired,
            signal: None,
        };
        let off = optimistic_network_state(&wired, false);
        assert_eq!(
            off,
            NetworkState {
                wifi_enabled: false,
                ..wired.clone()
            }
        );
        // ...so the drawn row does not change at all: a cable does not care
        // about the wireless switch.
        assert_eq!(network_row(&off), network_row(&wired));
    }

    #[test]
    fn picker_rows_carry_signal_lock_and_in_use_markers() {
        let mut connected = network("ENGINEAI", 72, "WPA2");
        connected.in_use = true;
        let row = picker_row(&connected);
        assert!(row.contains("ENGINEAI"));
        assert!(row.contains("72%"));
        assert!(row.contains('\u{f023}'), "secured networks show a lock");
        assert!(row.contains('\u{f00c}'), "the network in use is marked");

        let open = picker_row(&network("FreeWifi", 30, ""));
        assert!(!open.contains('\u{f023}'));
        assert!(!open.contains('\u{f00c}'));
    }

    #[test]
    fn signal_icons_distinguish_weak_from_strong() {
        assert_eq!(signal_icon(10), signal_icon(49));
        assert_eq!(signal_icon(50), signal_icon(90));
        assert_ne!(signal_icon(49), signal_icon(50));
    }

    #[test]
    fn every_glyph_stays_in_the_widely_available_range() {
        // FontAwesome-5-era f6xx codepoints are absent from common Nerd Font
        // builds and render as a hollow box; the shell sticks to FA4.
        let rows = [
            picker_row(&network("Net", 80, "WPA2")),
            picker_row(&network("Open", 20, "")),
            network_row(&NetworkState {
                wifi_enabled: false,
                connection: Some("Wired".into()),
                kind: LinkKind::Wired,
                signal: None,
            }),
            network_row(&NetworkState::default()),
            bluetooth_row(&BluetoothState {
                present: true,
                powered: true,
            }),
        ];
        for row in rows {
            for ch in row
                .chars()
                .filter(|ch| ('\u{f000}'..'\u{f900}').contains(ch))
            {
                assert!(
                    (ch as u32) < 0xf600,
                    "{ch:?} (U+{:04X}) is outside the FontAwesome-4 range",
                    ch as u32
                );
            }
        }
    }

    fn device(name: &str, connected: bool, paired: bool) -> BluetoothDevice {
        BluetoothDevice {
            address: "AA:BB:CC:DD:EE:FF".to_string(),
            name: name.to_string(),
            connected,
            paired,
            rssi: None,
            battery: None,
        }
    }

    #[test]
    fn device_lists_keep_names_containing_spaces() {
        let output =
            "Device AA:BB:CC:DD:EE:FF Ada's WH-1000XM4\nDevice 11:22:33:44:55:66 Magic Keyboard\n";
        let devices = parse_devices(output);

        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].address, "AA:BB:CC:DD:EE:FF");
        assert_eq!(devices[0].name, "Ada's WH-1000XM4");
        assert_eq!(devices[1].name, "Magic Keyboard");
    }

    #[test]
    fn a_nameless_device_falls_back_to_its_address() {
        let devices = parse_devices("Device AA:BB:CC:DD:EE:FF\n");
        assert_eq!(devices[0].name, "AA:BB:CC:DD:EE:FF");
    }

    #[test]
    fn non_device_chatter_is_ignored() {
        // bluetoothctl prints banners and prompts around the list.
        let output = "Agent registered\nDevice AA:BB:CC:DD:EE:FF Speaker\n[bluetooth]# \n";
        assert_eq!(parse_devices(output).len(), 1);
        assert!(parse_devices("").is_empty());
    }

    #[test]
    fn device_list_bounds_the_follow_up_info_fanout() {
        let output = (0..=MAX_BLUETOOTH_DEVICES)
            .map(|index| {
                format!(
                    "Device 00:00:00:00:{:02X}:{:02X} Device {index}\n",
                    index / 256,
                    index % 256
                )
            })
            .collect::<String>();
        assert_eq!(parse_devices(&output).len(), MAX_BLUETOOTH_DEVICES);

        let chatter = "not a device\n".repeat(MAX_BLUETOOTH_DEVICE_LINES);
        let after_budget = format!("{chatter}Device AA:BB:CC:DD:EE:FF Too Late\n");
        assert!(parse_devices(&after_budget).is_empty());
    }

    #[test]
    fn device_list_validates_deduplicates_and_bounds_names() {
        let long_name = "x".repeat(MAX_BLUETOOTH_DEVICE_NAME_CHARS + 20);
        let output = format!(
            "Device AA:BB:CC:DD:EE:FF {long_name}\n\
             Device aa:bb:cc:dd:ee:ff duplicate\n\
             Device not-an-address invalid\n"
        );
        let devices = parse_devices(&output);
        assert_eq!(devices.len(), 1);
        assert_eq!(
            devices[0].name.chars().count(),
            MAX_BLUETOOTH_DEVICE_NAME_CHARS
        );
    }

    #[test]
    fn device_info_reports_connection_and_pairing() {
        let output =
            "Device AA:BB:CC:DD:EE:FF (public)\n\tName: Speaker\n\tPaired: yes\n\tConnected: yes\n";
        assert_eq!(parse_device_info(output), (true, true));

        let idle = "\tPaired: yes\n\tConnected: no\n";
        assert_eq!(parse_device_info(idle), (false, true));
        assert_eq!(parse_device_info(""), (false, false));
    }

    #[test]
    fn bonded_counts_as_paired() {
        // Newer bluetoothctl reports Bonded rather than Paired.
        assert_eq!(parse_device_info("\tBonded: yes\n"), (false, true));
    }

    #[test]
    fn the_list_puts_connected_devices_first() {
        let mut devices = vec![
            device("Zeta", false, false),
            device("Alpha", false, true),
            device("Beta", true, true),
        ];
        sort_devices(&mut devices);
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Beta", "Alpha", "Zeta"]);
    }

    #[test]
    fn among_equals_the_loudest_device_is_the_one_in_your_hand() {
        // A discovery scan in a populated room returns mostly nameless
        // beacons, so the tie-break that matters is proximity, not the MAC
        // address masquerading as a name.
        let heard = |name: &str, rssi: i16| BluetoothDevice {
            rssi: Some(rssi),
            ..device(name, false, false)
        };
        let mut devices = vec![
            heard("AA-BB-CC-00-00-01", -90),
            heard("AA-BB-CC-00-00-02", -41),
            heard("AA-BB-CC-00-00-03", -67),
        ];
        sort_devices(&mut devices);
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "AA-BB-CC-00-00-02",
                "AA-BB-CC-00-00-03",
                "AA-BB-CC-00-00-01"
            ]
        );

        // State still wins over signal: a connected device stays on top even
        // when something unpaired is shouting next to it.
        let mut mixed = vec![heard("Loud beacon", -30), device("Speaker", true, true)];
        sort_devices(&mut mixed);
        assert_eq!(mixed[0].name, "Speaker");

        // The row shows the reading where a bond state would otherwise be,
        // so a scan's worth of nameless devices is at least orderable by eye.
        assert!(device_row(&heard("Beacon", -41)).contains("-41 dBm"));
        assert!(device_row(&device("Speaker", true, true)).contains("connected"));
        assert!(!device_row(&device("Keyboard", false, false)).contains("dBm"));

        // Devices nobody heard sort after the ones that were, and keep the
        // old alphabetical order among themselves.
        let mut silent = vec![
            device("Zeta", false, false),
            heard("Quiet", -95),
            device("Alpha", false, false),
        ];
        sort_devices(&mut silent);
        let names: Vec<&str> = silent.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Quiet", "Alpha", "Zeta"]);
    }

    #[test]
    fn the_helper_device_list_parses_into_rows_without_a_follow_up_sweep() {
        let devices = parse_bridge_devices(
            r#"[
              {"address":"5c:fb:7c:1a:2b:3c","name":"WH-1000XM4",
               "paired":true,"connected":true,"rssi":-52},
              {"address":"7C:10:C9:AA:BB:CC","name":"  ","paired":false,
               "connected":false,"rssi":null}
            ]"#,
        );
        assert_eq!(devices.len(), 2);
        // Addresses are upper-cased so they match every other wire form.
        assert_eq!(devices[0].address, "5C:FB:7C:1A:2B:3C");
        assert_eq!(devices[0].name, "WH-1000XM4");
        // Paired/Connected arrive with the list; no `bluetoothctl info` run.
        assert!(devices[0].paired);
        assert!(devices[0].connected);
        assert_eq!(devices[0].rssi, Some(-52));
        // A blank name is not a row the user can read: fall back to the
        // address, which is at least the handle they have.
        assert_eq!(devices[1].name, "7C:10:C9:AA:BB:CC");
        assert_eq!(devices[1].rssi, None);
    }

    #[test]
    fn the_battery_reading_is_tolerated_in_both_wire_directions() {
        // The field is append-only: a new bridge feeding an old jwm is read
        // by this same unknown-field-ignoring parse, and an old bridge — no
        // `battery` key at all — yields `None`, never a parse failure.
        let devices = parse_bridge_devices(
            r#"[
              {"address":"5C:FB:7C:1A:2B:3C","name":"Headphones",
               "connected":true,"battery":85},
              {"address":"7C:10:C9:AA:BB:CC","name":"Keyboard","battery":0},
              {"address":"11:22:33:44:55:66","name":"Old bridge"},
              {"address":"AA:BB:CC:DD:EE:FF","name":"Null","battery":null}
            ]"#,
        );
        assert_eq!(devices.len(), 4);
        // The parse sorts the list (connected first), so read by name.
        let battery_of = |name: &str| {
            devices
                .iter()
                .find(|device| device.name == name)
                .and_then(|device| device.battery)
        };
        assert_eq!(battery_of("Headphones"), Some(85));
        // Empty is an honest reading, not a missing one.
        assert_eq!(battery_of("Keyboard"), Some(0));
        assert_eq!(battery_of("Old bridge"), None);
        assert_eq!(battery_of("Null"), None);

        // Out-of-range is dropped, not saturated — a wrong number would
        // mislead where an absent one only omits (the RSSI precedent).
        for junk in [r#""battery":101"#, r#""battery":255"#, r#""battery":-1"#] {
            let devices = parse_bridge_devices(&format!(
                r#"[{{"address":"5C:FB:7C:1A:2B:3C","connected":true,{junk}}}]"#
            ));
            assert_eq!(devices[0].battery, None, "{junk}");
        }
        // So is a percentage that arrived as the wrong JSON type.
        let devices = parse_bridge_devices(r#"[{"address":"5C:FB:7C:1A:2B:3C","battery":"85"}]"#);
        assert_eq!(devices[0].battery, None);
        // And the boundary readings survive.
        let devices = parse_bridge_devices(r#"[{"address":"5C:FB:7C:1A:2B:3C","battery":100}]"#);
        assert_eq!(devices[0].battery, Some(100));
    }

    #[test]
    fn a_device_name_can_never_add_a_line_to_the_picker() {
        // Rows are joined with newlines and split back into lines, while the
        // selection pill and the pointer hit-map count *items* — so one
        // embedded newline in a name chosen by a stranger in radio range
        // draws an extra line and shifts every row below it off its own
        // highlight, making Enter act on a device other than the one that
        // looks selected.
        let hostile = "Speaker\n\u{f293}   Office Speaker\u{1b}[2J";
        let devices = parse_bridge_devices(&format!(
            r#"[{{"address":"5C:FB:7C:1A:2B:3C","name":{}}}]"#,
            serde_json::Value::from(hostile)
        ));
        assert_eq!(devices.len(), 1);
        assert!(
            !devices[0].name.chars().any(char::is_control),
            "{:?}",
            devices[0].name
        );
        assert!(!device_row(&devices[0]).contains('\n'));

        // The text path gets the same treatment: `lines()` already stops a
        // newline, but nothing stopped the rest.
        let devices = parse_devices("Device 5C:FB:7C:1A:2B:3C Speaker\u{1b}[2Jx\n");
        assert!(!devices[0].name.chars().any(char::is_control));
        let devices = parse_scan_output("[NEW] Device 5C:FB:7C:1A:2B:3C Speaker\u{7}beep\n");
        assert!(!devices[0].name.chars().any(char::is_control));

        // A name that was *only* control characters is not a row the user
        // can read; it falls back to the address like an empty one.
        let devices = parse_bridge_devices(r#"[{"address":"5C:FB:7C:1A:2B:3C","name":""}]"#);
        assert_eq!(devices[0].name, "5C:FB:7C:1A:2B:3C");
    }

    #[test]
    fn the_device_cap_keeps_what_the_user_can_act_on() {
        // The cap exists for a crowded room, which is exactly the room where
        // truncating in wire order — object-path order, i.e. MAC order —
        // would drop a connected headset at `F0:…` behind sixty-four
        // nameless beacons.
        let mut entries: Vec<String> = (0..(MAX_BLUETOOTH_DEVICES + 20))
            .map(|index| {
                format!(
                    r#"{{"address":"00:BB:CC:{:02X}:{:02X}:{:02X}","rssi":-90}}"#,
                    index / 256,
                    index % 256,
                    index % 7
                )
            })
            .collect();
        entries.push(
            r#"{"address":"F0:FF:FF:FF:FF:FF","name":"WH-1000XM4","paired":true,"connected":true}"#
                .to_string(),
        );
        let devices = parse_bridge_devices(&format!("[{}]", entries.join(",")));
        assert_eq!(devices.len(), MAX_BLUETOOTH_DEVICES);
        assert_eq!(
            devices[0].name, "WH-1000XM4",
            "the connected device survives the cap and leads the list"
        );
    }

    #[test]
    fn helper_output_is_validated_the_way_bluetoothctl_output_is() {
        // Not JSON, not an array, and an empty payload: all empty lists, not
        // panics — the helper is a child process like any other.
        assert!(parse_bridge_devices("bluetoothd crashed").is_empty());
        assert!(parse_bridge_devices("{}").is_empty());
        assert!(parse_bridge_devices("").is_empty());

        // Entries that could not name a device are dropped rather than
        // reaching the panel or, worse, a command argument.
        let devices = parse_bridge_devices(
            r#"[{"name":"no address"},
                {"address":"not-an-address","name":"junk"},
                {"address":"5C:FB:7C:1A:2B:3C","name":"Real"},
                {"address":"5c:fb:7c:1a:2b:3c","name":"Duplicate"}]"#,
        );
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "Real");

        // The device and name caps hold against a hostile helper payload.
        let long = "x".repeat(MAX_BLUETOOTH_DEVICE_NAME_CHARS * 4);
        let flood: Vec<String> = (0..(MAX_BLUETOOTH_DEVICES + 40))
            .map(|index| {
                format!(
                    r#"{{"address":"AA:BB:CC:{:02X}:{:02X}:{:02X}","name":"{long}"}}"#,
                    index / 256,
                    index % 256,
                    index % 11
                )
            })
            .collect();
        let devices = parse_bridge_devices(&format!("[{}]", flood.join(",")));
        assert_eq!(devices.len(), MAX_BLUETOOTH_DEVICES);
        assert!(
            devices
                .iter()
                .all(|d| d.name.chars().count() <= MAX_BLUETOOTH_DEVICE_NAME_CHARS)
        );

        // An out-of-range RSSI is dropped rather than saturated: a wrong
        // number would reorder the list.
        let devices = parse_bridge_devices(r#"[{"address":"5C:FB:7C:1A:2B:3C","rssi":-99999}]"#);
        assert_eq!(devices[0].rssi, None);
    }

    #[test]
    fn activating_a_device_toggles_its_connection() {
        assert_eq!(device_action(&device("Speaker", false, true)), "connect");
        assert_eq!(device_action(&device("Speaker", true, true)), "disconnect");
        // Never bonded: pairing must come before connecting is meaningful.
        assert_eq!(device_action(&device("Keyboard", false, false)), "pair");
    }

    #[test]
    fn scan_output_collects_new_devices_and_name_changes() {
        // Real `bluetoothctl --timeout 15 scan on` output: [NEW] on first
        // sighting, then property churn as advertisements arrive.
        let output = "[NEW] Device 5C:FB:7C:1A:2B:3C WH-1000XM4\n\
                      [CHG] Device 5C:FB:7C:1A:2B:3C RSSI: -61\n\
                      [CHG] Device 5C:FB:7C:1A:2B:3C TxPower: 4\n\
                      [NEW] Device 7C:10:C9:AA:BB:CC\n\
                      [CHG] Device 7C:10:C9:AA:BB:CC Name: MX Master 3S\n\
                      [CHG] Device 7C:10:C9:AA:BB:CC Alias: MX Master 3S\n\
                      [NEW] Device not-an-address junk\n\
                      [DEL] Device 5C:FB:7C:1A:2B:3C WH-1000XM4\n";
        let devices = parse_scan_output(output);

        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "WH-1000XM4");
        assert!(!devices[0].paired);
        assert!(!devices[0].connected);
        // Heard unnamed, named by a later Name: change.
        assert_eq!(devices[1].name, "MX Master 3S");
    }

    #[test]
    fn scan_output_deduplicates_and_bounds_the_catch() {
        let repeated = "[NEW] Device 5C:FB:7C:1A:2B:3C Speaker\n\
                        [CHG] Device 5C:fb:7c:1a:2b:3c Name: Speaker\n";
        assert_eq!(parse_scan_output(repeated).len(), 1);
        assert!(parse_scan_output("").is_empty());
        assert!(parse_scan_output("[bluetooth]# scan on\n").is_empty());

        let crowd = (0..MAX_BLUETOOTH_DEVICES + 20)
            .map(|index| {
                format!(
                    "[NEW] Device 00:00:00:{:02X}:{:02X}:{:02X} D{index}\n",
                    index / 65536,
                    (index / 256) % 256,
                    index % 256
                )
            })
            .collect::<String>();
        assert_eq!(parse_scan_output(&crowd).len(), MAX_BLUETOOTH_DEVICES);
    }

    #[test]
    fn discovered_devices_merge_under_the_remembered_list() {
        let mut remembered = vec![BluetoothDevice {
            address: "5C:FB:7C:1A:2B:3C".to_string(),
            name: "Speaker".to_string(),
            connected: false,
            paired: true,
            rssi: None,
            battery: None,
        }];
        let discovered = parse_scan_output(
            "[NEW] Device 5c:fb:7c:1a:2b:3c Speaker\n[NEW] Device 7C:10:C9:AA:BB:CC Keyboard\n",
        );
        merge_discovered(&mut remembered, discovered);

        assert_eq!(remembered.len(), 2);
        // The remembered entry wins: its live flags survive the merge.
        assert!(remembered[0].paired);
        assert_eq!(remembered[1].name, "Keyboard");
        assert!(!remembered[1].paired);
    }

    #[test]
    fn device_rows_mark_the_connected_one() {
        let row = device_row(&device("Speaker", true, true));
        assert!(row.contains("Speaker"));
        assert!(row.contains("connected"));
        assert!(row.contains('\u{f00c}'));
        assert!(!device_row(&device("Speaker", false, true)).contains('\u{f00c}'));
        assert!(device_row(&device("Speaker", false, true)).contains("paired"));
    }

    #[test]
    fn only_a_connected_row_carries_the_charge_reading() {
        let charged = BluetoothDevice {
            battery: Some(85),
            ..device("Speaker", true, true)
        };
        assert_eq!(
            device_row(&charged),
            format!("\u{f293} \u{f00c} {:<34} connected · 85%", "Speaker")
        );
        // Full and empty are printed like any other reading.
        let full = BluetoothDevice {
            battery: Some(100),
            ..device("Speaker", true, true)
        };
        assert!(device_row(&full).ends_with("connected · 100%"));
        let empty = BluetoothDevice {
            battery: Some(0),
            ..device("Speaker", true, true)
        };
        assert!(device_row(&empty).ends_with("connected · 0%"));

        // No reading, no fragment: a connected row without one is exactly the
        // row it was before the field existed.
        assert_eq!(
            device_row(&device("Speaker", true, true)),
            format!("\u{f293} \u{f00c} {:<34} connected", "Speaker")
        );

        // A percentage remembered from the last connection is stale noise on
        // any other row, so the fragment is connected-only — the paired and
        // the heard-just-now rows print their own trailing column as before.
        let idle = BluetoothDevice {
            battery: Some(85),
            ..device("Speaker", false, true)
        };
        let row = device_row(&idle);
        assert!(row.ends_with("paired"), "{row}");
        assert!(!row.contains('%'), "{row}");
        let beacon = BluetoothDevice {
            battery: Some(85),
            rssi: Some(-41),
            ..device("Beacon", false, false)
        };
        let row = device_row(&beacon);
        assert!(row.ends_with("-41 dBm"), "{row}");
        assert!(!row.contains('%'), "{row}");
    }

    #[test]
    fn bluetoothctl_failures_are_condensed() {
        let output = "Attempting to connect to AA:BB\nFailed to connect: org.bluez.Error.Failed br-connection-profile-unavailable\n";
        let message = summarize_bluetoothctl_error(output);
        assert!(message.starts_with("Failed to connect"));
        assert!(message.chars().count() <= 72);
        assert_eq!(
            summarize_bluetoothctl_error("Attempting to connect\n"),
            "the device did not respond"
        );
    }

    #[test]
    fn enter_on_a_working_radio_opens_the_picker_and_never_switches_it_off() {
        // The regression this guards: Enter used to toggle, so selecting the
        // row on a connected machine dropped the network.
        assert_eq!(
            plan_network_row(true, true, false),
            NetworkRowAction::OpenPicker
        );
        for radio_on in [true, false] {
            let action = plan_network_row(radio_on, true, false);
            assert_ne!(action, NetworkRowAction::SetRadio(false));
        }
    }

    #[test]
    fn the_bluetooth_row_mirrors_the_network_row() {
        // Enter opens the list, never powers a working controller down.
        assert_eq!(
            plan_bluetooth_row(true, true, false),
            BluetoothRowAction::OpenPicker
        );
        assert_eq!(
            plan_bluetooth_row(false, true, false),
            BluetoothRowAction::PowerOn
        );
        assert_eq!(
            plan_bluetooth_row(true, false, true),
            BluetoothRowAction::SetPower(false)
        );
        assert_eq!(
            plan_bluetooth_row(true, false, false),
            BluetoothRowAction::Nothing
        );
    }

    #[test]
    fn enter_switches_a_disabled_radio_on() {
        // With the radio off there is nothing to pick, so Enter enables it.
        assert_eq!(
            plan_network_row(false, true, false),
            NetworkRowAction::EnableRadio
        );
    }

    #[test]
    fn switching_the_radio_off_takes_an_explicit_left_or_right() {
        assert_eq!(
            plan_network_row(true, false, true),
            NetworkRowAction::SetRadio(false)
        );
        assert_eq!(
            plan_network_row(false, false, true),
            NetworkRowAction::SetRadio(true)
        );
    }

    #[test]
    fn other_keys_leave_the_radio_alone() {
        assert_eq!(
            plan_network_row(true, false, false),
            NetworkRowAction::Nothing
        );
    }

    #[test]
    fn a_saved_network_joins_without_asking_for_a_passphrase() {
        let secured = network("ENGINEAI", 72, "WPA2");
        assert_eq!(plan_connect(&secured, true, None), ConnectPlan::UseSaved);
    }

    #[test]
    fn an_unknown_secured_network_must_prompt_first() {
        let secured = network("Neighbour", 60, "WPA2");
        assert_eq!(
            plan_connect(&secured, false, None),
            ConnectPlan::NeedsPassphrase
        );
        assert_eq!(
            plan_connect(&secured, false, Some("hunter2")),
            ConnectPlan::WithPassphrase
        );
        // An empty prompt is not an answer; keep asking.
        assert_eq!(
            plan_connect(&secured, false, Some("")),
            ConnectPlan::NeedsPassphrase
        );
    }

    #[test]
    fn an_open_network_joins_directly() {
        assert_eq!(
            plan_connect(&network("FreeWifi", 40, ""), false, None),
            ConnectPlan::Open
        );
    }

    #[test]
    fn nmcli_errors_are_condensed_to_one_line() {
        let stderr = "Error: Connection activation failed: (7) Secrets were required, but not provided.\nmore noise\n";
        let message = summarize_nmcli_error(stderr);
        assert!(message.starts_with("Connection activation failed"));
        assert!(!message.contains('\n'));
        assert!(message.chars().count() <= 72);

        assert_eq!(summarize_nmcli_error(""), "connection failed");

        // `--ask` registers a polkit agent; where that fails, nmcli warns
        // first. The reason the join failed is still the line shown.
        let stderr = "Warning: polkit agent initialization failed: no session\n\
                      Error: Connection activation failed: (7) Secrets were required.\n";
        assert!(summarize_nmcli_error(stderr).starts_with("Connection activation failed"));
        // With no Error line at all, the first line is still better than none.
        assert_eq!(
            summarize_nmcli_error("Warning: something odd\n"),
            "Warning: something odd"
        );
    }

    #[test]
    fn connectivity_helpers_bound_stderr_and_wait_time() {
        let error = connectivity_output(
            "sh",
            &["-c", "printf 123456789 >&2"],
            Duration::from_secs(1),
            8,
        )
        .expect_err("oversized stderr must be rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

        let started = std::time::Instant::now();
        let error = connectivity_output(
            "sh",
            &["-c", "exec sleep 10"],
            Duration::from_millis(25),
            64,
        )
        .expect_err("sleeping helper must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_background_job_hands_its_result_back_once() {
        let job = BackgroundJob::spawn(|| 42_u32);
        let mut value = None;
        for _ in 0..200 {
            if let Some(result) = job.take() {
                value = Some(result);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(value, Some(42));
        // Taken once: a second poll must not repeat the work's result.
        assert_eq!(job.take(), None);
    }

    #[test]
    fn a_notified_background_job_publishes_before_waking() {
        let notifier = crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let job = BackgroundJob::spawn(move || {
            wait.recv().unwrap();
            73_u32
        })
        .with_notifier(Some(notifier.clone()));

        release.send(()).unwrap();
        let mut woke = false;
        for _ in 0..200 {
            if notifier.drain().unwrap() > 0 {
                woke = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(woke, "job completion did not signal its owning handler");
        assert_eq!(
            job.take(),
            Some(73),
            "a wake must never precede result publication"
        );
    }

    #[test]
    fn a_job_the_os_refused_a_thread_is_never_in_flight() {
        // A real job holds its guard shut while it runs, which is the whole
        // point of the coalescing: a second `s` must not start a second
        // `Adapter1.StartDiscovery` session over the first.
        let (release, wait) = std::sync::mpsc::channel();
        let running: BackgroundJob<()> = BackgroundJob::spawn(move || {
            wait.recv().unwrap();
        });
        assert!(running.started());
        assert!(job_in_flight(Some(&running)));

        // A handle the OS refused a thread for publishes nothing, ever. It
        // must read as "no work in flight" or the guard it sits behind stays
        // shut for the rest of the session — the picker's `s`/`r` keys, the
        // periodic connectivity read and the post-action re-reads all key on
        // exactly that.
        let refused: BackgroundJob<()> = BackgroundJob::refused();
        assert!(!refused.started());
        assert!(refused.take().is_none());
        assert!(!job_in_flight(Some(&refused)));

        // And an empty slot is not work either.
        assert!(!job_in_flight(None::<&BackgroundJob<()>>));
        release.send(()).unwrap();
    }

    #[test]
    fn unnotified_jobs_keep_the_idle_poll_fallback() {
        let (release, wait) = std::sync::mpsc::channel();
        let job = BackgroundJob::spawn(move || {
            wait.recv().unwrap();
        });
        assert!(!job.readiness_is_covered());

        let notifier = crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap();
        let job = job.with_notifier(Some(notifier));
        assert!(job.readiness_is_covered());
        release.send(()).unwrap();
    }

    #[test]
    fn the_bluetooth_row_reflects_power() {
        assert!(
            bluetooth_row(&BluetoothState {
                present: true,
                powered: true
            })
            .contains("[ on ]")
        );
        assert!(bluetooth_row(&BluetoothState::default()).contains("[ off ]"));
    }
}
