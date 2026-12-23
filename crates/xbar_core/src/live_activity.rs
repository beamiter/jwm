//! Unified Desktop Dynamic Island live-activity synthesis.
//!
//! Collects high-signal ambient desktop states (screen/audio recording, active
//! remote control, Agent sessions awaiting attention or running, Eva voice
//! activity, active media playback, and focus modes) into a single
//! priority-ordered, toolkit-independent queue with accessible labels and
//! typed shell routes.

use crate::model::{MediaPlayback, MediaState, ShellRoute, UserAction};

/// Maximum display length in bytes for a single live-activity label so wide
/// track titles never starve top-bar status controls.
pub const MAX_ACTIVITY_LABEL_BYTES: usize = 36;

/// Semantic category of an ambient desktop live activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveActivityKind {
    Recording,
    RemoteControl,
    AgentWaiting,
    EvaVoice,
    MediaPlaying,
    AgentRunning,
    FocusMode,
    KeepAwake,
}

/// Visual tone for rendering a live-activity capsule across themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveActivityTone {
    Urgent,
    Accent,
    Active,
    Muted,
}

/// One projected live activity ready for any bar or shell renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveActivity {
    pub kind: LiveActivityKind,
    /// Higher value wins the primary Dynamic Island capsule slot.
    pub priority: u8,
    pub icon: &'static str,
    pub label: String,
    pub detail: Option<String>,
    pub accessible_label: String,
    pub tone: LiveActivityTone,
    pub action: UserAction,
}

/// Pure, renderer-neutral inputs for live-activity resolution.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveActivityInput<'a> {
    pub recording_active: bool,
    pub recording_elapsed_secs: Option<u64>,
    pub remote_clients: u32,
    pub eva_listening: bool,
    pub agents_waiting: u32,
    pub agents_running: u32,
    pub media: Option<&'a MediaState>,
    pub dnd_enabled: bool,
    pub caffeine_enabled: bool,
}

/// Owned, IPC-serializable live-activity snapshot fetched off the UI thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LiveActivitySnapshot {
    pub recording_active: bool,
    pub recording_elapsed_secs: Option<u64>,
    pub remote_clients: u32,
    pub eva_listening: bool,
    pub agents_waiting: u32,
    pub agents_running: u32,
    pub dnd_enabled: bool,
    pub caffeine_enabled: bool,
}

/// One authoritative sample, with bounded media text from the WM.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LiveActivityFeed {
    #[serde(flatten)]
    pub snapshot: LiveActivitySnapshot,
    pub media: Option<MediaState>,
}

impl LiveActivityFeed {
    #[must_use]
    pub fn into_queue(self) -> LiveActivityQueue {
        self.snapshot.into_queue(self.media.as_ref())
    }
}

impl LiveActivitySnapshot {
    /// Combine this IPC snapshot with the bar's current MPRIS [`MediaState`]
    /// into a priority-ordered [`LiveActivityQueue`].
    #[must_use]
    pub fn into_queue(self, media: Option<&MediaState>) -> LiveActivityQueue {
        LiveActivityQueue::resolve(self.input(media))
    }

    /// An open panel can resume a paused player even when its compact
    /// indicator has disappeared. Keep it at the normal media priority.
    #[must_use]
    pub fn panel_queue(self, media: Option<&MediaState>) -> LiveActivityQueue {
        LiveActivityQueue::resolve_inner(self.input(media), true)
    }

    fn input(self, media: Option<&MediaState>) -> LiveActivityInput<'_> {
        LiveActivityInput {
            recording_active: self.recording_active,
            recording_elapsed_secs: self.recording_elapsed_secs,
            remote_clients: self.remote_clients,
            eva_listening: self.eva_listening,
            agents_waiting: self.agents_waiting,
            agents_running: self.agents_running,
            media,
            dnd_enabled: self.dnd_enabled,
            caffeine_enabled: self.caffeine_enabled,
        }
    }

    #[cfg(feature = "theme-ipc")]
    #[must_use]
    pub fn parse_ipc_replies(
        recording: Option<&serde_json::Value>,
        dnd: Option<&serde_json::Value>,
        idle: Option<&serde_json::Value>,
        agents: Option<&serde_json::Value>,
    ) -> Self {
        let recording_active = recording
            .and_then(|v| v["active"].as_bool())
            .unwrap_or(false);
        let recording_elapsed_secs = if recording_active {
            recording.and_then(|v| {
                v["elapsed_secs"]
                    .as_f64()
                    .filter(|s| s.is_finite() && *s >= 0.0)
                    .map(|s| s.floor() as u64)
                    .or_else(|| v["elapsed_secs"].as_u64())
            })
        } else {
            None
        };
        let dnd_enabled = dnd.and_then(|v| v["enabled"].as_bool()).unwrap_or(false);
        let caffeine_enabled = idle
            .and_then(|v| {
                v["manual_inhibit"]
                    .as_bool()
                    .or_else(|| v["caffeine"].as_bool())
            })
            .unwrap_or(false);
        let (agents_running, agents_waiting) = agents
            .and_then(crate::agent_summary::AgentSummary::parse)
            .map_or((0, 0), |s| (s.running, s.waiting));
        Self {
            recording_active,
            recording_elapsed_secs,
            remote_clients: 0,
            eva_listening: false,
            agents_waiting,
            agents_running,
            dnd_enabled,
            caffeine_enabled,
        }
    }
}

/// Non-blocking IPC watcher that polls JWM's lightweight status queries on a
/// single worker thread and publishes coalesced [`LiveActivitySnapshot`]s for
/// bar renderers (`CairoBar`, GTK/Relm headers, `jwm-shell`).
#[cfg(feature = "theme-ipc")]
pub struct LiveActivityWatcher {
    refresh: std::sync::mpsc::SyncSender<()>,
    latest: std::sync::Arc<std::sync::Mutex<Option<LiveActivityFeed>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(feature = "theme-ipc")]
impl LiveActivityWatcher {
    #[must_use]
    pub fn start() -> Self {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        let (refresh, requests) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new(None));
        let output = Arc::clone(&latest);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("live-activity".into())
            .spawn(move || {
                let mut previous = None;
                while requests.recv().is_ok() {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let path = default_ipc_socket_path();
                    let snapshot = fetch_live_activity_feed_from_path(&path).unwrap_or_default();
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    if previous.as_ref() != Some(&snapshot) {
                        *output.lock().unwrap_or_else(|p| p.into_inner()) = Some(snapshot.clone());
                        previous = Some(snapshot);
                    }
                }
            })
            .ok();
        let watcher = Self {
            refresh,
            latest,
            stop,
            worker,
        };
        watcher.request_refresh();
        watcher
    }

    pub fn request_refresh(&self) {
        let _ = self.refresh.try_send(());
    }

    #[must_use]
    pub fn take(&self) -> Option<LiveActivitySnapshot> {
        self.take_feed().map(|feed| feed.snapshot)
    }

    #[must_use]
    pub fn take_feed(&self) -> Option<LiveActivityFeed> {
        match self.latest.try_lock() {
            Ok(mut value) => value.take(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().take(),
            Err(_) => None,
        }
    }
}

#[cfg(feature = "theme-ipc")]
impl Drop for LiveActivityWatcher {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = self.refresh.try_send(());
        if let Some(worker) = self.worker.take()
            && worker.is_finished()
        {
            let _ = worker.join();
        }
        // A bounded in-flight socket request owns only its Arc state. Let it
        // observe stop and exit without holding up the GTK main thread.
    }
}

#[cfg(feature = "theme-ipc")]
fn default_ipc_socket_path() -> std::path::PathBuf {
    std::env::var_os("JWM_SOCKET")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .map(std::path::PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| {
                    std::path::PathBuf::from(format!("/tmp/jwm-{}", unsafe { libc::geteuid() }))
                })
                .join("jwm-ipc.sock")
        })
}

#[cfg(feature = "theme-ipc")]
fn query_ipc_json(
    path: &std::path::Path,
    query: &str,
    deadline: std::time::Instant,
) -> Option<serde_json::Value> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return None;
    }
    let mut stream = jwm_ipc_transport::connect(path, remaining).ok()?;
    jwm_ipc_transport::verify_same_user(&stream).ok()?;
    let mut req = serde_json::to_vec(&serde_json::json!({"query": query})).ok()?;
    req.push(b'\n');
    let write_budget = deadline.saturating_duration_since(std::time::Instant::now());
    jwm_ipc_transport::write_all_with_timeout(&mut stream, &req, write_budget).ok()?;
    let frame = jwm_ipc_transport::read_frame_until(
        &mut std::io::BufReader::new(stream),
        32 * 1024,
        deadline,
    )
    .ok()?;
    let response: serde_json::Value = serde_json::from_slice(&frame).ok()?;
    if response["success"].as_bool() != Some(true) && response["ok"].as_bool() != Some(true) {
        return None;
    }
    response.get("data").cloned()
}

/// Fetch one bounded [`LiveActivitySnapshot`] from a JWM Unix socket path.
#[cfg(feature = "theme-ipc")]
#[must_use]
pub fn fetch_live_activity_from_path(path: &std::path::Path) -> Option<LiveActivitySnapshot> {
    fetch_live_activity_feed_from_path(path).map(|feed| feed.snapshot)
}

#[cfg(feature = "theme-ipc")]
#[must_use]
pub fn fetch_live_activity_feed_from_path(path: &std::path::Path) -> Option<LiveActivityFeed> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    if let Some(value) = query_ipc_json(path, "get_live_activity", deadline)
        && value
            .get("recording_active")
            .is_some_and(serde_json::Value::is_boolean)
        && let Ok(snapshot) = serde_json::from_value::<LiveActivityFeed>(value)
    {
        return Some(snapshot);
    }
    let recording = query_ipc_json(path, "get_recording_status", deadline);
    let dnd = query_ipc_json(path, "get_dnd", deadline);
    let idle = query_ipc_json(path, "get_idle_status", deadline);
    let agents = query_ipc_json(path, "get_agent_summary", deadline);
    if recording.is_none() && dnd.is_none() && idle.is_none() && agents.is_none() {
        return None;
    }
    Some(LiveActivityFeed {
        snapshot: LiveActivitySnapshot::parse_ipc_replies(
            recording.as_ref(),
            dnd.as_ref(),
            idle.as_ref(),
            agents.as_ref(),
        ),
        media: None,
    })
}

/// Priority-ordered live desktop activities.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveActivityQueue {
    items: Vec<LiveActivity>,
}

impl LiveActivityQueue {
    /// Resolve all currently active desktop signals in strict priority order.
    #[must_use]
    pub fn resolve(input: LiveActivityInput<'_>) -> Self {
        Self::resolve_inner(input, false)
    }

    fn resolve_inner(input: LiveActivityInput<'_>, include_paused: bool) -> Self {
        let mut items = Vec::with_capacity(7);

        if input.recording_active {
            let elapsed = input.recording_elapsed_secs.map(format_mm_ss);
            let label = match &elapsed {
                Some(t) => format!("REC {t}"),
                None => "REC".to_owned(),
            };
            let accessible_label = match &elapsed {
                Some(t) => format!("Screen recording active, {t} elapsed"),
                None => "Screen recording active".to_owned(),
            };
            items.push(LiveActivity {
                kind: LiveActivityKind::Recording,
                priority: 100,
                icon: "●",
                label,
                detail: elapsed,
                accessible_label,
                tone: LiveActivityTone::Urgent,
                action: UserAction::OpenShellHub(ShellRoute::Hub),
            });
        }

        if input.remote_clients > 0 {
            let label = if input.remote_clients == 1 {
                "Remote · 1".to_owned()
            } else {
                format!("Remote · {}", input.remote_clients)
            };
            let accessible_label = format!(
                "Remote control sharing active with {} connected client(s)",
                input.remote_clients
            );
            items.push(LiveActivity {
                kind: LiveActivityKind::RemoteControl,
                priority: 90,
                icon: "⇄",
                label,
                detail: None,
                accessible_label,
                tone: LiveActivityTone::Urgent,
                action: UserAction::OpenShellHub(ShellRoute::RemoteControl),
            });
        }

        if input.agents_waiting > 0 {
            let label = format!("Agent · {} waiting", input.agents_waiting);
            let detail =
                (input.agents_running > 0).then(|| format!("{} running", input.agents_running));
            let accessible_label = format!(
                "{} agent session(s) waiting for input",
                input.agents_waiting
            );
            items.push(LiveActivity {
                kind: LiveActivityKind::AgentWaiting,
                priority: 80,
                icon: "✦",
                label,
                detail,
                accessible_label,
                tone: LiveActivityTone::Accent,
                action: UserAction::OpenShellHub(ShellRoute::AgentSessions),
            });
        }

        if input.eva_listening {
            items.push(LiveActivity {
                kind: LiveActivityKind::EvaVoice,
                priority: 75,
                icon: "◉",
                label: "Eva listening".to_owned(),
                detail: None,
                accessible_label: "Eva voice assistant is listening".to_owned(),
                tone: LiveActivityTone::Accent,
                action: UserAction::OpenShellHub(ShellRoute::Hub),
            });
        }

        if let Some(media) = input.media
            && (media.playback == MediaPlayback::Playing
                || (include_paused && media.playback == MediaPlayback::Paused))
        {
            let raw_title = media
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    media
                        .player
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("Playing");
            let label = truncate_utf8(raw_title, MAX_ACTIVITY_LABEL_BYTES);
            let detail = media
                .artist
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| truncate_utf8(s, MAX_ACTIVITY_LABEL_BYTES));
            let status = if media.playback == MediaPlayback::Paused {
                "Paused"
            } else {
                "Now playing"
            };
            let accessible_label = match &detail {
                Some(artist) => format!("{status}: {label} by {artist}"),
                None => format!("{status}: {label}"),
            };
            items.push(LiveActivity {
                kind: LiveActivityKind::MediaPlaying,
                priority: 60,
                icon: "♫",
                label,
                detail,
                accessible_label,
                tone: LiveActivityTone::Active,
                action: UserAction::MediaPlayPause,
            });
        }

        if input.agents_running > 0 && input.agents_waiting == 0 {
            let label = format!("Agent · {} running", input.agents_running);
            let accessible_label = format!("{} agent session(s) running", input.agents_running);
            items.push(LiveActivity {
                kind: LiveActivityKind::AgentRunning,
                priority: 50,
                icon: "✦",
                label,
                detail: None,
                accessible_label,
                tone: LiveActivityTone::Active,
                action: UserAction::OpenShellHub(ShellRoute::AgentSessions),
            });
        }

        // These are independent switches with separate actions in the
        // activity list. Count them separately in the compact badge too.
        for (enabled, kind, icon, label, description) in [
            (
                input.dnd_enabled,
                LiveActivityKind::FocusMode,
                "☾",
                "Do Not Disturb",
                "Do Not Disturb is enabled",
            ),
            (
                input.caffeine_enabled,
                LiveActivityKind::KeepAwake,
                "☀",
                "Keep awake",
                "Automatic idle actions are on hold",
            ),
        ] {
            if enabled {
                items.push(LiveActivity {
                    kind,
                    priority: 30,
                    icon,
                    label: label.into(),
                    detail: None,
                    accessible_label: description.into(),
                    tone: LiveActivityTone::Muted,
                    action: UserAction::OpenShellHub(ShellRoute::Hub),
                });
            }
        }

        items.sort_by_key(|item| std::cmp::Reverse(item.priority));
        Self { items }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[must_use]
    pub fn primary(&self) -> Option<&LiveActivity> {
        self.items.first()
    }

    #[must_use]
    pub fn secondary_count(&self) -> usize {
        self.items.len().saturating_sub(1)
    }

    #[must_use]
    pub fn items(&self) -> &[LiveActivity] {
        &self.items
    }

    /// Compact single-line pill text for a centered top-bar Dynamic Island,
    /// appending `+N` when additional lower-priority activities are active.
    #[must_use]
    pub fn compact_pill_text(&self) -> Option<String> {
        let primary = self.primary()?;
        let extra = self.secondary_count();
        if extra > 0 {
            Some(format!("{} {} +{extra}", primary.icon, primary.label))
        } else {
            Some(format!("{} {}", primary.icon, primary.label))
        }
    }
}

fn srgb_rgba(color: [f32; 4]) -> crate::presentation::Rgba {
    crate::presentation::Rgba::new(
        color[0].clamp(0.0, 1.0),
        color[1].clamp(0.0, 1.0),
        color[2].clamp(0.0, 1.0),
        color[3].clamp(0.0, 1.0),
    )
}

fn contrasting_ink(bg: [f32; 4]) -> crate::presentation::Rgba {
    let linear = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let lum = 0.2126 * linear(bg[0]) + 0.7152 * linear(bg[1]) + 0.0722 * linear(bg[2]);
    if lum > 0.179 {
        crate::presentation::Rgba::new(0.06, 0.09, 0.15, 1.0)
    } else {
        crate::presentation::Rgba::new(1.0, 1.0, 1.0, 1.0)
    }
}

impl crate::presentation::Scene {
    /// Project the highest-priority live activity as a centered Dynamic-Island
    /// pill capsule in the top bar without overlapping workspace tags or status
    /// indicators.
    ///
    /// Returns `true` when a capsule was placed. Narrow bars (`width < 520`)
    /// defer cleanly so existing controls never clip.
    pub fn add_live_activity(
        &mut self,
        queue: &LiveActivityQueue,
        theme: crate::ThemeMode,
        tokens: Option<crate::shell_palette::SemanticTokens>,
    ) -> bool {
        self.add_live_activity_with_state(queue, theme, tokens, &Default::default(), 12.)
    }

    /// Only use space left between real targets. Keeping this in the shared
    /// scene makes the GTK button, Cairo hit map and painted capsule agree.
    pub fn add_live_activity_with_state(
        &mut self,
        queue: &LiveActivityQueue,
        theme: crate::ThemeMode,
        tokens: Option<crate::shell_palette::SemanticTokens>,
        interaction: &crate::presentation::InteractionState,
        font_size: f32,
    ) -> bool {
        use crate::presentation::{
            HitRegion, NodeId, Rect, SceneNode, Stroke, TextAlign, VisualState,
        };
        let Some(primary) = queue.primary() else {
            return false;
        };
        let w = self.viewport.width;
        let h = self.viewport.height;
        if !w.is_finite()
            || !h.is_finite()
            || w < 520.
            || h < 20.
            || self.hits.iter().any(|hit| hit.id == NodeId::LiveActivity)
        {
            return false;
        }
        // Generic bars place status cells before tags. Desktop headers use
        // the opposite order. Subtract their actual rectangles instead of
        // inferring a left or right side from the control's semantic name.
        let mut occupied = Vec::new();
        let mut reserve = |r: Rect| {
            if r.x.is_finite()
                && r.width.is_finite()
                && r.width > 0.
                && r.y.is_finite()
                && r.height.is_finite()
                && r.height > 0.
                && r.y < h
                && r.bottom() > 0.
            {
                occupied.push(((r.x - 6.).max(6.), (r.right() + 6.).min(w - 6.)));
            }
        };
        for hit in &self.hits {
            if !matches!(
                hit.id,
                NodeId::Client | NodeId::ClientIcon | NodeId::Background
            ) {
                reserve(hit.bounds);
            }
        }
        // Non-clickable labels need space too. Client title and icon may
        // be replaced together by the activity capsule below.
        for node in &self.nodes {
            if !matches!(
                node.id(),
                NodeId::Client | NodeId::ClientIcon | NodeId::Background
            ) {
                reserve(node.bounds());
            }
        }
        occupied.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut gaps = Vec::new();
        let mut cursor = 6.;
        for (start, end) in occupied {
            if start > cursor {
                gaps.push((cursor, start));
            }
            cursor = cursor.max(end);
        }
        if cursor < w - 6. {
            gaps.push((cursor, w - 6.));
        }
        let Some((left, right)) = gaps
            .into_iter()
            .filter(|(a, b)| b - a >= 34.)
            .max_by(|a, b| {
                let aw = a.1 - a.0;
                let bw = b.1 - b.0;
                aw.total_cmp(&bw).then_with(|| {
                    let ad = ((a.0 + a.1) * 0.5 - w * 0.5).abs();
                    let bd = ((b.0 + b.1) * 0.5 - w * 0.5).abs();
                    bd.total_cmp(&ad)
                })
            })
        else {
            return false;
        };
        let room = right - left;
        let size = font_size.clamp(11., (h * 0.55).clamp(11., 20.));
        let more = queue.secondary_count();
        let badge = if more > 0 && room >= 64. {
            size * 2.5
        } else {
            0.
        };
        let length: f32 = primary
            .label
            .chars()
            .map(|ch| if ch.is_ascii() { 0.64 } else { 1. })
            .sum();
        let width = (length * size + 46. + badge)
            .ceil()
            .clamp(108., 290.)
            .min(room);
        let height = (h - 10.).clamp(18., 34.);
        let x = ((w - width) * 0.5)
            .floor()
            .clamp(left, (right - width).max(left));
        let y = ((h - height) * 0.5).floor();
        let bounds = Rect::new(x, y, width, height);
        let hovered = interaction.hovered() == Some(NodeId::LiveActivity);
        let pressed = interaction.pressed() == Some(NodeId::LiveActivity);
        let base = crate::shell_palette::ShellPalette::for_dark(theme == crate::ThemeMode::Dark);
        let palette = tokens.map_or(base, |t| base.with_tokens(t));
        let (fill_f, stroke_f, text_color) = match primary.tone {
            LiveActivityTone::Urgent => {
                let bg = [0.86, 0.19, 0.26, 0.94];
                (bg, [1.0, 0.76, 0.78, 0.48], contrasting_ink(bg))
            }
            LiveActivityTone::Accent => {
                let bg = [
                    palette.accent[0],
                    palette.accent[1],
                    palette.accent[2],
                    0.92,
                ];
                (bg, palette.rim, contrasting_ink(bg))
            }
            LiveActivityTone::Active => {
                let bg = [
                    palette.control_top[0],
                    palette.control_top[1],
                    palette.control_top[2],
                    palette.control_top[3].max(0.76),
                ];
                (bg, palette.rim, srgb_rgba(palette.ink))
            }
            LiveActivityTone::Muted => {
                let bg = [
                    palette.control_bottom[0],
                    palette.control_bottom[1],
                    palette.control_bottom[2],
                    palette.control_bottom[3].max(0.64),
                ];
                (bg, palette.divider, srgb_rgba(palette.muted_ink))
            }
        };

        // Keep the title and its icon together. Restore both on the
        // next scene without an activity, even at a different width.
        if self.nodes.iter().any(|n| {
            matches!(n.id(), NodeId::Client | NodeId::ClientIcon)
                && n.bounds().right() > x - 8.
                && n.bounds().x < bounds.right() + 8.
        }) {
            self.nodes
                .retain(|n| !matches!(n.id(), NodeId::Client | NodeId::ClientIcon));
            self.hits.retain(|hit| hit.id != NodeId::Client);
        }
        let state = VisualState {
            urgent: primary.tone == LiveActivityTone::Urgent,
            selected: primary.tone == LiveActivityTone::Accent,
            occupied: true,
            hovered,
        };
        let mut fill = srgb_rgba(fill_f);
        let mut stroke_color = srgb_rgba(stroke_f);
        if pressed || hovered {
            stroke_color = text_color;
            stroke_color.alpha = if pressed { 0.9 } else { 0.55 };
            fill.alpha = 1.;
        }
        let id = NodeId::LiveActivity;
        let radius = height * 0.5;
        self.nodes.push(SceneNode::RoundedRect {
            id,
            bounds,
            radius,
            fill,
            stroke: Some(Stroke {
                color: stroke_color,
                width: if pressed { 2. } else { 1. },
            }),
            state,
        });
        let icon_only = width - badge < 78.;
        let icon_width = if icon_only { width - badge } else { 32. };
        let icon_x = x + if icon_only { 0. } else { 2. };
        let accent = match primary.tone {
            LiveActivityTone::Active => srgb_rgba(palette.accent),
            _ => text_color,
        };
        if primary.kind == LiveActivityKind::MediaPlaying {
            for (i, fraction) in [0.27, 0.56, 0.38, 0.21].into_iter().enumerate() {
                let bh = (height * fraction).round();
                self.nodes.push(SceneNode::RoundedRect {
                    id,
                    bounds: Rect::new(
                        icon_x + (icon_width - 15.) * 0.5 + i as f32 * 4.,
                        y + (height - bh) * 0.5,
                        3.,
                        bh,
                    ),
                    radius: 1.5,
                    fill: accent,
                    stroke: None,
                    state,
                });
            }
        } else {
            self.nodes.push(SceneNode::Text {
                id,
                bounds: Rect::new(icon_x, y, icon_width, height),
                text: primary.icon.into(),
                size: size + 2.,
                color: accent,
                align: TextAlign::Center,
                state,
            });
        }
        if !icon_only {
            self.nodes.push(SceneNode::Text {
                id,
                bounds: Rect::new(x + 33., y, width - badge - 44., height),
                text: primary.label.clone(),
                size,
                color: text_color,
                align: TextAlign::Center,
                state,
            });
        }
        if badge > 0. {
            let mut tint = text_color;
            tint.alpha = 0.13;
            let side = (height - 8.).min(badge - 3.);
            let badge_bounds = Rect::new(
                bounds.right() - badge,
                y + (height - side) * 0.5,
                badge - 5.,
                side,
            );
            self.nodes.push(SceneNode::RoundedRect {
                id,
                bounds: badge_bounds,
                radius: side * 0.5,
                fill: tint,
                stroke: None,
                state,
            });
            self.nodes.push(SceneNode::Text {
                id,
                bounds: badge_bounds,
                text: format!("+{more}"),
                size: (size - 1.).max(10.).min(side),
                color: text_color,
                align: TextAlign::Center,
                state,
            });
        }
        self.hits.push(HitRegion {
            id: NodeId::LiveActivity,
            bounds,
            primary: Some(UserAction::OpenShellHub(ShellRoute::LiveActivities)),
            secondary: Some(primary.action),
            scroll_up: None,
            scroll_down: None,
        });
        true
    }
}

fn format_mm_ss(total_secs: u64) -> String {
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    if mins >= 60 {
        format!("{}:{:02}:{:02}", mins / 60, mins % 60, secs)
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let ellipsis = '…';
    let budget = max_bytes.saturating_sub(ellipsis.len_utf8());
    let mut end = 0;
    for (idx, ch) in input.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let mut out = input[..end].trim_end().to_owned();
    out.push(ellipsis);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_desktop_produces_no_live_activities() {
        let queue = LiveActivityQueue::resolve(LiveActivityInput::default());
        assert!(queue.is_empty());
        assert!(queue.primary().is_none());
        assert_eq!(queue.secondary_count(), 0);
        assert_eq!(queue.compact_pill_text(), None);
    }

    #[test]
    fn recording_and_remote_outrank_agents_media_and_focus() {
        let media = MediaState {
            player: Some("mpv".into()),
            title: Some("Clair de Lune".into()),
            artist: Some("Debussy".into()),
            playback: MediaPlayback::Playing,
        };
        let queue = LiveActivityQueue::resolve(LiveActivityInput {
            recording_active: true,
            recording_elapsed_secs: Some(125),
            remote_clients: 1,
            eva_listening: true,
            agents_waiting: 2,
            agents_running: 3,
            media: Some(&media),
            dnd_enabled: true,
            caffeine_enabled: true,
        });
        assert_eq!(queue.primary().unwrap().kind, LiveActivityKind::Recording);
        assert_eq!(queue.primary().unwrap().label, "REC 02:05");
        assert_eq!(queue.secondary_count(), 6);
        assert_eq!(queue.compact_pill_text().as_deref(), Some("● REC 02:05 +6"));
        let kinds: Vec<_> = queue.items().iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            vec![
                LiveActivityKind::Recording,
                LiveActivityKind::RemoteControl,
                LiveActivityKind::AgentWaiting,
                LiveActivityKind::EvaVoice,
                LiveActivityKind::MediaPlaying,
                LiveActivityKind::FocusMode,
                LiveActivityKind::KeepAwake,
            ]
        );
    }

    #[test]
    fn paused_media_does_not_claim_island_and_long_cjk_titles_truncate_cleanly() {
        let paused = MediaState {
            title: Some("Paused Track".into()),
            playback: MediaPlayback::Paused,
            ..MediaState::default()
        };
        assert!(
            LiveActivityQueue::resolve(LiveActivityInput {
                media: Some(&paused),
                ..LiveActivityInput::default()
            })
            .is_empty()
        );

        let playing = MediaState {
            title: Some("这是一个非常非常长的中文曲目标题用于验证安全截断行为".into()),
            playback: MediaPlayback::Playing,
            ..MediaState::default()
        };
        let queue = LiveActivityQueue::resolve(LiveActivityInput {
            media: Some(&playing),
            ..LiveActivityInput::default()
        });
        let primary = queue.primary().unwrap();
        assert!(primary.label.len() <= MAX_ACTIVITY_LABEL_BYTES);
        assert!(primary.label.ends_with('…'));
        assert!(primary.accessible_label.contains("Now playing:"));
    }

    #[test]
    fn scene_projects_centered_live_activity_capsule_without_overlapping_client_title() {
        use crate::presentation::{NodeId, Point, Rect, Scene, SceneNode, Size, TextAlign};

        let mut scene = Scene {
            viewport: Size::new(1280.0, 42.0),
            clip: Rect::new(0.0, 0.0, 1280.0, 42.0),
            nodes: vec![SceneNode::Text {
                id: NodeId::Client,
                bounds: Rect::new(320.0, 8.0, 640.0, 26.0),
                text: "Firefox — Documentation".into(),
                size: 12.0,
                color: crate::presentation::Rgba::new(1.0, 1.0, 1.0, 1.0),
                align: TextAlign::Center,
                state: Default::default(),
            }],
            hits: Vec::new(),
        };

        let queue = LiveActivityQueue::resolve(LiveActivityInput {
            recording_active: true,
            recording_elapsed_secs: Some(64),
            agents_waiting: 1,
            ..LiveActivityInput::default()
        });
        assert!(scene.add_live_activity(&queue, crate::ThemeMode::Dark, None));

        let hit = scene
            .hits
            .iter()
            .find(|h| h.id == NodeId::LiveActivity)
            .expect("live activity hit target");
        assert_eq!(
            hit.primary,
            Some(UserAction::OpenShellHub(ShellRoute::LiveActivities))
        );
        assert_eq!(
            hit.secondary,
            Some(UserAction::OpenShellHub(ShellRoute::Hub))
        );
        assert!(hit.bounds.contains(Point::new(640.0, 21.0)));
        assert!(scene.nodes_for(NodeId::Client).next().is_none());
        assert!(!scene.add_live_activity(&queue, crate::ThemeMode::Dark, None));

        // Narrow bars defer cleanly.
        let mut narrow = Scene {
            viewport: Size::new(400.0, 42.0),
            clip: Rect::new(0.0, 0.0, 400.0, 42.0),
            nodes: Vec::new(),
            hits: Vec::new(),
        };
        assert!(!narrow.add_live_activity(&queue, crate::ThemeMode::Dark, None));
    }

    #[test]
    fn activity_reserves_real_free_intervals_and_rejects_duplicate_registration() {
        use crate::presentation::{HitRegion, NodeId, Rect, Scene, Size};
        let queue = LiveActivityQueue::resolve(LiveActivityInput {
            recording_active: true,
            ..Default::default()
        });
        let mut scene = Scene {
            viewport: Size::new(600., 42.),
            clip: Rect::new(0., 0., 600., 42.),
            nodes: vec![],
            hits: vec![],
        };
        let hit = |id, x, width| HitRegion {
            id,
            bounds: Rect::new(x, 0., width, 42.),
            primary: None,
            secondary: None,
            scroll_up: None,
            scroll_down: None,
        };
        // Semantic order deliberately differs from left-to-right order.
        scene.hits.push(hit(NodeId::LayoutButton, 400., 200.));
        scene
            .hits
            .push(hit(NodeId::ShellHub(ShellRoute::Hub), 0., 354.));
        assert!(scene.add_live_activity(&queue, crate::ThemeMode::Dark, None));
        let bounds = scene.hits.last().unwrap().bounds;
        assert_eq!(bounds.x, 360.);
        assert_eq!(bounds.width, 34.);
        assert!(!scene.add_live_activity(&queue, crate::ThemeMode::Dark, None));
        let mut blocked = Scene {
            viewport: Size::new(600., 42.),
            clip: scene.clip,
            nodes: vec![],
            hits: vec![hit(NodeId::LayoutButton, 0., 600.)],
        };
        assert!(!blocked.add_live_activity(&queue, crate::ThemeMode::Dark, None));
        blocked.hits.clear();
        blocked.viewport.width = 519.;
        assert!(!blocked.add_live_activity(&queue, crate::ThemeMode::Dark, None));
    }

    #[cfg(feature = "theme-ipc")]
    #[test]
    fn unified_feed_uses_one_request_and_preserves_media() {
        use std::io::{BufRead, BufReader, Write};
        let sock =
            std::env::temp_dir().join(format!("xbar-live-single-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert!(line.contains("get_live_activity"));
            conn.write_all(br#"{"ok":true,"data":{"recording_active":false,"remote_clients":2,"eva_listening":true,"media":{"playback":"Playing","title":"Track","artist":null,"player":"test"}}}
"#).unwrap();
        });
        let feed = fetch_live_activity_feed_from_path(&sock).unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_file(&sock);
        assert_eq!(feed.snapshot.remote_clients, 2);
        assert!(feed.snapshot.eva_listening);
        assert_eq!(feed.media.as_ref().unwrap().title.as_deref(), Some("Track"));
        assert_eq!(feed.into_queue().items().len(), 3);
    }

    #[cfg(feature = "theme-ipc")]
    #[test]
    fn fetches_live_activity_snapshot_from_ipc_socket_and_builds_queue() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "xbar-live-activity-ipc-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("jwm-ipc.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind test unix socket");

        let server = std::thread::spawn(move || {
            for _ in 0..5 {
                let (mut conn, _) = listener.accept().expect("accept ipc client");
                let mut line = String::new();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                reader.read_line(&mut line).unwrap();
                let reply = if line.contains("get_live_activity") {
                    r#"{"success":false,"error":"unknown query"}"#
                } else if line.contains("get_recording_status") {
                    r#"{"success":true,"data":{"active":true,"elapsed_secs":75.4}}"#
                } else if line.contains("get_dnd") {
                    r#"{"success":true,"data":{"enabled":true}}"#
                } else if line.contains("get_idle_status") {
                    r#"{"success":true,"data":{"manual_inhibit":true}}"#
                } else {
                    r#"{"success":true,"data":{"protocol_version":1,"revision":2,"running":2,"waiting":1,"unknown":0,"total":3}}"#
                };
                conn.write_all(reply.as_bytes()).unwrap();
                conn.write_all(b"\n").unwrap();
            }
        });

        let snapshot = fetch_live_activity_from_path(&sock).expect("live activity snapshot");
        server.join().unwrap();
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir(&dir);

        assert!(snapshot.recording_active);
        assert_eq!(snapshot.recording_elapsed_secs, Some(75));
        assert!(snapshot.dnd_enabled);
        assert!(snapshot.caffeine_enabled);
        assert_eq!((snapshot.agents_running, snapshot.agents_waiting), (2, 1));
        let queue = snapshot.into_queue(None);
        assert_eq!(queue.primary().unwrap().label, "REC 01:15");
        assert_eq!(queue.compact_pill_text().as_deref(), Some("● REC 01:15 +3"));
    }
}

#[cfg(test)]
mod snapshot_transport_tests {
    use super::*;
    #[test]
    fn feed_keeps_media_and_activity_in_one_wire_sample() {
        let feed = LiveActivityFeed {
            snapshot: LiveActivitySnapshot {
                agents_waiting: 1,
                ..Default::default()
            },
            media: Some(MediaState {
                playback: MediaPlayback::Playing,
                title: Some("Track".into()),
                ..Default::default()
            }),
        };
        let value = serde_json::to_value(&feed).unwrap();
        assert_eq!(value["agents_waiting"], 1);
        assert!(value.get("snapshot").is_none());
        assert_eq!(
            serde_json::from_value::<LiveActivityFeed>(value).unwrap(),
            feed
        );
        assert_eq!(feed.into_queue().items().len(), 2);
        assert!(LiveActivityFeed::default().into_queue().items().is_empty());
    }

    #[test]
    fn partial_snapshots_default_inactive_fields_and_roundtrip_all_sources() {
        let partial: LiveActivitySnapshot =
            serde_json::from_str(r#"{"remote_clients":2,"eva_listening":true}"#).unwrap();
        assert_eq!(partial.remote_clients, 2);
        assert!(partial.eva_listening);
        assert!(!partial.recording_active);
        let snapshot = LiveActivitySnapshot {
            recording_active: true,
            recording_elapsed_secs: Some(3661),
            agents_waiting: 4,
            dnd_enabled: true,
            caffeine_enabled: true,
            ..partial
        };
        let encoded = serde_json::to_vec(&snapshot).unwrap();
        assert_eq!(
            serde_json::from_slice::<LiveActivitySnapshot>(&encoded).unwrap(),
            snapshot
        );
        let queue = snapshot.into_queue(None);
        assert_eq!(queue.primary().unwrap().kind, LiveActivityKind::Recording);
        assert_eq!(
            queue
                .items()
                .iter()
                .find(|x| x.kind == LiveActivityKind::RemoteControl)
                .unwrap()
                .action,
            UserAction::OpenShellHub(ShellRoute::RemoteControl)
        );
        assert_eq!(
            queue
                .items()
                .iter()
                .find(|x| x.kind == LiveActivityKind::AgentWaiting)
                .unwrap()
                .action,
            UserAction::OpenShellHub(ShellRoute::AgentSessions)
        );
    }
}
