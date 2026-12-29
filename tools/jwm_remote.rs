//! JWM-to-JWM remote desktop helper for direct, SSH and relayed sessions.

use clap::ValueEnum as _;
use clap::{Args, Parser, Subcommand};
use jwm::remote::capabilities;
use jwm::remote::client::{
    ClientOptions, run_client_reconnecting_with_video_codec, run_client_toggling_with_video_codec,
    with_outbound_history,
};
use jwm::remote::clipboard_files::{parse_size, staging_root};
use jwm::remote::clipboard_policy::{ClipboardDirection, ClipboardMode};
use jwm::remote::clipboard_staging_budget::{self, Status as StagingBudgetStatus};
use jwm::remote::host::{HostOptions, run_host_with_approval};
use jwm::remote::key::{KeySource, generate_key_file};
use jwm::remote::messages::{FrameCodec, FrameLimits};
use jwm::remote::profiles::{Connection, DesktopBackend, Profile, Store, Viewer};
use jwm::remote::quality::StreamQuality;
use jwm::remote::relay::{Endpoint, check_relay_config, run_relay_configured};
use jwm::remote::relay_setup::{
    RelayRoute, Role, current_remote_dir, default_desktop_key, relay_key_path,
};
use jwm::remote::resumable_control::ControlDuration;
use jwm::remote::session_env;
use jwm::remote::ssh::{SshOptions, run_ssh_with_gui_prompt, run_ssh_with_jpeg_override};
use jwm::remote::usability::{
    default_key_path, key_metadata, normalize_address, normalize_listen_address,
    normalize_relay_listen_address,
};
use jwm::remote::viewer_backend::{SeamlessInput, ViewerBackend};
use jwm::remote::window_position::WindowPosition;
use jwm::remote::window_size::WindowSize;
use jwm::remote::x11_capture::{
    CaptureArea, CaptureRegion, CaptureSource, ScalingPolicy, active_monitors,
};
use jwm::remote::x11_viewer::DEFAULT_ESCAPE_KEY;
use jwm::remote::{RemoteResult, messages::APPLICATION_VERSION, protocol::TRANSPORT_VERSION};
use std::path::{Path, PathBuf};

#[path = "jwm_remote_access_ui.rs"]
mod access_ui;
#[path = "jwm_remote_askpass.rs"]
mod askpass;
#[path = "jwm_remote_backup.rs"]
mod backup;
#[path = "jwm_remote_checks.rs"]
mod checks;
#[path = "jwm_remote_child.rs"]
mod child;
#[path = "jwm_remote_session.rs"]
mod managed_session;
#[path = "phone/mod.rs"]
mod phone;
#[path = "jwm_remote_phone_check.rs"]
mod phone_check;
#[path = "jwm_remote_picker.rs"]
mod picker;
#[path = "jwm_remote_picker_ui.rs"]
mod picker_ui;
#[path = "jwm_remote_relay_setup.rs"]
mod relay_cli;

const DEFAULT_JPEG_QUALITY_FLOOR: u8 = 40;
/// Default `--clipboard-file-limit`; matches `clipboard_sync::DEFAULT_FILE_LIMIT`.
const DEFAULT_CLIPBOARD_FILE_LIMIT: &str = "2G";

#[derive(Debug, Args, Default)]
struct RelayArgs {
    /// Connect out to a private relay. Match the viewer ID or the relay server’s --phone-id.
    ///
    /// A bare ID uses the default relay in $XDG_CONFIG_HOME/jwm/remote/relay.toml
    /// (written by enroll or invite --relay).
    #[arg(long, value_name = "ID[@HOST[:PORT]]")]
    relay: Option<RelayRoute>,
    /// Relay access key shared with the server, distinct from the private desktop key.
    /// Default: $XDG_CONFIG_HOME/jwm/remote/relay.key.
    #[arg(long, value_name = "PATH", requires = "relay")]
    relay_key_file: Option<PathBuf>,
}

impl RelayArgs {
    /// The desktop key: explicit, else the conventional relay key for this
    /// role and ID when it exists, else the classic default key path.
    fn desktop_key(&self, explicit: Option<PathBuf>, role: Role) -> std::io::Result<PathBuf> {
        if explicit.is_some() {
            return resolve_key_path(explicit);
        }
        if let Some(route) = &self.relay
            && let Ok(dir) = current_remote_dir()
            && let Some(path) = default_desktop_key(&dir, role, route.id())
        {
            return Ok(path);
        }
        resolve_key_path(None)
    }

    fn endpoint(&self, direct: Option<String>) -> RemoteResult<Endpoint> {
        let Some(route) = &self.relay else {
            return direct
                .map(Endpoint::Direct)
                .ok_or_else(|| profile_error("provide a host address or --relay").into());
        };
        let target = route.resolve(current_remote_dir)?;
        let key_file = match &self.relay_key_file {
            Some(path) => path.clone(),
            None => relay_key_path(&current_remote_dir()?),
        };
        Ok(Endpoint::Relay {
            target,
            key_file,
            lan: None,
        })
    }
}

#[derive(Debug, Args)]
struct DoctorProbeArgs {
    /// Test local hardware encoders and decoders with a synthetic frame.
    #[arg(long)]
    probe_video: bool,
    /// Test VA-API NV12 export and EGL import on one local DRM render node.
    #[arg(long, value_name = "RENDER_NODE")]
    probe_gpu_import: Option<PathBuf>,
    /// Verify VA-API sampling, the GPU fence and X11 DRI3 or Wayland DMA-BUF import.
    #[arg(long, value_name = "RENDER_NODE")]
    probe_gpu_present: Option<PathBuf>,
    /// Test same-device NV12 DMA-BUF import into the VA-API H.264 encoder.
    #[arg(long, value_name = "RENDER_NODE")]
    probe_gpu_encode: Option<PathBuf>,
    /// Test Wayland XRGB DMA-BUF conversion, resize and H.264 encoding with synthetic pixels.
    #[arg(long, value_name = "RENDER_NODE")]
    probe_gpu_capture: Option<PathBuf>,
}

/// Decoded-frame safety limits, independent of the viewport width policy.
#[derive(Debug, Clone, Args)]
struct FrameLimitArgs {
    /// Maximum decoded frame width (1..=16384; default 16384).
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=16384))]
    frame_max_width: Option<u16>,
    /// Maximum decoded frame height (1..=16384; default 16384).
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=16384))]
    frame_max_height: Option<u16>,
    /// Maximum decoded frame pixels (1..=67108864; default 67108864).
    /// SSH applies these limits to both the viewer and remote host.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=67108864))]
    frame_max_pixels: Option<u64>,
}

impl FrameLimitArgs {
    fn limits(&self) -> FrameLimits {
        let defaults = FrameLimits::default();
        FrameLimits {
            max_width: self.frame_max_width.unwrap_or(defaults.max_width),
            max_height: self.frame_max_height.unwrap_or(defaults.max_height),
            max_pixels: self.frame_max_pixels.unwrap_or(defaults.max_pixels),
        }
    }
}

/// Additional immutable source grants; never inferred from viewer requests.
#[derive(Debug, Clone, Default, Args)]
struct ShareArgs {
    /// Also grant this display (repeatable; max 32 sources total).
    #[arg(long, value_name = "NAME", value_parser = parse_monitor)]
    share_monitor: Vec<String>,
    /// Also grant this fixed root rectangle (repeatable).
    #[arg(long, value_name = "WxH+X+Y", value_parser = parse_region)]
    share_region: Vec<CaptureRegion>,
    /// Also grant the entire root, including every monitor.
    #[arg(long)]
    share_root: bool,
}

impl ShareArgs {
    fn is_empty(&self) -> bool {
        self.share_monitor.is_empty() && self.share_region.is_empty() && !self.share_root
    }

    fn areas(&self, initial: &CaptureArea) -> RemoteResult<Vec<CaptureArea>> {
        // Bound raw repetitions too, before building the unique catalog.
        if self.share_monitor.len() + self.share_region.len() + usize::from(self.share_root) > 31 {
            return Err(profile_error("at most 31 additional source grants are allowed").into());
        }
        let mut result = Vec::new();
        for area in self
            .share_monitor
            .iter()
            .cloned()
            .map(CaptureArea::Monitor)
            .chain(self.share_region.iter().copied().map(CaptureArea::Region))
            .chain(self.share_root.then_some(CaptureArea::Root))
        {
            if &area != initial && !result.contains(&area) {
                result.push(area);
            }
        }
        Ok(result)
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "jwm-remote",
    version,
    about = "JWM-to-JWM remote viewing and control over SSH, LAN or a private Internet relay",
    after_help = r#"When SSH login is available, start a temporary loopback host with a fresh key.
  jwm-remote ssh [USER@]HOST --grab-input
  jwm-remote ssh [USER@]HOST --wayland-desktop --grab-input

Moving to a new controller? Back up saved relay connections once, then restore
on any JWM machine. Both actions are also available in 'jwm-remote pick'.
  jwm-remote backup desktops.jwmremote
  jwm-remote restore desktops.jwmremote

Behind NAT, run a private Internet relay. Generate two different keys with
'jwm-remote keygen --output PATH'. Copy relay.key securely to all three machines.
Keep desktop.key on the two desktops only. Start the server, host and viewer in order.
  jwm-remote relay --listen 0.0.0.0:48221 --relay-key-file relay.key
  jwm-remote host --relay home@relay.example.org --relay-key-file relay.key --key-file desktop.key
  jwm-remote connect --relay home@relay.example.org --relay-key-file relay.key --key-file desktop.key --view-only

To add a computer, open 'jwm-remote pick' and press Ctrl+J. In a terminal,
use the controller's relay.key, then transfer the file and passphrase separately.
  jwm-remote invite office-pc --relay relay.example.org --output office.jwminvite --view-only
  jwm-remote enroll --file office.jwminvite         # on the new desktop
  jwm-remote host --relay office-pc --once           # share one session
  jwm-remote connect --relay office-pc --view-only   # on the controller

Check a phone route without granting access to the desktop, then share it.
  jwm-remote doctor --phone --relay home
  jwm-remote phone --relay home --remember --gui

For direct LAN access, check 'jwm-remote doctor' and create a private key with
'jwm-remote keygen'. Copy it securely to the other desktop.
  jwm-remote host --listen 0.0.0.0 --allow-lan
  jwm-remote connect HOST --view-only

Input needs host --allow-input. Clipboard requires explicit consent on both ends.
The default key is $XDG_CONFIG_HOME/jwm/remote.key or $HOME/.config/jwm/remote.key.
No command silently creates a key, opens LAN access, or enables clipboard sharing."#
)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Also report a failure as a desktop notification.
    ///
    /// For launching from a keyboard shortcut, where nobody sees the terminal.
    #[arg(long, global = true)]
    notify: bool,

    /// Emit one content-free terminal JSON record to stderr (human errors are unchanged).
    #[arg(long, global = true)]
    diagnostics_json: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Control selected JTerm sessions from a phone without sharing a desktop.
    Terminal {
        #[command(subcommand)]
        action: phone::terminal::Action,
    },
    /// Share this JWM desktop with phone browsers over HTTPS.
    Phone(phone::PhoneArgs),
    /// Manage paired browsers and automatic access after JWM X11 login.
    PhoneAccess {
        #[command(subcommand)]
        action: phone::access::Action,
    },
    /// Register and wake computers through this desktop's private LAN.
    Wake {
        #[command(subcommand)]
        action: phone::wake::Action,
    },
    /// Run a headless, authenticated rendezvous for two outbound connections.
    ///
    /// Give this server only the relay access key. Keep the separate desktop
    /// key on the two desktops. Use --listen 0.0.0.0:48221 on a public server.
    Relay {
        /// Local TCP address (default port 48221). Explicit port 0 selects a free port.
        #[arg(long, default_value = "127.0.0.1:48221", value_name = "LOCAL_HOST[:PORT]", value_parser = normalize_relay_listen_address)]
        listen: String,
        /// Required private relay access key file, created with keygen --output.
        #[arg(long, value_name = "PATH")]
        relay_key_file: PathBuf,
        /// Dedicated HTTPS address for a registered phone host, e.g. 0.0.0.0:8443.
        #[arg(long, requires = "phone_id", value_name = "IP:PORT")]
        phone_listen: Vec<std::net::SocketAddr>,
        /// Machine ID for the corresponding --phone-listen. Repeat both flags in the same order.
        #[arg(long, requires = "phone_listen", value_name = "ID")]
        phone_id: Vec<String>,
        /// Read additional dedicated phone ports from [phones] in TOML. SIGHUP reloads this file.
        #[arg(long, value_name = "PATH")]
        phone_routes_file: Option<PathBuf>,
        /// Validate the access key and phone mappings without binding or starting the relay.
        #[arg(long)]
        check_config: bool,
    },
    /// Start a viewer controlled by versioned JSON lines on standard input and output.
    Session(managed_session::SessionArgs),
    /// Choose a saved or recently seen desktop and check its TCP reachability.
    Pick(picker::PickerArgs),
    /// Inspect or explicitly cap received-file staging on this machine only.
    #[command(
        after_help = "No cap is enabled by default. SIZE is a positive byte count or binary K/M/G/T size, such as 512M or 1.5G.\nThis is a logical archive-byte admission cap shared by cooperating processes using the same private cache root, not a disk quota.\nstatus never creates or deletes files; set-limit never evicts copies; disable preserves accounting and files.\nNo setting is forwarded over SSH or saved in a connection profile."
    )]
    ClipboardStaging {
        #[command(subcommand)]
        action: ClipboardStagingAction,
    },
    /// Developer-only offline synthetic tile codec replay; emits JSON, opens no display.
    ReplayBenchmark {
        #[arg(long, default_value_t = 320, value_parser = clap::value_parser!(u16).range(1..=1920))]
        width: u16,
        #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u16).range(1..=1080))]
        height: u16,
        /// Measured frames per scene; total generated pixels are also bounded.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=300))]
        frames: u32,
        /// Separate warmup frames per scene; measured codec state starts fresh.
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(0..=30))]
        warmup: u32,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        #[arg(long, default_value_t = 75, value_parser = clap::value_parser!(u8).range(1..=100))]
        quality: u8,
    },
    /// Export exact offline replay RGB fixtures and tile baseline to a NEW directory.
    ReplayFixture {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 320, value_parser = clap::value_parser!(u16).range(1..=1920))]
        width: u16,
        #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u16).range(1..=1080))]
        height: u16,
        #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u32).range(1..=300))]
        frames: u32,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        #[arg(long, default_value_t = 75, value_parser = clap::value_parser!(u8).range(1..=100))]
        quality: u8,
    },
    /// Save, inspect and explicitly run named connection settings (no credentials).
    Profile {
        /// Existing private directory. Default: JWM config directory/remote-profiles.
        #[arg(long, global = true, value_name = "DIRECTORY")]
        directory: Option<PathBuf>,
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Generate a new private pre-shared key file (never overwrites).
    #[command(
        after_help = "First create the private parent directory yourself if needed. For the HOME default:\n  mkdir -p -m 700 \"$HOME/.config/jwm\"\n  jwm-remote keygen\nIf XDG_CONFIG_HOME is set, use \"$XDG_CONFIG_HOME/jwm\" instead.\nExisting directories are not repaired or chmodded. Copy the generated key only through a secure channel."
    )]
    Keygen {
        /// Default: the private JWM key path. Parent directory must already exist.
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Create an encrypted desktop invite file or print a one-line invite.
    #[command(after_help = relay_cli::INVITE_HELP)]
    Invite(relay_cli::InviteArgs),
    /// Join from an encrypted invitation or a one-line invite on standard input.
    #[command(after_help = relay_cli::ENROLL_HELP)]
    Enroll(relay_cli::EnrollArgs),
    /// Save a relay's desktop connections and keys in one passphrase-protected file.
    Backup {
        /// New file. Defaults to a timestamped .jwmremote file in Downloads.
        file: Option<PathBuf>,
        /// Choose a relay when more than one has saved connections.
        #[arg(long, value_name = "HOST[:PORT]")]
        relay: Option<String>,
    },
    /// Restore saved desktops on this controller. Never enables incoming access.
    Restore {
        /// Encrypted .jwmremote file from a trusted controller.
        file: PathBuf,
        /// Skip the post-restore relay check.
        #[arg(long)]
        offline: bool,
    },
    /// Share this desktop through the relay automatically in the graphical session.
    Autostart {
        #[command(subcommand)]
        action: relay_cli::AutostartAction,
    },
    /// Report local build and setup, with optional hardware codec tests.
    Doctor {
        /// Check the relay setup instead: keys, default relay, TCP, authentication and
        /// whether a host holds the ID (default: this machine's ID from relay.toml).
        #[arg(long = "relay", value_name = "ID[@HOST[:PORT]]", num_args = 0..=1)]
        relay_check: Option<Option<RelayRoute>>,
        /// Test this ID's public phone port and TLS 1.3 without sharing a desktop.
        /// Temporarily uses the route. Stop any existing phone share first.
        #[arg(long, requires = "relay_check", conflicts_with_all = ["key_file", "display", "viewer_backend", "viewer_wayland_display", "probe_video", "probe_gpu_import", "probe_gpu_present", "probe_gpu_encode", "probe_gpu_capture"])]
        phone: bool,
        /// Public phone DNS name or IPv4, if different from the relay host.
        #[arg(long, requires = "phone", value_name = "HOST", value_parser = phone::public_host)]
        public_host: Option<String>,
        /// Relay access key for doctor --relay (default: jwm/remote/relay.key).
        #[arg(long, value_name = "PATH", requires = "relay_check")]
        relay_key_file: Option<PathBuf>,
        /// Private key; defaults to the JWM key path shown in top-level help.
        #[arg(long, value_name = "PATH")]
        key_file: Option<PathBuf>,
        /// Local X11 display (defaults to DISPLAY); presence is not connectivity.
        #[arg(long, value_name = "DISPLAY")]
        display: Option<String>,
        /// Local viewer backend to check. Defaults to the desktop used by connect.
        #[arg(long, conflicts_with = "display")]
        viewer_backend: Option<ViewerBackend>,
        /// Native Wayland socket (defaults to the same socket as connect).
        #[arg(long, value_name = "SOCKET", conflicts_with = "display")]
        viewer_wayland_display: Option<String>,
        #[command(flatten)]
        probes: DoctorProbeArgs,
    },
    /// Share a JWM desktop directly or through an outbound relay connection.
    #[command(group(clap::ArgGroup::new("host_scroll_lease").args(["allow_wayland_pointer", "allow_wayland_control"]).multiple(false)))]
    Host {
        /// Local host IP/name, optionally with port (default 48221).
        ///
        /// Bare IPv6 uses the default port; use [IPv6]:PORT for another port.
        /// Non-loopback addresses still require --allow-lan. Explicit port 0
        /// asks the OS for a free port; use the printed listener port to connect.
        #[arg(
            long,
            default_value = "127.0.0.1:48221",
            value_name = "LOCAL_HOST[:PORT]",
            conflicts_with = "relay",
            value_parser = normalize_listen_address
        )]
        listen: String,

        /// Also accept authenticated viewers on this private IPv4 LAN, with the same desktop key.
        #[arg(long, requires = "relay", conflicts_with = "listen", value_name = "IP[:PORT]", value_parser = jwm::remote::lan::address)]
        lan_listen: Option<std::net::SocketAddrV4>,

        /// Share the default output (including calls) on request. Requires pactl and parec.
        #[arg(long, conflicts_with_all = ["window", "wayland_select"])]
        allow_audio: bool,

        #[command(flatten)]
        relay: RelayArgs,

        /// Private key; defaults to the JWM key path shown in top-level help.
        #[arg(long, value_name = "PATH", conflicts_with = "key_stdin")]
        key_file: Option<PathBuf>,

        /// Read one key line from standard input, and stop when it closes.
        ///
        /// This is how `jwm-remote ssh` starts a host: the key never touches
        /// a file, and the host ends with the SSH session that started it.
        #[arg(long, conflicts_with = "relay")]
        key_stdin: bool,

        /// X11 display to share (defaults to DISPLAY).
        ///
        /// `auto` uses the display of your running JWM session, which is what
        /// a host started over SSH needs; it is also used when DISPLAY is unset.
        /// `auto-single` requires exactly one identifiable JWM X11 desktop.
        #[arg(long, value_name = "DISPLAY|auto|auto-single")]
        display: Option<String>,

        /// Interactive upper frame-rate limit; unchanged areas are still suppressed.
        #[arg(long, default_value = "30", value_parser = parse_fps)]
        fps: u16,

        /// Allow H.264 hardware video. Scoped Wayland windows need an opt-in DMA-BUF capture device.
        #[arg(long, conflicts_with_all = ["window", "scroll_copy", "allow_static_lossless"])]
        allow_h264: bool,

        /// Allow mutually requested NVENC HEVC 4:4:4 for a desktop.
        #[arg(long, requires = "allow_h264", conflicts_with = "wayland_select")]
        allow_hevc444: bool,

        /// JPEG quality ceiling (default 85). Setting it selects JPEG unless hardware is explicitly allowed.
        #[arg(long, value_parser = parse_quality)]
        jpeg_quality: Option<u8>,

        /// Lowest quality used by ACK-driven adaptation (defaults to min(40, quality)).
        #[arg(
            long,
            value_parser = parse_quality,
            conflicts_with = "fixed_jpeg_quality"
        )]
        jpeg_quality_floor: Option<u8>,

        /// Disable ACK-driven quality adaptation and always use --jpeg-quality.
        #[arg(long)]
        fixed_jpeg_quality: bool,

        /// Ceiling on encoded width; default 0 fits the viewer up to native width.
        ///
        /// A viewer reports its window size and the host narrows below this
        /// automatically. A peer can never raise it.
        #[arg(long, default_value = "0", value_parser = parse_max_width)]
        max_width: u16,

        /// auto prefers JWM's Composite overlay and falls back to root.
        #[arg(long, default_value = "auto", value_parser = parse_capture_source)]
        capture_source: CaptureSource,

        /// Where frames are shrunk to the viewer's size: auto, gpu or cpu.
        ///
        /// Wayland desktop capture uses CPU resizing unless GPU capture
        /// is configured. cpu also disables DMA-BUF capture. On X11, gpu
        /// uses XRender and reads back only what is sent.
        /// auto does that except on NVIDIA's proprietary driver, where such
        /// reads can return a half-drawn frame. There the host checks a private
        /// pixmap readback against core GetImage and scales on the CPU.
        #[arg(long, default_value = "auto", value_parser = parse_scaling)]
        scaling: ScalingPolicy,

        /// Share one named monitor on X11 or JWM Wayland.
        ///
        /// The root spans every monitor, so on a dual 1920x1080 desk it is
        /// 3840x1080 and each display arrives at less than half the requested
        /// width. Re-resolved by name when the layout changes.
        #[arg(long, value_name = "NAME", conflicts_with = "region", value_parser = parse_monitor)]
        monitor: Option<String>,

        /// Share every active monitor separately and the combined desktop.
        /// Starts on the primary display unless --monitor specifies another.
        /// Discovers the displays each time the host starts.
        #[arg(long, conflicts_with_all = ["window", "region", "share_monitor", "share_region", "share_root", "wayland_select"])]
        share_all_monitors: bool,

        /// View one opaque X11 window instance; requires --once, without input or clipboard.
        #[arg(long, value_name = "XID", value_parser = parse_window_id, conflicts_with_all = ["monitor", "region", "share_monitor", "share_region", "share_root", "allow_input", "allow_clipboard"], requires = "once")]
        window: Option<u32>,

        #[command(flatten)]
        shares: ShareArgs,

        /// Share a fixed rectangle of the root, as WxH+X+Y.
        #[arg(long, value_name = "WxH+X+Y", value_parser = parse_region)]
        region: Option<CaptureRegion>,

        /// Permit binding beyond loopback.
        ///
        /// Traffic uses forward-secret encryption and pre-shared-key authentication.
        /// A leaked key file permits future impersonation; protect both endpoints.
        #[arg(long, conflicts_with = "relay")]
        allow_lan: bool,

        /// Permit the authenticated peer to inject keyboard and pointer input.
        #[arg(long)]
        allow_input: bool,

        /// Permit one live window instance to resize through native JWM authority.
        #[arg(long, requires_all = ["window", "once"])]
        allow_window_resize: bool,

        /// Share the JWM Wayland desktop for one session. Control, copies
        /// and sound require confirmation on the local physical keyboard.
        #[arg(long, requires = "once", group = "native_host_source", conflicts_with_all = [
            "display", "window", "capture_source", "wayland_select", "allow_window_resize",
            "wayland_resize_follow", "wayland_popups", "allow_wayland_keyboard", "allow_wayland_pointer",
            "allow_wayland_control", "allow_wayland_gestures", "allow_resumable_control",
            "max_wayland_control_duration", "allow_wayland_text", "allow_wayland_popup_pointer",
            "allow_wayland_scroll", "allow_wayland_horizontal_scroll",
        ])]
        wayland_desktop: bool,

        /// Require physical approval on the Wayland host even for view-only sharing.
        #[arg(long, requires = "wayland_desktop")]
        confirm_view: bool,

        /// Select live Wayland windows locally on one persistent connection.
        /// Plain view-only accepts comma-separated indices. Scoped modes take one index.
        #[arg(long, requires = "once", group = "native_host_source", conflicts_with_all = ["display", "window", "monitor", "region", "share_monitor", "share_region", "share_root", "allow_input", "allow_clipboard", "allow_window_resize", "key_stdin", "capture_source"])]
        wayland_select: bool,

        /// Keep a read-only selected Wayland source when the application changes size.
        /// No remote resize command, input permission, reselection or reconnect.
        #[arg(long, requires_all = ["wayland_select", "once"], conflicts_with_all = ["allow_input", "allow_clipboard", "allow_window_resize", "allow_wayland_keyboard", "allow_wayland_pointer", "allow_wayland_control", "allow_wayland_scroll", "allow_wayland_horizontal_scroll"])]
        wayland_resize_follow: bool,

        /// Include owned descendant xdg_popups inside the selected root canvas.
        /// The canvas is fixed unless --wayland-resize-follow is explicitly enabled.
        /// Explicit read-only capability; no output fallback or input.
        /// With --wayland-resize-follow, requires native combined capability v2.
        #[arg(long, requires_all = ["wayland_select", "once"], conflicts_with_all = ["allow_input", "allow_clipboard", "allow_window_resize", "allow_wayland_keyboard", "allow_wayland_pointer", "allow_wayland_control", "allow_wayland_scroll", "allow_wayland_horizontal_scroll"])]
        wayland_popups: bool,

        /// Permit a single explicitly requested, scoped Wayland keyboard lease.
        #[arg(long, requires_all = ["wayland_select", "once"], conflicts_with_all = ["allow_input", "allow_clipboard", "allow_window_resize"])]
        allow_wayland_keyboard: bool,

        /// Permit one scoped Wayland pointer lease (motion or atomic left click).
        #[arg(long, requires_all = ["wayland_select", "once"], conflicts_with_all = ["allow_wayland_keyboard", "allow_input", "allow_clipboard", "allow_window_resize"])]
        allow_wayland_pointer: bool,

        /// Permit one unified single-surface keyboard and pointer lease.
        #[arg(long, requires_all = ["wayland_select", "once"], conflicts_with_all = ["allow_wayland_keyboard", "allow_wayland_pointer", "allow_input", "allow_clipboard", "allow_window_resize"])]
        allow_wayland_control: bool,

        /// Permit explicitly requested modifier clicks and in-window Wayland dragging.
        #[arg(long, requires = "allow_wayland_control", conflicts_with_all = ["allow_resumable_control", "allow_static_lossless"])]
        allow_wayland_gestures: bool,

        /// Explicitly permit versioned pause/resume inside one fixed control lease.
        /// Requires a mutually opted-in client; never renews or regrants control.
        #[arg(long, requires_all = ["allow_wayland_control", "wayland_select", "once"], conflicts_with = "allow_static_lossless")]
        allow_resumable_control: bool,

        /// Explicit maximum control duration in seconds (30..=300; default 30).
        /// A client must request its own exact duration; excess requests are denied.
        #[arg(long, value_name = "SECONDS", value_parser = parse_control_duration, requires = "allow_resumable_control")]
        max_wayland_control_duration: Option<ControlDuration>,

        /// Permit one UTF-8 commit to the selected surface's existing clean IME context.
        #[arg(long, requires_all=["wayland_select","once"], conflicts_with_all=["allow_input","allow_clipboard","allow_window_resize","allow_wayland_keyboard","allow_wayland_pointer","allow_wayland_control","allow_wayland_scroll","allow_wayland_horizontal_scroll","wayland_popups","wayland_resize_follow"])]
        allow_wayland_text: bool,

        /// Experimental 30s isolated-seat atomic left clicks in one root/direct popup.
        /// Unlike --wayland-popups this permits input; GTK compatibility is not promised.
        #[arg(long, requires_all=["wayland_select","once"], conflicts_with_all=["allow_input","allow_clipboard","allow_window_resize","allow_wayland_keyboard","allow_wayland_pointer","allow_wayland_control","allow_wayland_text","allow_wayland_scroll","allow_wayland_horizontal_scroll","allow_static_lossless","wayland_popups","wayland_resize_follow","scroll_copy"])]
        allow_wayland_popup_pointer: bool,

        /// Allow bounded lossless repairs in read-only or explicit native keyboard/pointer sessions.
        #[arg(long, conflicts_with_all=["allow_input","allow_clipboard","allow_window_resize","allow_wayland_text"])]
        allow_static_lossless: bool,

        /// Experimentally encode exact bounded vertical screen shifts as copy plus changed pixels.
        /// Codec optimization only; grants no input or scrolling permission.
        #[arg(long)]
        scroll_copy: bool,

        /// Separately permit discrete vertical scroll on a pointer or unified lease.
        #[arg(long, requires = "host_scroll_lease")]
        allow_wayland_scroll: bool,

        /// Separately permit one-notch horizontal scroll; vertical permission does not imply it.
        #[arg(long, requires = "host_scroll_lease")]
        allow_wayland_horizontal_scroll: bool,

        /// Native Wayland socket for local selection (defaults to WAYLAND_DISPLAY).
        #[arg(long, value_name = "SOCKET", requires = "native_host_source")]
        wayland_display: Option<String>,

        /// Share the clipboard with the authenticated peer, both directions:
        /// text, images, and files copied in a file manager.
        ///
        /// Text marked secret by a password manager is never shared.
        #[arg(long)]
        allow_clipboard: bool,

        /// Narrow shared content; requires explicit clipboard consent.
        #[arg(long, default_value = "all", requires = "allow_clipboard")]
        clipboard_mode: ClipboardMode,

        /// Permitted direction, relative to the viewer and host.
        #[arg(long, default_value = "both", requires = "allow_clipboard")]
        clipboard_direction: ClipboardDirection,

        /// Largest file copy shared through the clipboard, such as 512M or
        /// 10G; 0 shares text and images only.
        #[arg(long, default_value = DEFAULT_CLIPBOARD_FILE_LIMIT, value_name = "SIZE", value_parser = parse_size)]
        clipboard_file_limit: u64,

        #[command(flatten)]
        frame_limits: FrameLimitArgs,

        /// Exit after the first connection ends (useful for tests/scripts).
        #[arg(long)]
        once: bool,

        // Internal status channel to the foreground stop control.
        #[arg(long, hide = true, requires_all = ["once", "relay"])]
        foreground_status: bool,

        /// Emit host pipeline statistics as JSON lines on stderr.
        #[arg(long)]
        stats_json: bool,
    },
    /// Open an X11 or locally approved JWM Wayland desktop through SSH.
    ///
    /// Starts a host on the other machine over SSH -- loopback only, for one
    /// session, with a fresh key handed over the SSH channel -- and opens it
    /// here through an SSH tunnel. Needs `jwm-remote` installed on both.
    /// The remote desktop defaults to X11. Use --wayland-desktop for JWM Wayland.
    Ssh {
        /// Stream quality preset. Auto fits the viewer and keeps existing encoder settings.
        #[arg(long, value_enum, default_value = "auto")]
        quality: StreamQuality,
        /// Emit local viewer and remote host telemetry as JSON lines on stderr.
        #[arg(long)]
        stats_json: bool,

        /// `[USER@]HOST` or a Host alias from your SSH configuration.
        #[arg(value_name = "[USER@]HOST")]
        destination: String,

        /// Host frame-rate ceiling (same range as host --fps).
        #[arg(long, value_parser = parse_fps)]
        fps: Option<u16>,

        /// Use JPEG for this session. SSH otherwise tries hardware HEVC 4:4:4 and H.264 in order.
        #[arg(long)]
        jpeg: bool,
        /// Use a 3.8 Mbit/s target for hardware HEVC or H.264; JPEG is the fallback.
        #[arg(long, conflicts_with_all = ["jpeg", "jpeg_quality"])]
        low_bandwidth: bool,
        /// Host adaptive JPEG quality ceiling (same range as host).
        #[arg(long, value_parser = parse_quality)]
        jpeg_quality: Option<u8>,
        /// Host encoded width ceiling; 0 fits the viewer to native width.
        #[arg(long, value_parser = parse_max_width)]
        max_width: Option<u16>,

        /// Request the remote JWM Wayland desktop. Someone must approve
        /// sharing on that computer with Ctrl+Shift+F12, even for view-only.
        #[arg(long)]
        wayland_desktop: bool,

        /// Wayland socket on the remote computer. Defaults to its WAYLAND_DISPLAY.
        #[arg(long, value_name = "SOCKET", requires = "wayland_desktop")]
        wayland_display: Option<String>,

        /// Share each monitor and the combined desktop on the remote computer.
        #[arg(long, conflicts_with_all = ["share_monitor", "share_region", "share_root"])]
        share_all_monitors: bool,

        /// Share one monitor by the remote X11 or Wayland output name.
        #[arg(long, value_name = "NAME", value_parser = parse_monitor)]
        monitor: Option<String>,

        #[command(flatten)]
        shares: ShareArgs,

        /// Watch only: the host is started without input control.
        #[arg(long)]
        view_only: bool,

        /// Click the viewer to grab local input; Ctrl+Super+F12 releases it.
        #[arg(long, conflicts_with = "view_only")]
        grab_input: bool,

        /// Leave the remote image to release input. Choose whether hovering or clicking acquires it.
        #[arg(long, value_enum, num_args = 0..=1, require_equals = true, default_missing_value = "hover", requires = "grab_input", conflicts_with = "view_only")]
        seamless_input: Option<SeamlessInput>,

        /// Base X keysym of the Ctrl+Super grab-release shortcut.
        #[arg(long, default_value = DEFAULT_ESCAPE_KEY, value_name = "KEYSYM")]
        escape_key: String,

        /// Share the clipboard with the other machine, both directions:
        /// text, images, and files copied in a file manager.
        #[arg(long)]
        clipboard: bool,

        /// Paste new remote copies locally without sharing this
        /// computer's clipboard. Defaults to text-images. Use =text for text
        /// only, =all to include files. The host must grant clipboard access.
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "text-images", value_name = "MODE", conflicts_with_all = ["clipboard", "clipboard_mode", "clipboard_direction"])]
        receive_clipboard: Option<ClipboardMode>,

        /// Narrow shared content; requires explicit clipboard consent.
        #[arg(long, default_value = "all", requires = "clipboard")]
        clipboard_mode: ClipboardMode,

        /// Permitted direction, relative to the viewer and host.
        #[arg(long, default_value = "both", requires = "clipboard")]
        clipboard_direction: ClipboardDirection,

        /// Largest file copy shared through the clipboard, such as 512M or
        /// 10G; 0 shares text and images only.
        #[arg(long, default_value = DEFAULT_CLIPBOARD_FILE_LIMIT, value_name = "SIZE", value_parser = parse_size)]
        clipboard_file_limit: u64,

        #[command(flatten)]
        frame_limits: FrameLimitArgs,

        /// Explicit local client size (max 8192 per axis, 16777216 pixels).
        /// The window manager may override this startup request.
        #[arg(long, value_name = "WIDTHxHEIGHT")]
        window_size: Option<WindowSize>,

        /// Best-effort local client origin X,Y; off-screen positions fall back.
        #[arg(long, value_name = "X,Y", allow_hyphen_values = true)]
        window_position: Option<WindowPosition>,

        /// Local X11 display for the viewer window (defaults to DISPLAY).
        #[arg(long, value_name = "DISPLAY")]
        display: Option<String>,

        /// Local window backend, x11 or wayland-desktop. Independent of the remote host.
        #[arg(long, value_parser = parse_ssh_viewer)]
        viewer_backend: Option<ViewerBackend>,

        /// Local compositor socket for --viewer-backend wayland-desktop.
        #[arg(
            long,
            value_name = "SOCKET",
            requires = "viewer_backend",
            conflicts_with = "display"
        )]
        viewer_wayland_display: Option<String>,

        /// Path of jwm-remote on the other machine (default: PATH, then the
        /// managed bundle). A leading ~/ is that machine's home.
        #[arg(long, value_name = "PATH")]
        remote_command: Option<String>,

        /// Extra ssh -o option, such as Port=2222; may be repeated.
        #[arg(long = "ssh-option", value_name = "OPTION")]
        ssh_options: Vec<String>,

        /// Scaling for the host and viewer. On X11, auto uses XRender except
        /// on NVIDIA's proprietary driver. Native Wayland desktop viewers
        /// can enlarge frames in the compositor. gpu prefers acceleration
        /// when available and cpu forces CPU scaling.
        #[arg(long, default_value = "auto", value_parser = parse_scaling)]
        scaling: ScalingPolicy,
    },
    /// Open a remote JWM desktop in an explicitly selected local viewer.
    #[command(group(clap::ArgGroup::new("native_viewer_mode")
        .args(["view_only", "wayland_keyboard", "wayland_pointer", "wayland_control", "wayland_text_stdin", "wayland_popup_pointer"]).multiple(false)))]
    #[command(group(clap::ArgGroup::new("viewer_scroll_lease").args(["wayland_pointer", "wayland_control"]).multiple(false)))]
    #[command(group(clap::ArgGroup::new("lossless_session_mode").args(["view_only", "wayland_keyboard", "wayland_pointer", "wayland_control"]).multiple(false)))]
    Connect {
        /// Stream quality preset. Auto fits the viewer and keeps existing encoder settings.
        #[arg(long, value_enum, default_value = "auto")]
        quality: StreamQuality,
        /// Emit viewer telemetry as JSON lines on stderr.
        #[arg(long)]
        stats_json: bool,

        /// Default to wayland-desktop on a compatible JWM Wayland desktop, x11
        /// elsewhere. Use wayland for an explicit scoped mode or view-only.
        #[arg(long, requires_if("wayland", "native_viewer_mode"))]
        viewer_backend: Option<ViewerBackend>,

        /// Native viewer Wayland socket; never an X11 display.
        #[arg(long, value_name = "SOCKET", requires = "viewer_backend")]
        viewer_wayland_display: Option<String>,
        /// Hostname/IP, optionally with port (default 48221). Use [IPv6%ZONE]:PORT for scoped IPv6.
        #[arg(value_name = "HOST[:PORT]", value_parser = normalize_address, required_unless_present = "relay", conflicts_with = "relay")]
        address: Option<String>,

        /// Prefer this private desktop IP when on its LAN. Unreachable addresses fall back to --relay.
        #[arg(long, requires = "relay", conflicts_with = "address", value_name = "IP[:PORT]", value_parser = jwm::remote::lan::address)]
        prefer_lan: Option<std::net::SocketAddrV4>,

        /// Request desktop sound for this session. Requires a compatible host with --allow-audio and local paplay.
        #[arg(long, conflicts_with_all = ["wayland_keyboard", "wayland_pointer", "wayland_control", "wayland_text_stdin", "wayland_popup_pointer", "static_lossless", "resize_source", "follow_source_size"])]
        audio: bool,

        #[command(flatten)]
        relay: RelayArgs,

        /// Use JPEG for this session instead of automatic hardware video.
        #[arg(long)]
        jpeg: bool,

        /// Open or close this endpoint's desktop viewer. Super+R also closes it while it holds input.
        #[arg(long)]
        toggle: bool,

        /// Cycle this viewer's shared sources. Opens it if needed.
        #[arg(long, requires = "toggle")]
        next_source: bool,

        /// Additional attempts after a proven transport drop and clean teardown.
        /// Applies to direct and relayed connections. No retries on startup, escape/close or host refusal.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=5))]
        reconnect_attempts: u8,

        /// Private key; defaults to the JWM key path shown in top-level help.
        #[arg(long, value_name = "PATH")]
        key_file: Option<PathBuf>,

        /// Explicit local client size (max 8192 per axis, 16777216 pixels).
        /// The window manager may override this startup request.
        #[arg(long, value_name = "WIDTHxHEIGHT")]
        window_size: Option<WindowSize>,

        /// Explicitly resize the authorized source once, after first presentation.
        #[arg(long, value_name = "WIDTHxHEIGHT", requires = "view_only", conflicts_with_all = ["reconnect_attempts", "clipboard", "grab_input"])]
        resize_source: Option<WindowSize>,

        /// Resize one authorized remote X11 window to follow this desktop viewer's client size.
        /// Explicit view-only mode, at most 4 requests/s; stops on refusal or timeout.
        #[arg(long, requires = "view_only", conflicts_with_all = ["resize_source", "wayland_keyboard", "wayland_pointer", "clipboard", "grab_input", "reconnect_attempts"])]
        follow_source_size: bool,

        /// Request keyboard-only control of the locally selected Wayland surface.
        /// No pointer, clipboard, input grab, reconnect, or saved authorization.
        #[arg(long, conflicts_with_all = ["view_only", "resize_source", "clipboard", "grab_input", "reconnect_attempts"])]
        wayland_keyboard: bool,

        /// Request a fresh-frame scoped pointer lease, not legacy pointer input.
        #[arg(long, conflicts_with_all = ["wayland_keyboard", "view_only", "resize_source", "clipboard", "grab_input", "reconnect_attempts"])]
        wayland_pointer: bool,

        /// Request one native single-surface keyboard and pointer lease.
        /// No drag, modifier-click, clipboard, reconnect or saved authorization.
        #[arg(long, requires = "viewer_backend", conflicts_with_all = ["wayland_keyboard", "wayland_pointer", "view_only", "resize_source", "follow_source_size", "clipboard", "grab_input", "reconnect_attempts"])]
        wayland_control: bool,

        /// Experimental JWM udev-only pointer-entry focus and shortcut handoff.
        /// Also opts into resumable-control; host must use --allow-resumable-control.
        /// Default 30s lease; no drag/modifier-click or pointer confinement.
        /// Leaving restores local control. After black-bar exit, fully leave/reenter.
        /// Entry requires released keys/buttons and a clean modifier/lock state.
        /// Unexpected focus changes (including compositor policy) end the session.
        /// Ctrl+Super+F12 ends the session permanently; no automatic regrant.
        #[arg(long, requires_all = ["wayland_control", "viewer_backend"], conflicts_with_all = ["static_lossless", "seamless_input", "view_only", "clipboard", "grab_input", "resize_source", "follow_source_size", "reconnect_attempts"])]
        wayland_seamless_input: bool,

        /// Explicit exact control duration in seconds (30..=300; default 30).
        /// Requires independent host approval; never renews during pause/resume.
        #[arg(long, value_name = "SECONDS", value_parser = parse_control_duration, requires = "wayland_seamless_input")]
        wayland_control_duration: Option<ControlDuration>,

        /// Read one exact UTF-8 text payload from stdin (1..=4000 bytes, no NUL).
        /// Requires a native Wayland viewer; no keyboard or clipboard fallback.
        #[arg(long, requires="viewer_backend", conflicts_with_all=["view_only","wayland_keyboard","wayland_pointer","wayland_control","wayland_scroll","wayland_horizontal_scroll","clipboard","grab_input","resize_source","follow_source_size","reconnect_attempts"])]
        wayland_text_stdin: bool,

        /// Experimental 30s root/direct-popup atomic left clicks, no input fallback.
        /// This is not read-only popup capture; GTK compatibility is not promised.
        #[arg(long, requires="viewer_backend", conflicts_with_all=["view_only","wayland_keyboard","wayland_pointer","wayland_control","wayland_text_stdin","wayland_scroll","wayland_horizontal_scroll","static_lossless","clipboard","grab_input","resize_source","follow_source_size","reconnect_attempts"])]
        wayland_popup_pointer: bool,

        /// Explicitly request bounded PNG repair of stable encoded RGB pixels.
        #[arg(long, requires="lossless_session_mode", conflicts_with_all=["wayland_text_stdin","clipboard","grab_input","resize_source","follow_source_size"])]
        static_lossless: bool,

        /// Separately request single-notch vertical scroll; never smooth or horizontal.
        #[arg(long, requires = "viewer_scroll_lease")]
        wayland_scroll: bool,

        /// Separately request one-notch horizontal scroll, without Shift translation.
        #[arg(long, requires = "viewer_scroll_lease")]
        wayland_horizontal_scroll: bool,

        /// Best-effort local client origin X,Y; off-screen positions fall back.
        #[arg(long, value_name = "X,Y", allow_hyphen_values = true)]
        window_position: Option<WindowPosition>,

        /// Local X11 display for the viewer window (defaults to DISPLAY).
        #[arg(long, value_name = "DISPLAY")]
        display: Option<String>,

        /// Never send local keyboard or pointer events.
        #[arg(long)]
        view_only: bool,

        /// Click the viewer to grab local input; Ctrl+Super+F12 releases it.
        #[arg(long, conflicts_with = "view_only")]
        grab_input: bool,

        /// Release input on leaving the remote image. Choose hover or click to acquire it.
        #[arg(long, value_enum, num_args = 0..=1, require_equals = true, default_missing_value = "hover", requires = "grab_input", conflicts_with = "view_only")]
        seamless_input: Option<SeamlessInput>,

        /// Base X keysym of the Ctrl+Super grab-release shortcut.
        ///
        /// Without Ctrl+Super, this key is forwarded to the remote as usual.
        #[arg(long, default_value = DEFAULT_ESCAPE_KEY, value_name = "KEYSYM")]
        escape_key: String,

        /// Share the clipboard with the host, both directions: text,
        /// images, and files copied in a file manager.
        ///
        /// The host must also be started with --allow-clipboard.
        #[arg(long)]
        clipboard: bool,

        /// Paste new remote copies locally without sharing this
        /// computer's clipboard. Defaults to text-images. Use =text for text
        /// only, =all to include files. The host must grant clipboard access.
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "text-images", value_name = "MODE", conflicts_with_all = ["clipboard", "clipboard_mode", "clipboard_direction", "resize_source", "follow_source_size", "wayland_keyboard", "wayland_pointer", "wayland_control", "wayland_text_stdin", "wayland_popup_pointer", "static_lossless"])]
        receive_clipboard: Option<ClipboardMode>,

        /// Narrow shared content; requires explicit clipboard consent.
        #[arg(long, default_value = "all", requires = "clipboard")]
        clipboard_mode: ClipboardMode,

        /// Permitted direction, relative to the viewer and host.
        #[arg(long, default_value = "both", requires = "clipboard")]
        clipboard_direction: ClipboardDirection,

        /// Largest file copy shared through the clipboard, such as 512M or
        /// 10G; 0 shares text and images only.
        #[arg(long, default_value = DEFAULT_CLIPBOARD_FILE_LIMIT, value_name = "SIZE", value_parser = parse_size)]
        clipboard_file_limit: u64,

        #[command(flatten)]
        frame_limits: FrameLimitArgs,

        /// Native Wayland desktop viewers use wp_viewporter for upscaling.
        /// On X11, auto uses XRender except on NVIDIA's proprietary driver.
        /// gpu prefers compositor or XRender scaling and cpu forces CPU scaling.
        #[arg(long, default_value = "auto", value_parser = parse_scaling)]
        scaling: ScalingPolicy,
    },
}

#[derive(Debug, Subcommand)]
enum ClipboardStagingAction {
    /// Read local cap and accounting without creating, deleting or repairing state.
    Status,
    /// Enable or replace the cap; refuses a limit below current reservations.
    SetLimit {
        /// Positive bytes or binary K/M/G/T size; use disable to remove the cap.
        #[arg(value_name = "SIZE", value_parser = parse_staging_limit)]
        size: u64,
    },
    /// Remove the cap, preserving accounting and all staged files.
    Disable,
}

#[derive(Debug, Subcommand)]
enum ProfileAction {
    /// Create the private profile directory explicitly; never changes existing permissions.
    Init,
    /// Save settings without connecting. Example: save desk -- ssh user@desk --view-only
    Save {
        name: String,
        #[arg(long)]
        replace: bool,
        /// A connect or ssh invocation, following --. No SSH options/commands are stored.
        #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
        connection: Vec<String>,
    },
    List,
    Show {
        name: String,
    },
    /// Start exactly the saved settings; optional flags only reduce permissions.
    Run {
        name: String,
        #[arg(long)]
        view_only: bool,
        #[arg(long)]
        no_clipboard: bool,
    },
    Remove {
        name: String,
    },
}

fn main() -> std::process::ExitCode {
    // The standalone helper also owns the hub, prompts and local viewer
    // controls. Resolve the session theme before the first dialog opens.
    if wayland_session() {
        jwm::config::set_backend_family(jwm::config::BackendFamily::Wayland);
    }
    if let Some(result) = askpass::maybe_run() {
        return result;
    }
    let cli = Cli::parse();
    let command = diagnostic_command(&cli.command);
    let result = run(cli.command);
    if cli.diagnostics_json {
        // Best effort only: diagnostics must never change the command outcome.
        let _ = emit_diagnostic(&mut std::io::stderr().lock(), command, &result);
    }
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("jwm-remote: {error}");
            if cli.notify {
                notify_failure(&error.to_string());
            }
            std::process::ExitCode::FAILURE
        }
    }
}

fn diagnostic_command(command: &Command) -> &'static str {
    match command {
        Command::Terminal { .. } => "terminal",
        Command::Phone(_) => "phone",
        Command::PhoneAccess { .. } => "phone_access",
        Command::Wake { .. } => "wake",
        Command::Relay { .. } => "relay",
        Command::Host { .. } => "host",
        Command::Connect { .. } => "connect",
        Command::Session(_) => "session",
        Command::Pick(_) => "pick",
        Command::Ssh { .. } => "ssh",
        Command::Keygen { .. } => "keygen",
        Command::Invite(_) => "invite",
        Command::Enroll(_) => "enroll",
        Command::Backup { .. } => "backup",
        Command::Restore { .. } => "restore",
        Command::Autostart { .. } => "autostart",
        Command::Doctor { .. } => "doctor",
        Command::ReplayBenchmark { .. } => "replay_benchmark",
        Command::ReplayFixture { .. } => "replay_fixture",
        Command::ClipboardStaging { action } => match action {
            ClipboardStagingAction::Status => "clipboard_staging_status",
            ClipboardStagingAction::SetLimit { .. } => "clipboard_staging_set_limit",
            ClipboardStagingAction::Disable => "clipboard_staging_disable",
        },
        Command::Profile { action, .. } => match action {
            ProfileAction::Init => "profile_init",
            ProfileAction::Save { .. } => "profile_save",
            ProfileAction::List => "profile_list",
            ProfileAction::Show { .. } => "profile_show",
            ProfileAction::Run { .. } => "profile_run",
            ProfileAction::Remove { .. } => "profile_remove",
        },
    }
}

fn emit_diagnostic(
    writer: &mut impl std::io::Write,
    command: &'static str,
    result: &RemoteResult<()>,
) -> std::io::Result<()> {
    #[derive(serde::Serialize)]
    struct Record {
        #[serde(rename = "type")]
        record_type: &'static str,
        schema_version: u8,
        command: &'static str,
        outcome: &'static str,
        #[serde(flatten)]
        failure: jwm::remote::client::FailureDiagnostic,
    }
    let failure = match result {
        Err(error) => jwm::remote::client::classify_failure(error.as_ref()),
        Ok(()) => jwm::remote::client::FailureDiagnostic {
            stage: None,
            category: "success",
            io_kind: None,
            peer_close_code: None,
            cleanup: "unknown",
            reconnect_certified: false,
        },
    };
    let record = Record {
        record_type: "jwm_remote_command_result",
        schema_version: 2,
        command,
        outcome: if result.is_ok() { "success" } else { "error" },
        failure,
    };
    let mut bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    writer.write_all(&bytes)
}

fn profile_error(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}

/// Expand the explicit receive-only gesture before profile validation,
/// connection identity and negotiation. No new protocol or saved-profile bit.
fn viewer_clipboard(
    enabled: bool,
    mode: ClipboardMode,
    direction: ClipboardDirection,
    receive: Option<ClipboardMode>,
) -> (bool, ClipboardMode, ClipboardDirection) {
    match receive {
        Some(scope) => (true, scope, ClipboardDirection::FromHost),
        None => (enabled, mode, direction),
    }
}

fn saved_desktop_backend(
    backend: Option<ViewerBackend>,
    wayland_socket: Option<&str>,
    x11_placement: bool,
) -> RemoteResult<Option<DesktopBackend>> {
    if wayland_socket.is_some() || backend == Some(ViewerBackend::Wayland) {
        return Err(profile_error(
            "profiles cannot store a Wayland socket or scoped window viewer",
        )
        .into());
    }
    match backend {
        None => Ok(None),
        Some(ViewerBackend::X11) => Ok(Some(DesktopBackend::X11)),
        Some(ViewerBackend::WaylandDesktop) if !x11_placement => {
            Ok(Some(DesktopBackend::WaylandDesktop))
        }
        _ => Err(profile_error("wayland-desktop cannot use an X11 display or position").into()),
    }
}

fn profile_from_command(command: Command) -> RemoteResult<Profile> {
    let (connection, viewer) = match command {
        Command::Connect {
            quality,
            stats_json,
            viewer_backend,
            viewer_wayland_display,
            reconnect_attempts,
            address,
            prefer_lan,
            audio,
            relay,
            jpeg,
            toggle,
            next_source: _,
            key_file,
            display,
            window_size,
            resize_source,
            follow_source_size,
            wayland_keyboard,
            wayland_pointer,
            wayland_control,
            wayland_seamless_input,
            wayland_control_duration,
            wayland_text_stdin,
            wayland_popup_pointer,
            static_lossless,
            wayland_scroll,
            wayland_horizontal_scroll,
            window_position,
            view_only,
            grab_input,
            seamless_input,
            escape_key,
            receive_clipboard,
            clipboard,
            clipboard_mode,
            clipboard_direction,
            clipboard_file_limit,
            frame_limits,
            scaling,
        } => {
            let (clipboard, clipboard_mode, clipboard_direction) = viewer_clipboard(
                clipboard,
                clipboard_mode,
                clipboard_direction,
                receive_clipboard,
            );
            if audio {
                return Err(profile_error(
                    "request sound for this connection only; profiles do not store --audio",
                )
                .into());
            }
            if stats_json {
                return Err(profile_error("profiles do not store --stats-json").into());
            }
            if jpeg {
                return Err(
                    profile_error("profiles do not store --jpeg; use connect directly").into(),
                );
            }
            if toggle {
                return Err(
                    profile_error("profiles do not store --toggle; use connect directly").into(),
                );
            }
            if wayland_seamless_input || wayland_control_duration.is_some() {
                return Err(profile_error("Wayland seamless input consent cannot be saved in a profile; use connect directly").into());
            }
            if seamless_input.is_some() {
                return Err(profile_error("seamless input consent cannot be saved in a profile; use connect or ssh directly").into());
            }
            if scaling != ScalingPolicy::Auto {
                return Err(profile_error(
                    "profiles do not store scaling overrides; use connect directly",
                )
                .into());
            }
            let desktop_backend = saved_desktop_backend(
                viewer_backend,
                viewer_wayland_display.as_deref(),
                display.is_some() || window_position.is_some(),
            )?;
            if wayland_keyboard
                || wayland_pointer
                || wayland_scroll
                || wayland_horizontal_scroll
                || wayland_control
                || wayland_text_stdin
                || wayland_popup_pointer
                || static_lossless
            {
                return Err(profile_error(
                    "Wayland input authorization cannot be saved in a profile",
                )
                .into());
            }
            if follow_source_size {
                return Err(profile_error("source-size following cannot be saved in a profile; consent is direct-connect only").into());
            }
            if resize_source.is_some() {
                return Err(
                    profile_error("explicit source resize cannot be saved in a profile").into(),
                );
            }
            if reconnect_attempts != 0 {
                return Err(profile_error(
                    "reconnect consent cannot be saved in a profile; use connect directly",
                )
                .into());
            }
            if key_file.as_ref().is_some_and(|path| !path.is_absolute()) {
                return Err(profile_error(
                    "saved key paths must be absolute (contents are never stored)",
                )
                .into());
            }
            let connection = match relay.endpoint(address)?.with_lan(prefer_lan)? {
                Endpoint::Direct(address) => Connection::Connect { address, key_file },
                Endpoint::Relay {
                    target,
                    key_file: relay_key_file,
                    lan,
                } => {
                    if !relay_key_file.is_absolute() {
                        return Err(profile_error("saved relay key paths must be absolute").into());
                    }
                    Connection::Relay {
                        target,
                        relay_key_file,
                        key_file,
                        prefer_lan: lan,
                    }
                }
            };
            (
                connection,
                Viewer {
                    desktop_backend,
                    quality,
                    display,
                    window_size,
                    window_position,
                    view_only,
                    grab_input,
                    escape_key,
                    clipboard,
                    clipboard_mode,
                    clipboard_direction,
                    clipboard_file_limit,
                    frame_max_width: frame_limits.frame_max_width,
                    frame_max_height: frame_limits.frame_max_height,
                    frame_max_pixels: frame_limits.frame_max_pixels,
                },
            )
        }
        Command::Ssh {
            viewer_backend,
            viewer_wayland_display,
            wayland_desktop,
            wayland_display,
            share_all_monitors,
            quality,
            stats_json,
            destination,
            monitor,
            shares,
            fps,
            jpeg,
            low_bandwidth,
            jpeg_quality,
            max_width,
            display,
            window_size,
            window_position,
            view_only,
            grab_input,
            seamless_input,
            escape_key,
            receive_clipboard,
            clipboard,
            clipboard_mode,
            clipboard_direction,
            clipboard_file_limit,
            frame_limits,
            remote_command,
            ssh_options,
            scaling,
        } => {
            let desktop_backend = saved_desktop_backend(
                viewer_backend,
                viewer_wayland_display.as_deref(),
                display.is_some() || window_position.is_some(),
            )?;
            let (clipboard, clipboard_mode, clipboard_direction) = viewer_clipboard(
                clipboard,
                clipboard_mode,
                clipboard_direction,
                receive_clipboard,
            );
            if stats_json {
                return Err(profile_error("profiles do not store --stats-json").into());
            }
            jwm::remote::ssh::validate_destination(&destination)?;
            if jpeg {
                return Err(profile_error("profiles do not store --jpeg; use ssh directly").into());
            }
            if seamless_input.is_some() {
                return Err(profile_error("seamless input consent cannot be saved in a profile; use connect or ssh directly").into());
            }
            if scaling != ScalingPolicy::Auto {
                return Err(profile_error(
                    "profiles do not store scaling overrides; use ssh directly",
                )
                .into());
            }
            if wayland_display.is_some() {
                return Err(profile_error(
                    "profiles do not store a remote Wayland socket; use ssh directly",
                )
                .into());
            }
            if share_all_monitors || !shares.is_empty() {
                return Err(profile_error("profiles do not store extra source grants; use ssh directly with --share-all-monitors/--share-monitor/--share-region/--share-root").into());
            }
            if remote_command.is_some() || !ssh_options.is_empty() {
                return Err(profile_error("profiles do not store SSH commands or arbitrary options; use an SSH config alias").into());
            }
            (
                Connection::Ssh {
                    destination,
                    wayland_desktop,
                    monitor,
                    fps,
                    jpeg_quality,
                    max_width,
                    low_bandwidth,
                },
                Viewer {
                    desktop_backend,
                    quality,
                    display,
                    window_size,
                    window_position,
                    view_only,
                    grab_input,
                    escape_key,
                    clipboard,
                    clipboard_mode,
                    clipboard_direction,
                    clipboard_file_limit,
                    frame_max_width: frame_limits.frame_max_width,
                    frame_max_height: frame_limits.frame_max_height,
                    frame_max_pixels: frame_limits.frame_max_pixels,
                },
            )
        }
        _ => return Err(profile_error("only connect and ssh commands can be saved").into()),
    };
    jwm::remote::x11_viewer::validate_escape_key(&viewer.escape_key)?;
    let profile = Profile {
        version: 1,
        connection,
        viewer,
    };
    // Reject control characters and unbounded strings even in manually edited JSON.
    let text = serde_json::to_value(&profile)?;
    fn check(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(value) => {
                value.len() <= 4096 && !value.chars().any(char::is_control)
            }
            serde_json::Value::Array(values) => values.iter().all(check),
            serde_json::Value::Object(values) => values.values().all(check),
            _ => true,
        }
    }
    if !check(&text) {
        return Err(profile_error(
            "profile strings must be bounded and contain no control characters",
        )
        .into());
    }
    Ok(profile)
}

/// Reuse the real CLI parser on every load: ranges/conflicts cannot drift.
fn command_from_profile(profile: &Profile) -> RemoteResult<Command> {
    fn add_key(args: &mut Vec<String>, flag: &str, path: Option<&Path>) -> RemoteResult<()> {
        if let Some(path) = path {
            args.extend([
                flag.to_owned(),
                path.to_str()
                    .ok_or_else(|| profile_error("profile key path must be UTF-8"))?
                    .to_owned(),
            ]);
        }
        Ok(())
    }

    let mut args = vec!["jwm-remote".to_owned()];
    match &profile.connection {
        Connection::Connect { address, key_file } => {
            args.extend(["connect".to_owned(), address.clone()]);
            add_key(&mut args, "--key-file", key_file.as_deref())?;
        }
        Connection::Relay {
            target,
            relay_key_file,
            key_file,
            prefer_lan,
        } => {
            args.extend([
                "connect".to_owned(),
                "--relay".to_owned(),
                target.to_string(),
            ]);
            add_key(&mut args, "--relay-key-file", Some(relay_key_file))?;
            add_key(&mut args, "--key-file", key_file.as_deref())?;
            if let Some(address) = prefer_lan {
                args.extend(["--prefer-lan".into(), address.to_string()]);
            }
        }
        Connection::Ssh {
            destination,
            wayland_desktop,
            monitor,
            fps,
            jpeg_quality,
            max_width,
            low_bandwidth,
        } => {
            args.extend(["ssh".to_owned(), destination.clone()]);
            if *wayland_desktop {
                args.push("--wayland-desktop".to_owned());
            }
            if *low_bandwidth {
                args.push("--low-bandwidth".to_owned());
            }
            if let Some(monitor) = monitor {
                args.extend(["--monitor".to_owned(), monitor.clone()]);
            }
            for (flag, value) in [
                ("--fps", fps.map(u64::from)),
                ("--jpeg-quality", jpeg_quality.map(u64::from)),
                ("--max-width", max_width.map(u64::from)),
            ] {
                if let Some(value) = value {
                    args.extend([flag.to_owned(), value.to_string()]);
                }
            }
        }
    }
    let viewer = &profile.viewer;
    if let Some(backend) = viewer.desktop_backend {
        let name = match backend {
            DesktopBackend::X11 => "x11",
            DesktopBackend::WaylandDesktop => "wayland-desktop",
        };
        args.extend(["--viewer-backend".to_owned(), name.to_owned()]);
    }
    if !viewer.quality.is_auto() {
        args.extend([
            "--quality".into(),
            viewer
                .quality
                .to_possible_value()
                .unwrap()
                .get_name()
                .into(),
        ]);
    }
    if let Some(position) = viewer.window_position {
        args.extend(["--window-position".to_owned(), position.to_string()]);
    }
    if let Some(size) = viewer.window_size {
        size.validate()?;
        args.extend(["--window-size".to_owned(), size.to_string()]);
    }
    for (flag, value) in [
        ("--frame-max-width", viewer.frame_max_width.map(u64::from)),
        ("--frame-max-height", viewer.frame_max_height.map(u64::from)),
        ("--frame-max-pixels", viewer.frame_max_pixels),
    ] {
        if let Some(value) = value {
            args.extend([flag.to_owned(), value.to_string()]);
        }
    }

    if let Some(display) = &viewer.display {
        args.extend(["--display".to_owned(), display.clone()]);
    }
    for (flag, enabled) in [
        ("--view-only", viewer.view_only),
        ("--grab-input", viewer.grab_input),
        ("--clipboard", viewer.clipboard),
    ] {
        if enabled {
            args.push(flag.to_owned());
        }
    }
    if viewer.clipboard {
        args.extend([
            "--clipboard-mode".to_owned(),
            viewer.clipboard_mode.to_string(),
            "--clipboard-direction".to_owned(),
            viewer.clipboard_direction.to_string(),
        ]);
    }
    args.extend([
        "--escape-key".to_owned(),
        viewer.escape_key.clone(),
        "--clipboard-file-limit".to_owned(),
        viewer.clipboard_file_limit.to_string(),
    ]);
    Ok(Cli::try_parse_from(args)?.command)
}

fn validated_profile(profile: Profile) -> RemoteResult<Profile> {
    if profile.version != 1 {
        return Err(profile_error("unsupported profile schema version").into());
    }
    let mut validated = profile_from_command(command_from_profile(&profile)?)?;
    // Disabled consent remains authoritative. Keep dormant narrowing without
    // synthesizing consent merely to round-trip through command-line parsing.
    if !profile.viewer.clipboard {
        validated.viewer.clipboard_mode = profile.viewer.clipboard_mode;
        validated.viewer.clipboard_direction = profile.viewer.clipboard_direction;
    }
    if validated.viewer.clipboard_file_limit != profile.viewer.clipboard_file_limit {
        return Err(profile_error(
            "profile clipboard limit cannot round-trip through the CLI size parser",
        )
        .into());
    }
    Ok(validated)
}

fn profile_directory(directory: Option<PathBuf>) -> RemoteResult<PathBuf> {
    Ok(match directory {
        Some(path) => path,
        None => resolve_key_path(None)?
            .parent()
            .ok_or_else(|| profile_error("missing config directory"))?
            .join("remote-profiles"),
    })
}

fn load_profiles(directory: &Path) -> RemoteResult<Vec<(String, Profile)>> {
    let store = match Store::open(directory) {
        Ok(store) => store,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    store
        .list()?
        .into_iter()
        .map(|name| Ok((name.clone(), validated_profile(store.load(&name)?)?)))
        .collect()
}

fn run_profile(directory: Option<PathBuf>, action: ProfileAction) -> RemoteResult<()> {
    let directory = profile_directory(directory)?;
    if matches!(action, ProfileAction::Init) {
        Store::init(&directory)?;
        println!("Initialized private profile directory: {directory:?}");
        return Ok(());
    }
    let store = Store::open(&directory)?;
    match action {
        ProfileAction::Init => unreachable!("handled before opening store"),
        ProfileAction::Save {
            name,
            replace,
            connection,
        } => {
            let cli =
                Cli::try_parse_from(std::iter::once("jwm-remote".to_owned()).chain(connection))?;
            let profile = validated_profile(profile_from_command(cli.command)?)?;
            store.save(&name, &profile, replace)?;
            println!("Saved profile {name}; no connection was started.");
        }
        ProfileAction::List => {
            for name in store.list()? {
                validated_profile(store.load(&name)?)?;
                println!("{name}");
            }
        }
        ProfileAction::Show { name } => println!(
            "{}",
            serde_json::to_string_pretty(&validated_profile(store.load(&name)?)?)?
        ),
        ProfileAction::Remove { name } => {
            store.remove(&name)?;
            println!("Removed profile {name}.");
        }
        ProfileAction::Run {
            name,
            view_only,
            no_clipboard,
        } => {
            let mut profile = validated_profile(store.load(&name)?)?;
            if view_only {
                profile.viewer.view_only = true;
                profile.viewer.grab_input = false;
            }
            if no_clipboard {
                profile.viewer.clipboard = false;
            }
            let command = command_from_profile(&profile)?;
            // Do not retain the store lock for the session lifetime.
            drop(store);
            return run(command);
        }
    }
    Ok(())
}

/// Show a failure through the desktop's notification service, best effort.
fn notify_failure(message: &str) {
    // The first line is the cause; the rest is advice for a terminal reader.
    let body: String = message
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end_matches("; the lines above say more")
        .chars()
        .take(300)
        .collect();
    let _ = std::process::Command::new("notify-send")
        .args([
            "--app-name=JWM Remote",
            "--icon=network-error",
            "Remote desktop failed",
            &body,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

fn resolve_key_path(explicit: Option<PathBuf>) -> std::io::Result<PathBuf> {
    explicit.map_or_else(
        || {
            default_key_path(
                std::env::var_os("XDG_CONFIG_HOME"),
                std::env::var_os("HOME"),
            )
        },
        Ok,
    )
}

/// Parse exact bytes without floating-point rounding at the u64 boundary.
fn parse_staging_limit(value: &str) -> Result<u64, String> {
    let invalid =
        || "expected positive whole bytes or a binary K/M/G/T size such as 512M or 1.5G".to_owned();
    let value = value.trim();
    if value.is_empty() || value.len() > 64 {
        return Err(invalid());
    }
    let split = value
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(value.len());
    let number = &value[..split];
    let unit = value[split..].trim().to_ascii_uppercase();
    let multiplier: u128 = match unit.as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        _ => return Err(invalid()),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > 18
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || (number.contains('.') && fraction.is_empty())
    {
        return Err(invalid());
    }
    let whole = whole.parse::<u64>().map_err(|_| invalid())?;
    let denominator = 10_u128.pow(fraction.len() as u32);
    let numerator = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u128>().map_err(|_| invalid())? * multiplier
    };
    if !numerator.is_multiple_of(denominator) {
        return Err("staging limit must resolve to a whole number of bytes".to_owned());
    }
    let bytes = u128::from(whole) * multiplier + numerator / denominator;
    let bytes = u64::try_from(bytes).map_err(|_| "staging limit exceeds u64 bytes".to_owned())?;
    if bytes == 0 {
        return Err("staging limit must be greater than zero; use clipboard-staging disable to remove the cap".to_owned());
    }
    Ok(bytes)
}

fn write_staging_status(
    writer: &mut impl std::io::Write,
    root: &Path,
    status: &StagingBudgetStatus,
) -> std::io::Result<()> {
    // Debug formatting escapes control characters in the local cache path.
    writeln!(writer, "Local clipboard staging root: {root:?}")?;
    match status.limit_bytes {
        Some(limit) => writeln!(writer, "Admission cap: {limit} bytes")?,
        None => writeln!(writer, "Admission cap: disabled (uncapped)")?,
    }
    writeln!(writer, "Reserved archive bytes: {}", status.reserved_bytes)?;
    writeln!(writer, "Reservations: {}", status.reservations)?;
    writeln!(
        writer,
        "Accounting: {}",
        if status.initialized {
            "initialized"
        } else {
            "not initialized (read-only inventory)"
        }
    )?;
    writeln!(
        writer,
        "Scope: cooperating processes using this cache root; not a filesystem quota."
    )
}

fn run_clipboard_staging(
    action: ClipboardStagingAction,
    root: &Path,
    writer: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let status = match action {
        ClipboardStagingAction::Status => clipboard_staging_budget::status(root)?,
        ClipboardStagingAction::SetLimit { size } => {
            let status = clipboard_staging_budget::set_limit(root, size)?;
            writeln!(
                writer,
                "Clipboard staging admission cap set; no files evicted."
            )?;
            status
        }
        ClipboardStagingAction::Disable => {
            let status = clipboard_staging_budget::disable(root)?;
            writeln!(
                writer,
                "Clipboard staging admission cap disabled; accounting and files preserved."
            )?;
            status
        }
    };
    write_staging_status(writer, root, &status)
}

/// Conditional backend conflicts must be checked before key lookup or connect.
fn validate_follow_source_cli(
    follow: bool,
    backend: ViewerBackend,
    wayland_display: Option<&str>,
) -> RemoteResult<()> {
    if follow
        && (backend == ViewerBackend::Wayland
            || (backend == ViewerBackend::X11 && wayland_display.is_some()))
    {
        return Err(profile_error(
            "--follow-source-size requires a direct X11 or wayland-desktop viewer",
        )
        .into());
    }
    Ok(())
}

fn run(command: Command) -> RemoteResult<()> {
    run_with_ssh_prompt(command, None)
}

// Choose a local window only when actually opening a connection. Parsing,
// saving or inspecting a profile must never open a display or change its
// permissions. Explicit placement and scoped input keep their own backends.
fn prefer_session_viewer(command: &mut Command, compatible: impl FnOnce() -> bool) {
    let selected = match command {
        Command::Session(args) => return args.prefer_session_viewer(compatible),
        Command::Connect {
            viewer_backend,
            viewer_wayland_display: None,
            display: None,
            window_position: None,
            wayland_keyboard: false,
            wayland_pointer: false,
            wayland_control: false,
            wayland_text_stdin: false,
            wayland_popup_pointer: false,
            wayland_scroll: false,
            wayland_horizontal_scroll: false,
            ..
        }
        | Command::Ssh {
            viewer_backend,
            viewer_wayland_display: None,
            display: None,
            window_position: None,
            ..
        }
        | Command::Doctor {
            viewer_backend,
            viewer_wayland_display: None,
            display: None,
            relay_check: None,
            ..
        } => viewer_backend,
        _ => return,
    };
    if selected.is_none() && compatible() {
        *selected = Some(ViewerBackend::WaylandDesktop);
    }
}

fn select_session_viewer(command: &mut Command) {
    prefer_session_viewer(command, || {
        #[cfg(feature = "remote-wayland")]
        {
            wayland_session() && jwm::remote::wayland_desktop::viewer_available()
        }
        #[cfg(not(feature = "remote-wayland"))]
        false
    });
}

fn run_with_ssh_prompt(mut command: Command, askpass: Option<&Path>) -> RemoteResult<()> {
    select_session_viewer(&mut command);
    match command {
        Command::Terminal { action } => phone::terminal::run(action),
        Command::Phone(args) => phone::run(args),
        Command::PhoneAccess { action } => phone::access::run(action),
        Command::Wake { action } => phone::wake::run(action),
        Command::Relay {
            listen,
            relay_key_file,
            phone_listen,
            phone_id,
            phone_routes_file,
            check_config,
        } => {
            if phone_listen.len() != phone_id.len() {
                return Err("provide one --phone-listen per --phone-id".into());
            }
            let routes = phone_listen.into_iter().zip(phone_id).collect::<Vec<_>>();
            let file = phone_routes_file.as_deref();
            if check_config {
                let count = check_relay_config(&listen, &relay_key_file, &routes, file)?;
                println!("Relay configuration OK: {count} phone routes. No ports opened.");
                return Ok(());
            }
            run_relay_configured(&listen, &relay_key_file, &routes, file)
        }
        Command::Pick(args) => picker::run_picker(args),
        Command::Session(args) => managed_session::run(args),
        Command::ClipboardStaging { action } => {
            run_clipboard_staging(action, &staging_root()?, &mut std::io::stdout().lock())?;
            Ok(())
        }
        Command::ReplayBenchmark {
            width,
            height,
            frames,
            warmup,
            seed,
            quality,
        } => {
            let report =
                jwm::remote::replay_benchmark::run(jwm::remote::replay_benchmark::ReplayConfig {
                    width,
                    height,
                    frames,
                    warmup,
                    seed,
                    quality,
                })?;
            serde_json::to_writer_pretty(std::io::stdout().lock(), &report)?;
            println!();
            Ok(())
        }
        Command::ReplayFixture {
            output,
            width,
            height,
            frames,
            seed,
            quality,
        } => {
            jwm::remote::replay_benchmark::export_fixture(
                jwm::remote::replay_benchmark::ReplayConfig {
                    width,
                    height,
                    frames,
                    warmup: 0,
                    seed,
                    quality,
                },
                &output,
            )?;
            println!("{}", output.join("manifest.json").display());
            Ok(())
        }
        Command::Profile { directory, action } => run_profile(directory, action),
        Command::Keygen { output } => {
            let output = resolve_key_path(output)?;
            if let Some(parent) = output.parent().filter(|path| !path.as_os_str().is_empty())
                && !parent.is_dir()
            {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound,
                    format!("key parent directory does not exist: {:?}. Create a private directory first (see keygen --help); nothing was created", parent)).into());
            }
            generate_key_file(&output)?;
            println!("Generated private remote key: {:?}", output);
            Ok(())
        }
        Command::Invite(args) => relay_cli::run_invite(args),
        Command::Enroll(args) => relay_cli::run_enroll(args),
        Command::Backup { file, relay } => backup::run_backup(file, relay),
        Command::Restore { file, offline } => backup::run_restore(&file, offline),
        Command::Autostart { action } => relay_cli::run_autostart(action),
        Command::Doctor {
            phone: true,
            relay_check: Some(route),
            relay_key_file,
            public_host,
            ..
        } => phone_check::run(route, relay_key_file, public_host),
        Command::Doctor {
            relay_check: Some(route),
            relay_key_file,
            key_file,
            ..
        } => relay_cli::run_relay_doctor(route, relay_key_file, key_file),
        Command::Doctor {
            key_file,
            display,
            viewer_backend,
            viewer_wayland_display,
            probes,
            ..
        } => run_doctor(
            resolve_key_path(key_file)?,
            display,
            viewer_backend.unwrap_or_default(),
            viewer_wayland_display,
            probes,
        ),
        Command::Host {
            listen,
            lan_listen,
            allow_audio,
            relay,
            key_file,
            key_stdin,
            display,
            fps,
            allow_h264,
            allow_hevc444,
            jpeg_quality,
            jpeg_quality_floor,
            fixed_jpeg_quality,
            max_width,
            capture_source,
            scaling,
            monitor,
            share_all_monitors,
            window,
            shares,
            region,
            allow_lan,
            allow_input,
            allow_window_resize,
            wayland_desktop,
            confirm_view,
            wayland_select,
            wayland_resize_follow,
            wayland_popups,
            allow_wayland_keyboard,
            allow_wayland_pointer,
            allow_wayland_control,
            allow_wayland_gestures,
            allow_resumable_control,
            max_wayland_control_duration,
            allow_wayland_text,
            allow_wayland_popup_pointer,
            allow_static_lossless,
            allow_wayland_scroll,
            allow_wayland_horizontal_scroll,
            scroll_copy,
            wayland_display,
            allow_clipboard,
            clipboard_mode,
            clipboard_direction,
            clipboard_file_limit,
            frame_limits,
            once,
            foreground_status,
            stats_json,
        } => {
            validate_control_lossless_cli(
                allow_static_lossless,
                allow_wayland_control,
                allow_wayland_scroll,
                allow_wayland_horizontal_scroll,
            )?;
            let key = if key_stdin {
                KeySource::Stdin
            } else {
                KeySource::File(relay.desktop_key(key_file, Role::Host)?)
            };
            let capture_source = if wayland_desktop {
                CaptureSource::WaylandDesktop
            } else {
                capture_source
            };
            let display = if wayland_select || wayland_desktop {
                None
            } else {
                resolve_host_display(display)?
            };
            let automatic_video = !wayland_select
                && window.is_none()
                && !scroll_copy
                && !allow_static_lossless
                && jpeg_quality.is_none()
                && jpeg_quality_floor.is_none()
                && !fixed_jpeg_quality;
            let jpeg_quality = jpeg_quality.unwrap_or(85);
            let jpeg_quality_floor = resolve_quality_floor(jpeg_quality, jpeg_quality_floor)?;
            let mut capture_area = match (window, monitor, region) {
                (Some(id), _, _) => CaptureArea::Window(id),
                (None, Some(name), _) => CaptureArea::Monitor(name),
                (None, None, Some(region)) => CaptureArea::Region(region),
                (None, None, None) => CaptureArea::Root,
            };
            let shared_sources = if share_all_monitors {
                let monitors = if wayland_desktop {
                    desktop_monitors(true, wayland_display.as_deref())?
                } else {
                    active_monitors(display.as_deref())?
                };
                let (initial, others) = all_monitor_grants(
                    &capture_area,
                    monitors.into_iter().map(|m| m.name).collect(),
                )?;
                capture_area = initial;
                others
            } else {
                shares.areas(&capture_area)?
            };
            run_host_with_approval(
                HostOptions {
                    max_control_duration: max_wayland_control_duration.unwrap_or_default(),
                    listen: relay.endpoint(Some(listen))?.with_lan(lan_listen)?,
                    key,
                    display,
                    fps,
                    jpeg_quality,
                    jpeg_quality_floor,
                    fixed_jpeg_quality,
                    max_width,
                    capture_source,
                    capture_area,
                    shared_sources,
                    scaling,
                    allow_lan,
                    allow_input,
                    allow_window_resize,
                    wayland_select,
                    wayland_resize_follow,
                    wayland_popups,
                    allow_wayland_keyboard,
                    allow_wayland_pointer,
                    allow_wayland_control,
                    allow_wayland_gestures,
                    allow_resumable_control,
                    allow_wayland_text,
                    allow_wayland_popup_pointer,
                    allow_static_lossless,
                    allow_wayland_scroll,
                    allow_wayland_horizontal_scroll,
                    scroll_copy,
                    wayland_display,
                    allow_clipboard,
                    clipboard_mode,
                    clipboard_direction,
                    clipboard_file_limit,
                    frame_limits: frame_limits.limits(),
                    once,
                    stats_json,
                },
                allow_h264 || automatic_video,
                allow_hevc444 || (automatic_video && !allow_h264),
                allow_audio,
                confirm_view,
                if foreground_status {
                    child::report_progress
                } else {
                    |_| {}
                },
            )
        }
        Command::Ssh {
            viewer_backend,
            viewer_wayland_display,
            wayland_desktop,
            wayland_display,
            share_all_monitors,
            quality,
            stats_json,
            destination,
            fps,
            jpeg,
            low_bandwidth,
            jpeg_quality,
            max_width,
            monitor,
            shares,
            view_only,
            grab_input,
            seamless_input,
            escape_key,
            receive_clipboard,
            clipboard,
            clipboard_mode,
            clipboard_direction,
            clipboard_file_limit,
            frame_limits,
            display,
            window_size,
            window_position,
            remote_command,
            ssh_options,
            scaling,
        } => {
            let (clipboard, clipboard_mode, clipboard_direction) = viewer_clipboard(
                clipboard,
                clipboard_mode,
                clipboard_direction,
                receive_clipboard,
            );
            let initial = monitor
                .clone()
                .map_or(CaptureArea::Root, CaptureArea::Monitor);
            let shared_sources = shares.areas(&initial)?;
            let transport = if wayland_desktop {
                "ssh-wayland"
            } else {
                "ssh"
            };
            let history_target = format!("{transport}:{destination}");
            let options = SshOptions {
                wayland_desktop,
                wayland_display,
                share_all_monitors,
                viewer_backend: viewer_backend.unwrap_or_default(),
                viewer_wayland_display,
                quality,
                stats_json,
                destination,
                fps,
                jpeg_quality,
                max_width,
                low_bandwidth,
                ssh_options,
                remote_command,
                monitor,
                shared_sources,
                display,
                window_size,
                window_position,
                view_only,
                grab_input,
                seamless_input,
                clipboard,
                clipboard_mode,
                clipboard_direction,
                clipboard_file_limit,
                frame_limits: frame_limits.limits(),
                escape_key,
                scaling,
            };
            with_outbound_history(history_target, || match askpass {
                Some(helper) => run_ssh_with_gui_prompt(options, jpeg, helper),
                None => run_ssh_with_jpeg_override(options, jpeg),
            })
        }
        command @ Command::Connect { .. } => run_connect(command, None).map(|_| ()),
    }
}

fn run_connect(command: Command, waiting_for: Option<String>) -> RemoteResult<bool> {
    let Command::Connect {
        jpeg,
        audio,
        toggle,
        next_source,
        ..
    } = command
    else {
        unreachable!("only desktop connections use the direct viewer");
    };
    let (options, reconnect_attempts) = connect_options(command)?;
    let history_target = options.address.history_target();
    let preferred = jwm::remote::client::ClientMedia {
        codec: if jpeg || !cfg!(feature = "remote-h264") {
            FrameCodec::JpegTiles
        } else {
            FrameCodec::Hevc444
        },
        audio,
    };
    with_outbound_history(history_target, || {
        if toggle {
            run_client_toggling_with_video_codec(
                options,
                reconnect_attempts,
                preferred,
                next_source,
            )?;
        } else if let Some(target) = waiting_for {
            return jwm::remote::client::run_client_with_progress(
                options,
                reconnect_attempts,
                preferred,
                move |updates| picker_ui::wait_for_connection(&target, updates),
            );
        } else {
            run_client_reconnecting_with_video_codec(options, reconnect_attempts, preferred)?;
        }
        Ok(true)
    })
}

fn wayland_session() -> bool {
    match std::env::var("XDG_SESSION_TYPE") {
        Ok(s) if s.eq_ignore_ascii_case("wayland") => true,
        Ok(s) if s.eq_ignore_ascii_case("x11") => false,
        _ => std::env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty()),
    }
}

fn desktop_monitors(
    wayland: bool,
    display: Option<&str>,
) -> RemoteResult<Vec<jwm::remote::x11_capture::ActiveMonitor>> {
    if wayland {
        #[cfg(feature = "remote-wayland")]
        return jwm::remote::wayland_desktop::active_monitors(display);
        #[cfg(not(feature = "remote-wayland"))]
        return Err("Install jwm-remote with remote-wayland to share JWM Wayland outputs.".into());
    }
    active_monitors(display)
}

fn all_monitor_grants(
    initial: &CaptureArea,
    mut names: Vec<String>,
) -> RemoteResult<(CaptureArea, Vec<CaptureArea>)> {
    if names.is_empty() || names.len() >= jwm::remote::source_session::MAX_GRANTED_SOURCES {
        return Err(profile_error("share all requires 1–31 active monitors").into());
    }
    let first = match initial {
        CaptureArea::Root => 0,
        CaptureArea::Monitor(name) => names
            .iter()
            .position(|m| m.eq_ignore_ascii_case(name))
            .ok_or_else(|| profile_error(&format!("initial monitor {name:?} is unavailable")))?,
        _ => return Err(profile_error("share all requires a desktop or monitor").into()),
    };
    let initial = CaptureArea::Monitor(names.remove(first));
    let mut others: Vec<_> = names.into_iter().map(CaptureArea::Monitor).collect();
    if !others.is_empty() {
        others.push(CaptureArea::Root);
    }
    Ok((initial, others))
}

/// The display a host shares: as given, else DISPLAY, else -- and always for
/// `auto` -- the display of the user's running JWM session. GUI background
/// sharing uses `auto-single` to avoid selecting another graphical login.
fn resolve_host_display(display: Option<String>) -> RemoteResult<Option<String>> {
    let from_environment = || {
        std::env::var("DISPLAY")
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let single = display.as_deref() == Some("auto-single");
    match display {
        Some(display) if !single && display != "auto" => return Ok(Some(display)),
        None if from_environment().is_some() => return Ok(None),
        _ => {}
    }
    let session = if single {
        session_env::discover_single()?
    } else {
        session_env::discover()?
    };
    eprintln!(
        "jwm-remote: using DISPLAY {} of your JWM session (pid {})",
        session.display, session.pid
    );
    if let Some(xauthority) = &session.xauthority {
        // x11rb reads the cookie path from the environment only.
        // SAFETY: still single-threaded here; no thread has been started
        // that could read the environment concurrently.
        unsafe { std::env::set_var("XAUTHORITY", xauthority) };
    }
    if single && !session_env::jwm_desktop(Some(&session.display)) {
        return Err(profile_error("Cannot confirm this JWM X11 desktop. Use Share one session to choose a desktop explicitly.").into());
    }
    Ok(Some(session.display))
}

fn run_doctor(
    key_file: PathBuf,
    display: Option<String>,
    backend: ViewerBackend,
    wayland_display: Option<String>,
    probes: DoctorProbeArgs,
) -> RemoteResult<()> {
    println!("jwm-remote {} local preflight", env!("CARGO_PKG_VERSION"));
    println!("Local protocol: transport {TRANSPORT_VERSION}, application {APPLICATION_VERSION}");
    println!(
        "Build features: remote-x11=true remote-wayland={} remote-h264={} remote-fast-jpeg={}",
        capabilities::NATIVE_WAYLAND,
        capabilities::HARDWARE_VIDEO,
        capabilities::FAST_JPEG
    );
    println!("Peer compatibility: run doctor on both peers and compare protocol versions");
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
    println!("Session type: {session:?}; selected viewer: {backend}");

    backend
        .validate_wayland_display(wayland_display.as_deref())
        .map_err(profile_error)?;
    let display_ok = match backend {
        ViewerBackend::X11 => {
            let display = display
                .clone()
                .or_else(|| std::env::var("DISPLAY").ok())
                .filter(|value| !value.trim().is_empty());
            println!(
                "DISPLAY: {:?} (not opened)",
                display.as_deref().unwrap_or("missing")
            );
            // Over SSH, the host can locate a local X11 JWM session.
            let session_display = display
                .is_none()
                .then(|| session_env::discover().ok())
                .flatten();
            if let Some(found) = &session_display {
                println!(
                    "JWM session: DISPLAY {:?} (pid {}); used by host --display auto",
                    found.display, found.pid
                );
            }
            if display.is_none() && session_display.is_none() {
                println!("FAIL: provide an X11 display or select the native Wayland viewer");
                false
            } else {
                println!("X11 capture scopes: root, overlay, monitor, region and view-only window");
                true
            }
        }
        ViewerBackend::Wayland | ViewerBackend::WaylandDesktop => {
            use std::os::unix::fs::FileTypeExt;
            match capabilities::viewer_wayland_socket(wayland_display.as_deref()) {
                Ok(path) => {
                    let exists = path
                        .metadata()
                        .is_ok_and(|info| info.file_type().is_socket());
                    let check = if probes.probe_gpu_present.is_some() {
                        "off-screen GPU import requested"
                    } else {
                        "metadata only"
                    };
                    println!("Wayland socket: {path:?}; exists={exists} ({check})");
                    if backend == ViewerBackend::WaylandDesktop {
                        println!(
                            "Native Wayland desktop viewer: keyboard, mouse, display switching and optional clipboard"
                        );
                        println!("Viewing does not require local image copy capture.");
                        println!(
                            "Hosting with jwm-remote host --wayland-desktop --once requires JWM wayland-udev with image copy capture enabled."
                        );
                        println!(
                            "Control, clipboard and audio require confirmation on the JWM Wayland host."
                        );
                    } else {
                        println!(
                            "Native viewer: view-only or one scoped keyboard, pointer, control, text or popup mode"
                        );
                        println!("Wayland capture scope: one selected surface with JPEG tiles");
                    }
                    if capabilities::HARDWARE_VIDEO && backend == ViewerBackend::WaylandDesktop {
                        println!(
                            "Try --probe-gpu-capture RENDER_NODE on the host and \
                             --probe-gpu-present RENDER_NODE on the viewer with synthetic pixels."
                        );
                        println!(
                            "For H.264 capture of one full output, set JWM_REMOTE_GPU_CAPTURE \
                             to the compositor's render node and use host --wayland-desktop \
                             --once --allow-h264. Crops and switchable shares use SHM."
                        );
                        println!(
                            "Set JWM_REMOTE_GPU_PRESENT on the viewer for same-device \
                             Wayland DMA-BUF presentation. Check --stats-json during a session."
                        );
                    } else if capabilities::HARDWARE_VIDEO {
                        println!(
                            "Wayland GPU capture can use H.264 for a fixed view-only surface. \
                             Set JWM_REMOTE_GPU_CAPTURE and use host --wayland-select --allow-h264. \
                             The source probes same-device DMA-BUF and VA-API compatibility."
                        );
                    }
                    exists
                }
                Err(error) => {
                    println!("FAIL: {error}");
                    false
                }
            }
        }
    };
    if probes.probe_video {
        for codec in capabilities::HARDWARE_CODECS {
            for (direction, result) in [
                ("encode", capabilities::probe_encoder(codec)),
                ("decode", capabilities::probe_decoder(codec)),
            ] {
                match result {
                    Ok(device) => {
                        println!("{} {direction}: {device} test frame passed", codec.name())
                    }
                    Err(error) => println!("{} {direction}: unavailable ({error})", codec.name()),
                }
            }
        }
    } else {
        println!("Hardware codec runtime: use --probe-video to test a local frame");
    }
    if let Some(node) = probes.probe_gpu_import {
        match capabilities::probe_gpu_import(&node) {
            Ok(summary) => println!("GPU import: {summary}"),
            Err(error) => println!("GPU import unavailable on {node:?} ({error})"),
        }
    }
    if let Some(node) = probes.probe_gpu_present {
        let summary = match backend {
            ViewerBackend::X11 => capabilities::probe_gpu_present(&node, display.as_deref())?,
            ViewerBackend::Wayland | ViewerBackend::WaylandDesktop => {
                capabilities::probe_wayland_gpu_present(&node, wayland_display.as_deref())?
            }
        };
        println!("GPU present: {summary}");
    }
    if let Some(node) = probes.probe_gpu_encode {
        println!(
            "GPU encode import: {}",
            capabilities::probe_gpu_encode(&node)?
        );
    }
    if let Some(node) = probes.probe_gpu_capture {
        println!("GPU capture: {}", capabilities::probe_gpu_capture(&node)?);
    }
    println!("Key path: {:?}", key_file);
    let key_ok = match key_metadata(&key_file, unsafe { libc::geteuid() }) {
        Ok(summary) => {
            println!("Key metadata: {summary}");
            true
        }
        Err(error) => {
            println!("FAIL: key metadata: {error}");
            println!("See keygen --help or select an existing private key with --key-file.");
            false
        }
    };
    println!(
        "A connected session reports the selected source, capture mode, codec and negotiated limits."
    );
    if display_ok && key_ok {
        println!("Local setup checks passed.");
        Ok(())
    } else {
        Err(std::io::Error::other("local preflight found setup problems").into())
    }
}

fn parse_fps(value: &str) -> Result<u16, String> {
    parse_range(value, 1, 60, "fps")
}

fn parse_quality(value: &str) -> Result<u8, String> {
    parse_range(value, 1, 100, "JPEG quality")
}

fn resolve_quality_floor(maximum: u8, explicit_floor: Option<u8>) -> Result<u8, String> {
    let floor = explicit_floor.unwrap_or(maximum.min(DEFAULT_JPEG_QUALITY_FLOOR));
    if floor > maximum {
        return Err(format!(
            "JPEG quality floor {floor} exceeds the configured maximum {maximum}"
        ));
    }
    Ok(floor)
}

fn parse_max_width(value: &str) -> Result<u16, String> {
    let parsed = value
        .parse::<u16>()
        .map_err(|error| format!("max width must be an integer: {error}"))?;
    if parsed == 0 || (320..=16_384).contains(&parsed) {
        Ok(parsed)
    } else {
        Err("max width must be 0 or between 320 and 16384".into())
    }
}

fn parse_capture_source(value: &str) -> Result<CaptureSource, String> {
    value.parse()
}

fn parse_ssh_viewer(value: &str) -> Result<ViewerBackend, String> {
    match value.parse::<ViewerBackend>()? {
        ViewerBackend::Wayland => Err("SSH viewer must be x11 or wayland-desktop".into()),
        backend => Ok(backend),
    }
}

fn parse_scaling(value: &str) -> Result<ScalingPolicy, String> {
    value.parse()
}

fn parse_monitor(value: &str) -> Result<String, String> {
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err("monitor name must be 1..256 bytes without control characters".into());
    }
    Ok(value.to_owned())
}

fn parse_region(value: &str) -> Result<CaptureRegion, String> {
    value.parse()
}

fn parse_range<T>(value: &str, min: T, max: T, label: &str) -> Result<T, String>
where
    T: std::str::FromStr + PartialOrd + Copy + std::fmt::Display,
    T::Err: std::fmt::Display,
{
    let parsed = value
        .parse::<T>()
        .map_err(|error| format!("{label} must be an integer: {error}"))?;
    if parsed < min || parsed > max {
        return Err(format!("{label} must be between {min} and {max}"));
    }
    Ok(parsed)
}

/// Accept xwininfo-style hexadecimal IDs or unsigned decimal IDs.
fn parse_window_id(value: &str) -> Result<u32, String> {
    let parsed = if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16)
    } else {
        value.parse::<u32>()
    };
    parsed
        .ok()
        .filter(|id| *id != 0)
        .ok_or_else(|| "window XID must be a nonzero decimal or hexadecimal integer".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn phone_checks_require_a_relay_and_do_not_accept_desktop_or_input_options() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(
                ["jwm-remote", "doctor"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        assert!(parse(&["--phone", "--relay", "pc"]).is_ok());
        assert!(
            parse(&[
                "--relay",
                "pc@relay.example.org",
                "--phone",
                "--public-host",
                "phone.example.org"
            ])
            .is_ok()
        );
        for invalid in [
            "--phone",
            "--relay pc --public-host relay.example.org",
            "--relay pc --phone --public-host https://example.org",
            "--relay pc --phone --key-file desktop.key",
            "--relay pc --phone --allow-input",
            "--relay pc --phone --display :0",
            "--relay pc --phone --probe-video",
            "--relay pc --phone --probe-gpu-capture /dev/dri/renderD128",
        ] {
            assert!(
                parse(&invalid.split_whitespace().collect::<Vec<_>>()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn relay_routes_accept_default_keys_and_default_to_no_desktop_listener() {
        let route = [
            "--relay",
            "home@relay.example.org",
            "--relay-key-file",
            "/keys/relay",
        ];
        for verb in ["host", "connect", "session"] {
            let parse = |args: &[&str]| {
                Cli::try_parse_from(["jwm-remote", verb].into_iter().chain(args.iter().copied()))
            };
            assert!(parse(&route).is_ok(), "{verb}");
            assert!(parse(&route[..2]).is_ok(), "{verb} with default relay key");
            assert!(
                parse(&["--relay", "home"]).is_ok(),
                "{verb} with default server"
            );
            assert!(parse(&["--relay", "bad/id"]).is_err());
            assert!(parse(&route[2..]).is_err());
            if verb == "host" {
                for extra in [
                    &["--allow-lan"][..],
                    &["--listen", "127.0.0.1"],
                    &["--key-stdin"],
                ] {
                    assert!(parse(&[route.as_slice(), extra].concat()).is_err());
                }
                let Command::Host {
                    listen,
                    relay,
                    allow_lan,
                    lan_listen,
                    allow_audio,
                    allow_input,
                    allow_clipboard,
                    ..
                } = parse(&route[..2]).unwrap().command
                else {
                    unreachable!();
                };
                assert!(!allow_lan && !allow_input && !allow_clipboard && !allow_audio);
                assert_eq!(lan_listen, None);
                let Endpoint::Relay {
                    target, key_file, ..
                } = relay.endpoint(Some(listen)).unwrap()
                else {
                    panic!("an omitted access key must not select the direct listener");
                };
                assert_eq!(target.as_str(), "home@relay.example.org:48221");
                assert_eq!(key_file, current_remote_dir().unwrap().join("relay.key"));
            } else {
                assert!(parse(&[]).is_err());
                assert!(parse(&[route.as_slice(), &["desktop"]].concat()).is_err());
            }
        }
        assert!(Cli::try_parse_from(["jwm-remote", "relay"]).is_err());
        assert!(Cli::try_parse_from(["jwm-remote", "relay", "--key-file", "desktop"]).is_err());
        let invalid = Cli::try_parse_from([
            "jwm-remote",
            "relay",
            "--listen",
            "http://host",
            "--relay-key-file",
            "access",
        ])
        .unwrap_err();
        assert!(invalid.to_string().contains("relay --listen"));
        let server =
            Cli::try_parse_from(["jwm-remote", "relay", "--relay-key-file", "access"]).unwrap();
        assert_eq!(diagnostic_command(&server.command), "relay");
        assert!(
            matches!(&server.command, Command::Relay { listen, .. } if listen == "127.0.0.1:48221")
        );
        assert!(profile_from_command(server.command).is_err());
    }

    #[test]
    fn relay_profiles_round_trip_without_opening_keys_or_downgrading_to_direct() {
        let profile = |path| {
            profile_from_command(
                Cli::try_parse_from([
                    "jwm-remote",
                    "connect",
                    "--relay",
                    "Home@[2001:db8::1]:443",
                    "--relay-key-file",
                    path,
                    "--key-file",
                    "/keys/desktop",
                    "--quality",
                    "economy",
                    "--view-only",
                ])
                .unwrap()
                .command,
            )
        };
        assert!(profile("relative").is_err());
        let profile = profile("/keys/access").unwrap();
        let mut stored = serde_json::to_value(&profile).unwrap();
        assert_eq!(stored["connection"]["transport"], "relay");
        assert_eq!(stored["connection"]["target"], "Home@[2001:db8::1]:443");
        assert_eq!(
            validated_profile(Profile::decode(&serde_json::to_vec(&stored).unwrap()).unwrap())
                .unwrap(),
            profile
        );
        let (options, attempts) = connect_options(command_from_profile(&profile).unwrap()).unwrap();
        assert_eq!(
            options.address.history_target(),
            "relay:Home@[2001:db8::1]:443"
        );
        assert_eq!(options.peer_label, "Home via [2001:db8::1]:443");
        assert_eq!(options.quality, StreamQuality::Economy);
        assert!(options.view_only && !options.grab_input && !options.clipboard);
        assert_eq!(attempts, 0);
        assert!(matches!(options.key, KeySource::File(path) if path == Path::new("/keys/desktop")));
        assert!(
            matches!(options.address, Endpoint::Relay { key_file, .. } if key_file == Path::new("/keys/access"))
        );
        stored["connection"]["target"] = "invalid".into();
        assert!(Profile::decode(&serde_json::to_vec(&stored).unwrap()).is_err());
        stored["connection"]["target"] = "Home@localhost".into();
        stored["connection"]
            .as_object_mut()
            .unwrap()
            .remove("relay_key_file");
        assert!(Profile::decode(&serde_json::to_vec(&stored).unwrap()).is_err());
    }

    #[test]
    fn private_preferences_are_persisted_but_recovery_and_audio_are_not() {
        let route = [
            "jwm-remote",
            "connect",
            "--relay",
            "office@relay.example.org",
            "--key-file",
            "/keys/desktop",
            "--relay-key-file",
            "/keys/access",
            "--prefer-lan",
            "192.168.9.4:49000",
        ];
        let command = |extra: &[&str]| {
            Cli::try_parse_from(route.into_iter().chain(extra.iter().copied()))
                .unwrap()
                .command
        };
        let profile = profile_from_command(command(&[])).unwrap();
        let saved = serde_json::to_value(&profile).unwrap();
        assert_eq!(saved["connection"]["prefer_lan"], "192.168.9.4:49000");
        let restored =
            validated_profile(Profile::decode(&serde_json::to_vec(&saved).unwrap()).unwrap())
                .unwrap();
        let (options, attempts) =
            connect_options(command_from_profile(&restored).unwrap()).unwrap();
        assert_eq!(attempts, 0);
        assert_eq!(
            options.address.lan(),
            Some("192.168.9.4:49000".parse().unwrap())
        );
        assert_eq!(
            options.address.history_target(),
            "relay:office@relay.example.org:48221"
        );
        for extra in [&["--audio"][..], &["--reconnect-attempts", "2"]] {
            assert!(profile_from_command(command(extra)).is_err());
        }
        for args in [
            "host --lan-listen 192.168.9.3",
            "host --listen 127.0.0.1 --lan-listen 192.168.9.3",
            "host --relay office --lan-listen 0.0.0.0",
            "host --relay office --lan-listen 203.0.113.1",
            "connect 192.168.1.1 --prefer-lan 192.168.9.3",
            "connect --relay office --prefer-lan relay.example.org",
            "host --window 123 --allow-audio",
            "host --wayland-select --once --allow-audio",
            "connect 127.0.0.1 --wayland-keyboard --audio",
        ] {
            assert!(
                Cli::try_parse_from(["jwm-remote"].into_iter().chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
        let command = Cli::try_parse_from([
            "jwm-remote",
            "connect",
            "--relay",
            "office@192.168.9.4:49000",
            "--prefer-lan",
            "192.168.9.4:49000",
        ])
        .unwrap()
        .command;
        assert!(connect_options(command).is_err());
    }

    #[test]
    fn toggle_is_an_explicit_desktop_viewer_action() {
        let arguments = [
            "jwm-remote",
            "connect",
            "127.0.0.1",
            "--key-file",
            "/unused-key",
        ];
        let ordinary = Cli::try_parse_from(arguments).unwrap().command;
        assert!(matches!(ordinary, Command::Connect { toggle: false, .. }));
        assert!(Cli::try_parse_from(arguments.into_iter().chain(["--next-source"])).is_err());
        let cycle = Cli::try_parse_from(arguments.into_iter().chain(["--toggle", "--next-source"]))
            .unwrap()
            .command;
        assert!(matches!(
            cycle,
            Command::Connect {
                toggle: true,
                next_source: true,
                ..
            }
        ));
        let toggled = Cli::try_parse_from(arguments.into_iter().chain(["--toggle"]))
            .unwrap()
            .command;
        assert!(matches!(toggled, Command::Connect { toggle: true, .. }));
        assert!(
            profile_from_command(toggled)
                .unwrap_err()
                .to_string()
                .contains("--toggle")
        );
        let native = Cli::try_parse_from(arguments.into_iter().chain([
            "--toggle",
            "--viewer-backend",
            "wayland",
            "--view-only",
        ]))
        .unwrap()
        .command;
        assert!(
            connect_options(native)
                .unwrap_err()
                .to_string()
                .contains("--toggle requires a desktop viewer")
        );
    }

    #[test]
    fn seamless_input_is_explicit_and_never_profile_saved() {
        for command in ["connect", "ssh"] {
            assert!(
                Cli::try_parse_from(["jwm-remote", command, "desk", "--seamless-input"]).is_err()
            );
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    command,
                    "desk",
                    "--grab-input",
                    "--seamless-input=click-if-available"
                ])
                .is_err()
            );
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    command,
                    "desk",
                    "--grab-input",
                    "--seamless-input",
                    "--view-only"
                ])
                .is_err()
            );
            for (flag, expected) in [
                ("--seamless-input", SeamlessInput::Hover),
                ("--seamless-input=click", SeamlessInput::Click),
            ] {
                assert!(Cli::try_parse_from(["jwm-remote", command, flag, "desk"]).is_err());
                let parsed =
                    Cli::try_parse_from(["jwm-remote", command, "--grab-input", flag, "desk"])
                        .unwrap()
                        .command;
                match &parsed {
                    Command::Connect { seamless_input, .. }
                    | Command::Ssh { seamless_input, .. } => {
                        assert_eq!(*seamless_input, Some(expected));
                    }
                    _ => unreachable!(),
                }
                assert!(
                    profile_from_command(parsed)
                        .unwrap_err()
                        .to_string()
                        .contains("seamless input consent")
                );
            }
        }
    }

    #[test]
    fn follow_source_size_is_explicit_narrow_and_never_profile_saved() {
        let plain = Cli::try_parse_from(["jwm-remote", "connect", "desk", "--view-only"])
            .unwrap()
            .command;
        assert!(matches!(
            &plain,
            Command::Connect {
                follow_source_size: false,
                ..
            }
        ));
        let profile = profile_from_command(plain).unwrap();
        assert!(matches!(
            command_from_profile(&profile).unwrap(),
            Command::Connect {
                follow_source_size: false,
                ..
            }
        ));
        let mut encoded = serde_json::to_value(profile).unwrap();
        encoded["viewer"]["follow_source_size"] = serde_json::json!(true);
        assert!(Profile::decode(&serde_json::to_vec(&encoded).unwrap()).is_err());
        let base = [
            "jwm-remote",
            "connect",
            "desk",
            "--view-only",
            "--follow-source-size",
        ];
        let enabled = Cli::try_parse_from(base).unwrap().command;
        assert!(matches!(
            &enabled,
            Command::Connect {
                follow_source_size: true,
                ..
            }
        ));
        assert!(
            profile_from_command(enabled)
                .unwrap_err()
                .to_string()
                .contains("cannot be saved")
        );
        assert!(
            Cli::try_parse_from(["jwm-remote", "connect", "desk", "--follow-source-size"]).is_err()
        );
        for extra in [
            vec!["--resize-source", "640x480"],
            vec!["--wayland-keyboard"],
            vec!["--wayland-pointer"],
            vec!["--clipboard"],
            vec!["--grab-input"],
            vec!["--reconnect-attempts", "0"],
            vec!["--reconnect-attempts", "1"],
            vec!["--viewer-wayland-display", "wayland-1"],
        ] {
            let mut args = base.to_vec();
            args.extend(extra);
            assert!(Cli::try_parse_from(args).is_err());
        }
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "ssh",
                "desk",
                "--view-only",
                "--follow-source-size"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--follow-source-size"]).is_err());
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "profile",
                "run",
                "desk",
                "--follow-source-size"
            ])
            .is_err()
        );
        assert!(validate_follow_source_cli(true, ViewerBackend::X11, None).is_ok());
        assert!(
            validate_follow_source_cli(true, ViewerBackend::WaylandDesktop, Some("wayland-1"))
                .is_ok()
        );
        assert!(validate_follow_source_cli(true, ViewerBackend::Wayland, None).is_err());
        assert!(validate_follow_source_cli(true, ViewerBackend::X11, Some("wayland-1")).is_err());
        // Actual command dispatch rejects the backend before key-file access or
        // any display/network work. No socket is opened by this negative test.
        let invalid = Cli::try_parse_from([
            "jwm-remote",
            "connect",
            "desk",
            "--view-only",
            "--follow-source-size",
            "--viewer-backend",
            "wayland",
        ])
        .unwrap()
        .command;
        assert!(
            run(invalid)
                .unwrap_err()
                .to_string()
                .contains("requires a direct X11 or wayland-desktop viewer")
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "desk",
                "--view-only",
                "--follow-source-size",
                "--viewer-backend",
                "x11"
            ])
            .is_ok()
        );
    }

    #[test]
    fn session_viewer_picks_native_only_for_unqualified_desktop_launches() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("jwm-remote").chain(args.iter().copied()))
                .unwrap()
                .command
        };
        for mut command in [
            parse(&["connect", "host", "--view-only"]),
            parse(&["connect", "host", "--view-only", "--follow-source-size"]),
            parse(&["connect", "host", "--view-only", "--static-lossless"]),
            parse(&["connect", "host", "--toggle", "--grab-input"]),
            parse(&["connect", "host", "--scaling", "gpu"]),
            parse(&["connect", "host", "--scaling", "cpu"]),
            parse(&["ssh", "host", "--scaling", "gpu"]),
            parse(&["ssh", "host", "--scaling", "cpu"]),
            parse(&["ssh", "host", "--view-only"]),
            parse(&["doctor"]),
            parse(&["doctor", "--probe-gpu-present", "/dev/dri/renderD128"]),
        ] {
            prefer_session_viewer(&mut command, || false);
            prefer_session_viewer(&mut command, || true);
            assert!(matches!(
                command,
                Command::Connect {
                    viewer_backend: Some(ViewerBackend::WaylandDesktop),
                    ..
                } | Command::Ssh {
                    viewer_backend: Some(ViewerBackend::WaylandDesktop),
                    ..
                } | Command::Doctor {
                    viewer_backend: Some(ViewerBackend::WaylandDesktop),
                    ..
                }
            ));
        }
        for mut command in [
            parse(&["connect", "host", "--display", ":8"]),
            parse(&["ssh", "host", "--viewer-backend", "x11"]),
            parse(&["ssh", "host", "--display", ":7"]),
            parse(&["connect", "host", "--viewer-backend", "x11"]),
            parse(&["connect", "host", "--window-position", "1,2"]),
            parse(&["connect", "host", "--wayland-keyboard"]),
            parse(&[
                "connect",
                "host",
                "--viewer-backend",
                "wayland",
                "--view-only",
            ]),
            parse(&[
                "connect",
                "host",
                "--viewer-backend",
                "wayland-desktop",
                "--viewer-wayland-display",
                "wayland-owned",
            ]),
            parse(&[
                "doctor",
                "--display",
                ":7",
                "--probe-gpu-present",
                "/dev/dri/renderD128",
            ]),
            parse(&[
                "doctor",
                "--viewer-backend",
                "x11",
                "--probe-gpu-present",
                "/dev/dri/renderD128",
            ]),
            parse(&["doctor", "--viewer-backend", "x11"]),
            parse(&["host", "--once"]),
        ] {
            prefer_session_viewer(&mut command, || panic!("unexpected desktop connection"));
        }
        let profile = profile_from_command(parse(&["connect", "host", "--view-only"])).unwrap();
        assert!(
            profile_from_command(parse(&[
                "ssh",
                "host",
                "--viewer-backend",
                "wayland-desktop",
                "--viewer-wayland-display",
                "wayland-owned"
            ]))
            .is_err()
        );
        let mut opened = command_from_profile(&profile).unwrap();
        prefer_session_viewer(&mut opened, || true);
        assert!(matches!(
            opened,
            Command::Connect {
                viewer_backend: Some(ViewerBackend::WaylandDesktop),
                view_only: true,
                clipboard: false,
                grab_input: false,
                ..
            }
        ));
    }

    #[test]
    fn native_viewer_backend_requires_explicit_mode_and_is_not_profile_saved() {
        let cli = Cli::try_parse_from(["jwm-remote", "connect", "host"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Connect {
                viewer_backend: None,
                ..
            }
        ));
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--viewer-backend",
                "wayland"
            ])
            .is_err()
        );
        let cli = Cli::try_parse_from([
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--view-only",
            "--viewer-wayland-display",
            "wayland-owned",
        ])
        .unwrap();
        assert!(profile_from_command(cli.command).is_err());
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--viewer-backend",
                "unknown"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "ssh",
                "host",
                "--viewer-backend",
                "wayland",
                "--view-only"
            ])
            .is_err()
        );
    }

    #[test]
    fn native_wayland_keyboard_is_explicit_narrow_and_never_profile_saved() {
        let base = [
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--wayland-keyboard",
        ];
        let cli = Cli::try_parse_from(base).unwrap();
        assert!(matches!(
            &cli.command,
            Command::Connect {
                viewer_backend: Some(ViewerBackend::Wayland),
                wayland_keyboard: true,
                view_only: false,
                wayland_pointer: false,
                wayland_scroll: false,
                wayland_horizontal_scroll: false,
                grab_input: false,
                clipboard: false,
                reconnect_attempts: 0,
                ..
            }
        ));
        assert!(profile_from_command(cli.command).is_err());
        let explicit_socket = Cli::try_parse_from(
            base.into_iter()
                .chain(["--viewer-wayland-display", "owned-wayland"]),
        )
        .unwrap();
        assert!(profile_from_command(explicit_socket.command).is_err());
        for extra in [
            vec!["--view-only"],
            vec!["--wayland-pointer"],
            vec!["--wayland-pointer", "--wayland-scroll"],
            vec!["--clipboard"],
            vec!["--grab-input"],
            vec!["--resize-source", "640x480"],
            vec!["--follow-source-size"],
            vec!["--reconnect-attempts", "1"],
        ] {
            let args = base.into_iter().chain(extra).collect::<Vec<_>>();
            assert!(
                Cli::try_parse_from(&args).is_err(),
                "unsafe native keyboard CLI accepted: {args:?}"
            );
        }
        // Profile save captures trailing arguments before validation. Exercise
        // its real construction boundary without writing a profile or dialing.
        let outer = Cli::try_parse_from(
            ["jwm-remote", "profile", "save", "native", "--"]
                .into_iter()
                .chain(base.into_iter().skip(1)),
        )
        .unwrap();
        let Command::Profile {
            action: ProfileAction::Save { connection, .. },
            ..
        } = outer.command
        else {
            panic!("profile save expected")
        };
        let command =
            Cli::try_parse_from(std::iter::once("jwm-remote".to_owned()).chain(connection))
                .unwrap()
                .command;
        assert!(profile_from_command(command).is_err());
    }

    #[test]
    fn native_wayland_control_is_explicit_narrow_and_never_profile_saved() {
        let base = [
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--wayland-control",
        ];
        let cli = Cli::try_parse_from(base).unwrap();
        assert!(matches!(
            &cli.command,
            Command::Connect {
                wayland_control: true,
                wayland_keyboard: false,
                wayland_pointer: false,
                wayland_scroll: false,
                wayland_horizontal_scroll: false,
                ..
            }
        ));
        assert!(profile_from_command(cli.command).is_err());
        for extra in [
            vec!["--view-only"],
            vec!["--wayland-keyboard"],
            vec!["--wayland-pointer"],
            vec!["--clipboard"],
            vec!["--grab-input"],
            vec!["--resize-source", "640x480"],
            vec!["--follow-source-size"],
            vec!["--reconnect-attempts", "1"],
        ] {
            assert!(Cli::try_parse_from(base.into_iter().chain(extra)).is_err());
        }
        let host = [
            "jwm-remote",
            "host",
            "--wayland-select",
            "--once",
            "--allow-wayland-control",
        ];
        assert!(Cli::try_parse_from(host).is_ok());
        for extra in [
            "--allow-wayland-keyboard",
            "--allow-wayland-pointer",
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
        ] {
            assert!(Cli::try_parse_from(host.into_iter().chain([extra])).is_err());
        }
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--allow-wayland-control"]).is_err());
    }

    #[test]
    fn unified_scroll_requires_both_explicit_permissions_and_is_not_saved() {
        let host = [
            "jwm-remote",
            "host",
            "--wayland-select",
            "--once",
            "--allow-wayland-control",
        ];
        let plain = Cli::try_parse_from(host).unwrap();
        assert!(matches!(
            plain.command,
            Command::Host {
                allow_wayland_control: true,
                allow_wayland_scroll: false,
                allow_wayland_horizontal_scroll: false,
                ..
            }
        ));
        let with_scroll =
            Cli::try_parse_from(host.into_iter().chain(["--allow-wayland-scroll"])).unwrap();
        assert!(matches!(
            with_scroll.command,
            Command::Host {
                allow_wayland_control: true,
                allow_wayland_scroll: true,
                ..
            }
        ));
        let viewer = [
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--wayland-control",
        ];
        let plain = Cli::try_parse_from(viewer).unwrap();
        assert!(matches!(
            plain.command,
            Command::Connect {
                wayland_control: true,
                wayland_scroll: false,
                wayland_horizontal_scroll: false,
                ..
            }
        ));
        let with_scroll =
            Cli::try_parse_from(viewer.into_iter().chain(["--wayland-scroll"])).unwrap();
        assert!(matches!(
            &with_scroll.command,
            Command::Connect {
                wayland_control: true,
                wayland_scroll: true,
                ..
            }
        ));
        assert!(profile_from_command(with_scroll.command).is_err());
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--viewer-backend",
                "wayland",
                "--wayland-keyboard",
                "--wayland-scroll"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--wayland-select",
                "--once",
                "--allow-wayland-keyboard",
                "--allow-wayland-scroll"
            ])
            .is_err()
        );
        for unsafe_flag in [
            "--wayland-pointer",
            "--wayland-keyboard",
            "--clipboard",
            "--grab-input",
        ] {
            assert!(
                Cli::try_parse_from(viewer.into_iter().chain(["--wayland-scroll", unsafe_flag]))
                    .is_err()
            );
        }
    }

    #[test]
    fn native_wayland_pointer_is_explicit_narrow_and_never_profile_saved() {
        let base = [
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--wayland-pointer",
        ];
        let cli = Cli::try_parse_from(base).unwrap();
        assert!(matches!(
            &cli.command,
            Command::Connect {
                viewer_backend: Some(ViewerBackend::Wayland),
                wayland_pointer: true,
                wayland_keyboard: false,
                wayland_scroll: false,
                wayland_horizontal_scroll: false,
                view_only: false,
                clipboard: false,
                grab_input: false,
                reconnect_attempts: 0,
                ..
            }
        ));
        assert!(profile_from_command(cli.command).is_err());
        for extra in [
            vec!["--view-only"],
            vec!["--wayland-keyboard"],
            vec!["--clipboard"],
            vec!["--grab-input"],
            vec!["--resize-source", "640x480"],
            vec!["--follow-source-size"],
            vec!["--reconnect-attempts", "1"],
        ] {
            assert!(Cli::try_parse_from(base.into_iter().chain(extra)).is_err());
        }
        let scroll = Cli::try_parse_from(base.into_iter().chain(["--wayland-scroll"])).unwrap();
        assert!(matches!(
            &scroll.command,
            Command::Connect {
                wayland_pointer: true,
                wayland_scroll: true,
                wayland_keyboard: false,
                ..
            }
        ));
        assert!(profile_from_command(scroll.command).is_err());
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--viewer-backend",
                "wayland",
                "--wayland-scroll"
            ])
            .is_err()
        );
    }
    #[test]
    fn staging_limit_parser_is_exact_nonzero_and_checked() {
        for (text, expected) in [
            ("1", 1),
            ("512M", 512 << 20),
            ("1.5G", 3 << 29),
            (" 1.5 mib ", 3 << 19),
            ("1 KB", 1024),
            ("1.000000000000000000B", 1),
            ("0.0009765625K", 1),
            ("18446744073709551615", u64::MAX),
        ] {
            assert_eq!(parse_staging_limit(text), Ok(expected), "{text}");
        }
        for text in [
            "",
            "0",
            "0B",
            "0.0G",
            "0.1",
            "0.1K",
            "1.",
            ".5G",
            "-1",
            "+1",
            "NaN",
            "inf",
            "1e3",
            "1 2M",
            "1MiBB",
            "1P",
            "18446744073709551616",
            "16777216T",
            "16777215.999999999T",
            "18446744073709551615K",
            "1.0000000000000000000B",
        ] {
            assert!(parse_staging_limit(text).is_err(), "{text}");
        }
        assert!(
            parse_staging_limit("0")
                .unwrap_err()
                .contains("clipboard-staging disable")
        );
        assert!(
            parse_staging_limit("0.1K")
                .unwrap_err()
                .contains("whole number of bytes")
        );
        assert!(
            parse_staging_limit("16777216T")
                .unwrap_err()
                .contains("exceeds u64")
        );
    }

    #[test]
    fn staging_cli_requires_explicit_action_and_size() {
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "clipboard-staging", "status"])
                .unwrap()
                .command,
            Command::ClipboardStaging {
                action: ClipboardStagingAction::Status
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "clipboard-staging", "disable"])
                .unwrap()
                .command,
            Command::ClipboardStaging {
                action: ClipboardStagingAction::Disable
            }
        ));
        let Command::ClipboardStaging {
            action: ClipboardStagingAction::SetLimit { size },
        } = Cli::try_parse_from(["jwm-remote", "clipboard-staging", "set-limit", "1.5G"])
            .unwrap()
            .command
        else {
            panic!("set-limit expected")
        };
        assert_eq!(size, 3 << 29);
        for args in [
            vec!["jwm-remote", "clipboard-staging"],
            vec!["jwm-remote", "clipboard-staging", "set-limit"],
            vec!["jwm-remote", "clipboard-staging", "set-limit", "0"],
            vec!["jwm-remote", "clipboard-staging", "status", "1G"],
            vec!["jwm-remote", "clipboard-staging", "disable", "1G"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
        let help = Cli::try_parse_from(["jwm-remote", "clipboard-staging", "--help"])
            .unwrap_err()
            .to_string();
        for expected in [
            "No cap is enabled by default",
            "set-limit",
            "disable",
            "not a disk quota",
            "No setting is forwarded over SSH",
        ] {
            assert!(help.contains(expected), "missing {expected}");
        }
        let help = Cli::try_parse_from(["jwm-remote", "clipboard-staging", "set-limit", "--help"])
            .unwrap_err()
            .to_string();
        assert!(help.contains("<SIZE>"));
        assert!(!help.contains("[default:"));
    }

    #[test]
    fn staging_commands_cannot_be_saved_or_overridden_per_connection() {
        for tail in [vec!["status"], vec!["set-limit", "1G"], vec!["disable"]] {
            let mut args = vec!["jwm-remote", "clipboard-staging"];
            args.extend(tail);
            let command = Cli::try_parse_from(args).unwrap().command;
            let error = profile_from_command(command).unwrap_err();
            assert!(error.to_string().contains("only connect and ssh"));
        }
        for args in [
            vec![
                "jwm-remote",
                "ssh",
                "desk",
                "--clipboard-staging-limit",
                "1G",
            ],
            vec!["jwm-remote", "host", "--clipboard-staging-limit", "1G"],
            vec![
                "jwm-remote",
                "connect",
                "desk",
                "--clipboard-staging-limit",
                "1G",
            ],
            vec![
                "jwm-remote",
                "profile",
                "run",
                "desk",
                "--clipboard-staging-limit",
                "1G",
            ],
            vec![
                "jwm-remote",
                "clipboard-staging",
                "status",
                "--directory",
                "/tmp/other",
            ],
            vec![
                "jwm-remote",
                "clipboard-staging",
                "status",
                "--display",
                ":0",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
        let profile = profile_from_command(
            Cli::try_parse_from(["jwm-remote", "ssh", "desk"])
                .unwrap()
                .command,
        )
        .unwrap();
        let mut value = serde_json::to_value(profile).unwrap();
        value["viewer"]["clipboard_staging_limit"] = 1024.into();
        assert!(Profile::decode(&serde_json::to_vec(&value).unwrap()).is_err());
    }

    #[test]
    fn staging_status_output_is_exact_and_escapes_the_local_path() {
        let mut output = Vec::new();
        let status = StagingBudgetStatus {
            initialized: false,
            limit_bytes: None,
            reserved_bytes: 123,
            reservations: 2,
        };
        write_staging_status(&mut output, Path::new("/cache\nFAKE"), &status).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "Local clipboard staging root: \"/cache\\nFAKE\"\n",
                "Admission cap: disabled (uncapped)\n",
                "Reserved archive bytes: 123\n",
                "Reservations: 2\n",
                "Accounting: not initialized (read-only inventory)\n",
                "Scope: cooperating processes using this cache root; not a filesystem quota.\n",
            )
        );
        let mut output = Vec::new();
        let status = StagingBudgetStatus {
            initialized: true,
            limit_bytes: Some(u64::MAX),
            ..status
        };
        write_staging_status(&mut output, Path::new("/cache"), &status).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Admission cap: 18446744073709551615 bytes\n"));
        assert!(output.contains("Accounting: initialized\n"));
    }

    #[test]
    fn staging_status_on_missing_root_does_not_create_anything() {
        let absent_parent =
            std::env::temp_dir().join(format!("jwm-staging-cli-{:032x}", rand::random::<u128>()));
        let root = absent_parent.join("remote-clipboard");
        assert!(!absent_parent.exists());
        let mut output = Vec::new();
        run_clipboard_staging(ClipboardStagingAction::Status, &root, &mut output).unwrap();
        assert!(!absent_parent.exists());
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Admission cap: disabled (uncapped)\n"));
        assert!(output.contains("Reserved archive bytes: 0\n"));
    }

    #[test]
    fn staging_invalid_limit_emits_no_success_and_creates_no_root() {
        let root = std::env::temp_dir().join(format!(
            "jwm-staging-cli-invalid-{:032x}",
            rand::random::<u128>()
        ));
        assert!(!root.exists());
        let mut output = Vec::new();
        let error = run_clipboard_staging(
            ClipboardStagingAction::SetLimit { size: 0 },
            &root,
            &mut output,
        )
        .unwrap_err();
        assert!(error.to_string().contains("disable"));
        assert!(output.is_empty());
        assert!(!root.exists());
    }

    #[test]
    fn staging_command_diagnostics_are_fixed_and_content_free() {
        for (tail, expected) in [
            (vec!["status"], "clipboard_staging_status"),
            (
                vec!["set-limit", "123456789"],
                "clipboard_staging_set_limit",
            ),
            (vec!["disable"], "clipboard_staging_disable"),
        ] {
            let mut args = vec!["jwm-remote", "clipboard-staging", "--diagnostics-json"];
            args.extend(tail);
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(cli.diagnostics_json);
            assert_eq!(diagnostic_command(&cli.command), expected);
            let mut output = Vec::new();
            emit_diagnostic(&mut output, expected, &Ok(())).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(value["command"], expected);
            assert_eq!(value["schema_version"], 2);
            assert_eq!(value["outcome"], "success");
            assert!(value.get("limit_bytes").is_none());
            output.clear();
            let error = Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "PRIVATE /cache/user 123456789 reserved bytes",
            )
            .into());
            emit_diagnostic(&mut output, expected, &error).unwrap();
            let text = String::from_utf8(output).unwrap();
            assert!(!text.contains("PRIVATE"));
            assert!(!text.contains("/cache/user"));
            assert!(!text.contains("123456789"));
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["outcome"], "error");
            assert_eq!(value["category"], "io");
            assert_eq!(value["io_kind"], "would_block");
        }
    }

    #[test]
    fn replay_cli_is_offline_bounded_and_not_a_profile() {
        let command = Cli::try_parse_from([
            "jwm-remote",
            "replay-benchmark",
            "--width",
            "17",
            "--height",
            "9",
            "--frames",
            "2",
            "--warmup",
            "0",
        ])
        .unwrap()
        .command;
        run(command).unwrap();
        let command = Cli::try_parse_from(["jwm-remote", "replay-benchmark"])
            .unwrap()
            .command;
        assert!(profile_from_command(command).is_err());
        for args in [
            ["--width", "0"],
            ["--height", "1081"],
            ["--frames", "301"],
            ["--warmup", "31"],
            ["--quality", "101"],
        ] {
            assert!(
                Cli::try_parse_from(["jwm-remote", "replay-benchmark", args[0], args[1]]).is_err()
            );
        }
        let command = Cli::try_parse_from([
            "jwm-remote",
            "replay-benchmark",
            "--width",
            "1920",
            "--height",
            "1080",
            "--frames",
            "300",
        ])
        .unwrap()
        .command;
        assert!(run(command).is_err());
    }

    #[test]
    fn all_monitors_requires_opt_in_and_respects_the_initial_display() {
        let primary = CaptureArea::Monitor("eDP-1".into());
        let external = CaptureArea::Monitor("DP-2".into());
        let names = || vec!["eDP-1".to_string(), "DP-2".to_string()];
        assert_eq!(
            all_monitor_grants(&CaptureArea::Root, names()).unwrap(),
            (primary.clone(), vec![external.clone(), CaptureArea::Root])
        );
        assert_eq!(
            all_monitor_grants(&external, names()).unwrap(),
            (external.clone(), vec![primary.clone(), CaptureArea::Root])
        );
        assert_eq!(
            all_monitor_grants(&CaptureArea::Root, vec!["eDP-1".into()]).unwrap(),
            (primary, vec![])
        );
        assert!(all_monitor_grants(&external, vec!["eDP-1".into()]).is_err());
        assert!(all_monitor_grants(&CaptureArea::Root, vec![]).is_err());
        assert!(all_monitor_grants(&CaptureArea::Root, vec!["DP".into(); 32]).is_err());
        for option in [
            "--share-root",
            "--window=123",
            "--region=800x600+0+0",
            "--share-monitor=DP-2",
            "--wayland-select",
        ] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "host",
                    "--once",
                    "--share-all-monitors",
                    option
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn source_grants_are_explicit_bounded_and_deduplicated() {
        let Command::Host {
            monitor, shares, ..
        } = Cli::try_parse_from([
            "jwm-remote",
            "host",
            "--monitor",
            "DP-0",
            "--share-monitor",
            "DP-1",
            "--share-monitor",
            "DP-0",
            "--share-monitor",
            "DP-1",
            "--share-region",
            "100x80+0+0",
        ])
        .unwrap()
        .command
        else {
            panic!("host expected")
        };
        let initial = CaptureArea::Monitor(monitor.unwrap());
        let areas = shares.areas(&initial).unwrap();
        assert_eq!(areas.len(), 2);
        assert_eq!(areas[0], CaptureArea::Monitor("DP-1".into()));
        assert!(!areas.contains(&CaptureArea::Root));
        assert!(ShareArgs::default().areas(&initial).unwrap().is_empty());
        let root = ShareArgs {
            share_root: true,
            ..ShareArgs::default()
        };
        assert_eq!(root.areas(&initial).unwrap(), vec![CaptureArea::Root]);
        assert!(root.areas(&CaptureArea::Root).unwrap().is_empty());
        let too_many = ShareArgs {
            share_monitor: vec!["DP-1".into(); 32],
            ..ShareArgs::default()
        };
        assert!(too_many.areas(&initial).is_err());
        for name in ["".to_owned(), "a".repeat(257), "bad\nname".into()] {
            assert!(parse_monitor(&name).is_err());
        }
    }

    #[test]
    fn profiles_reject_extra_source_grants_instead_of_losing_them() {
        for flag in [
            vec!["--share-root"],
            vec!["--share-monitor", "DP-1"],
            vec!["--share-region", "10x10+0+0"],
        ] {
            let mut args = vec!["jwm-remote", "ssh", "desk", "--view-only"];
            args.extend(flag);
            assert!(profile_from_command(Cli::try_parse_from(args).unwrap().command).is_err());
        }
    }

    #[test]
    fn decoded_frame_limits_are_bounded_and_independent_of_viewport() {
        for command in ["host", "connect", "ssh"] {
            let base = if command == "host" {
                vec!["jwm-remote", command]
            } else {
                vec!["jwm-remote", command, "desk"]
            };
            for (flag, maximum) in [
                ("--frame-max-width", "16384"),
                ("--frame-max-height", "16384"),
                ("--frame-max-pixels", "67108864"),
            ] {
                for good in ["1", maximum] {
                    let mut args = base.clone();
                    args.extend([flag, good]);
                    assert!(Cli::try_parse_from(args).is_ok());
                }
                for bad in ["0", "-1", "18446744073709551616", "67108865"] {
                    let mut args = base.clone();
                    args.extend([flag, bad]);
                    assert!(Cli::try_parse_from(args).is_err());
                }
            }
            let mut args = base.clone();
            args.push("--help");
            let help = Cli::try_parse_from(args).unwrap_err().to_string();
            assert!(help.contains("--frame-max-width"));
            assert!(help.contains("--frame-max-height"));
            assert!(help.contains("--frame-max-pixels"));
        }
        let Command::Host {
            frame_limits,
            max_width,
            ..
        } = Cli::try_parse_from([
            "jwm-remote",
            "host",
            "--max-width",
            "1280",
            "--frame-max-width",
            "800",
            "--frame-max-height",
            "600",
            "--frame-max-pixels",
            "300000",
        ])
        .unwrap()
        .command
        else {
            panic!()
        };
        assert_eq!(max_width, 1280);
        assert_eq!(
            frame_limits.limits(),
            FrameLimits {
                max_width: 800,
                max_height: 600,
                max_pixels: 300000
            }
        );
    }

    #[test]
    fn profile_frame_limits_roundtrip_and_legacy_defaults_are_safe() {
        for transport in ["connect", "ssh"] {
            let profile = profile_from_command(
                Cli::try_parse_from([
                    "jwm-remote",
                    transport,
                    "desk",
                    "--frame-max-width",
                    "800",
                    "--frame-max-height",
                    "600",
                    "--frame-max-pixels",
                    "300000",
                ])
                .unwrap()
                .command,
            )
            .unwrap();
            assert_eq!(validated_profile(profile.clone()).unwrap(), profile);
            let mut value = serde_json::to_value(&profile).unwrap();
            for field in ["frame_max_width", "frame_max_height", "frame_max_pixels"] {
                value["viewer"].as_object_mut().unwrap().remove(field);
            }
            let legacy = Profile::decode(&serde_json::to_vec(&value).unwrap()).unwrap();
            let command = command_from_profile(&legacy).unwrap();
            let limits = match command {
                Command::Connect { frame_limits, .. } | Command::Ssh { frame_limits, .. } => {
                    frame_limits.limits()
                }
                _ => panic!(),
            };
            assert_eq!(limits, FrameLimits::default());
            for field in ["frame_max_width", "frame_max_height", "frame_max_pixels"] {
                let mut bad = value.clone();
                bad["viewer"][field] = 0.into();
                let bad = Profile::decode(&serde_json::to_vec(&bad).unwrap()).unwrap();
                assert!(validated_profile(bad).is_err());
            }
        }
    }

    #[test]
    fn reconnect_is_explicit_bounded_and_cannot_be_saved_or_used_by_ssh() {
        let Command::Connect {
            reconnect_attempts, ..
        } = Cli::try_parse_from(["jwm-remote", "connect", "host"])
            .unwrap()
            .command
        else {
            panic!()
        };
        assert_eq!(reconnect_attempts, 0);
        for n in ["0", "1", "5"] {
            assert!(
                Cli::try_parse_from(["jwm-remote", "connect", "host", "--reconnect-attempts", n])
                    .is_ok()
            );
        }
        for n in ["6", "256", "-1"] {
            assert!(
                Cli::try_parse_from(["jwm-remote", "connect", "host", "--reconnect-attempts", n])
                    .is_err()
            );
        }
        let cli =
            Cli::try_parse_from(["jwm-remote", "connect", "host", "--reconnect-attempts", "1"])
                .unwrap();
        assert!(profile_from_command(cli.command).is_err());
        assert!(
            Cli::try_parse_from(["jwm-remote", "ssh", "host", "--reconnect-attempts", "1"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "profile",
                "run",
                "host",
                "--reconnect-attempts",
                "1"
            ])
            .is_err()
        );
    }

    use super::*;

    #[test]
    fn receive_clipboard_is_explicit_one_way_and_profile_safe() {
        for transport in ["connect", "ssh"] {
            for (flag, scope) in [
                ("--receive-clipboard", ClipboardMode::TextImages),
                ("--receive-clipboard=text", ClipboardMode::Text),
                ("--receive-clipboard=all", ClipboardMode::All),
            ] {
                let args = ["jwm-remote", transport, "desk", flag];
                let command = || Cli::try_parse_from(args).unwrap().command;
                let profile = profile_from_command(command()).unwrap();
                assert!(profile.viewer.clipboard);
                assert_eq!(profile.viewer.clipboard_mode, scope);
                assert_eq!(
                    profile.viewer.clipboard_direction,
                    ClipboardDirection::FromHost
                );
                assert_eq!(validated_profile(profile.clone()).unwrap(), profile);
                if transport == "connect" {
                    let (options, _) = connect_options(command()).unwrap();
                    assert!(options.clipboard);
                    assert_eq!(options.clipboard_direction, ClipboardDirection::FromHost);
                    assert_eq!(options.clipboard_mode, scope);
                }
                for conflict in [
                    "--clipboard",
                    "--clipboard-direction=both",
                    "--clipboard-mode=all",
                ] {
                    assert!(
                        Cli::try_parse_from(args.into_iter().chain([conflict])).is_err(),
                        "{transport} should reject {flag} with {conflict}"
                    );
                }
            }
        }
        for denied in [
            vec!["host", "--receive-clipboard"],
            vec!["connect", "desk", "--receive-clipboard=unknown"],
            vec![
                "connect",
                "desk",
                "--receive-clipboard",
                "--view-only",
                "--follow-source-size",
            ],
            vec![
                "connect",
                "desk",
                "--receive-clipboard",
                "--wayland-keyboard",
            ],
        ] {
            assert!(Cli::try_parse_from(["jwm-remote"].into_iter().chain(denied)).is_err());
        }
    }

    #[test]
    fn clipboard_scope_requires_consent_and_roundtrips_profiles() {
        for transport in ["connect", "ssh", "host"] {
            let mut base = vec!["jwm-remote", transport];
            if transport != "host" {
                base.push("desk");
            }
            assert!(Cli::try_parse_from(base.clone()).is_ok());
            for (flag, value) in [
                ("--clipboard-mode", "text"),
                ("--clipboard-direction", "to-host"),
                ("--clipboard-mode", "all"),
                ("--clipboard-direction", "both"),
            ] {
                let mut args = base.clone();
                args.extend([flag, value]);
                assert!(Cli::try_parse_from(args).is_err());
            }
            base.push(if transport == "host" {
                "--allow-clipboard"
            } else {
                "--clipboard"
            });
            for mode in ["text", "text-images", "all"] {
                for direction in ["both", "to-host", "from-host"] {
                    let mut args = base.clone();
                    args.extend(["--clipboard-mode", mode, "--clipboard-direction", direction]);
                    let command = Cli::try_parse_from(args).unwrap().command;
                    if transport != "host" {
                        let mut profile = profile_from_command(command).unwrap();
                        assert!(profile.viewer.clipboard);
                        assert_eq!(profile.viewer.clipboard_mode.to_string(), mode);
                        assert_eq!(profile.viewer.clipboard_direction.to_string(), direction);
                        assert_eq!(validated_profile(profile.clone()).unwrap(), profile);
                        profile.viewer.clipboard = false;
                        assert_eq!(validated_profile(profile.clone()).unwrap(), profile);
                        match command_from_profile(&profile).unwrap() {
                            Command::Connect { clipboard, .. } | Command::Ssh { clipboard, .. } => {
                                assert!(!clipboard)
                            }
                            _ => unreachable!(),
                        }
                    }
                }
            }
            for (flag, value) in [
                ("--clipboard-mode", "image"),
                ("--clipboard-direction", "outgoing"),
            ] {
                let mut args = base.clone();
                args.extend([flag, value]);
                assert!(Cli::try_parse_from(args).is_err());
            }
        }
        for flag in ["--clipboard-mode", "--clipboard-direction"] {
            assert!(
                Cli::try_parse_from(["jwm-remote", "profile", "run", "desk", flag, "all"]).is_err()
            );
        }
    }

    #[test]
    fn scaling_flags_are_parsed_and_rejected_in_profiles() {
        for transport in ["connect host", "ssh host"] {
            for mode in ["auto", "gpu", "cpu"] {
                let mut args = vec!["jwm-remote"];
                args.extend(transport.split_whitespace());
                args.extend(["--scaling", mode]);
                let cli = Cli::try_parse_from(args).unwrap();
                let scaling = match cli.command {
                    Command::Connect { scaling, .. } | Command::Ssh { scaling, .. } => scaling,
                    _ => unreachable!(),
                };
                assert_eq!(scaling.to_string(), mode);
                let profile_res = profile_from_command(cli.command);
                if mode == "auto" {
                    assert!(profile_res.is_ok());
                } else {
                    assert!(profile_res.is_err());
                }
            }
        }
    }

    #[test]
    fn profile_cli_lifecycle_only_uses_an_explicit_temporary_store() {
        let directory =
            std::env::temp_dir().join(format!("jwm-profile-cli-{:032x}", rand::random::<u128>()));
        run_profile(Some(directory.clone()), ProfileAction::Init).unwrap();
        let save = |replace| ProfileAction::Save {
            name: "desk".into(),
            replace,
            connection: ["ssh", "user@desk", "--view-only"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        };
        run_profile(Some(directory.clone()), save(false)).unwrap();
        assert!(run_profile(Some(directory.clone()), save(false)).is_err());
        run_profile(Some(directory.clone()), save(true)).unwrap();
        run_profile(Some(directory.clone()), ProfileAction::List).unwrap();
        run_profile(
            Some(directory.clone()),
            ProfileAction::Show {
                name: "desk".into(),
            },
        )
        .unwrap();
        run_profile(
            Some(directory.clone()),
            ProfileAction::Remove {
                name: "desk".into(),
            },
        )
        .unwrap();
        assert!(Store::open(&directory).unwrap().list().unwrap().is_empty());
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn ssh_profiles_distinguish_remote_desktop_from_local_backend() {
        let base = ["jwm-remote", "ssh", "user@desk"];
        for remote in [false, true] {
            let mut args = base.to_vec();
            args.extend([
                "--viewer-backend",
                "x11",
                "--monitor",
                "DP-2",
                "--view-only",
            ]);
            if remote {
                args.push("--wayland-desktop");
            }
            let profile = profile_from_command(Cli::try_parse_from(args).unwrap().command).unwrap();
            let data = serde_json::to_string(&profile).unwrap();
            assert_eq!(data.contains("wayland_desktop"), remote);
            let profile = validated_profile(Profile::decode(data.as_bytes()).unwrap()).unwrap();
            let Command::Ssh {
                wayland_desktop,
                wayland_display: None,
                viewer_backend: Some(ViewerBackend::X11),
                view_only: true,
                monitor: Some(monitor),
                ..
            } = command_from_profile(&profile).unwrap()
            else {
                panic!("SSH settings changed")
            };
            assert_eq!(monitor, "DP-2");
            assert_eq!(wayland_desktop, remote);
        }
        let parse =
            |args: &[&str]| Cli::try_parse_from(base.into_iter().chain(args.iter().copied()));
        for flag in ["--wayland-display=wayland-42", "--share-all-monitors"] {
            let command = parse(&["--wayland-desktop", flag]).unwrap().command;
            assert!(profile_from_command(command).is_err());
        }
        assert!(parse(&["--wayland-display=wayland-42"]).is_err());
        for flag in [
            "--share-root",
            "--share-monitor=DP-2",
            "--share-region=20x40+0+0",
        ] {
            assert!(parse(&["--share-all-monitors", flag]).is_err());
        }
        assert!(
            parse(&[
                "--wayland-desktop",
                "--wayland-display=wayland-42",
                "--viewer-backend=x11",
                "--display=:22",
                "--share-all-monitors",
                "--monitor=DP-2"
            ])
            .is_ok()
        );
    }

    #[test]
    fn wayland_ssh_helper_cannot_start_a_different_capture_mode() {
        let base = [
            "jwm-remote",
            "host",
            "--once",
            "--key-stdin",
            "--confirm-view",
        ];
        assert!(Cli::try_parse_from(base).is_err());
        assert!(
            Cli::try_parse_from(
                base.into_iter()
                    .chain(["--wayland-desktop", "--display=auto"])
            )
            .is_err()
        );
        assert!(matches!(
            Cli::try_parse_from(base.into_iter().chain(["--wayland-desktop"]))
                .unwrap()
                .command,
            Command::Host {
                wayland_desktop: true,
                confirm_view: true,
                allow_input: false,
                allow_clipboard: false,
                allow_audio: false,
                ..
            }
        ));
    }
    #[test]
    fn low_bandwidth_ssh_option_survives_saved_profile_selection() {
        let args = ["jwm-remote", "ssh", "desk", "--low-bandwidth"];
        let profile = profile_from_command(Cli::try_parse_from(args).unwrap().command).unwrap();
        let profile = Profile::decode(&serde_json::to_vec(&profile).unwrap()).unwrap();
        assert!(matches!(
            command_from_profile(&profile).unwrap(),
            Command::Ssh {
                low_bandwidth: true,
                ..
            }
        ));
        assert!(Cli::try_parse_from(args.into_iter().chain(["--jpeg"])).is_err());
    }

    #[test]
    fn profile_cli_roundtrips_settings_without_starting_a_session() {
        for args in [
            vec![
                "jwm-remote",
                "profile",
                "save",
                "desk",
                "--",
                "ssh",
                "user@desk",
                "--monitor",
                "DP-0",
                "--fps",
                "24",
                "--jpeg-quality",
                "70",
                "--max-width",
                "1280",
                "--view-only",
            ],
            vec![
                "jwm-remote",
                "profile",
                "save",
                "desk",
                "--",
                "connect",
                "host",
                "--key-file",
                "/tmp/key",
                "--clipboard",
                "--clipboard-file-limit",
                "512M",
                "--grab-input",
                "--display",
                ":1",
            ],
        ] {
            let Command::Profile {
                action:
                    ProfileAction::Save {
                        name, connection, ..
                    },
                ..
            } = Cli::try_parse_from(args).unwrap().command
            else {
                panic!("save expected");
            };
            assert_eq!(name, "desk");
            let command =
                Cli::try_parse_from(std::iter::once("jwm-remote".into()).chain(connection))
                    .unwrap()
                    .command;
            let profile = profile_from_command(command).unwrap();
            assert_eq!(validated_profile(profile.clone()).unwrap(), profile);
            let encoded = serde_json::to_vec(&profile).unwrap();
            assert_eq!(Profile::decode(&encoded).unwrap(), profile);
        }
        for args in [
            vec!["jwm-remote", "profile", "list"],
            vec![
                "jwm-remote",
                "profile",
                "--directory",
                "/tmp/profiles",
                "show",
                "desk",
            ],
            vec![
                "jwm-remote",
                "profile",
                "run",
                "desk",
                "--view-only",
                "--no-clipboard",
            ],
            vec!["jwm-remote", "profile", "remove", "desk"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok());
        }
        let Command::Profile {
            action:
                ProfileAction::Save {
                    replace,
                    connection,
                    ..
                },
            ..
        } = Cli::try_parse_from([
            "jwm-remote",
            "profile",
            "save",
            "desk",
            "--replace",
            "--",
            "ssh",
            "desk",
        ])
        .unwrap()
        .command
        else {
            panic!("save expected");
        };
        assert!(replace);
        assert_eq!(connection, ["ssh", "desk"]);
        assert!(
            Cli::try_parse_from(["jwm-remote", "profile", "run", "desk", "--clipboard"]).is_err()
        );
    }

    #[test]
    fn saved_desktop_preference_survives_reload_without_persisting_a_socket_or_lease() {
        for transport in ["connect", "ssh"] {
            let parse = |extra: &[&str]| {
                let base = ["jwm-remote", transport, "desk", "--view-only"];
                Cli::try_parse_from(base.into_iter().chain(extra.iter().copied()))
                    .unwrap()
                    .command
            };
            let legacy = profile_from_command(parse(&[])).unwrap();
            let mut legacy_json = serde_json::to_value(&legacy).unwrap();
            assert!(legacy_json["viewer"].get("desktop_backend").is_none());
            legacy_json["viewer"]["desktop_backend"] = serde_json::json!("wayland");
            assert!(Profile::decode(&serde_json::to_vec(&legacy_json).unwrap()).is_err());
            for (name, expected) in [
                ("x11", ViewerBackend::X11),
                ("wayland-desktop", ViewerBackend::WaylandDesktop),
            ] {
                let saved = profile_from_command(parse(&["--viewer-backend", name])).unwrap();
                let loaded = Profile::decode(&serde_json::to_vec(&saved).unwrap()).unwrap();
                let validated = validated_profile(loaded).unwrap();
                assert_eq!(validated, saved);
                let mut command = command_from_profile(&validated).unwrap();
                prefer_session_viewer(&mut command, || panic!("explicit choice must win"));
                match command {
                    Command::Connect {
                        viewer_backend,
                        view_only: true,
                        clipboard: false,
                        ..
                    }
                    | Command::Ssh {
                        viewer_backend,
                        view_only: true,
                        clipboard: false,
                        ..
                    } => assert_eq!(viewer_backend, Some(expected)),
                    _ => panic!("viewer permissions changed"),
                }
            }
            for flags in [
                ["--viewer-wayland-display", "wayland-owned"],
                ["--display", ":4"],
                ["--window-position", "10,20"],
            ] {
                assert!(
                    profile_from_command(parse(&[
                        "--viewer-backend",
                        "wayland-desktop",
                        flags[0],
                        flags[1]
                    ]))
                    .is_err()
                );
            }
        }
    }

    #[test]
    fn window_position_profiles_and_signed_cli_are_explicit_and_compatible() {
        for transport in ["connect", "ssh"] {
            let command = Cli::try_parse_from([
                "jwm-remote",
                transport,
                "desk",
                "--view-only",
                "--window-position",
                "-32768,32767",
            ])
            .unwrap()
            .command;
            let profile = profile_from_command(command).unwrap();
            assert_eq!(
                profile.viewer.window_position,
                Some(WindowPosition {
                    x: -32768,
                    y: 32767
                })
            );
            assert_eq!(validated_profile(profile.clone()).unwrap(), profile);
            assert!(profile.viewer.view_only);
            assert!(!profile.viewer.clipboard);
            let mut encoded = serde_json::to_value(&profile).unwrap();
            encoded["viewer"]
                .as_object_mut()
                .unwrap()
                .remove("window_position");
            let legacy =
                validated_profile(Profile::decode(&serde_json::to_vec(&encoded).unwrap()).unwrap())
                    .unwrap();
            assert_eq!(legacy.viewer.window_position, None);
            encoded["viewer"]["window_position"] = serde_json::json!({"x":32768,"y":0});
            assert!(Profile::decode(&serde_json::to_vec(&encoded).unwrap()).is_err());
            encoded["viewer"]["window_position"] = serde_json::json!({"x":0,"y":0,"source":1});
            assert!(Profile::decode(&serde_json::to_vec(&encoded).unwrap()).is_err());
            for value in ["32768,0", "0,-32769", "1,2,3", " 1,2"] {
                assert!(
                    Cli::try_parse_from([
                        "jwm-remote",
                        transport,
                        "desk",
                        "--window-position",
                        value
                    ])
                    .is_err()
                );
            }
        }
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--window-position", "1,2"]).is_err());
    }

    #[test]
    fn window_size_cli_and_profiles_roundtrip_without_changing_permissions() {
        for transport in ["connect", "ssh"] {
            let command = Cli::try_parse_from([
                "jwm-remote",
                transport,
                "desk",
                "--view-only",
                "--window-size",
                "1280x720",
                "--frame-max-pixels",
                "10000",
            ])
            .unwrap()
            .command;
            let profile = profile_from_command(command).unwrap();
            assert_eq!(
                profile.viewer.window_size.unwrap().dimensions(),
                (1280, 720)
            );
            assert_eq!(profile.viewer.frame_max_pixels, Some(10000));
            assert!(profile.viewer.view_only);
            assert!(!profile.viewer.clipboard);
            assert_eq!(validated_profile(profile.clone()).unwrap(), profile);
            let mut legacy = serde_json::to_value(&profile).unwrap();
            legacy["viewer"]
                .as_object_mut()
                .unwrap()
                .remove("window_size");
            let legacy =
                validated_profile(Profile::decode(&serde_json::to_vec(&legacy).unwrap()).unwrap())
                    .unwrap();
            assert_eq!(legacy.viewer.window_size, None);
            for size in ["0x720", "8193x1", "8192x2049", "1280X720", "1x1x1"] {
                assert!(
                    Cli::try_parse_from(["jwm-remote", transport, "desk", "--window-size", size])
                        .is_err()
                );
            }
            let mut invalid = profile.clone();
            invalid.viewer.window_size = Some(WindowSize {
                width: 8192,
                height: 2049,
            });
            assert!(validated_profile(invalid).is_err());
            let mut edited = serde_json::to_value(&profile).unwrap();
            edited["viewer"]["window_size"]["position"] = 1.into();
            assert!(Profile::decode(&serde_json::to_vec(&edited).unwrap()).is_err());
        }
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--window-size", "1280x720"]).is_err());
    }

    #[test]
    fn saved_profiles_reject_commands_secrets_and_invalid_semantics() {
        // Invalid monitor names are rejected at the CLI boundary, before a
        // profile can be constructed or a host connection can be attempted.
        assert!(
            Cli::try_parse_from(["jwm-remote", "ssh", "desk", "--monitor", "bad\nname",]).is_err()
        );
        for args in [
            vec!["jwm-remote", "host"],
            vec!["jwm-remote", "ssh", "desk", "--remote-command", "custom"],
            vec![
                "jwm-remote",
                "ssh",
                "desk",
                "--ssh-option",
                "ProxyCommand=custom",
            ],
            vec![
                "jwm-remote",
                "connect",
                "desk",
                "--key-file",
                "relative.key",
            ],
            vec!["jwm-remote", "ssh", "bad host"],
            vec!["jwm-remote", "ssh", "desk", "--escape-key", "not_a_keysym"],
        ] {
            assert!(profile_from_command(Cli::try_parse_from(args).unwrap().command).is_err());
        }
        let profile = profile_from_command(
            Cli::try_parse_from(["jwm-remote", "ssh", "desk", "--view-only"])
                .unwrap()
                .command,
        )
        .unwrap();
        assert!(profile.viewer.view_only);
        assert!(!profile.viewer.clipboard);
        let mut bad = profile.clone();
        bad.viewer.grab_input = true;
        assert!(validated_profile(bad).is_err());
        for (fps, quality, width) in [
            (Some(0), None, None),
            (None, Some(101), None),
            (None, None, Some(1)),
        ] {
            let mut bad = profile.clone();
            bad.connection = Connection::Ssh {
                destination: "desk".into(),
                wayland_desktop: false,
                monitor: None,
                fps,
                jpeg_quality: quality,
                max_width: width,
                low_bandwidth: false,
            };
            assert!(validated_profile(bad).is_err());
        }
    }

    #[test]
    fn interactive_defaults_keep_native_fit_and_congestion_escape_floor() {
        let Command::Host {
            fps,
            jpeg_quality,
            jpeg_quality_floor,
            max_width,
            ..
        } = Cli::try_parse_from(["jwm-remote", "host"]).unwrap().command
        else {
            panic!("host expected")
        };
        assert_eq!((fps, jpeg_quality, max_width), (30, None, 0));
        assert_eq!(
            resolve_quality_floor(jpeg_quality.unwrap_or(85), jpeg_quality_floor).unwrap(),
            40
        );
        let Command::Host {
            fps,
            jpeg_quality,
            max_width,
            ..
        } = Cli::try_parse_from([
            "jwm-remote",
            "host",
            "--fps",
            "12",
            "--jpeg-quality",
            "70",
            "--max-width",
            "1280",
        ])
        .unwrap()
        .command
        else {
            panic!("host expected")
        };
        assert_eq!((fps, jpeg_quality, max_width), (12, Some(70), 1280));
    }

    #[test]
    fn host_listen_short_forms_preserve_defaults_permissions_and_port_zero() {
        let Command::Host {
            listen,
            allow_lan,
            allow_input,
            allow_clipboard,
            ..
        } = Cli::try_parse_from(["jwm-remote", "host"]).unwrap().command
        else {
            panic!("host variant expected")
        };
        assert_eq!(listen, "127.0.0.1:48221");
        assert!(!allow_lan && !allow_input && !allow_clipboard);
        for (input, expected) in [
            ("192.0.2.10", "192.0.2.10:48221"),
            ("localhost", "localhost:48221"),
            ("hostname:0", "hostname:0"),
            ("127.0.0.1:0", "127.0.0.1:0"),
            ("::1", "[::1]:48221"),
            ("[::1]", "[::1]:48221"),
            ("[::1]:0", "[::1]:0"),
        ] {
            let Command::Host {
                listen,
                allow_lan,
                allow_input,
                allow_clipboard,
                ..
            } = Cli::try_parse_from(["jwm-remote", "host", "--listen", input])
                .unwrap()
                .command
            else {
                panic!("host variant expected")
            };
            assert_eq!(listen, expected);
            assert!(!allow_lan && !allow_input && !allow_clipboard);
        }
        let Command::Host {
            listen, allow_lan, ..
        } = Cli::try_parse_from([
            "jwm-remote",
            "host",
            "--listen",
            "192.0.2.10",
            "--allow-lan",
        ])
        .unwrap()
        .command
        else {
            panic!("host variant expected")
        };
        assert_eq!(listen, "192.0.2.10:48221");
        assert!(allow_lan);
    }

    #[test]
    fn connect_accepts_scoped_ipv6_without_changing_permissions() {
        for (input, expected) in [
            ("fe80::1%eth0", "[fe80::1%eth0]:48221"),
            ("[fe80::1%eth0]:1234", "[fe80::1%eth0]:1234"),
        ] {
            let Command::Connect {
                address,
                view_only,
                grab_input,
                ..
            } = Cli::try_parse_from(["jwm-remote", "connect", input, "--view-only"])
                .unwrap()
                .command
            else {
                panic!("connect variant expected")
            };
            assert_eq!(address.as_deref(), Some(expected));
            assert!(view_only);
            assert!(!grab_input);
        }
        for invalid in ["[fe80::1%eth0]:0", "[fe80::1%]:1234", "fe80::1%eth0:1234"] {
            assert!(Cli::try_parse_from(["jwm-remote", "connect", invalid]).is_err());
        }
    }

    #[test]
    fn host_listen_help_matches_parser_and_bad_addresses_fail_before_startup() {
        for invalid in ["", ":48221", "host:65536", "host:", "[::1]:", "host\x1b"] {
            let error =
                Cli::try_parse_from(["jwm-remote", "host", "--listen", invalid]).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
            assert!(error.to_string().contains("host --listen"));
        }
        let help = Cli::try_parse_from(["jwm-remote", "host", "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let help = help.to_string();
        assert!(help.contains("LOCAL_HOST[:PORT]"));
        assert!(help.contains("default 48221"));
        assert!(help.contains("port 0"));
    }

    #[test]
    fn help_and_short_examples_match_the_parser() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
        for command in [
            vec!["jwm-remote", "--help"],
            vec!["jwm-remote", "keygen", "--help"],
            vec!["jwm-remote", "doctor", "--help"],
            vec!["jwm-remote", "host", "--help"],
            vec!["jwm-remote", "connect", "--help"],
            vec!["jwm-remote", "ssh", "--help"],
        ] {
            let error = Cli::try_parse_from(command).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        }
        for command in [
            vec!["jwm-remote", "keygen"],
            vec!["jwm-remote", "doctor"],
            vec![
                "jwm-remote",
                "host",
                "--listen",
                "0.0.0.0:48221",
                "--allow-lan",
            ],
            vec!["jwm-remote", "connect", "host", "--view-only"],
            vec![
                "jwm-remote",
                "connect",
                "[::1]:1234",
                "--key-file",
                "private.key",
                "--grab-input",
            ],
        ] {
            assert!(Cli::try_parse_from(command).is_ok());
        }
        let Command::Ssh {
            destination,
            monitor,
            ssh_options,
            ..
        } = Cli::try_parse_from([
            "jwm-remote",
            "ssh",
            "ubuntu@desk",
            "--grab-input",
            "--monitor",
            "DP-0",
            "--ssh-option",
            "Port=2222",
            "--ssh-option",
            "User=me",
        ])
        .unwrap()
        .command
        else {
            panic!("ssh variant expected")
        };
        assert_eq!(destination, "ubuntu@desk");
        assert!(
            Cli::try_parse_from(["jwm-remote", "ssh", "desk", "--notify"])
                .unwrap()
                .notify
        );
        assert_eq!(monitor.as_deref(), Some("DP-0"));
        assert_eq!(ssh_options, ["Port=2222", "User=me"]);
        for conflicting in [
            vec!["jwm-remote", "ssh", "desk", "--view-only", "--grab-input"],
            vec!["jwm-remote", "host", "--key-stdin", "--key-file", "k"],
        ] {
            assert!(Cli::try_parse_from(conflicting).is_err());
        }
        assert!(
            Cli::try_parse_from(["jwm-remote", "host", "--key-stdin", "--display", "auto"]).is_ok()
        );

        let Command::Connect {
            address, key_file, ..
        } = Cli::try_parse_from(["jwm-remote", "connect", "host"])
            .unwrap()
            .command
        else {
            panic!("connect variant expected")
        };
        assert_eq!(address.as_deref(), Some("host:48221"));
        assert!(key_file.is_none());
        assert_eq!(
            resolve_key_path(Some(PathBuf::from("explicit.key"))).unwrap(),
            PathBuf::from("explicit.key")
        );
    }

    #[test]
    fn window_host_is_explicit_single_use_and_view_only() {
        let base = ["jwm-remote", "host", "--window", "0x200001", "--once"];
        assert!(Cli::try_parse_from(base).is_ok());
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--window", "1"]).is_err());
        for flag in ["--allow-input", "--allow-clipboard", "--share-root"] {
            let mut args = base.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err());
        }
        for id in ["0", "0x0", "-1", "4294967296", "window-name"] {
            assert!(parse_window_id(id).is_err());
        }
        assert_eq!(parse_window_id("0x200001").unwrap(), 0x200001);
    }

    #[test]
    fn cli_rejects_conflicting_permissions_and_malformed_addresses() {
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--view-only",
                "--grab-input"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["jwm-remote", "connect", "host:99999"]).is_err());
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--monitor",
                "DP-1",
                "--region",
                "100x100+0+0"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["jwm-remote", "doctor", "--allow-lan"]).is_err());
        assert!(Cli::try_parse_from(["jwm-remote", "doctor", "--allow-input"]).is_err());
        assert!(Cli::try_parse_from(["jwm-remote", "doctor", "--clipboard"]).is_err());
    }

    #[test]
    fn unsafe_ranges_fail_at_cli_boundary() {
        assert_eq!(parse_fps("60"), Ok(60));
        assert!(parse_fps("0").is_err());
        assert!(parse_quality("101").is_err());
        assert_eq!(resolve_quality_floor(70, None), Ok(40));
        assert_eq!(resolve_quality_floor(25, None), Ok(25));
        assert_eq!(resolve_quality_floor(70, Some(50)), Ok(50));
        assert!(resolve_quality_floor(39, Some(40)).is_err());
        assert_eq!(parse_max_width("0"), Ok(0));
        assert!(parse_max_width("100").is_err());
    }

    #[test]
    fn fixed_quality_conflicts_with_an_explicit_adaptive_floor() {
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--key-file",
                "key",
                "--fixed-jpeg-quality",
                "--jpeg-quality-floor",
                "40",
            ])
            .is_err()
        );
    }
    #[test]
    fn diagnostics_global_flag_and_defaults() {
        for args in [
            vec!["jwm-remote", "--diagnostics-json", "doctor"],
            vec!["jwm-remote", "doctor", "--diagnostics-json"],
            vec!["jwm-remote", "profile", "--diagnostics-json", "list"],
            vec!["jwm-remote", "profile", "list", "--diagnostics-json"],
        ] {
            assert!(Cli::try_parse_from(args).unwrap().diagnostics_json);
        }
        let cli = Cli::try_parse_from(["jwm-remote", "doctor"]).unwrap();
        assert!(!cli.diagnostics_json);
        assert!(!cli.notify);
    }

    #[test]
    fn diagnostics_schema_is_fixed_and_private_text_is_absent() {
        let mut output = Vec::new();
        emit_diagnostic(&mut output, "doctor", &Ok(())).unwrap();
        assert_eq!(output.iter().filter(|&&b| b == b'\n').count(), 1);
        let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "type": "jwm_remote_command_result", "schema_version": 2,
                "command": "doctor", "outcome": "success", "stage": null,
                "category": "success", "io_kind": null, "peer_close_code": null,
                "cleanup": "unknown",
                "reconnect_certified": false
            })
        );
        let error = Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "PRIVATE /home/alice/key host:48221 profile-secret \n\u{1b}[31m",
        )
        .into());
        output.clear();
        emit_diagnostic(&mut output, "profile_run", &error).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(!text.contains("PRIVATE"));
        assert!(!text.contains("alice"));
        assert!(!text.contains("host:48221"));
        assert!(!text.contains("profile-secret"));
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["category"], "io");
        assert_eq!(value["io_kind"], "permission_denied");
        assert_eq!(value["cleanup"], "unknown");
    }

    #[test]
    fn diagnostic_writer_failure_is_returned_without_changing_result() {
        struct BrokenWriter;
        impl std::io::Write for BrokenWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let result = Ok(());
        assert!(emit_diagnostic(&mut BrokenWriter, "doctor", &result).is_err());
        assert!(result.is_ok());
    }

    #[test]
    fn terminal_emitter_has_one_main_call_site() {
        let source = include_str!("jwm_remote.rs");
        let main = source
            .split("fn main() ")
            .nth(1)
            .unwrap()
            .split("fn diagnostic_command")
            .next()
            .unwrap();
        assert_eq!(main.matches("emit_diagnostic(").count(), 1);
        assert_eq!(main.matches("run(cli.command)").count(), 1);
        let run = source
            .split("fn run(command:")
            .nth(1)
            .unwrap()
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(!run.contains("emit_diagnostic("));
    }
}

#[cfg(test)]
mod explicit_resize_tests {
    use super::*;
    #[test]
    fn explicit_resize_flags_require_scope_and_cannot_be_saved() {
        let args = [
            "jwm-remote",
            "connect",
            "127.0.0.1:9876",
            "--view-only",
            "--resize-source",
            "480x320",
        ];
        let parsed = Cli::try_parse_from(args).unwrap();
        assert!(profile_from_command(parsed.command).is_err());
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--resize-source",
                "480x320"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--view-only",
                "--resize-source",
                "480x320",
                "--reconnect-attempts",
                "1"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--allow-window-resize"]).is_err());
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--window",
                "0x200001",
                "--once",
                "--allow-window-resize"
            ])
            .is_ok()
        );
    }
}

#[cfg(test)]
mod wayland_source_cli_tests {
    use super::*;
    #[test]
    fn wayland_resize_follow_is_host_only_explicit_and_read_only() {
        let cli =
            Cli::try_parse_from(["jwm-remote", "host", "--wayland-select", "--once"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Host {
                wayland_resize_follow: false,
                ..
            }
        ));
        let cli = Cli::try_parse_from([
            "jwm-remote",
            "host",
            "--wayland-select",
            "--once",
            "--wayland-resize-follow",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Host {
                wayland_resize_follow: true,
                ..
            }
        ));
        assert!(
            Cli::try_parse_from(["jwm-remote", "host", "--once", "--wayland-resize-follow"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["jwm-remote", "connect", "--wayland-resize-follow"]).is_err());
        for option in [
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
            "--allow-wayland-keyboard",
            "--allow-wayland-pointer",
            "--allow-wayland-control",
            "--allow-wayland-scroll",
        ] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "host",
                    "--wayland-select",
                    "--once",
                    "--wayland-resize-follow",
                    option
                ])
                .is_err(),
                "{option}"
            );
        }
    }
    #[test]
    fn native_desktop_explicitly_selects_output_permissions_and_excludes_window_grants() {
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(
                ["jwm-remote", "host", "--wayland-desktop"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
        };
        assert!(parse(&[]).is_err());
        let Command::Host {
            wayland_desktop: true,
            wayland_select: false,
            allow_input: false,
            allow_clipboard: false,
            allow_audio: false,
            ..
        } = parse(&["--once"]).unwrap().command
        else {
            panic!("desktop grants must default to view only")
        };
        assert!(
            parse(&[
                "--once",
                "--wayland-display=wayland-local",
                "--allow-input",
                "--allow-clipboard",
                "--allow-audio",
                "--monitor=DP-2",
                "--share-all-monitors"
            ])
            .is_ok()
        );
        assert!(parse(&["--once", "--region=800x600+0+0", "--share-monitor=HDMI-A-1"]).is_ok());
        for denied in [
            "--wayland-select",
            "--window=12",
            "--display=:78",
            "--capture-source=overlay",
            "--allow-wayland-control",
            "--allow-window-resize",
        ] {
            assert!(parse(&["--once", denied]).is_err(), "{denied}");
        }
    }

    #[test]
    fn wayland_selection_is_local_single_use_and_has_no_x11_permissions() {
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--wayland-select", "--once"]).is_ok());
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--wayland-select"]).is_err());
        assert!(
            Cli::try_parse_from(["jwm-remote", "host", "--wayland-display", "wayland-1"]).is_err()
        );
        for denied in [
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
            "--key-stdin",
            "--share-root",
        ] {
            assert!(
                Cli::try_parse_from(["jwm-remote", "host", "--wayland-select", "--once", denied])
                    .is_err(),
                "{denied}"
            );
        }
        for denied in [
            "--display",
            "--window",
            "--monitor",
            "--region",
            "--capture-source",
        ] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "host",
                    "--wayland-select",
                    "--once",
                    denied,
                    "1"
                ])
                .is_err(),
                "{denied}"
            );
        }
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--wayland-select",
                "--once",
                "--wayland-display",
                "wayland-private"
            ])
            .is_ok()
        );
    }
}

#[cfg(test)]
mod wayland_keyboard_cli_tests {
    use super::*;

    #[test]
    fn keyboard_lease_requires_explicit_native_host_and_scoped_viewer() {
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--wayland-select",
                "--once",
                "--allow-wayland-keyboard"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["jwm-remote", "host", "--allow-wayland-keyboard", "--once"])
                .is_err()
        );
        for denied in [
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
        ] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "host",
                    "--wayland-select",
                    "--once",
                    "--allow-wayland-keyboard",
                    denied
                ])
                .is_err()
            );
        }
        assert!(
            Cli::try_parse_from(["jwm-remote", "connect", "127.0.0.1", "--wayland-keyboard"])
                .is_ok()
        );
        for denied in ["--view-only", "--clipboard", "--grab-input"] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "connect",
                    "127.0.0.1",
                    "--wayland-keyboard",
                    denied
                ])
                .is_err()
            );
        }
        for (flag, value) in [
            ("--resize-source", "800x600"),
            ("--reconnect-attempts", "1"),
        ] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "connect",
                    "127.0.0.1",
                    "--wayland-keyboard",
                    flag,
                    value
                ])
                .is_err()
            );
        }
        let command =
            Cli::try_parse_from(["jwm-remote", "connect", "127.0.0.1", "--wayland-keyboard"])
                .unwrap()
                .command;
        assert!(profile_from_command(command).is_err());
    }
}

#[cfg(test)]
mod wayland_pointer_cli_tests {
    use super::*;
    #[test]
    fn pointer_permission_is_explicit_exclusive_and_not_persisted() {
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--wayland-select",
                "--once",
                "--allow-wayland-pointer"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["jwm-remote", "host", "--once", "--allow-wayland-pointer"])
                .is_err()
        );
        for other in [
            "--allow-wayland-keyboard",
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
        ] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "host",
                    "--wayland-select",
                    "--once",
                    "--allow-wayland-pointer",
                    other
                ])
                .is_err()
            );
        }
        for other in [
            "--wayland-keyboard",
            "--view-only",
            "--clipboard",
            "--grab-input",
        ] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "connect",
                    "127.0.0.1",
                    "--wayland-pointer",
                    other
                ])
                .is_err()
            );
        }
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "127.0.0.1",
                "--wayland-pointer",
                "--reconnect-attempts",
                "1"
            ])
            .is_err()
        );
        let cli = Cli::try_parse_from(["jwm-remote", "connect", "127.0.0.1", "--wayland-pointer"])
            .unwrap();
        assert!(profile_from_command(cli.command).is_err());
    }
}

#[cfg(test)]
mod wayland_scroll_cli_tests {
    use super::*;
    #[test]
    fn scroll_requires_explicit_pointer_and_cannot_be_saved() {
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--wayland-select",
                "--once",
                "--allow-wayland-scroll"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--wayland-select",
                "--once",
                "--allow-wayland-pointer",
                "--allow-wayland-scroll"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["jwm-remote", "connect", "127.0.0.1", "--wayland-scroll"])
                .is_err()
        );
        let cli = Cli::try_parse_from([
            "jwm-remote",
            "connect",
            "127.0.0.1",
            "--wayland-pointer",
            "--wayland-scroll",
        ])
        .unwrap();
        assert!(profile_from_command(cli.command).is_err());
        for restricted in [
            "--view-only",
            "--wayland-keyboard",
            "--clipboard",
            "--grab-input",
        ] {
            assert!(
                Cli::try_parse_from([
                    "jwm-remote",
                    "connect",
                    "127.0.0.1",
                    "--wayland-pointer",
                    "--wayland-scroll",
                    restricted
                ])
                .is_err()
            );
        }
    }
}

#[cfg(test)]
mod scroll_copy_cli_tests {
    use super::*;
    #[test]
    fn scroll_copy_is_host_only_default_off_and_does_not_grant_input() {
        for enabled in [false, true] {
            let mut args = vec!["jwm-remote", "host"];
            if enabled {
                args.push("--scroll-copy");
            }
            let Command::Host {
                scroll_copy,
                allow_input,
                allow_wayland_pointer,
                allow_wayland_control,
                allow_wayland_text,
                allow_static_lossless,
                allow_wayland_scroll,
                allow_clipboard,
                ..
            } = Cli::try_parse_from(args).unwrap().command
            else {
                panic!("host expected")
            };
            assert_eq!(scroll_copy, enabled);
            assert!(
                !allow_input
                    && !allow_wayland_pointer
                    && !allow_wayland_control
                    && !allow_wayland_text
                    && !allow_static_lossless
                    && !allow_wayland_scroll
                    && !allow_clipboard
            );
        }
        for args in [
            vec!["jwm-remote", "connect", "127.0.0.1", "--scroll-copy"],
            vec!["jwm-remote", "ssh", "example", "--scroll-copy"],
        ] {
            assert!(
                Cli::try_parse_from(&args).is_err(),
                "unexpectedly accepted {args:?}"
            );
        }
        // Profile save deliberately captures raw connection arguments. Follow
        // run_profile's nested parse/validation boundary, not the outer parser.
        // Neither step opens a connection or writes a profile.
        for connection in [
            vec!["--scroll-copy"],
            vec!["connect", "127.0.0.1", "--scroll-copy"],
            vec!["ssh", "example", "--scroll-copy"],
            vec!["host", "--scroll-copy"],
        ] {
            let args = ["jwm-remote", "profile", "save", "example", "--"]
                .into_iter()
                .chain(connection.iter().copied())
                .collect::<Vec<_>>();
            let Command::Profile {
                action:
                    ProfileAction::Save {
                        connection: raw, ..
                    },
                ..
            } = Cli::try_parse_from(&args).unwrap().command
            else {
                panic!("profile save expected for {args:?}")
            };
            let parsed = Cli::try_parse_from(std::iter::once("jwm-remote".to_owned()).chain(raw));
            if connection[0] == "host" {
                let error = profile_from_command(parsed.unwrap().command).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "only connect and ssh commands can be saved"
                );
            } else {
                assert!(
                    parsed.is_err(),
                    "nested profile connection accepted {args:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod horizontal_scroll_cli_tests {
    use super::*;
    #[test]
    fn horizontal_scroll_is_separate_host_and_viewer_opt_in() {
        for permission in ["--allow-wayland-pointer", "--allow-wayland-control"] {
            let cli = Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--once",
                "--wayland-select",
                permission,
                "--allow-wayland-horizontal-scroll",
            ])
            .unwrap();
            assert!(matches!(
                cli.command,
                Command::Host {
                    allow_wayland_horizontal_scroll: true,
                    allow_wayland_scroll: false,
                    ..
                }
            ));
        }
        for lease in ["--wayland-pointer", "--wayland-control"] {
            let cli = Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "localhost:48221",
                "--viewer-backend",
                "wayland",
                lease,
                "--wayland-horizontal-scroll",
            ])
            .unwrap();
            assert!(matches!(
                &cli.command,
                Command::Connect {
                    wayland_horizontal_scroll: true,
                    wayland_scroll: false,
                    ..
                }
            ));
            assert!(profile_from_command(cli.command).is_err());
        }
        assert!(
            Cli::try_parse_from(["jwm-remote", "host", "--allow-wayland-horizontal-scroll"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "localhost:48221",
                "--wayland-horizontal-scroll"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--once",
                "--wayland-select",
                "--wayland-resize-follow",
                "--allow-wayland-horizontal-scroll"
            ])
            .is_err()
        );
    }
}

#[cfg(test)]
mod popup_cli_tests {
    use super::*;
    #[test]
    fn popup_capture_is_host_only_default_off_and_read_only() {
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "host", "--once", "--wayland-select"])
                .unwrap()
                .command,
            Command::Host {
                wayland_popups: false,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--once",
                "--wayland-select",
                "--wayland-popups"
            ])
            .unwrap()
            .command,
            Command::Host {
                wayland_popups: true,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--once",
                "--wayland-select",
                "--wayland-popups",
                "--wayland-resize-follow"
            ])
            .unwrap()
            .command,
            Command::Host {
                wayland_popups: true,
                wayland_resize_follow: true,
                ..
            }
        ));
        for follow in [false, true] {
            for option in [
                "--allow-input",
                "--allow-clipboard",
                "--allow-window-resize",
                "--allow-wayland-keyboard",
                "--allow-wayland-pointer",
                "--allow-wayland-control",
                "--allow-wayland-scroll",
                "--allow-wayland-horizontal-scroll",
            ] {
                let mut args = vec![
                    "jwm-remote",
                    "host",
                    "--once",
                    "--wayland-select",
                    "--wayland-popups",
                    option,
                ];
                if follow {
                    args.push("--wayland-resize-follow");
                }
                assert!(
                    Cli::try_parse_from(&args).is_err(),
                    "follow={follow}, option={option}"
                );
            }
        }
        for args in [
            vec!["jwm-remote", "host", "--once", "--wayland-popups"],
            vec!["jwm-remote", "host", "--wayland-select", "--wayland-popups"],
            vec!["jwm-remote", "connect", "--wayland-popups"],
            vec!["jwm-remote", "ssh", "--wayland-popups"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
    }
}

fn read_explicit_text(
    reader: impl std::io::Read,
) -> RemoteResult<jwm::remote::wayland_text_wire::ExplicitText> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take((jwm::remote::wayland_text_wire::MAX_TEXT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    jwm::remote::wayland_text_wire::ExplicitText::new(bytes)
}
#[cfg(test)]
mod explicit_text_cli_tests {
    use super::*;
    #[test]
    fn exact_text_is_bounded_and_not_trimmed() {
        let text = read_explicit_text("中文e\u{301}🙂\n".as_bytes()).unwrap();
        assert_eq!(text.as_bytes(), "中文e\u{301}🙂\n".as_bytes());
        assert!(read_explicit_text(&b""[..]).is_err());
        assert!(read_explicit_text(&b"a\0b"[..]).is_err());
        assert!(read_explicit_text(vec![b'a'; 4001].as_slice()).is_err());
    }
    #[test]
    fn text_host_requires_explicit_exclusive_single_source() {
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "host"]).unwrap().command,
            Command::Host {
                allow_wayland_text: false,
                ..
            }
        ));
        let base = [
            "jwm-remote",
            "host",
            "--wayland-select",
            "--once",
            "--allow-wayland-text",
        ];
        assert!(matches!(
            Cli::try_parse_from(base).unwrap().command,
            Command::Host {
                allow_wayland_text: true,
                ..
            }
        ));
        for flag in [
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
            "--allow-wayland-keyboard",
            "--allow-wayland-pointer",
            "--allow-wayland-control",
            "--wayland-popups",
            "--wayland-resize-follow",
        ] {
            let mut args = base.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err(), "{flag}");
        }
        assert!(Cli::try_parse_from(["jwm-remote", "host", "--allow-wayland-text"]).is_err());
    }
    #[test]
    fn text_mode_cannot_be_saved_or_mixed() {
        let args = [
            "jwm-remote",
            "connect",
            "127.0.0.1:7788",
            "--viewer-backend",
            "wayland",
            "--wayland-text-stdin",
        ];
        let parsed = Cli::try_parse_from(args).unwrap();
        assert!(profile_from_command(parsed.command).is_err());
        for extra in [
            "--wayland-keyboard",
            "--wayland-pointer",
            "--wayland-control",
            "--view-only",
            "--grab-input",
        ] {
            let mut a = args.to_vec();
            a.push(extra);
            assert!(Cli::try_parse_from(a).is_err(), "{extra}");
        }
    }
}

fn validate_native_lossless_cli(
    lossless: bool,
    native_input: bool,
    backend: ViewerBackend,
) -> RemoteResult<()> {
    if lossless && native_input && backend != ViewerBackend::Wayland {
        return Err("native input plus static lossless requires --viewer-backend wayland".into());
    }
    Ok(())
}

#[cfg(test)]
mod static_lossless_cli_tests {
    use super::*;
    #[test]
    fn unified_control_lossless_is_explicit_scoped_and_not_saved() {
        let h = [
            "jwm-remote",
            "host",
            "--once",
            "--wayland-select",
            "--allow-wayland-control",
            "--allow-static-lossless",
        ];
        let c = [
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--wayland-control",
            "--static-lossless",
        ];
        assert!(Cli::try_parse_from(h).is_ok());
        assert!(Cli::try_parse_from(c).is_ok());
        assert!(profile_from_command(Cli::try_parse_from(c).unwrap().command).is_err());
        for (vertical, horizontal) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(
                validate_control_lossless_cli(true, true, vertical, horizontal).is_ok(),
                !vertical && !horizontal
            );
            assert!(validate_control_lossless_cli(false, true, vertical, horizontal).is_ok());
            assert!(validate_control_lossless_cli(true, false, vertical, horizontal).is_ok());
        }
        for flag in [
            "--wayland-keyboard",
            "--wayland-pointer",
            "--view-only",
            "--wayland-text-stdin",
            "--clipboard",
            "--grab-input",
            "--follow-source-size",
        ] {
            let mut args = c.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err(), "{flag}");
        }
        for flag in [
            "--allow-wayland-keyboard",
            "--allow-wayland-pointer",
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
            "--wayland-popups",
            "--wayland-resize-follow",
        ] {
            let mut args = h.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err(), "{flag}");
        }
        for flag in ["--wayland-control", "--static-lossless"] {
            assert!(Cli::try_parse_from(["jwm-remote", "ssh", "host", flag]).is_err());
        }
    }

    #[test]
    fn keyboard_lossless_requires_explicit_native_viewer_and_native_host_selection() {
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--allow-static-lossless",
                "--allow-wayland-keyboard",
                "--wayland-select",
                "--once"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "host",
                "--allow-static-lossless",
                "--allow-wayland-keyboard"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--static-lossless",
                "--wayland-keyboard",
                "--viewer-backend",
                "wayland"
            ])
            .is_ok()
        );
        assert!(validate_native_lossless_cli(true, true, ViewerBackend::X11).is_err());
        assert!(validate_native_lossless_cli(true, true, ViewerBackend::Wayland).is_ok());
        assert!(validate_native_lossless_cli(true, false, ViewerBackend::X11).is_ok());
        assert!(validate_native_lossless_cli(false, true, ViewerBackend::X11).is_ok());
    }
    #[test]
    fn pointer_lossless_is_explicit_native_and_rejects_other_combinations() {
        let host = [
            "jwm-remote",
            "host",
            "--once",
            "--wayland-select",
            "--allow-wayland-pointer",
            "--allow-static-lossless",
        ];
        let client = [
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--wayland-pointer",
            "--static-lossless",
        ];
        assert!(Cli::try_parse_from(host).is_ok());
        assert!(Cli::try_parse_from(client).is_ok());
        assert!(profile_from_command(Cli::try_parse_from(client).unwrap().command).is_err());
        for flag in [
            "--allow-wayland-keyboard",
            "--allow-wayland-control",
            "--wayland-popups",
            "--wayland-resize-follow",
            "--allow-clipboard",
            "--allow-input",
            "--allow-window-resize",
        ] {
            let mut args = host.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err(), "{flag}");
        }
        for flag in [
            "--wayland-keyboard",
            "--wayland-control",
            "--view-only",
            "--clipboard",
            "--grab-input",
            "--follow-source-size",
        ] {
            let mut args = client.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err(), "{flag}");
        }
    }
    #[test]
    fn pointer_lossless_vertical_scroll_requires_explicit_scoped_mode() {
        let host = [
            "jwm-remote",
            "host",
            "--once",
            "--wayland-select",
            "--allow-wayland-pointer",
            "--allow-static-lossless",
            "--allow-wayland-scroll",
        ];
        let client = [
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--wayland-pointer",
            "--static-lossless",
            "--wayland-scroll",
        ];
        assert!(matches!(
            Cli::try_parse_from(host).unwrap().command,
            Command::Host {
                allow_static_lossless: true,
                allow_wayland_pointer: true,
                allow_wayland_scroll: true,
                allow_wayland_horizontal_scroll: false,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(client).unwrap().command,
            Command::Connect {
                static_lossless: true,
                wayland_pointer: true,
                wayland_scroll: true,
                wayland_horizontal_scroll: false,
                ..
            }
        ));
        assert!(profile_from_command(Cli::try_parse_from(client).unwrap().command).is_err());
        for flag in ["--allow-wayland-pointer", "--wayland-select", "--once"] {
            let args: Vec<_> = host.iter().copied().filter(|arg| *arg != flag).collect();
            assert!(Cli::try_parse_from(args).is_err(), "missing {flag}");
        }
        for flag in [
            "--allow-wayland-control",
            "--allow-wayland-keyboard",
            "--allow-wayland-text",
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
            "--wayland-popups",
            "--wayland-resize-follow",
        ] {
            let mut args = host.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err(), "{flag}");
        }
        for flag in [
            "--wayland-control",
            "--wayland-keyboard",
            "--wayland-text-stdin",
            "--view-only",
            "--clipboard",
            "--grab-input",
            "--follow-source-size",
        ] {
            let mut args = client.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err(), "{flag}");
        }
        for replacement in ["--view-only", "--wayland-keyboard", "--wayland-control"] {
            let args: Vec<_> = client
                .iter()
                .map(|arg| {
                    if *arg == "--wayland-pointer" {
                        replacement
                    } else {
                        *arg
                    }
                })
                .collect();
            if replacement == "--wayland-control" {
                let parsed = Cli::try_parse_from(args).unwrap();
                let Command::Connect {
                    static_lossless,
                    wayland_control,
                    wayland_scroll,
                    wayland_horizontal_scroll,
                    ..
                } = parsed.command
                else {
                    panic!("connect expected")
                };
                assert!(
                    validate_control_lossless_cli(
                        static_lossless,
                        wayland_control,
                        wayland_scroll,
                        wayland_horizontal_scroll
                    )
                    .is_err()
                );
            } else {
                assert!(Cli::try_parse_from(args).is_err(), "{replacement}");
            }
        }
        let mut reconnect = client.to_vec();
        reconnect.extend(["--reconnect-attempts", "1"]);
        assert!(Cli::try_parse_from(reconnect).is_err());
        // The backend requirement is checked at dispatch, not inferred from the flags.
        assert!(validate_native_lossless_cli(true, true, ViewerBackend::X11).is_err());
    }
    #[test]
    fn horizontal_pointer_lossless_is_independent_and_not_saved_or_ssh() {
        for vertical in [false, true] {
            let mut h = vec![
                "jwm-remote",
                "host",
                "--wayland-select",
                "--once",
                "--allow-wayland-pointer",
                "--allow-static-lossless",
                "--allow-wayland-horizontal-scroll",
            ];
            let mut c = vec![
                "jwm-remote",
                "connect",
                "host",
                "--viewer-backend",
                "wayland",
                "--wayland-pointer",
                "--static-lossless",
                "--wayland-horizontal-scroll",
            ];
            if vertical {
                h.push("--allow-wayland-scroll");
                c.push("--wayland-scroll");
            }
            match Cli::try_parse_from(&h).unwrap().command {
                Command::Host {
                    allow_wayland_scroll,
                    allow_wayland_horizontal_scroll,
                    ..
                } => {
                    assert_eq!(allow_wayland_scroll, vertical);
                    assert!(allow_wayland_horizontal_scroll);
                }
                _ => panic!("host"),
            }
            match Cli::try_parse_from(&c).unwrap().command {
                Command::Connect {
                    wayland_scroll,
                    wayland_horizontal_scroll,
                    ..
                } => {
                    assert_eq!(wayland_scroll, vertical);
                    assert!(wayland_horizontal_scroll);
                }
                _ => panic!("client"),
            }
            assert!(profile_from_command(Cli::try_parse_from(&c).unwrap().command).is_err());
            for flag in ["--allow-wayland-pointer", "--wayland-select", "--once"] {
                assert!(Cli::try_parse_from(h.iter().copied().filter(|arg| *arg != flag)).is_err());
            }
            for flag in [
                "--allow-wayland-keyboard",
                "--allow-wayland-control",
                "--allow-wayland-text",
                "--allow-clipboard",
                "--allow-window-resize",
                "--wayland-popups",
                "--wayland-resize-follow",
            ] {
                let mut mixed = h.clone();
                mixed.push(flag);
                assert!(Cli::try_parse_from(mixed).is_err());
            }
            for flag in [
                "--wayland-keyboard",
                "--wayland-control",
                "--view-only",
                "--wayland-text-stdin",
                "--clipboard",
                "--grab-input",
                "--follow-source-size",
            ] {
                let mut mixed = c.clone();
                mixed.push(flag);
                assert!(Cli::try_parse_from(mixed).is_err());
            }
            let mut reconnect = c.clone();
            reconnect.extend(["--reconnect-attempts", "1"]);
            assert!(Cli::try_parse_from(reconnect).is_err());
        }
        for flag in [
            "--wayland-horizontal-scroll",
            "--static-lossless",
            "--wayland-pointer",
        ] {
            assert!(Cli::try_parse_from(["jwm-remote", "ssh", "host", flag]).is_err());
        }
        assert!(
            Cli::try_parse_from([
                "jwm-remote",
                "connect",
                "host",
                "--view-only",
                "--static-lossless",
                "--wayland-horizontal-scroll"
            ])
            .is_err()
        );
        assert!(validate_native_lossless_cli(true, true, ViewerBackend::X11).is_err());
    }

    #[test]
    fn capability_requires_explicit_readonly_and_is_not_saved() {
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "host"]).unwrap().command,
            Command::Host {
                allow_static_lossless: false,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "host", "--allow-static-lossless"])
                .unwrap()
                .command,
            Command::Host {
                allow_static_lossless: true,
                ..
            }
        ));
        let base = [
            "jwm-remote",
            "connect",
            "host",
            "--view-only",
            "--static-lossless",
        ];
        assert!(profile_from_command(Cli::try_parse_from(base).unwrap().command).is_err());
        assert!(
            Cli::try_parse_from(["jwm-remote", "connect", "host", "--static-lossless"]).is_err()
        );
        for flag in [
            "--wayland-keyboard",
            "--wayland-pointer",
            "--wayland-control",
            "--wayland-text-stdin",
            "--clipboard",
            "--grab-input",
            "--follow-source-size",
        ] {
            let mut args = base.to_vec();
            args.push(flag);
            assert!(Cli::try_parse_from(args).is_err(), "{flag}");
        }
        for flag in [
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
            "--allow-wayland-pointer",
            "--allow-wayland-control",
            "--allow-wayland-text",
        ] {
            assert!(
                Cli::try_parse_from(["jwm-remote", "host", "--allow-static-lossless", flag])
                    .is_err(),
                "{flag}"
            );
        }
    }
}

fn validate_control_lossless_cli(
    lossless: bool,
    control: bool,
    vertical: bool,
    horizontal: bool,
) -> RemoteResult<()> {
    if lossless && control && (vertical || horizontal) {
        return Err("unified control with static lossless repair does not support scroll".into());
    }
    Ok(())
}

fn validate_popup_viewer_cli(enabled: bool, backend: ViewerBackend) -> RemoteResult<()> {
    if enabled && backend != ViewerBackend::Wayland {
        return Err("popup pointer requires --viewer-backend wayland".into());
    }
    Ok(())
}

#[cfg(test)]
mod popup_pointer_cli_tests {
    use super::*;
    #[test]
    fn popup_is_explicit_native_exclusive_and_not_saved() {
        let h = [
            "jwm-remote",
            "host",
            "--wayland-select",
            "--once",
            "--allow-wayland-popup-pointer",
        ];
        let c = [
            "jwm-remote",
            "connect",
            "host",
            "--viewer-backend",
            "wayland",
            "--wayland-popup-pointer",
        ];
        assert!(matches!(
            Cli::try_parse_from(h).unwrap().command,
            Command::Host {
                allow_wayland_popup_pointer: true,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(c).unwrap().command,
            Command::Connect {
                wayland_popup_pointer: true,
                ..
            }
        ));
        assert!(profile_from_command(Cli::try_parse_from(c).unwrap().command).is_err());
        for flag in [
            "--allow-input",
            "--allow-clipboard",
            "--allow-window-resize",
            "--allow-wayland-keyboard",
            "--allow-wayland-pointer",
            "--allow-wayland-control",
            "--allow-wayland-text",
            "--allow-wayland-scroll",
            "--allow-wayland-horizontal-scroll",
            "--allow-static-lossless",
            "--wayland-popups",
            "--wayland-resize-follow",
            "--scroll-copy",
        ] {
            let mut a = h.to_vec();
            a.push(flag);
            assert!(Cli::try_parse_from(a).is_err(), "{flag}");
        }
        for flag in [
            "--view-only",
            "--wayland-keyboard",
            "--wayland-pointer",
            "--wayland-control",
            "--wayland-text-stdin",
            "--wayland-scroll",
            "--wayland-horizontal-scroll",
            "--static-lossless",
            "--clipboard",
            "--grab-input",
            "--follow-source-size",
        ] {
            let mut a = c.to_vec();
            a.push(flag);
            assert!(Cli::try_parse_from(a).is_err(), "{flag}");
        }
        for args in [
            vec!["--reconnect-attempts", "1"],
            vec!["--resize-source", "320x240"],
        ] {
            let mut a = c.to_vec();
            a.extend(args);
            assert!(Cli::try_parse_from(a).is_err());
        }
        for absent in ["--wayland-select", "--once"] {
            assert!(Cli::try_parse_from(h.into_iter().filter(|a| *a != absent)).is_err());
        }
        for flag in ["--wayland-popup-pointer", "--allow-wayland-popup-pointer"] {
            assert!(Cli::try_parse_from(["jwm-remote", "ssh", "host", flag]).is_err());
        }
        assert!(validate_popup_viewer_cli(true, ViewerBackend::X11).is_err());
        assert!(validate_popup_viewer_cli(true, ViewerBackend::Wayland).is_ok());
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "host"]).unwrap().command,
            Command::Host {
                allow_wayland_popup_pointer: false,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "connect", "host"])
                .unwrap()
                .command,
            Command::Connect {
                wayland_popup_pointer: false,
                ..
            }
        ));
    }
}

fn validate_wayland_seamless_cli(enabled: bool, backend: ViewerBackend) -> RemoteResult<()> {
    if enabled && backend != ViewerBackend::Wayland {
        return Err(profile_error(
            "--wayland-seamless-input requires --viewer-backend wayland; no X11 fallback",
        )
        .into());
    }
    if enabled && !cfg!(feature = "remote-wayland") {
        return Err(
            profile_error("--wayland-seamless-input requires a remote-wayland build").into(),
        );
    }
    Ok(())
}

/// Shared parser-to-runtime boundary, used by run and CLI regression tests.
fn connect_options(command: Command) -> RemoteResult<(ClientOptions, u8)> {
    let Command::Connect {
        quality,
        stats_json,
        viewer_backend,
        viewer_wayland_display,
        reconnect_attempts,
        address,
        prefer_lan,
        audio: _,
        relay,
        jpeg: _,
        toggle,
        next_source: _,
        key_file,
        display,
        window_size,
        resize_source,
        follow_source_size,
        wayland_keyboard,
        wayland_pointer,
        wayland_control,
        wayland_seamless_input,
        wayland_control_duration,
        wayland_text_stdin,
        wayland_popup_pointer,
        static_lossless,
        wayland_scroll,
        wayland_horizontal_scroll,
        window_position,
        view_only,
        grab_input,
        seamless_input,
        receive_clipboard,
        clipboard,
        clipboard_mode,
        clipboard_direction,
        clipboard_file_limit,
        frame_limits,
        escape_key,
        scaling,
    } = command
    else {
        return Err(profile_error("connect command expected").into());
    };
    let (clipboard, clipboard_mode, clipboard_direction) = viewer_clipboard(
        clipboard,
        clipboard_mode,
        clipboard_direction,
        receive_clipboard,
    );
    let viewer_backend = viewer_backend.unwrap_or_default();
    if toggle && viewer_backend == ViewerBackend::Wayland {
        return Err(profile_error("--toggle requires a desktop viewer").into());
    }
    validate_control_lossless_cli(
        static_lossless,
        wayland_control,
        wayland_scroll,
        wayland_horizontal_scroll,
    )?;
    validate_wayland_seamless_cli(wayland_seamless_input, viewer_backend)?;
    validate_popup_viewer_cli(wayland_popup_pointer, viewer_backend)?;
    validate_native_lossless_cli(
        static_lossless,
        wayland_keyboard || wayland_pointer || wayland_control,
        viewer_backend,
    )?;
    validate_follow_source_cli(
        follow_source_size,
        viewer_backend,
        viewer_wayland_display.as_deref(),
    )?;
    let key = relay.desktop_key(key_file, Role::Viewer)?;
    let address = relay.endpoint(address)?.with_lan(prefer_lan)?;
    Ok((
        ClientOptions {
            quality,
            stats_json,
            control_duration: wayland_control_duration.unwrap_or_default(),
            viewer_backend,
            viewer_wayland_display,
            peer_label: address.label(),
            address,
            key: KeySource::File(key),
            display,
            window_size,
            resize_source,
            follow_source_size,
            wayland_keyboard,
            wayland_pointer,
            wayland_control,
            wayland_gestures: false,
            resumable_control: wayland_seamless_input,
            wayland_seamless_input,
            wayland_popup_pointer,
            static_lossless,
            wayland_text: if wayland_text_stdin {
                Some(read_explicit_text(std::io::stdin().lock())?)
            } else {
                None
            },
            wayland_scroll,
            wayland_horizontal_scroll,
            window_position,
            x11_parent_window: None,
            view_only,
            grab_input,
            seamless_input,
            clipboard,
            clipboard_mode,
            clipboard_direction,
            clipboard_file_limit,
            frame_limits: frame_limits.limits(),
            escape_key,
            scaling,
        },
        reconnect_attempts,
    ))
}

#[cfg(test)]
mod wayland_seamless_cli_tests {
    use super::*;

    const CLIENT: [&str; 9] = [
        "jwm-remote",
        "connect",
        "host",
        "--key-file",
        "/unused-key",
        "--viewer-backend",
        "wayland",
        "--wayland-control",
        "--wayland-seamless-input",
    ];
    const HOST: [&str; 6] = [
        "jwm-remote",
        "host",
        "--wayland-select",
        "--once",
        "--allow-wayland-control",
        "--allow-resumable-control",
    ];

    #[test]
    fn native_seamless_cli_forwards_real_options_and_defaults_off() {
        for args in [
            vec!["jwm-remote", "connect", "host", "--key-file", "/unused-key"],
            CLIENT[..8].to_vec(),
        ] {
            let (options, attempts) =
                connect_options(Cli::try_parse_from(args).unwrap().command).unwrap();
            assert!(!options.resumable_control && !options.wayland_seamless_input);
            assert_eq!(attempts, 0);
        }
        let parsed = Cli::try_parse_from(CLIENT).unwrap().command;
        if cfg!(feature = "remote-wayland") {
            let (options, attempts) = connect_options(parsed).unwrap();
            assert!(
                options.wayland_control
                    && options.resumable_control
                    && options.wayland_seamless_input
            );
            assert_eq!(options.viewer_backend, ViewerBackend::Wayland);
            assert!(
                options.seamless_input.is_none()
                    && !options.grab_input
                    && !options.clipboard
                    && !options.static_lossless
            );
            assert_eq!(attempts, 0);
        } else {
            assert!(
                connect_options(parsed)
                    .unwrap_err()
                    .to_string()
                    .contains("remote-wayland build")
            );
        }
        assert!(matches!(
            Cli::try_parse_from(["jwm-remote", "host"]).unwrap().command,
            Command::Host {
                allow_resumable_control: false,
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(HOST).unwrap().command,
            Command::Host {
                allow_wayland_control: true,
                allow_resumable_control: true,
                once: true,
                wayland_select: true,
                ..
            }
        ));
    }

    #[test]
    fn native_seamless_cli_rejects_incompatible_modes() {
        for extra in [
            vec!["--view-only"],
            vec!["--wayland-keyboard"],
            vec!["--wayland-pointer"],
            vec!["--wayland-text-stdin"],
            vec!["--wayland-popup-pointer"],
            vec!["--clipboard"],
            vec!["--grab-input"],
            vec!["--seamless-input"],
            vec!["--static-lossless"],
            vec!["--resize-source", "640x480"],
            vec!["--follow-source-size"],
            vec!["--reconnect-attempts", "1"],
        ] {
            assert!(
                Cli::try_parse_from(CLIENT.into_iter().chain(extra.clone())).is_err(),
                "{extra:?}"
            );
        }
        for extra in [
            "--allow-static-lossless",
            "--allow-input",
            "--allow-clipboard",
            "--wayland-popups",
            "--wayland-resize-follow",
        ] {
            assert!(
                Cli::try_parse_from(HOST.into_iter().chain([extra])).is_err(),
                "{extra}"
            );
        }
        for removed in ["--allow-wayland-control", "--wayland-select", "--once"] {
            assert!(
                Cli::try_parse_from(HOST.into_iter().filter(|arg| *arg != removed)).is_err(),
                "{removed}"
            );
        }
        assert!(
            Cli::try_parse_from(CLIENT.into_iter().filter(|arg| *arg != "--wayland-control"))
                .is_err()
        );
    }

    #[test]
    fn native_seamless_cli_wrong_backend_fails_before_key_or_network_io() {
        let args = CLIENT.map(|arg| if arg == "wayland" { "x11" } else { arg });
        let error = run(Cli::try_parse_from(args).unwrap().command)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("requires --viewer-backend wayland"),
            "{error}"
        );
    }

    #[test]
    fn native_seamless_cli_has_no_ssh_or_saved_authority() {
        for flag in [
            "--wayland-seamless-input",
            "--allow-resumable-control",
            "--resumable-control",
        ] {
            assert!(Cli::try_parse_from(["jwm-remote", "ssh", "host", flag]).is_err());
        }
        let error = profile_from_command(Cli::try_parse_from(CLIENT).unwrap().command)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Wayland seamless input consent cannot be saved"));
        assert!(profile_from_command(Cli::try_parse_from(HOST).unwrap().command).is_err());
    }

    #[test]
    fn native_seamless_cli_help_discloses_both_peers_and_fixed_lifetime() {
        let help = Cli::try_parse_from(["jwm-remote", "connect", "--help"])
            .unwrap_err()
            .to_string();
        for text in [
            "--wayland-seamless-input",
            "--allow-resumable-control",
            "30s",
            "Ctrl+Super+F12",
            "no automatic regrant",
        ] {
            assert!(help.contains(text), "missing {text}: {help}");
        }
    }
}

fn parse_control_duration(value: &str) -> Result<ControlDuration, String> {
    let seconds = value.parse::<u16>().map_err(|_| {
        "control duration must be an integer from 30 through 300 seconds".to_owned()
    })?;
    ControlDuration::from_secs(seconds).map_err(|error| error.to_string())
}

#[cfg(test)]
mod control_duration_cli_tests {
    use super::*;
    const CLIENT: [&str; 9] = [
        "jwm-remote",
        "connect",
        "host",
        "--key-file",
        "/unused-key",
        "--viewer-backend",
        "wayland",
        "--wayland-control",
        "--wayland-seamless-input",
    ];
    const HOST: [&str; 6] = [
        "jwm-remote",
        "host",
        "--wayland-select",
        "--once",
        "--allow-wayland-control",
        "--allow-resumable-control",
    ];
    #[test]
    fn duration_cli_defaults_thirty_and_explicit_options_are_exact() {
        for value in [None, Some("30"), Some("120"), Some("300")] {
            let suffix: Vec<&str> = value
                .map(|value| vec!["--wayland-control-duration", value])
                .unwrap_or_default();
            let command = Cli::try_parse_from(CLIENT.into_iter().chain(suffix))
                .unwrap()
                .command;
            if cfg!(feature = "remote-wayland") {
                let (options, attempts) = connect_options(command).unwrap();
                assert_eq!(
                    options.control_duration.as_secs(),
                    value.unwrap_or("30").parse::<u16>().unwrap()
                );
                assert!(options.resumable_control && options.wayland_seamless_input);
                assert_eq!(attempts, 0);
            }
            let suffix: Vec<&str> = value
                .map(|value| vec!["--max-wayland-control-duration", value])
                .unwrap_or_default();
            let Command::Host {
                max_wayland_control_duration,
                ..
            } = Cli::try_parse_from(HOST.into_iter().chain(suffix))
                .unwrap()
                .command
            else {
                panic!("host expected");
            };
            assert_eq!(
                max_wayland_control_duration.unwrap_or_default().as_secs(),
                value.unwrap_or("30").parse::<u16>().unwrap()
            );
        }
        let (options, _) = connect_options(
            Cli::try_parse_from(["jwm-remote", "connect", "host", "--key-file", "/unused-key"])
                .unwrap()
                .command,
        )
        .unwrap();
        assert_eq!(options.control_duration.as_secs(), 30);
        assert!(!options.resumable_control);
    }
    #[test]
    fn duration_cli_rejects_unbounded_values_or_missing_explicit_mode() {
        for value in ["0", "29", "301", "65536", "-1", "30.5", "forever"] {
            assert!(
                Cli::try_parse_from(
                    CLIENT
                        .into_iter()
                        .chain(["--wayland-control-duration", value])
                )
                .is_err()
            );
            assert!(
                Cli::try_parse_from(
                    HOST.into_iter()
                        .chain(["--max-wayland-control-duration", value])
                )
                .is_err()
            );
        }
        for removed in ["--wayland-seamless-input", "--wayland-control"] {
            assert!(
                Cli::try_parse_from(
                    CLIENT
                        .into_iter()
                        .filter(|arg| *arg != removed)
                        .chain(["--wayland-control-duration", "120"])
                )
                .is_err()
            );
        }
        assert!(
            Cli::try_parse_from(
                HOST.into_iter()
                    .filter(|arg| *arg != "--allow-resumable-control")
                    .chain(["--max-wayland-control-duration", "120"])
            )
            .is_err()
        );
        for flag in [
            "--wayland-control-duration",
            "--max-wayland-control-duration",
        ] {
            assert!(Cli::try_parse_from(["jwm-remote", "ssh", "host", flag, "120"]).is_err());
        }
    }
    #[test]
    fn explicit_duration_even_thirty_is_never_profile_saved() {
        for value in ["30", "120", "300"] {
            let command = Cli::try_parse_from(
                CLIENT
                    .into_iter()
                    .chain(["--wayland-control-duration", value]),
            )
            .unwrap()
            .command;
            assert!(
                profile_from_command(command)
                    .unwrap_err()
                    .to_string()
                    .contains("consent cannot be saved")
            );
        }
    }
}
