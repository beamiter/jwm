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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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

impl LiveActivitySnapshot {
    /// Combine this IPC snapshot with the bar's current MPRIS [`MediaState`]
    /// into a priority-ordered [`LiveActivityQueue`].
    #[must_use]
    pub fn into_queue(self, media: Option<&MediaState>) -> LiveActivityQueue {
        LiveActivityQueue::resolve(LiveActivityInput {
            recording_active: self.recording_active,
            recording_elapsed_secs: self.recording_elapsed_secs,
            remote_clients: self.remote_clients,
            eva_listening: self.eva_listening,
            agents_waiting: self.agents_waiting,
            agents_running: self.agents_running,
            media,
            dnd_enabled: self.dnd_enabled,
            caffeine_enabled: self.caffeine_enabled,
        })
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
    latest: std::sync::Arc<std::sync::Mutex<Option<LiveActivitySnapshot>>>,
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
                    if let Some(snapshot) = fetch_live_activity_from_path(&path)
                        && previous != Some(snapshot)
                    {
                        *output.lock().unwrap_or_else(|p| p.into_inner()) = Some(snapshot);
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
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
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
    if response["success"].as_bool() != Some(true) {
        return None;
    }
    response.get("data").cloned()
}

/// Fetch one bounded [`LiveActivitySnapshot`] from a JWM Unix socket path.
#[cfg(feature = "theme-ipc")]
#[must_use]
pub fn fetch_live_activity_from_path(path: &std::path::Path) -> Option<LiveActivitySnapshot> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let recording = query_ipc_json(path, "get_recording_status", deadline);
    let dnd = query_ipc_json(path, "get_dnd", deadline);
    let idle = query_ipc_json(path, "get_idle_status", deadline);
    let agents = query_ipc_json(path, "get_agent_summary", deadline);
    if recording.is_none() && dnd.is_none() && idle.is_none() && agents.is_none() {
        return None;
    }
    Some(LiveActivitySnapshot::parse_ipc_replies(
        recording.as_ref(),
        dnd.as_ref(),
        idle.as_ref(),
        agents.as_ref(),
    ))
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
                action: UserAction::OpenShellHub(ShellRoute::Hub),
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
                action: UserAction::OpenShellHub(ShellRoute::Applications),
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
            && media.playback == MediaPlayback::Playing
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
            let accessible_label = match &detail {
                Some(artist) => format!("Now playing: {label} by {artist}"),
                None => format!("Now playing: {label}"),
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
                action: UserAction::OpenShellHub(ShellRoute::Applications),
            });
        }

        if input.dnd_enabled || input.caffeine_enabled {
            let (icon, label, accessible_label) = match (input.dnd_enabled, input.caffeine_enabled)
            {
                (true, true) => (
                    "☾",
                    "DND · Awake".to_owned(),
                    "Do Not Disturb and Caffeine are enabled".to_owned(),
                ),
                (true, false) => (
                    "☾",
                    "Do Not Disturb".to_owned(),
                    "Do Not Disturb is enabled".to_owned(),
                ),
                (false, true) => (
                    "☕",
                    "Awake".to_owned(),
                    "Caffeine is keeping the display awake".to_owned(),
                ),
                (false, false) => unreachable!(),
            };
            items.push(LiveActivity {
                kind: LiveActivityKind::FocusMode,
                priority: 30,
                icon,
                label,
                detail: None,
                accessible_label,
                tone: LiveActivityTone::Muted,
                action: UserAction::OpenShellHub(ShellRoute::Hub),
            });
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
        use crate::presentation::{
            HitRegion, NodeId, Rect, SceneNode, Stroke, TextAlign, VisualState,
        };
        let Some(primary) = queue.primary() else {
            return false;
        };
        let Some(text) = queue.compact_pill_text() else {
            return false;
        };
        if !self.viewport.width.is_finite()
            || !self.viewport.height.is_finite()
            || self.viewport.width < 520.0
            || self.viewport.height < 20.0
        {
            return false;
        }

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

        let char_count = text.chars().count() as f32;
        let max_pill_w = (self.viewport.width * 0.28).clamp(120.0, 260.0);
        let pill_w = (char_count * 7.4 + 26.0).clamp(96.0, max_pill_w);
        let pill_h = (self.viewport.height - 10.0).clamp(18.0, 28.0);
        let pill_y = ((self.viewport.height - pill_h) * 0.5).floor();
        let pill_x = ((self.viewport.width - pill_w) * 0.5).floor();
        let bounds = Rect::new(pill_x, pill_y, pill_w, pill_h);

        // Trim any centered Client title node so it never paints under the capsule.
        let gap = 10.0;
        for node in &mut self.nodes {
            if let SceneNode::Text {
                id: NodeId::Client,
                bounds: client_bounds,
                ..
            } = node
                && client_bounds.right() > bounds.x - gap
                && client_bounds.x < bounds.right() + gap
            {
                let left_room = (bounds.x - gap - client_bounds.x).max(0.0);
                let right_start = bounds.right() + gap;
                let right_room = (client_bounds.right() - right_start).max(0.0);
                if left_room >= right_room && left_room >= 48.0 {
                    client_bounds.width = left_room;
                } else if right_room >= 48.0 {
                    client_bounds.x = right_start;
                    client_bounds.width = right_room;
                } else {
                    client_bounds.width = 0.0;
                }
            }
        }

        let state = VisualState {
            urgent: primary.tone == LiveActivityTone::Urgent,
            selected: primary.tone == LiveActivityTone::Accent,
            occupied: true,
            hovered: false,
        };
        let radius = pill_h * 0.5;
        self.nodes.push(SceneNode::RoundedRect {
            id: NodeId::LiveActivity,
            bounds,
            radius,
            fill: srgb_rgba(fill_f),
            stroke: Some(Stroke {
                color: srgb_rgba(stroke_f),
                width: 1.0,
            }),
            state,
        });
        self.nodes.push(SceneNode::Text {
            id: NodeId::LiveActivity,
            bounds: bounds.inset(10.0, 0.0),
            text,
            size: 11.5,
            color: text_color,
            align: TextAlign::Center,
            state,
        });
        self.hits.push(HitRegion {
            id: NodeId::LiveActivity,
            bounds,
            primary: Some(primary.action),
            secondary: Some(UserAction::OpenShellHub(ShellRoute::Hub)),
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
        assert_eq!(queue.secondary_count(), 5);
        assert_eq!(queue.compact_pill_text().as_deref(), Some("● REC 02:05 +5"));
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
        assert_eq!(hit.primary, Some(UserAction::OpenShellHub(ShellRoute::Hub)));
        assert!(hit.bounds.contains(Point::new(640.0, 21.0)));

        let client_bounds = scene
            .nodes
            .iter()
            .find_map(|node| match node {
                SceneNode::Text {
                    id: NodeId::Client,
                    bounds,
                    ..
                } => Some(*bounds),
                _ => None,
            })
            .unwrap();
        assert!(
            client_bounds.right() <= hit.bounds.x || client_bounds.x >= hit.bounds.right(),
            "client title {client_bounds:?} must not overlap live activity {hit:?}"
        );

        // Narrow bars defer cleanly.
        let mut narrow = Scene {
            viewport: Size::new(400.0, 42.0),
            clip: Rect::new(0.0, 0.0, 400.0, 42.0),
            nodes: Vec::new(),
            hits: Vec::new(),
        };
        assert!(!narrow.add_live_activity(&queue, crate::ThemeMode::Dark, None));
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
            for _ in 0..4 {
                let (mut conn, _) = listener.accept().expect("accept ipc client");
                let mut line = String::new();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                reader.read_line(&mut line).unwrap();
                let reply = if line.contains("get_recording_status") {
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
        assert_eq!(queue.compact_pill_text().as_deref(), Some("● REC 01:15 +2"));
    }
}
