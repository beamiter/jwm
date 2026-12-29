#![deny(clippy::correctness, clippy::suspicious, clippy::perf)]
#![allow(clippy::style, clippy::complexity, clippy::pedantic)]
#![recursion_limit = "512"]

use chrono::Local;
use clap::{Parser, Subcommand};
use glob::glob;

mod nested_smoke;
mod perf;
mod perf_contract;
use nix::fcntl::{Flock, FlockArg, OFlag, open};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo, read, write as nix_write};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::flag;
use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const DAEMON_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const RESPONSE_LOCK_TIMEOUT: Duration = Duration::from_secs(12);
/// Linux guarantees atomic FIFO writes up to at least 4096 bytes. Keeping one
/// control command inside that bound lets the nonblocking client use one write
/// without risking a duplicated partial command on retry.
const MAX_CONTROL_COMMAND_BYTES: usize = 4096;
/// Bound each CLI response payload independently of chunking or subscription
/// length. The terminating newline does not count toward this limit.
const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;
const IPC_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DAEMON_PIDFILE_BYTES: usize = 256;
// A daemon argv is small; reject unexpectedly large procfs input rather than
// allocating Linux's potentially multi-megabyte maximum argument vector.
const MAX_DAEMON_CMDLINE_BYTES: usize = 128 * 1024;

fn read_bounded_regular_file(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    // Opening a substituted FIFO must never wait for its writer. Check the
    // opened descriptor, so a path replacement cannot bypass the type check.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    let mut bytes = Vec::new();
    // Procfs reports zero size for cmdline, and ordinary files can grow during
    // the read, so the actual bytes read enforce the bound.
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds read limit",
        ));
    }
    Ok(bytes)
}

fn read_bounded_text_file(path: &Path, limit: usize) -> io::Result<String> {
    String::from_utf8(read_bounded_regular_file(path, limit)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

// --- Runtime directory (XDG_RUNTIME_DIR) ---

fn runtime_dir() -> PathBuf {
    match jwm::ipc_server::validated_socket_path() {
        Ok(socket) => socket
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/dev/null/jwm-runtime-unavailable")),
        Err(error) => {
            eprintln!("Refusing unsafe JWM runtime directory: {error}");
            // A deterministic path below a regular device file makes later
            // filesystem operations fail closed instead of following an
            // attacker-controlled runtime directory.
            PathBuf::from("/dev/null/jwm-runtime-unavailable")
        }
    }
}

fn pidfile_path() -> PathBuf {
    runtime_dir().join("jwm_daemon.pid")
}

fn daemon_lock_path() -> PathBuf {
    runtime_dir().join("jwm_daemon.lock")
}

fn daemon_operation_lock_path() -> PathBuf {
    runtime_dir().join("jwm_daemon.operation.lock")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessIdentity {
    pid: i32,
    start_time: u64,
    boot_id: [u8; 16],
}

fn parse_boot_id(value: &str) -> Option<[u8; 16]> {
    let compact: Vec<_> = value.trim().bytes().filter(|byte| *byte != b'-').collect();
    if compact.len() != 32 {
        return None;
    }
    let mut boot_id = [0u8; 16];
    for (index, pair) in compact.chunks_exact(2).enumerate() {
        let high = (pair[0] as char).to_digit(16)? as u8;
        let low = (pair[1] as char).to_digit(16)? as u8;
        boot_id[index] = (high << 4) | low;
    }
    Some(boot_id)
}

fn format_boot_id(boot_id: [u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(32);
    for byte in boot_id {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn current_boot_id() -> Option<[u8; 16]> {
    let value = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    parse_boot_id(&value)
}

fn parse_linux_proc_stat_identity(stat: &str) -> Option<(char, u64)> {
    let fields = stat.rsplit_once(") ")?.1;
    let mut fields = fields.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let start_time = fields.nth(18)?.parse().ok()?;
    Some((state, start_time))
}

fn process_identity(pid: i32) -> Option<ProcessIdentity> {
    if pid <= 0 {
        return None;
    }
    let (state, start_time) = fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| parse_linux_proc_stat_identity(&stat))?;
    if matches!(state, 'Z' | 'X' | 'x') || start_time == 0 {
        return None;
    }
    Some(ProcessIdentity {
        pid,
        start_time,
        boot_id: current_boot_id()?,
    })
}

fn parse_daemon_pidfile(content: &str) -> Option<ProcessIdentity> {
    let mut fields = content.split_whitespace();
    if fields.next()? != "v2" {
        return None;
    }
    let pid = fields.next()?.parse().ok()?;
    let start_time = fields.next()?.parse().ok()?;
    let boot_id = parse_boot_id(fields.next()?)?;
    if fields.next().is_some() || pid <= 0 || start_time == 0 {
        return None;
    }
    Some(ProcessIdentity {
        pid,
        start_time,
        boot_id,
    })
}

fn parse_v1_daemon_pidfile(content: &str) -> Option<(i32, u64)> {
    let mut fields = content.split_whitespace();
    if fields.next()? != "v1" {
        return None;
    }
    let pid = fields.next()?.parse().ok()?;
    let start_time = fields.next()?.parse().ok()?;
    (fields.next().is_none() && pid > 0 && start_time > 0).then_some((pid, start_time))
}

/// Read the pid-only format written by jwm-tool releases before process
/// start-time binding was introduced. Callers must authenticate the live
/// process before trusting the returned PID.
fn parse_legacy_daemon_pidfile(content: &str) -> Option<i32> {
    let mut fields = content.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    (fields.next().is_none() && pid > 0).then_some(pid)
}

fn process_identity_matches(expected: ProcessIdentity) -> bool {
    process_identity(expected.pid) == Some(expected)
}

fn control_pipe_path(daemon_pid: i32) -> PathBuf {
    runtime_dir().join(format!("jwm_control_{}", daemon_pid))
}

fn response_path(control_pipe: &Path) -> PathBuf {
    let name = control_pipe
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    control_pipe
        .parent()
        .filter(|parent| parent.is_absolute())
        .map(Path::to_path_buf)
        .unwrap_or_else(runtime_dir)
        .join(format!("{}_response", name))
}

#[derive(Debug)]
struct ResponseLock {
    _flock: Flock<File>,
    legacy_path: PathBuf,
}

impl Drop for ResponseLock {
    fn drop(&mut self) {
        // The legacy create_new protocol needs the sentinel removed to admit
        // its next owner. `_flock` is released only after this Drop body, so
        // new clients cannot race each other while handing the path over.
        let _ = fs::remove_file(&self.legacy_path);
    }
}

fn response_lock_path(control_pipe: &Path) -> PathBuf {
    response_path(control_pipe).with_extension("lock")
}

fn response_flock_path(control_pipe: &Path) -> PathBuf {
    response_path(control_pipe).with_extension("flock")
}

fn read_legacy_response_lock_owner(path: &Path) -> Option<i32> {
    let record = read_bounded_text_file(path, MAX_DAEMON_PIDFILE_BYTES).ok()?;
    parse_legacy_daemon_pidfile(&record)
}

fn acquire_response_lock(control_pipe: &Path, timeout: Duration) -> io::Result<ResponseLock> {
    let legacy_path = response_lock_path(control_pipe);
    let flock_path = response_flock_path(control_pipe);
    let deadline = Instant::now() + timeout;

    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "another jwm-tool command is still waiting for the daemon response",
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&flock_path)?;
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(flock) => {
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&legacy_path)
                {
                    Ok(mut sentinel) => {
                        writeln!(sentinel, "{}", std::process::id())?;
                        sentinel.flush()?;
                        return Ok(ResponseLock {
                            _flock: flock,
                            legacy_path,
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        let owner_live = read_legacy_response_lock_owner(&legacy_path)
                            .is_some_and(|pid| process_identity(pid).is_some());
                        let old_enough_to_be_stale = fs::metadata(&legacy_path)
                            .and_then(|metadata| metadata.modified())
                            .ok()
                            .and_then(|modified| modified.elapsed().ok())
                            .is_some_and(|age| age >= Duration::from_secs(1));
                        if !owner_live && old_enough_to_be_stale {
                            match fs::remove_file(&legacy_path) {
                                Ok(()) => {}
                                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                                Err(error) => return Err(error),
                            }
                            drop(flock);
                            continue;
                        }
                        drop(flock);
                    }
                    Err(error) => return Err(error),
                }

                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "another jwm-tool command is still waiting for the daemon response",
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err((_file, error))
                if error == nix::errno::Errno::EWOULDBLOCK
                    || error == nix::errno::Errno::EAGAIN =>
            {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "another jwm-tool command is still waiting for the daemon response",
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err((_file, error)) => return Err(io::Error::from_raw_os_error(error as i32)),
        }
    }
}

fn acquire_daemon_lock_at(path: &Path) -> io::Result<Flock<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(mut file) => {
            file.set_len(0)?;
            writeln!(file, "{}", std::process::id())?;
            file.flush()?;
            Ok(file)
        }
        Err((_file, error))
            if error == nix::errno::Errno::EWOULDBLOCK || error == nix::errno::Errno::EAGAIN =>
        {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "another jwm-tool daemon owns the runtime lock",
            ))
        }
        Err((_file, error)) => Err(io::Error::from_raw_os_error(error as i32)),
    }
}

fn acquire_daemon_operation_lock(timeout: Duration) -> io::Result<Flock<File>> {
    let deadline = Instant::now() + timeout;
    loop {
        match acquire_daemon_lock_at(&daemon_operation_lock_path()) {
            Ok(lock) => return Ok(lock),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "another jwm-tool daemon lifecycle operation is still running",
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error),
        }
    }
}

fn control_pipe_glob_pattern() -> String {
    format!("{}/jwm_control_*", runtime_dir().display())
}

// --- CLI ---

#[derive(Parser)]
#[command(
    name = "jwm-tool",
    version,
    about = "JWM 管理工具（单二进制多子命令）",
    long_about = "JWM 管理工具 — 通过 IPC 控制 JWM 窗口管理器。\n\
                  支持守护进程管理、窗口/标签/布局操作、事件订阅等功能。\n\
                  IPC 套接字位于 $XDG_RUNTIME_DIR/jwm-ipc.sock",
    after_help = "\x1b[1m示例:\x1b[0m\n  \
                  jwm-tool daemon                        # 启动守护进程\n  \
                  jwm-tool status                        # 查看守护进程状态\n  \
                  jwm-tool health --json                 # 查看 JWM 实时健康状态\n  \
                  jwm-tool capabilities                  # 发现 IPC 控制面\n  \
                  jwm-tool msg view --args '{\"tag\":2}'   # 切换到标签 2\n  \
                  jwm-tool msg get_windows               # 查询所有窗口\n  \
                  jwm-tool msg get_windows --raw          # 查询并输出原始 JSON\n  \
                  jwm-tool rebuild                       # 重新编译并重启 JWM"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 把 24 张整点图片打包成动态 HEIC 壁纸。省略目录时打开图形选择器。
    WallpaperPack {
        folder: Option<PathBuf>,
        /// 输出文件路径，默认保存到 JWM 壁纸库。
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// 启动守护进程（管理 JWM 进程的生命周期）
    Daemon {
        /// 自定义JWM可执行文件路径（默认 /usr/local/bin/jwm，可用 env JWM_BINARY 覆盖）
        #[arg(long, env = "JWM_BINARY")]
        jwm_binary: Option<String>,
        /// 指定运行后端（可用 env JWM_BACKEND 覆盖）
        #[arg(long, env = "JWM_BACKEND")]
        backend: Option<String>,
    },

    /// 重启 JWM 进程
    Restart,
    /// 停止 JWM 进程（守护进程保持运行）
    Stop,
    /// 启动 JWM 进程（需先启动守护进程）
    Start,
    /// 退出守护进程及 JWM
    Quit,
    /// 查看守护进程与 JWM 运行状态
    Status,

    /// 查看 JWM 实时健康状态（不依赖守护进程）
    Health {
        /// 输出版本化 JSON 状态
        #[arg(long)]
        json: bool,
    },

    /// 列出 JWM IPC 支持的命令、查询和订阅主题
    Capabilities {
        /// 输出机器可读 JSON
        #[arg(long)]
        json: bool,
    },

    /// 编译并重启 JWM（cargo build --release）
    Rebuild {
        /// JWM 源码目录（默认 $HOME/jwm，可用 env JWM_DIR 覆盖）
        #[arg(long, env = "JWM_DIR", default_value_t = default_jwm_dir())]
        jwm_dir: String,
    },

    /// 安装 JWM 与桌面入口（参考 install-jwm.sh）
    Install {
        /// JWM 源码目录（默认 $HOME/jwm，可用 env JWM_DIR 覆盖）
        #[arg(long, env = "JWM_DIR", default_value_t = default_jwm_dir())]
        jwm_dir: String,
    },

    /// 检查守护进程是否存活（未运行时退出码为 1）
    DaemonCheck,
    /// 重启守护进程
    DaemonRestart,

    /// 打印调试信息（PID、套接字、控制管道等）
    Debug,

    /// 性能契约 (Phase 5)：采集带系统标签的基线，按回归预算对比
    Perf {
        #[command(subcommand)]
        action: PerfAction,
    },

    /// 对比 niri / Hyprland 打印 wayland-udev 后端竞争力审计
    WaylandAudit {
        /// 输出 Markdown 表格，便于贴进文档或 issue
        #[arg(long)]
        markdown: bool,
    },

    /// 聚合 Wayland/KMS/合成器诊断状态
    ///
    /// IPC 完全不可用时返回非零；旧服务仅部分查询成功时保留可用结果并标记 degraded。
    WaylandStatus {
        /// 输出完整 JSON 响应集合
        #[arg(long)]
        json: bool,
    },

    /// Wayland smoke matrix 预检（不启动 GUI 客户端）
    WaylandSmoke {
        /// 输出完整 JSON 矩阵
        #[arg(long)]
        json: bool,
        /// 保存 JSON 报告；可选目录，默认 $XDG_RUNTIME_DIR/jwm-smoke
        #[arg(long, value_name = "DIR", num_args = 0..=1)]
        save: Option<Option<PathBuf>>,
    },

    /// 嵌套后端冒烟矩阵：启动 wayland-winit / wayland-x11 及 Xephyr 内的
    /// x11rb / xcb，验证启动、IPC 健康、配置重载、窗口生命周期、截图能力、
    /// 策略场景（x11rb vs xcb 可观测状态差分）与干净退出
    NestedSmoke {
        /// 只测指定后端（winit | x11 | x11rb | xcb | x11-transports；
        /// 默认按宿主会话自动选择全部）
        #[arg(long, value_name = "BACKEND")]
        backend: Option<String>,
        /// 输出版本化 JSON 报告
        #[arg(long)]
        json: bool,
        /// 保存 JSON 报告；可选目录，默认 $XDG_RUNTIME_DIR/jwm-smoke
        #[arg(long, value_name = "DIR", num_args = 0..=1)]
        save: Option<Option<PathBuf>>,
        /// 被测 jwm 可执行文件（默认与 jwm-tool 同目录，其次 PATH）
        #[arg(long, env = "JWM_BINARY", value_name = "PATH")]
        jwm_binary: Option<PathBuf>,
        /// 窗口生命周期步骤使用的客户端命令（空格分隔；默认自动探测）
        #[arg(long, value_name = "CMD")]
        client: Option<String>,
        /// 通过时也保留私有运行目录与日志
        #[arg(long)]
        keep: bool,
    },

    /// 打印推荐的 Wayland scrolling 触控板手势配置片段
    WaylandGestureConfig {
        /// 只输出 TOML 片段，不带说明文字
        #[arg(long)]
        toml: bool,
    },

    /// 向 JWM IPC 发送消息 (JSON)
    #[command(
        long_about = "通过 Unix 套接字向 JWM 发送 IPC 消息。\n\
                      名称以 get_ 开头或已注册为查询时自动发送 query。\n\n\
                      \x1b[1m可用命令:\x1b[0m\n  \
                      窗口: focusstack, focus_direction, swap_direction, killclient, zoom, togglefloating, togglemaximize,\n        \
                      togglesticky, togglepip, togglescratchpad, toggle_spawn_placement, movestack, snap_window, restore_snap\n  \
                      布局: setmfact, setcfact, incnmaster, setlayout, cyclelayout, togglebar\n  \
                      标签: view, tag, toggleview, toggletag, loopview\n  \
                      显示器: focusmon, tagmon, focus_monitor_direction, send_monitor_direction\n  \
                      其他: spawn, quit, restart, reload_config, set_config, set_config_batch, command_batch\n  \
                      录屏: start_recording, set_recording_region, stop_recording, get_recording_status, toggle_recording, adjust_recording_region\n  \
                      录音: start_audio_recording, stop_audio_recording, get_audio_recording_status, toggle_audio_recording\n  \
                      导航: window_switcher, application_switcher, toggle_overview, toggle_tags_overview\n  \
                      通知: notify, close_notification, clear_notifications\n  \
                      WaterLily: toggle_waterlily, waterlily_case, waterlily_palette, get_waterlily_status\n\n\
                      \x1b[1m可用查询:\x1b[0m\n  \
                      get_status, get_capabilities, get_windows, get_workspaces, get_monitors, get_tree,\n  \
                      get_config, get_config_status, get_version, get_show_bar, get_vf, get_owns_output,\n  \
                      get_visible_fullscreen, get_bar_visible, get_bar, get_closed_placement, get_cp,\n  \
                      get_prev_layout, get_pl\n  \
                      完整列表: jwm-tool capabilities\n\n\
                      \x1b[1m可用布局:\x1b[0m\n  \
                      tile, float, monocle, fibonacci, centered_master, bstack,\n  \
                      grid, deck, three_col, tatami, fullscreen\n\n\
                      \x1b[1m事件主题 (--subscribe):\x1b[0m\n  \
                      window (window/new, window/close, window/focus, window/title, window/state)\n  \
                      tag (tag/view), layout (layout/set), monitor (monitor/focus)\n  \
                      bar (monitor/bar occupancy), config (config/reload), * (订阅全部)",
        after_help = "\x1b[1m示例:\x1b[0m\n  \
                      jwm-tool msg view --args '{\"tag\":2}'              # 切换到标签 2\n  \
                      jwm-tool msg focusstack --args '{\"value\":-1}'     # 聚焦上一个窗口\n  \
                      jwm-tool msg setlayout --args '{\"layout\":\"monocle\"}' # 设置布局\n  \
                      jwm-tool msg setmfact --args '0.05'               # 调整主区比例\n  \
                      jwm-tool msg spawn --args '{\"cmd\":[\"alacritty\"]}' # 启动终端\n  \
                      jwm-tool msg killclient                           # 关闭当前窗口\n  \
                      jwm-tool msg get_windows                          # 查询所有窗口\n  \
                      jwm-tool msg get_show_bar                         # 查询栏偏好与 occupancy\n  \
                      jwm-tool msg get_vf                               # 查询栏 occupancy\n  \
                      jwm-tool msg get_cp                               # 查询 closed_placement_count\n  \
                      jwm-tool msg get_pl                               # 查询 prev_layout\n  \
                      jwm-tool msg get_windows --raw                    # 原始 JSON 输出\n  \
                      jwm-tool msg reload_config                        # 重新加载配置\n  \
                      jwm-tool msg set_config --args '{\"key\":\"appearance.gap_px\",\"value\":8}'\n  \
                      jwm-tool msg set_config_batch --args '{\"values\":{\"appearance.gap_px\":8,\"status_bar.show_bar\":false}}'\n  \
                      jwm-tool msg command_batch --args '{\"commands\":[{\"command\":\"view\",\"args\":{\"tag\":1}},{\"command\":\"focusstack\",\"args\":{\"value\":1}}]}'\n  \
                      jwm-tool msg \"\" --subscribe 'window,tag'          # 订阅事件流\n  \
                      jwm-tool msg \"\" --subscribe 'bar'                 # 只订阅栏 occupancy\n  \
                      jwm-tool msg \"\" --subscribe '*'                   # 订阅全部事件"
    )]
    Msg {
        /// 命令或查询名称（get_ 前缀自动识别为查询）
        #[arg(help = "命令或查询名称（get_ 前缀自动识别为查询）\n\
                      命令: view, tag, focusstack, killclient, zoom, setlayout, spawn, ...\n\
                      查询: get_status, get_capabilities, get_windows, get_workspaces, ...")]
        name: String,
        /// JSON 参数，格式取决于命令类型
        #[arg(
            long,
            default_value = "null",
            help = "JSON 参数，格式取决于命令类型\n\
                      整数参数: '{\"value\": N}' 或直接 'N'  (focusstack, movestack, ...)\n\
                      浮点参数: '{\"value\": F}' 或直接 'F'  (setmfact, setcfact)\n\
                      标签参数: '{\"tag\": N}'               (view, tag, toggleview, ...)\n\
                      布局参数: '{\"layout\": \"name\"}'       (setlayout)\n\
                      命令参数: '{\"cmd\": [\"prog\", ...]}'   (spawn)"
        )]
        args: String,
        /// 订阅事件流（逗号分隔的主题列表）
        #[arg(
            long,
            help = "订阅事件流（逗号分隔的主题列表）\n\
                      主题: window, tag, layout, monitor, config, * (全部)\n\
                      事件: window/new, window/close, window/focus, window/title, window/state,\n\
                            tag/view, layout/set, monitor/focus, config/reload"
        )]
        subscribe: Option<String>,
        /// 输出原始 JSON（不做格式化美化）
        #[arg(long)]
        raw: bool,
    },
}

fn default_jwm_dir() -> String {
    env::var("HOME")
        .map(|h| format!("{}/jwm", h))
        .unwrap_or_else(|_| "./jwm".to_string())
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(runtime_dir)
}

fn log_dir() -> PathBuf {
    home_dir().join(".local/share/jwm")
}

fn log_file() -> PathBuf {
    log_dir().join("jwm_daemon.log")
}

/// 单个日志代的大小上限。超过后当前日志重命名为 `<name>.1`（替换旧的
/// 上一代），磁盘占用被限制在大约两代以内。长期运行建议改用 journald，
/// 见 tools/README.md。
const MAX_DAEMON_LOG_BYTES: u64 = 1024 * 1024;

fn rotated_log_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map_or_else(
        || std::ffi::OsString::from("jwm_daemon.log"),
        |n| n.to_os_string(),
    );
    name.push(".1");
    path.with_file_name(name)
}

fn rotate_log_if_needed(path: &Path, max_bytes: u64) -> io::Result<()> {
    let size = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        _ => return Ok(()),
    };
    if size < max_bytes {
        return Ok(());
    }
    fs::rename(path, rotated_log_path(path))
}

fn append_log_with_rotation(path: &Path, line: &str, max_bytes: u64) -> io::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    rotate_log_if_needed(path, max_bytes)?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{line}")?;
    file.flush()
}

fn now_ts() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn log_line(msg: &str) {
    let timestamp = now_ts();
    let line = format!("[{timestamp}] {msg}");
    let path = log_file();

    if let Err(error) = append_log_with_rotation(&path, &line, MAX_DAEMON_LOG_BYTES) {
        eprintln!("[{timestamp}] 无法写入日志文件 {}: {error}", path.display());
    }
    println!("{line}");
}

// --- Bounded child stderr (one drain and one writer for the daemon lifetime) ---
mod child_diagnostics {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    };
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    pub(super) const LOG_BYTES: u64 = 256 * 1024;
    const CHUNK_BYTES: usize = 8192;
    const QUEUED_CHUNKS: usize = 8;
    const FINISH_TIMEOUT: Duration = Duration::from_millis(300);

    pub(super) struct RotatingLog {
        path: PathBuf,
        file: File,
        size: u64,
        limit: u64,
    }
    impl RotatingLog {
        pub(super) fn open(path: &Path, limit: u64) -> io::Result<Self> {
            if limit == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "zero stderr log limit",
                ));
            }
            let file = Self::open_file(path, false)?;
            let mut size = file.metadata()?.len();
            if size > limit {
                file.set_len(0)?;
                size = 0;
            }
            let previous = super::rotated_log_path(path);
            if previous.try_exists()? {
                let old = Self::open_file(&previous, false)?;
                if old.metadata()?.len() > limit {
                    old.set_len(0)?;
                }
            }
            Ok(Self {
                path: path.to_owned(),
                file,
                size,
                limit,
            })
        }
        fn open_file(path: &Path, exclusive: bool) -> io::Result<File> {
            let file = OpenOptions::new()
                .append(true)
                .create(!exclusive)
                .create_new(exclusive)
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || metadata.nlink() != 1
                || metadata.uid() != unsafe { nix::libc::geteuid() }
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "stderr log must be an owned regular file with one link",
                ));
            }
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            Ok(file)
        }
    }
    impl Write for RotatingLog {
        fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
            let total = bytes.len();
            while !bytes.is_empty() {
                if self.size == self.limit {
                    fs::rename(&self.path, super::rotated_log_path(&self.path))?;
                    self.file = Self::open_file(&self.path, true)?;
                    self.size = 0;
                }
                let count = bytes.len().min((self.limit - self.size) as usize);
                self.file.write_all(&bytes[..count])?;
                self.size += count as u64;
                bytes = &bytes[count..];
            }
            Ok(total)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }

    #[derive(Default)]
    pub(super) struct CaptureStats {
        pub(super) dropped_bytes: AtomicU64,
        pub(super) write_failed: AtomicBool,
        drain_truncated: AtomicBool,
    }
    pub(super) struct Capture {
        writer: Option<UnixStream>,
        stop: Arc<AtomicBool>,
        pub(super) stats: Arc<CaptureStats>,
        reader: Option<JoinHandle<()>>,
        reader_done: mpsc::Receiver<()>,
        logger: Option<JoinHandle<()>>,
        logger_done: mpsc::Receiver<()>,
    }
    impl Capture {
        pub(super) fn start(path: &Path) -> io::Result<Self> {
            Self::with_writer(RotatingLog::open(path, LOG_BYTES)?, path.to_owned())
        }
        pub(super) fn with_writer(
            sink: impl Write + Send + 'static,
            label: PathBuf,
        ) -> io::Result<Self> {
            let (mut input, writer) = UnixStream::pair()?;
            input.set_nonblocking(true)?;
            let (send, receive) = mpsc::sync_channel::<Vec<u8>>(QUEUED_CHUNKS);
            let (reader_finished, reader_done) = mpsc::sync_channel(1);
            let (logger_finished, logger_done) = mpsc::sync_channel(1);
            let stop = Arc::new(AtomicBool::new(false));
            let stats = Arc::new(CaptureStats::default());
            let reader_stop = Arc::clone(&stop);
            let reader_stats = Arc::clone(&stats);
            let reader = thread::Builder::new()
                .name("jwm-stderr-drain".into())
                .spawn(move || {
                    let mut bytes = [0u8; CHUNK_BYTES];
                    let mut finish_by = None;
                    loop {
                        if reader_stop.load(Ordering::Acquire) {
                            let deadline = *finish_by
                                .get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
                            if Instant::now() >= deadline {
                                reader_stats.drain_truncated.store(true, Ordering::Release);
                                break;
                            }
                        }
                        match input.read(&mut bytes) {
                            Ok(0) => break,
                            Ok(count) => {
                                if send.try_send(bytes[..count].to_vec()).is_err() {
                                    reader_stats
                                        .dropped_bytes
                                        .fetch_add(count as u64, Ordering::Relaxed);
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                if finish_by.is_some() {
                                    break;
                                }
                                let mut descriptors =
                                    [PollFd::new(input.as_fd(), PollFlags::POLLIN)];
                                let _ = poll(&mut descriptors, PollTimeout::from(50u8));
                            }
                            Err(error) => {
                                eprintln!("jwm-tool: child stderr read failed: {error}");
                                break;
                            }
                        }
                    }
                    drop(send);
                    let _ = reader_finished.send(());
                })?;
            let logger_stats = Arc::clone(&stats);
            let logger = thread::Builder::new().name("jwm-stderr-log".into()).spawn(move || {
                let mut sink = Some(sink);
                let mut reported_drops = 0;
                while let Ok(bytes) = receive.recv() {
                    let dropped = logger_stats.dropped_bytes.load(Ordering::Relaxed);
                    if let Some(output) = sink.as_mut() {
                        let result = (|| {
                            if dropped != reported_drops {
                                writeln!(output, "\n[jwm-tool: dropped {} stderr bytes under logging pressure]", dropped - reported_drops)?;
                                reported_drops = dropped;
                            }
                            output.write_all(&bytes)
                        })();
                        if let Err(error) = result {
                            logger_stats.write_failed.store(true, Ordering::Release);
                            eprintln!("jwm-tool: child stderr logging disabled at {}: {error}; continuing to drain/discard", label.display());
                            sink = None;
                        }
                    } else {
                        logger_stats.dropped_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    }
                }
                if let Some(output) = sink.as_mut() {
                    let dropped = logger_stats.dropped_bytes.load(Ordering::Relaxed);
                    let result = (|| {
                        if dropped != reported_drops {
                            writeln!(output, "\n[jwm-tool: dropped {} stderr bytes under logging pressure]", dropped - reported_drops)?;
                        }
                        output.flush()
                    })();
                    if let Err(error) = result {
                        logger_stats.write_failed.store(true, Ordering::Release);
                        eprintln!("jwm-tool: child stderr final flush failed at {}: {error}", label.display());
                    }
                }
                let _ = logger_finished.send(());
            });
            let logger = match logger {
                Ok(logger) => logger,
                Err(error) => {
                    stop.store(true, Ordering::Release);
                    drop(writer);
                    if reader_done.recv_timeout(FINISH_TIMEOUT).is_ok() {
                        let _ = reader.join();
                    }
                    return Err(error);
                }
            };
            Ok(Self {
                writer: Some(writer),
                stop,
                stats,
                reader: Some(reader),
                reader_done,
                logger: Some(logger),
                logger_done,
            })
        }
        pub(super) fn stdio(&self) -> io::Result<Stdio> {
            let fd: OwnedFd = self
                .writer
                .as_ref()
                .expect("active stderr capture")
                .try_clone()?
                .into();
            Ok(Stdio::from(fd))
        }
        fn finish_thread(
            thread: &mut Option<JoinHandle<()>>,
            done: &mpsc::Receiver<()>,
            label: &str,
        ) {
            let deadline = Instant::now() + FINISH_TIMEOUT;
            let _ = done.recv_timeout(FINISH_TIMEOUT);
            // A completion message can precede local destructors (including
            // a filesystem close). Never turn it into an unbounded join.
            while thread.as_ref().is_some_and(|thread| !thread.is_finished())
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            if thread.as_ref().is_some_and(JoinHandle::is_finished) {
                if thread.take().unwrap().join().is_err() {
                    eprintln!("jwm-tool: {label} thread panicked");
                }
            } else {
                eprintln!(
                    "jwm-tool: {label} did not finish within bounded shutdown; diagnostic tail may be incomplete"
                );
                thread.take();
            }
        }
    }
    impl Drop for Capture {
        fn drop(&mut self) {
            self.writer.take();
            self.stop.store(true, Ordering::Release);
            Self::finish_thread(&mut self.reader, &self.reader_done, "stderr drain");
            Self::finish_thread(&mut self.logger, &self.logger_done, "stderr writer");
            if self.stats.drain_truncated.load(Ordering::Acquire) {
                eprintln!(
                    "jwm-tool: child stderr shutdown drain budget exhausted; diagnostic tail may be incomplete"
                );
            }
            let dropped = self.stats.dropped_bytes.load(Ordering::Relaxed);
            if dropped != 0 {
                eprintln!(
                    "jwm-tool: discarded {dropped} child stderr bytes under logging pressure"
                );
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedChildExit {
    Code(i32),
    Signal { number: i32, core_dumped: bool },
    UnavailableEchild,
    Other(i32),
}
impl ManagedChildExit {
    fn from_status(status: std::process::ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt;
        if let Some(code) = status.code() {
            Self::Code(code)
        } else if let Some(number) = status.signal() {
            Self::Signal {
                number,
                core_dumped: status.core_dumped(),
            }
        } else {
            Self::Other(status.into_raw())
        }
    }
    fn description(self) -> String {
        match self {
            Self::Code(code) => format!("exit_code={code}"),
            Self::Signal { number, core_dumped } => format!("signal={number}, core_dumped={core_dumped}"),
            Self::UnavailableEchild => "status_unavailable=ECHILD (child status was not available; exit code/signal unknown)".into(),
            Self::Other(raw) => format!("unrecognized_wait_status={raw}"),
        }
    }
}

// --- JwmManager ---

struct JwmManager {
    jwm_binary: PathBuf,
    backend: Option<String>,
    jwm_child: Option<Child>,
    jwm_pid: Option<i32>,
    unexpected_exit: bool,
    last_exit: Option<ManagedChildExit>,
    report_child_exit: bool,
    child_stderr: Option<child_diagnostics::Capture>,
}

impl JwmManager {
    fn new(jwm_binary: PathBuf, backend: Option<String>) -> Self {
        Self {
            jwm_binary,
            backend,
            jwm_child: None,
            jwm_pid: None,
            unexpected_exit: false,
            last_exit: None,
            report_child_exit: false,
            child_stderr: None,
        }
    }

    fn start(&mut self) -> io::Result<()> {
        if self.is_running() {
            if let Some(pid) = self.jwm_pid {
                log_line(&format!("JWM已在运行，PID: {}", pid));
            }
            return Ok(());
        }
        if !self.jwm_binary.is_file() {
            log_line(&format!(
                "错误: JWM二进制文件不存在: {}",
                self.jwm_binary.display()
            ));
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "JWM binary not found",
            ));
        }
        log_line(&format!("启动JWM: {}", self.jwm_binary.display()));
        let child = self.launch_command().spawn()?;
        let pid = child.id() as i32;
        self.jwm_pid = Some(pid);
        self.jwm_child = Some(child);
        self.unexpected_exit = false;
        self.last_exit = None;
        log_line(&format!("JWM已启动，PID: {}", pid));
        Ok(())
    }

    fn enable_child_diagnostics(&mut self, path: &Path) {
        self.report_child_exit = true;
        self.child_stderr = match child_diagnostics::Capture::start(path) {
            Ok(capture) => {
                log_line(&format!(
                    "JWM stderr诊断: {} (两代，各最多{}字节，0600)",
                    path.display(),
                    child_diagnostics::LOG_BYTES
                ));
                Some(capture)
            }
            Err(error) => {
                log_line(&format!(
                    "JWM stderr诊断不可用: {}: {error}; 子进程stderr将丢弃",
                    path.display()
                ));
                None
            }
        };
    }

    fn record_child_exit(&mut self, pid: u32, outcome: ManagedChildExit) {
        self.last_exit = Some(outcome);
        if self.report_child_exit {
            log_line(&format!(
                "JWM子进程结束: PID={pid}, {}",
                outcome.description()
            ));
        }
    }

    /// The command that launches the managed JWM.
    ///
    /// It carries this daemon's PID in `DAEMON_PID_ENV`. On a normal exit JWM
    /// runs `jwm-tool quit` only when that marker names its direct parent, so
    /// the daemon's own child still shuts the daemon down synchronously while
    /// a nested or test JWM that merely inherits the runtime directory (and
    /// therefore finds this daemon's control pipe) can never quit it.
    fn launch_command(&self) -> Command {
        let mut command = Command::new(&self.jwm_binary);
        if let Some(backend) = self.backend.as_ref() {
            if !backend.trim().is_empty() {
                command.env("JWM_BACKEND", backend);
            }
        }
        command
            .env(
                jwm::application::DAEMON_PID_ENV,
                std::process::id().to_string(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(
                match self.child_stderr.as_ref().map(|capture| capture.stdio()) {
                    Some(Ok(stderr)) => stderr,
                    Some(Err(error)) => {
                        log_line(&format!(
                            "JWM stderr诊断管道不可用: {error}; 子进程stderr将丢弃"
                        ));
                        Stdio::null()
                    }
                    None => Stdio::null(),
                },
            );
        command
    }

    /// Poll through the owning Child; no independent waitpid may reap it and
    /// leave a reusable PID behind in the manager.
    fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !self.is_running() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(100).min(deadline - now));
        }
    }

    fn stop(&mut self) -> io::Result<()> {
        self.stop_with(|manager, pid, signal| {
            if let Err(error) = kill(Pid::from_raw(pid), signal) {
                log_line(&format!("发送 {signal:?} 失败: {error}"));
            }
            manager.wait_for_exit(Duration::from_secs(2))
        })
    }

    fn stop_with(
        &mut self,
        mut signal_and_wait: impl FnMut(&mut Self, i32, Signal) -> bool,
    ) -> io::Result<()> {
        if !self.is_running() {
            self.unexpected_exit = false;
            log_line("JWM进程未运行");
            return Ok(());
        }
        let pid = self.jwm_child.as_ref().expect("live child is owned").id() as i32;
        log_line(&format!("停止JWM进程: {pid}"));
        let mut terminated = signal_and_wait(self, pid, Signal::SIGTERM);
        if !terminated {
            log_line(&format!("强制终止JWM进程: {pid}"));
            terminated = signal_and_wait(self, pid, Signal::SIGKILL);
        }
        if !terminated {
            // An unconfirmed exit is not a successful stop. Keep the owning
            // Child so neither restart nor daemon shutdown can orphan it.
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "JWM exit was not confirmed; retaining child ownership",
            ));
        }
        self.jwm_pid = None;
        self.jwm_child = None;
        self.unexpected_exit = false;
        log_line("JWM进程已停止");
        Ok(())
    }

    fn restart(&mut self) -> io::Result<()> {
        log_line("重启JWM...");
        self.stop()?;
        self.start()
    }

    fn status_str(&mut self) -> String {
        if self.is_running() {
            if let Some(pid) = self.jwm_pid {
                return format!("JWM运行中，PID: {}", pid);
            }
        }
        "JWM未运行".to_string()
    }

    fn is_running(&mut self) -> bool {
        let Some(child) = self.jwm_child.as_mut() else {
            self.jwm_pid = None;
            return false;
        };
        self.jwm_pid = Some(child.id() as i32);
        loop {
            match child.try_wait() {
                Ok(None) => {
                    self.jwm_pid = Some(child.id() as i32);
                    return true;
                }
                Ok(Some(status)) => {
                    let pid = child.id();
                    self.record_child_exit(pid, ManagedChildExit::from_status(status));
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                    let pid = child.id();
                    self.record_child_exit(pid, ManagedChildExit::UnavailableEchild);
                    break;
                }
                Err(error) => {
                    // Do not replace or discard a child whose status is unknown.
                    log_line(&format!("try_wait 错误: {error}"));
                    return true;
                }
            }
        }
        self.jwm_pid = None;
        self.jwm_child = None;
        self.unexpected_exit = true;
        false
    }
}

// --- Atomic response write ---

fn write_response(resp_file: &Path, s: &str) -> bool {
    let tmp = resp_file.with_extension("tmp");
    fs::write(&tmp, s)
        .and_then(|()| fs::rename(&tmp, resp_file))
        .is_ok()
}

fn handle_unexpected_child_exit(
    manager: &mut JwmManager,
    response_published: bool,
    cleanup: impl FnOnce(bool),
) -> bool {
    // A status command may already have reaped the child and cleared the
    // ownership fields. Its final reply still belongs to the waiting client.
    let _ = manager.is_running();
    if manager.unexpected_exit {
        // The X11 desktop entry runs this daemon as the login session's
        // lifetime owner. Returning here on a WM crash asks the display
        // manager/xinit to tear down the X server and every application.
        // Keep the control FIFO alive for `start` after repairing/rolling
        // back the executable. Do not repeatedly launch a broken upgrade.
        // A clean child exit still means logout; Wayland owns its display
        // connections and deliberately retains its existing policy.
        if matches!(manager.backend.as_deref(), Some("xcb" | "x11rb"))
            && !matches!(manager.last_exit, Some(ManagedChildExit::Code(0)))
        {
            manager.unexpected_exit = false;
            log_line(
                "X11 JWM异常退出；保留登录会话与daemon控制入口。修复或回滚程序后运行 jwm-tool start；显式 jwm-tool quit 结束会话。",
            );
            return false;
        }
        cleanup(response_published);
        true
    } else {
        false
    }
}

fn daemon_command_response(action: &str, result: io::Result<()>) -> String {
    match result {
        Ok(()) => format!("{action}_done"),
        Err(error) => format!("{action}_error: {error}"),
    }
}

fn validate_daemon_response(response: &str) -> io::Result<()> {
    if response.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "daemon returned an empty response",
        ));
    }
    if response == "unknown_command" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "daemon rejected an unknown command",
        ));
    }
    if let Some((action, detail)) = response.split_once("_error:") {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("{action}: {}", detail.trim()),
        ));
    }
    Ok(())
}

// --- IPC helpers ---

fn write_pidfile(pid: i32) -> io::Result<()> {
    let _ = fs::create_dir_all(runtime_dir());
    let identity = process_identity(pid).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("cannot read process identity for daemon PID {pid}"),
        )
    })?;
    fs::write(
        pidfile_path(),
        format!(
            "v2 {} {} {}\n",
            identity.pid,
            identity.start_time,
            format_boot_id(identity.boot_id)
        ),
    )
}

fn path_without_deleted_suffix(path: &Path) -> PathBuf {
    let display = path.as_os_str().to_string_lossy();
    PathBuf::from(display.strip_suffix(" (deleted)").unwrap_or(&display))
}

fn legacy_daemon_metadata_matches(
    cmdline: &[u8],
    executable: &Path,
    current_executable: Option<&Path>,
) -> bool {
    let mut arguments = cmdline
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty());
    let Some(_invoked_as) = arguments.next() else {
        return false;
    };
    if arguments.next() != Some(b"daemon".as_slice()) {
        return false;
    }

    let executable = path_without_deleted_suffix(executable);
    let same_executable = current_executable
        .map(path_without_deleted_suffix)
        .is_some_and(|current| current == executable);
    let conventional_name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "jwm-tool" | "jwm_tool"));
    same_executable || conventional_name
}

/// Bind a legacy pid-only record to the process start time, but only after
/// proving that the live process is actually a jwm-tool daemon. Reading the
/// identity again after `/proc` metadata closes the PID-reuse window during
/// verification. New daemons always replace the legacy record with v1.
fn legacy_daemon_identity(pid: i32) -> Option<ProcessIdentity> {
    let before = process_identity(pid)?;
    let cmdline = read_bounded_regular_file(
        Path::new(&format!("/proc/{pid}/cmdline")),
        MAX_DAEMON_CMDLINE_BYTES,
    )
    .ok()?;
    let executable = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let current_executable = env::current_exe().ok();
    if !legacy_daemon_metadata_matches(&cmdline, &executable, current_executable.as_deref()) {
        return None;
    }
    (process_identity(pid) == Some(before)).then_some(before)
}

fn read_daemon_identity() -> Option<ProcessIdentity> {
    let content = read_bounded_text_file(&pidfile_path(), MAX_DAEMON_PIDFILE_BYTES).ok()?;
    if let Some(identity) = parse_daemon_pidfile(&content) {
        return Some(identity);
    }
    if let Some((pid, recorded_start_time)) = parse_v1_daemon_pidfile(&content) {
        let identity = legacy_daemon_identity(pid)?;
        return (identity.start_time == recorded_start_time).then_some(identity);
    }
    let pid = parse_legacy_daemon_pidfile(&content)?;
    legacy_daemon_identity(pid)
}

fn remove_owned_pidfile() {
    let current = process_identity(std::process::id() as i32);
    if current.is_some() && read_daemon_identity() == current {
        let _ = fs::remove_file(pidfile_path());
    }
}

fn cleanup_resources(control_pipe: &Path, preserve_response: bool) {
    log_line("开始清理资源...");
    let resp = response_path(control_pipe);
    let _ = fs::remove_file(control_pipe);
    cleanup_response_files(&resp, preserve_response);
    remove_owned_pidfile();
    log_line("清理完成，守护进程退出");
}

fn cleanup_response_files(response: &Path, preserve_response: bool) {
    // A successful quit's final acknowledgement belongs to the serialized
    // requesting client until it has read it. Removing it during daemon
    // cleanup races the client's polling interval.
    if !preserve_response {
        let _ = fs::remove_file(response);
    }
    let _ = fs::remove_file(response.with_extension("tmp"));
}

fn mkfifo_safe(p: &Path) -> io::Result<()> {
    let _ = fs::remove_file(p);
    mkfifo(p, Mode::from_bits_truncate(0o600))
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("mkfifo error: {e}")))
}

fn open_fifo_rdwr_nonblock(p: &Path) -> io::Result<OwnedFd> {
    open(p, OFlag::O_RDWR | OFlag::O_NONBLOCK, Mode::empty())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("打开FIFO失败: {e}")))
}

fn write_fifo_nonblock(path: &Path, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_CONTROL_COMMAND_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "control command is {} bytes; maximum is {MAX_CONTROL_COMMAND_BYTES}",
                data.len()
            ),
        ));
    }
    let fd = open(path, OFlag::O_WRONLY | OFlag::O_NONBLOCK, Mode::empty())
        .map_err(|error| io::Error::from_raw_os_error(error as i32))?;
    loop {
        match nix_write(&fd, data) {
            Ok(written) if written == data.len() => return Ok(()),
            Ok(written) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    format!(
                        "control FIFO accepted only {written} of {} bytes",
                        data.len()
                    ),
                ));
            }
            Err(nix::errno::Errno::EINTR) => {}
            Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
        }
    }
}

/// Incremental FIFO decoder. The receiver enforces the sender's bound too:
/// discard an oversized frame through its delimiter, never interpreting its
/// suffix (which might be a valid lifecycle command) as a fresh command.
#[derive(Default)]
struct ControlCommandReader {
    bytes: Vec<u8>,
    discarding: bool,
}

impl ControlCommandReader {
    fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut commands = Vec::new();
        for &byte in chunk {
            if byte == b'\n' {
                if !self.discarding {
                    if let Ok(line) = std::str::from_utf8(&self.bytes) {
                        let command = line.trim();
                        if !command.is_empty() {
                            commands.push(command.to_owned());
                        }
                    }
                }
                self.bytes.clear();
                self.discarding = false;
            } else if !self.discarding {
                // MAX_CONTROL_COMMAND_BYTES includes the terminating newline.
                if self.bytes.len() >= MAX_CONTROL_COMMAND_BYTES - 1 {
                    self.bytes.clear();
                    self.discarding = true;
                } else {
                    self.bytes.push(byte);
                }
            }
        }
        commands
    }
}

fn read_commands_from_fd<F: AsFd>(
    fd: F,
    reader: &mut ControlCommandReader,
) -> io::Result<Vec<String>> {
    let mut chunk = [0u8; 1024];
    loop {
        match read(fd.as_fd(), &mut chunk) {
            Ok(count) => return Ok(reader.feed(&chunk[..count])),
            Err(nix::errno::Errno::EAGAIN) => return Ok(Vec::new()),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(io::Error::other(format!("读取FIFO失败: {error}"))),
        }
    }
}

#[cfg(test)]
mod control_command_tests {
    use super::{ControlCommandReader, MAX_CONTROL_COMMAND_BYTES};

    #[test]
    fn fifo_receiver_bounds_unterminated_frames_and_discards_their_suffix() {
        let mut reader = ControlCommandReader::default();
        for _ in 0..128 {
            assert!(reader.feed(&[b'x'; 1024]).is_empty());
            assert!(reader.bytes.len() < MAX_CONTROL_COMMAND_BYTES);
        }
        assert_eq!(reader.feed(b"quit\nstatus\n"), vec!["status"]);
        assert!(!reader.discarding);
        assert!(reader.bytes.is_empty());
    }

    #[test]
    fn fifo_receiver_accepts_exact_limit_and_rejects_one_extra_byte() {
        let mut reader = ControlCommandReader::default();
        let exact = vec![b'x'; MAX_CONTROL_COMMAND_BYTES - 1];
        assert!(reader.feed(&exact).is_empty());
        assert_eq!(
            reader.feed(b"\n"),
            vec!["x".repeat(MAX_CONTROL_COMMAND_BYTES - 1)]
        );
        assert!(reader.feed(&exact).is_empty());
        assert!(reader.feed(b"x\n").is_empty());
        assert_eq!(reader.feed(b"start\nstop\n"), vec!["start", "stop"]);
    }

    #[test]
    fn fifo_receiver_preserves_split_utf8_and_rejects_invalid_frames() {
        let mut reader = ControlCommandReader::default();
        assert!(reader.feed(b" \xe4\xbd").is_empty());
        assert_eq!(reader.feed(b"\xa0\r\n"), vec!["你"]);
        assert_eq!(reader.feed(b"\xffquit\n\nstatus\n"), vec!["status"]);
    }
}

// --- Daemon main loop ---

fn run_daemon(jwm_binary: PathBuf, backend: Option<String>) -> io::Result<()> {
    let startup_lock = acquire_daemon_operation_lock(RESPONSE_LOCK_TIMEOUT)?;
    // The lock spans the daemon's whole lifetime. Unlike a check-then-write
    // pidfile protocol, the kernel makes concurrent startup arbitration
    // atomic and releases ownership even after a crash or SIGKILL.
    let _daemon_lock = acquire_daemon_lock_at(&daemon_lock_path())?;
    let term_flag = Arc::new(AtomicBool::new(false));
    flag::register(SIGTERM, Arc::clone(&term_flag)).expect("注册SIGTERM失败");
    flag::register(SIGINT, Arc::clone(&term_flag)).expect("注册SIGINT失败");

    // Check for existing daemon
    if let Some(old_identity) = read_daemon_identity() {
        if process_identity_matches(old_identity) {
            eprintln!("守护进程已在运行，PID: {}", old_identity.pid);
            std::process::exit(1);
        } else {
            let _ = fs::remove_file(pidfile_path());
        }
    }

    let daemon_pid = std::process::id() as i32;
    write_pidfile(daemon_pid)?;

    let control_pipe = control_pipe_path(daemon_pid);
    if let Err(e) = mkfifo_safe(&control_pipe) {
        log_line(&format!(
            "错误: 无法创建控制管道 {}: {}",
            control_pipe.display(),
            e
        ));
        std::process::exit(1);
    }

    let fifo_fd = match open_fifo_rdwr_nonblock(&control_pipe) {
        Ok(fd) => fd,
        Err(e) => {
            log_line(&format!("错误: {}", e));
            std::process::exit(1);
        }
    };

    log_line(&format!("JWM守护进程启动，PID: {}", daemon_pid));
    log_line(&format!("控制管道: {}", control_pipe.display()));

    let mut mgr = JwmManager::new(jwm_binary, backend);
    mgr.enable_child_diagnostics(&runtime_dir().join("jwm_child_stderr.log"));
    if let Err(error) = mgr.start() {
        cleanup_resources(&control_pipe, false);
        return Err(error);
    }

    log_line("开始主循环，监听命令...");
    // Resource creation is now complete. A force-restart may proceed, while
    // `_daemon_lock` continues to enforce singleton ownership for this whole
    // process lifetime.
    drop(startup_lock);

    let mut line_buf = ControlCommandReader::default();

    loop {
        if term_flag.swap(false, Ordering::Relaxed) {
            if let Some(pid) = mgr.jwm_pid {
                log_line(&format!("终止JWM进程: {}", pid));
            }
            match mgr.stop() {
                Ok(()) => {
                    cleanup_resources(&control_pipe, false);
                    break;
                }
                Err(error) => log_line(&format!("停止尚未确认，守护进程保留子进程所有权: {error}")),
            }
        }

        // poll() on FIFO fd — block up to 200ms instead of busy-sleep
        let mut poll_fds = [PollFd::new(fifo_fd.as_fd(), PollFlags::POLLIN)];
        let _ = poll(&mut poll_fds, PollTimeout::from(200u8));

        // Only a reply published in this iteration survives an unexpected
        // child exit. Old files and failed reply writes retain normal cleanup.
        let mut response_published = false;
        match read_commands_from_fd(&fifo_fd, &mut line_buf) {
            Ok(cmds) => {
                for cmd in cmds {
                    log_line(&format!("收到命令: {}", cmd));
                    let resp_path = response_path(&control_pipe);
                    match cmd.as_str() {
                        "restart" => {
                            let response = daemon_command_response("restart", mgr.restart());
                            response_published = write_response(&resp_path, &response);
                        }
                        "stop" => {
                            let response = daemon_command_response("stop", mgr.stop());
                            response_published = write_response(&resp_path, &response);
                        }
                        "start" => {
                            let response = daemon_command_response("start", mgr.start());
                            response_published = write_response(&resp_path, &response);
                        }
                        "quit" => {
                            log_line("收到退出命令");
                            let result = mgr.stop();
                            let stopped = result.is_ok();
                            response_published = write_response(
                                &resp_path,
                                &daemon_command_response("quit", result),
                            );
                            if stopped {
                                cleanup_resources(&control_pipe, response_published);
                                return Ok(());
                            }
                        }
                        "status" => {
                            let s = mgr.status_str();
                            response_published = write_response(&resp_path, &s);
                        }
                        other => {
                            log_line(&format!("未知命令: {}", other));
                            response_published = write_response(&resp_path, "unknown_command");
                        }
                    }
                }
            }
            Err(e) => {
                log_line(&format!("读取命令错误: {}", e));
            }
        }

        if handle_unexpected_child_exit(&mut mgr, response_published, |preserve_response| {
            log_line("检测到JWM意外退出, 守护进程一并退出");
            cleanup_resources(&control_pipe, preserve_response);
        }) {
            return Ok(());
        }
    }

    Ok(())
}

// --- Control client helpers ---

fn read_daemon_pid() -> Option<i32> {
    let identity = read_daemon_identity()?;
    process_identity_matches(identity).then_some(identity.pid)
}

fn control_pipe_for(pid: i32) -> PathBuf {
    control_pipe_path(pid)
}

fn is_fifo(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.file_type().is_fifo())
        .unwrap_or(false)
}

fn find_control_pipe() -> Option<PathBuf> {
    let pid = read_daemon_pid()?;
    let pipe = control_pipe_for(pid);
    if is_fifo(&pipe) { Some(pipe) } else { None }
}

fn send_command(cmd: &str) -> io::Result<()> {
    let pipe = find_control_pipe().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "未找到JWM守护进程或控制管道；请先启动 jwm-tool daemon",
        )
    })?;
    let _response_lock = acquire_response_lock(&pipe, RESPONSE_LOCK_TIMEOUT)?;
    let resp_path = response_path(&pipe);
    let tmp_resp_path = resp_path.with_extension("tmp");
    let _ = fs::remove_file(&resp_path);
    let _ = fs::remove_file(&tmp_resp_path);

    println!("发送命令: {cmd}");
    let data = format!("{cmd}\n");
    let mut last_error: Option<io::Error> = None;
    for _ in 0..10 {
        match write_fifo_nonblock(&pipe, data.as_bytes()) {
            Ok(_) => {
                last_error = None;
                break;
            }
            Err(error)
                if error.kind() == io::ErrorKind::BrokenPipe
                    || error.kind() == io::ErrorKind::WouldBlock
                    || matches!(
                        error.raw_os_error(),
                        Some(code)
                            if code == nix::libc::EPIPE
                                || code == nix::libc::ENXIO
                                || code == nix::libc::EAGAIN
                    ) =>
            {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(error) = last_error {
        return Err(error);
    }

    let deadline = Instant::now() + DAEMON_RESPONSE_TIMEOUT;
    while Instant::now() < deadline {
        if resp_path.exists() {
            let content = read_bounded_text_file(&resp_path, MAX_IPC_FRAME_BYTES)?;
            let _ = fs::remove_file(&resp_path);
            let response = content.trim();
            println!("响应: {response}");
            return validate_daemon_response(response);
        }
        thread::sleep(Duration::from_millis(50));
    }

    let _ = fs::remove_file(&resp_path);
    let _ = fs::remove_file(&tmp_resp_path);
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "命令 {cmd:?} 已发送，但在 {} 秒内未收到守护进程响应",
            DAEMON_RESPONSE_TIMEOUT.as_secs()
        ),
    ))
}

fn check_daemon() -> bool {
    if let Some(pipe) = find_control_pipe() {
        println!("JWM守护进程正在运行");
        if let Some(pid) = read_daemon_pid() {
            println!("PID: {}", pid);
        }
        println!("控制管道: {}", pipe.display());
        true
    } else {
        println!("JWM守护进程未运行");
        false
    }
}

// The daemon owns the Child and needs up to two 2-second stop phases plus
// its poll interval. Never SIGKILL the owner before it can reap that child.
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(6);

fn observe_daemon_process(pid: i32) -> io::Result<Option<ProcessIdentity>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let (state, start_time) = parse_linux_proc_stat_identity(&stat)
        .filter(|(_, start_time)| *start_time > 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid daemon process identity",
            )
        })?;
    if matches!(state, 'Z' | 'X' | 'x') {
        return Ok(None);
    }
    let boot_id = current_boot_id().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "cannot verify current boot identity",
        )
    })?;
    Ok(Some(ProcessIdentity {
        pid,
        start_time,
        boot_id,
    }))
}

fn stop_daemon_owner_with(
    expected: ProcessIdentity,
    mut observe: impl FnMut() -> io::Result<Option<ProcessIdentity>>,
    mut terminate: impl FnMut() -> io::Result<()>,
    mut elapsed: impl FnMut() -> Duration,
    mut pause: impl FnMut(Duration),
) -> io::Result<()> {
    let mut signalled = false;
    loop {
        match observe()? {
            None => return Ok(()),
            Some(actual) if actual != expected => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "daemon process identity changed; preserving runtime files",
                ));
            }
            Some(_) => {}
        }
        let elapsed = elapsed();
        if elapsed >= DAEMON_STOP_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon exit is unconfirmed; preserving its child ownership and runtime files",
            ));
        }
        if !signalled {
            terminate()?;
            signalled = true;
        }
        pause(Duration::from_millis(50).min(DAEMON_STOP_TIMEOUT - elapsed));
    }
}

fn daemon_pidfile_record() -> io::Result<Option<String>> {
    match read_bounded_text_file(&pidfile_path(), MAX_DAEMON_PIDFILE_BYTES) {
        Ok(record) => Ok(Some(record)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn daemon_record_cleanup_allowed(before: &Option<String>, after: &Option<String>) -> bool {
    after.is_none() || before == after
}

fn terminate_verified_daemon(expected: ProcessIdentity) -> io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // Pin the process before the final identity check. A PID reused between
    // verification and signaling must never redirect SIGTERM to its successor.
    // SAFETY: pidfd_open takes an integer PID and flags; ownership of a valid
    // returned descriptor is transferred once into OwnedFd.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, expected.pid, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    match observe_daemon_process(expected.pid)? {
        None => return Ok(()),
        Some(actual) if actual == expected => {}
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "daemon identity changed while acquiring pidfd",
            ));
        }
    }
    // SAFETY: fd owns a live pidfd, siginfo is null and flags are zero.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn kill_daemon_by_pidfile() -> io::Result<Option<String>> {
    let record = daemon_pidfile_record()?;
    if record.is_none() {
        return Ok(None);
    }
    let identity = match read_daemon_identity() {
        Some(identity) => identity,
        None => {
            // An old PID-only/v1 record cannot authenticate a live owner, but
            // a definite disappearance is safe to clean once the singleton
            // lock below is acquired. Permission/parse errors stay failures.
            let text = record.as_deref().expect("record checked above");
            let legacy_pid = parse_v1_daemon_pidfile(text)
                .map(|(pid, _)| pid)
                .or_else(|| parse_legacy_daemon_pidfile(text));
            if let Some(pid) = legacy_pid
                && observe_daemon_process(pid)?.is_none()
            {
                return Ok(record);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cannot authenticate daemon pidfile; preserving runtime files",
            ));
        }
    };
    println!("终止旧的守护进程: {}", identity.pid);
    let started = Instant::now();
    stop_daemon_owner_with(
        identity,
        || observe_daemon_process(identity.pid),
        || terminate_verified_daemon(identity),
        || started.elapsed(),
        thread::sleep,
    )?;
    Ok(record)
}

fn cleanup_old_pipes_and_pidfile() {
    if let Ok(entries) = glob(&control_pipe_glob_pattern()) {
        for entry in entries.flatten() {
            // Advisory locks are tied to the opened inode. Unlinking a live
            // lock would let another client create a new inode and enter the
            // response protocol concurrently with its current owner.
            if entry
                .extension()
                .is_some_and(|extension| extension == "lock" || extension == "flock")
            {
                continue;
            }
            let _ = fs::remove_file(entry);
        }
    }
    let _ = fs::remove_file(pidfile_path());
}

fn force_restart_daemon() -> io::Result<()> {
    let operation_lock = acquire_daemon_operation_lock(RESPONSE_LOCK_TIMEOUT)?;
    println!("强制重启守护进程...");
    let old_record = kill_daemon_by_pidfile()?;
    // A disappeared/unreadable PID is not enough: also acquire the kernel
    // singleton lock before removing resources or launching a replacement.
    let daemon_lock = acquire_daemon_lock_at(&daemon_lock_path())?;
    if !daemon_record_cleanup_allowed(&old_record, &daemon_pidfile_record()?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "daemon pidfile changed during stop; preserving runtime files",
        ));
    }
    cleanup_old_pipes_and_pidfile();

    println!("启动新的守护进程...");
    let exe = env::current_exe()?;
    let child = Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let _ = child.id();
    // The replacement daemon starts by taking this same operation lock, so it
    // cannot publish a pidfile/FIFO until cleanup above is irrevocably done.
    drop(daemon_lock);
    drop(operation_lock);

    thread::sleep(Duration::from_secs(1));
    if check_daemon() {
        println!("守护进程重启成功");
        Ok(())
    } else {
        eprintln!("守护进程重启失败");
        Err(io::Error::new(
            io::ErrorKind::Other,
            "daemon restart failed",
        ))
    }
}

// --- Build & Install ---

fn rebuild_and_restart(jwm_dir: &str) -> io::Result<()> {
    let target_dir = jwm_target_dir(
        Path::new(jwm_dir),
        env::var_os("CARGO_TARGET_DIR").as_deref(),
    )?;
    if !check_daemon() {
        println!("守护进程未运行，正在强制重启...");
        force_restart_daemon()?;
    }

    println!("开始编译JWM...");
    let status = Command::new("cargo")
        .arg("build")
        .arg("--locked")
        .arg("--release")
        .arg("--target-dir")
        .arg(&target_dir)
        .current_dir(jwm_dir)
        .status()?;
    if !status.success() {
        eprintln!("编译失败！");
        return Err(io::Error::new(io::ErrorKind::Other, "cargo build failed"));
    }

    install_jwm(jwm_dir)?;

    println!("重启JWM...");
    send_command("restart")?;
    println!("JWM编译并重启完成！");
    Ok(())
}

/// Copy into a private same-directory temporary first, then rename over the
/// destination. An interrupted or failed copy never deletes/truncates the
/// working executable. This is per-file atomic, not a multi-file transaction.
const ATOMIC_INSTALL_SCRIPT: &str = r#"set -eu
src=$1
destdir=$2
mode=$3
name=${src##*/}
temporary=$(mktemp "${destdir%/}/.jwm-install.XXXXXXXX")
trap 'if [ -n "$temporary" ]; then rm -f -- "$temporary"; fi' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
install -m "$mode" -- "$src" "$temporary"
mv -Tf -- "$temporary" "${destdir%/}/$name"
temporary=
"#;

fn sudo_install(src: &Path, dest_dir: &str, mode: &str) -> io::Result<()> {
    let status = Command::new("sudo")
        .args(["sh", "-c", ATOMIC_INSTALL_SCRIPT, "jwm-install"])
        .arg(src)
        .arg(dest_dir)
        .arg(mode)
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "install {} to {} failed",
            src.display(),
            dest_dir
        )));
    }
    Ok(())
}

fn jwm_target_dir(
    jwm_dir: &Path,
    target_override: Option<&std::ffi::OsStr>,
) -> io::Result<PathBuf> {
    let root = if jwm_dir.is_absolute() {
        jwm_dir.to_owned()
    } else {
        env::current_dir()?.join(jwm_dir)
    };
    let target = target_override
        .filter(|value| !value.is_empty())
        .map(Path::new)
        .unwrap_or_else(|| Path::new("target"));
    Ok(root.join(target))
}

#[cfg(test)]
mod install_target_tests {
    use super::*;

    #[test]
    fn target_path_is_shared_by_build_and_install() {
        let root = Path::new("/fixture/project space");
        assert_eq!(jwm_target_dir(root, None).unwrap(), root.join("target"));
        assert_eq!(
            jwm_target_dir(root, Some("custom target".as_ref())).unwrap(),
            root.join("custom target")
        );
        assert_eq!(
            jwm_target_dir(root, Some("/fixture/absolute target".as_ref())).unwrap(),
            Path::new("/fixture/absolute target")
        );
        let plan = jwm_install_plan(root, Path::new("/fixture/absolute target"));
        for entry in plan.iter().filter(|entry| entry.mode == "0755") {
            assert_eq!(
                entry.source,
                Path::new("/fixture/absolute target/release").join(entry.name)
            );
        }
    }

    #[test]
    fn atomic_install_failure_preserves_destination_and_cleans_owned_temporary() {
        let root = std::env::temp_dir().join(format!("jwm-atomic-install-{}", std::process::id()));
        // create_dir proves ownership; never adopt/clean an existing test path.
        fs::create_dir(&root).unwrap();
        let destination = root.join("missing-source");
        fs::write(&destination, b"old working binary").unwrap();
        let failed = Command::new("sh")
            .args(["-c", ATOMIC_INSTALL_SCRIPT, "jwm-install"])
            .arg(root.join("absent/missing-source"))
            .arg(&root)
            .arg("0755")
            .output()
            .unwrap();
        assert!(!failed.status.success());
        assert_eq!(fs::read(&destination).unwrap(), b"old working binary");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_file(destination).unwrap();
        fs::remove_dir(root).unwrap();
    }
}

#[derive(Debug, PartialEq, Eq)]
struct InstallPlanEntry {
    name: &'static str,
    source: PathBuf,
    destination_dir: &'static str,
    mode: &'static str,
}

/// Build the complete install plan before touching system paths.
///
/// Keeping the source and destination together prevents a newly inserted file
/// from silently changing another entry's destination through positional
/// indexing.
fn jwm_install_plan(jwm_dir: &Path, target_dir: &Path) -> Vec<InstallPlanEntry> {
    vec![
        InstallPlanEntry {
            name: "jwm",
            source: target_dir.join("release/jwm"),
            destination_dir: "/usr/local/bin/",
            mode: "0755",
        },
        InstallPlanEntry {
            name: "jwm-tool",
            source: target_dir.join("release/jwm-tool"),
            destination_dir: "/usr/local/bin/",
            mode: "0755",
        },
        InstallPlanEntry {
            name: "jwm-support",
            source: target_dir.join("release/jwm-support"),
            destination_dir: "/usr/local/bin/",
            mode: "0755",
        },
        InstallPlanEntry {
            name: "jwm-x11rb.desktop",
            source: jwm_dir.join("jwm-x11rb.desktop"),
            destination_dir: "/usr/share/xsessions/",
            mode: "0644",
        },
        InstallPlanEntry {
            name: "jwm-xcb.desktop",
            source: jwm_dir.join("jwm-xcb.desktop"),
            destination_dir: "/usr/share/xsessions/",
            mode: "0644",
        },
        InstallPlanEntry {
            name: "jwm-wayland.desktop",
            source: jwm_dir.join("jwm-wayland.desktop"),
            destination_dir: "/usr/share/wayland-sessions/",
            mode: "0644",
        },
    ]
}

fn install_jwm(jwm_dir: &str) -> io::Result<()> {
    let jwm_dir = Path::new(jwm_dir);
    let target_dir = jwm_target_dir(jwm_dir, env::var_os("CARGO_TARGET_DIR").as_deref())?;
    let install_plan = jwm_install_plan(jwm_dir, &target_dir);

    for entry in &install_plan {
        if !entry.source.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} 未找到: {}", entry.name, entry.source.display()),
            ));
        }
    }

    println!("安装 JWM、jwm-tool 与 jwm-support...");

    for entry in &install_plan {
        sudo_install(&entry.source, entry.destination_dir, entry.mode)?;
    }

    println!("安装完成");
    Ok(())
}

// --- Debug ---

/// `grep` argv for the `debug` report's JWM process check.
///
/// `ps_grep` spawns grep without a shell, so the flag and the pattern must be
/// separate argv elements with no shell quoting: a single `-E "jwm[^_]"`
/// element makes grep reject it as an option cluster and print its usage
/// instead of any process line. `$` is an alternative to `[^_]` because
/// `ps aux` ends a bare `jwm` command line right after the name, and the
/// `[^_]` class alone needs one more character there.
const DEBUG_JWM_PROCESS_GREP_ARGS: &[&str] = &["-E", "jwm([^_]|$)"];

/// Build the `grep` command `ps_grep` runs; each element of `args` is passed
/// to grep as exactly one argv element.
fn grep_command(args: &[&str]) -> Command {
    let mut grep = Command::new("grep");
    grep.args(args);
    grep
}

/// Run `ps aux | grep <args...>` and print matching lines.
fn ps_grep(args: &[&str]) {
    let _ = Command::new("ps")
        .arg("aux")
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut ps| {
            let mut grep = grep_command(args)
                .stdin(ps.stdout.take().expect("ps stdout"))
                .stdout(Stdio::inherit())
                .spawn()?;
            let _ = ps.wait();
            let _ = grep.wait();
            Ok(())
        });
}

fn tail_lines(p: &Path, n: usize) -> io::Result<Vec<String>> {
    use std::io::{BufRead, BufReader};
    let f = fs::File::open(p)?;
    let reader = BufReader::new(f);
    let mut buf: VecDeque<String> = VecDeque::with_capacity(n + 1);
    for line in reader.lines() {
        if let Ok(l) = line {
            buf.push_back(l);
            if buf.len() > n {
                buf.pop_front();
            }
        }
    }
    Ok(buf.into())
}

fn debug_info() {
    println!("=== JWM守护进程调试信息 ===");
    println!("时间: {}", Local::now().format("%Y-%m-%d %H:%M:%S"));
    println!("运行目录: {}", runtime_dir().display());
    println!();

    println!("1. 检查守护进程:");
    ps_grep(&["jwm-tool"]);

    println!("\n2. 检查PID文件:");
    if let Ok(pid) = read_bounded_text_file(&pidfile_path(), MAX_DAEMON_PIDFILE_BYTES) {
        println!("PID文件存在: {}", pid.trim());
    } else {
        println!("PID文件不存在");
    }

    println!("\n3. 检查控制管道:");
    let mut found = false;
    if let Ok(entries) = glob(&control_pipe_glob_pattern()) {
        for entry in entries.flatten() {
            found = true;
            if let Ok(meta) = fs::metadata(&entry) {
                println!(
                    "{}  {}",
                    if meta.file_type().is_fifo() {
                        "FIFO"
                    } else {
                        "NOT_FIFO"
                    },
                    entry.display()
                );
            }
        }
    }
    if !found {
        println!("未找到控制管道");
    }

    println!("\n4. 检查JWM进程:");
    ps_grep(DEBUG_JWM_PROCESS_GREP_ARGS);

    println!("\n5. 检查日志:");
    let lf = log_file();
    if lf.exists() {
        println!("最近的日志:");
        match tail_lines(&lf, 10) {
            Ok(lines) => {
                for l in lines {
                    println!("{}", l);
                }
            }
            Err(_) => println!("读取日志失败"),
        }
    } else {
        println!("日志文件不存在");
    }

    println!("\n6. X11信息:");
    println!("DISPLAY: {}", env::var("DISPLAY").unwrap_or_default());
    ps_grep(&[" X"]);
}

// --- Wayland competitiveness audit ---

struct AuditRow {
    area: &'static str,
    competitor_signal: &'static str,
    jwm_now: &'static str,
    next_move: &'static str,
}

const WAYLAND_AUDIT_ROWS: &[AuditRow] = &[
    AuditRow {
        area: "布局体验",
        competitor_signal: "niri 的核心识别度来自 scrollable tiling；Hyprland 覆盖 dwindle/master/scrolling 等多布局。",
        jwm_now: "JWM 已有多布局、tag、overview、Wayland scrolling layout 模块，但 Wayland UX 仍更像 X11 WM 移植。",
        next_move: "把 scrolling layout 升为 Wayland 一等体验：独立每输出状态、自然触控板手势、overview 中可见列/窗口时间线。",
    },
    AuditRow {
        area: "协议与生态",
        competitor_signal: "niri/Hyprland 都依赖 layer-shell、screencopy、gamma、workspace、portal、XWayland 等生态协议形成日用闭环。",
        jwm_now: "udev 后端已覆盖 layer-shell、xdg-output、IME、XWayland、screencopy、image-copy-capture、workspace、gamma、output-power/management、foreign-toplevel、virtual-pointer。",
        next_move: "把现有 wayland-smoke 协议/客户端预检升级为可选的真实客户端运行器，并为 waybar、kanshi、grim、OBS、wlsunset 留下可比较的运行证据。",
    },
    AuditRow {
        area: "显示管线",
        competitor_signal: "Hyprland 强在动效/外观和游戏路径；niri 强在稳定的多显示器、混合 DPI、低干扰重排。",
        jwm_now: "JWM 已有 DRM/KMS、dmabuf feedback、direct scanout、VRR/tearing、HDR metadata、scene-linear、KMS gamma/CTM offload，以及每输出 presentation/direct-scanout 诊断。",
        next_move: "在真实硬件上固化热插拔、混合 DPI/刷新率、direct-scanout 进退与 HDR/VRR 的验收矩阵和基线。",
    },
    AuditRow {
        area: "控制面",
        competitor_signal: "Hyprland 的 hyprctl 提供 monitors/workspaces/clients/devices/configerrors/rollinglog/JSON 等强控制面。",
        jwm_now: "`jwm-tool wayland-status --json` 已聚合输出、协议、KMS、颜色、capture、session-lock、tearing 与延迟诊断。",
        next_move: "把聚合状态收敛为稳定 finding code/严重级别，并将隐私安全的摘要纳入 support bundle。",
    },
    AuditRow {
        area: "配置与规则",
        competitor_signal: "niri/Hyprland 的 live reload、窗口规则、工作区规则和动效参数是日用生产力入口。",
        jwm_now: "JWM 已有配置热加载、规则、动画/blur/HDR/VRR 选项；Wayland 协议开关目前偏环境变量。",
        next_move: "把 Wayland optional globals、HDR/VRR/tearing 策略、portal/capture 策略纳入 config_wayland.toml，并在 reload 后输出差异。",
    },
    AuditRow {
        area: "可靠性",
        competitor_signal: "niri 强调日用稳定、属性测试、profiling、输入延迟测量；Hyprland 依靠活跃生态快速修复兼容问题。",
        jwm_now: "JWM 已有性能契约、wayland-smoke 预检和 versioned nested-smoke 后端矩阵；预检目前不启动真实 GUI 客户端。",
        next_move: "补真实硬件与跨 toolkit 的侵入式矩阵，记录截图、协议绑定、帧统计和失败日志，并保持预检模式无副作用。",
    },
];

fn print_wayland_audit(markdown: bool) {
    if markdown {
        println!("# JWM wayland-udev 竞争力审计\n");
        println!("| 领域 | niri / Hyprland 信号 | JWM 当前状态 | 下一步 |");
        println!("| --- | --- | --- | --- |");
        for row in WAYLAND_AUDIT_ROWS {
            println!(
                "| {} | {} | {} | {} |",
                row.area, row.competitor_signal, row.jwm_now, row.next_move
            );
        }
        return;
    }

    println!("=== JWM wayland-udev 竞争力审计 ===");
    println!("目标: 对标 niri 的专注体验与 Hyprland 的生态/控制面，并继续进化。");
    println!();
    for row in WAYLAND_AUDIT_ROWS {
        println!("[{}]", row.area);
        println!("  对手信号: {}", row.competitor_signal);
        println!("  JWM现在: {}", row.jwm_now);
        println!("  下一步: {}", row.next_move);
        println!();
    }
}

fn recommended_scrolling_gesture_toml() -> &'static str {
    r#"# 3+ finger swipes are intercepted only when configured.
# Keep this threshold high enough to avoid accidental client gesture capture.
behavior.gesture_swipe_threshold = 80.0

[[behavior.gesture_swipe]]
fingers = 3
direction = "left"
function = "scrolling_focus_column"
argument = 1

[[behavior.gesture_swipe]]
fingers = 3
direction = "right"
function = "scrolling_focus_column"
argument = -1

[[behavior.gesture_swipe]]
fingers = 3
direction = "up"
function = "scrolling_focus_window"
argument = -1

[[behavior.gesture_swipe]]
fingers = 3
direction = "down"
function = "scrolling_focus_window"
argument = 1
"#
}

fn print_wayland_gesture_config(toml_only: bool) {
    if !toml_only {
        println!("=== JWM Wayland Scrolling Gesture Config ===");
        println!("Paste this TOML into your JWM config to enable 3-finger scrolling navigation.");
        println!("The compositor only intercepts configured 3+ finger swipes.");
        println!(
            "If your config already sets behavior.gesture_swipe_threshold, keep only one value."
        );
        println!();
    }
    print!("{}", recommended_scrolling_gesture_toml());
}

struct SmokeTarget {
    area: &'static str,
    name: &'static str,
    commands: &'static [&'static str],
    required_protocols: &'static [&'static str],
    coverage: &'static str,
}

const WAYLAND_SMOKE_TARGETS: &[SmokeTarget] = &[
    SmokeTarget {
        area: "native",
        name: "terminal",
        commands: &["foot", "kitty", "alacritty"],
        required_protocols: &["xdg_wm_base", "wl_shm", "wl_data_device_manager"],
        coverage: "xdg-shell keyboard/pointer focus and resize",
    },
    SmokeTarget {
        area: "native",
        name: "gtk",
        commands: &["gtk4-demo", "gtk3-demo", "gedit", "nautilus"],
        required_protocols: &[
            "xdg_wm_base",
            "xdg_decoration",
            "wl_data_device_manager",
            "fractional_scale",
            "text_input",
        ],
        coverage: "GTK xdg-shell, popups, clipboard, fractional scale",
    },
    SmokeTarget {
        area: "native",
        name: "qt",
        commands: &["qterminal", "qtcreator", "assistant"],
        required_protocols: &[
            "xdg_wm_base",
            "xdg_decoration",
            "wl_data_device_manager",
            "fractional_scale",
        ],
        coverage: "Qt xdg-shell, decorations, mixed DPI",
    },
    SmokeTarget {
        area: "native",
        name: "electron",
        commands: &["code", "chromium", "discord"],
        required_protocols: &[
            "xdg_wm_base",
            "xdg_decoration",
            "wl_data_device_manager",
            "text_input",
            "presentation_time",
        ],
        coverage: "Electron frame pacing, IME, clipboard, popups",
    },
    SmokeTarget {
        area: "native",
        name: "sdl_vulkan",
        commands: &["vkcube", "weston-simple-egl", "glmark2-wayland"],
        required_protocols: &[
            "xdg_wm_base",
            "presentation_time",
            "wp_tearing_control_manager_v1",
        ],
        coverage: "games, dmabuf, presentation timing, VRR/tearing hints",
    },
    SmokeTarget {
        area: "shell",
        name: "bar",
        commands: &["waybar"],
        required_protocols: &["zwlr_layer_shell_v1", "wl_output", "xdg_output"],
        coverage: "layer-shell anchors, exclusive zones, output changes",
    },
    SmokeTarget {
        area: "shell",
        name: "launcher",
        commands: &["wofi", "rofi"],
        required_protocols: &[
            "xdg_wm_base",
            "zwlr_layer_shell_v1",
            "keyboard_shortcuts_inhibit",
        ],
        coverage: "popup/override placement, keyboard grabs",
    },
    SmokeTarget {
        area: "capture",
        name: "screenshot",
        commands: &["grim", "slurp"],
        required_protocols: &["zwlr_screencopy_manager_v1", "zwlr_layer_shell_v1"],
        coverage: "screencopy, selection overlays, capture policy",
    },
    SmokeTarget {
        area: "capture",
        name: "recording",
        commands: &["wf-recorder", "obs"],
        required_protocols: &[
            "zwlr_screencopy_manager_v1",
            "ext_image_copy_capture_manager_v1",
            "ext_output_image_capture_source_manager_v1",
        ],
        coverage: "screencopy/image-copy capture queues and dmabuf formats",
    },
    SmokeTarget {
        area: "color",
        name: "gamma",
        commands: &["wlsunset", "gammastep"],
        required_protocols: &["zwlr_gamma_control_manager_v1", "wp_color_manager_v1"],
        coverage: "gamma-control, color pipeline, output color diagnostics",
    },
    SmokeTarget {
        area: "output",
        name: "output_management",
        commands: &["kanshi", "wlr-randr"],
        required_protocols: &["zwlr_output_manager_v1", "zwlr_output_power_manager_v1"],
        coverage: "wlr-output-management apply/test and rollback diagnostics",
    },
    SmokeTarget {
        area: "xwayland",
        name: "xterm",
        commands: &["xterm", "xeyes"],
        required_protocols: &["xwayland_keyboard_grab", "wl_data_device_manager"],
        coverage: "XWayland map/focus/configure paths",
    },
    SmokeTarget {
        area: "xwayland",
        name: "legacy_window_types",
        commands: &["xmessage", "xclock", "xeyes"],
        required_protocols: &["xwayland_keyboard_grab"],
        coverage: "XWayland dialog/utility/override-redirect style legacy windows",
    },
    SmokeTarget {
        area: "xwayland",
        name: "steam",
        commands: &["steam"],
        required_protocols: &[
            "xwayland_keyboard_grab",
            "wp_tearing_control_manager_v1",
            "presentation_time",
        ],
        coverage: "XWayland fullscreen game and focus-steal behavior",
    },
    SmokeTarget {
        area: "xwayland",
        name: "legacy_tray",
        commands: &["stalonetray", "nm-applet", "blueman-applet"],
        required_protocols: &["xwayland_keyboard_grab"],
        coverage: "legacy X11 tray/status icons and override-redirect helpers",
    },
    SmokeTarget {
        area: "xwayland",
        name: "clipboard_bridge",
        commands: &["xclip", "xsel", "wl-copy"],
        required_protocols: &[
            "wl_data_device_manager",
            "primary_selection",
            "data_control",
        ],
        coverage: "X11/Wayland clipboard bridge smoke",
    },
];

fn split_path_list(path: &str) -> Vec<PathBuf> {
    path.split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn executable_in_dirs(command: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if command.contains('/') {
        let path = PathBuf::from(command);
        return is_executable_file(&path).then_some(path);
    }

    dirs.iter()
        .map(|dir| dir.join(command))
        .find(|path| is_executable_file(path))
}

fn is_executable_file(path: &Path) -> bool {
    jwm::terminal_prober::is_executable(path)
}

fn smoke_target_json(
    target: &SmokeTarget,
    path_dirs: &[PathBuf],
    published_protocols: Option<&HashSet<String>>,
    xwayland_status: Option<&serde_json::Value>,
) -> serde_json::Value {
    let found = target.commands.iter().find_map(|command| {
        executable_in_dirs(command, path_dirs).map(|path| {
            serde_json::json!({
                "command": command,
                "path": path.display().to_string(),
            })
        })
    });
    let (published, missing, satisfied) = match published_protocols {
        Some(protocols) => {
            let published = target
                .required_protocols
                .iter()
                .copied()
                .filter(|protocol| protocols.contains(*protocol))
                .collect::<Vec<_>>();
            let missing = target
                .required_protocols
                .iter()
                .copied()
                .filter(|protocol| !protocols.contains(*protocol))
                .collect::<Vec<_>>();
            (
                serde_json::json!(published),
                serde_json::json!(missing),
                serde_json::json!(missing.is_empty()),
            )
        }
        None => (
            serde_json::json!([]),
            serde_json::json!([]),
            serde_json::Value::Null,
        ),
    };

    let xwayland = if target.area == "xwayland" {
        let ready = xwayland_status
            .and_then(|status| status.get("wm_ready"))
            .and_then(|value| value.as_bool());
        serde_json::json!({
            "known": xwayland_status.is_some(),
            "wm_ready": ready,
            "display": xwayland_status
                .and_then(|status| status.get("display"))
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            "mapped_window_count": xwayland_status
                .and_then(|status| status.get("mapped_window_count"))
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            "satisfied": ready,
        })
    } else {
        serde_json::Value::Null
    };

    serde_json::json!({
        "area": target.area,
        "name": target.name,
        "commands": target.commands,
        "required_protocols": target.required_protocols,
        "protocols": {
            "known": published_protocols.is_some(),
            "published": published,
            "missing": missing,
            "satisfied": satisfied,
        },
        "xwayland": xwayland,
        "coverage": target.coverage,
        "available": found.is_some(),
        "found": found,
    })
}

fn query_wayland_status_data() -> Result<serde_json::Value, String> {
    match send_ipc_query("get_wayland_status") {
        Ok(resp) if resp.get("success").and_then(|v| v.as_bool()) == Some(true) => {
            Ok(resp.get("data").cloned().unwrap_or_default())
        }
        Ok(resp) => Err(resp
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("get_wayland_status failed")
            .to_string()),
        Err(e) => Err(e.to_string()),
    }
}

fn published_protocols_from_status(data: &serde_json::Value) -> Option<HashSet<String>> {
    let catalog = data
        .get("protocols")
        .and_then(|v| v.get("catalog"))
        .and_then(|v| v.as_array())?;
    Some(
        catalog
            .iter()
            .filter(|entry| entry.get("published").and_then(|v| v.as_bool()) == Some(true))
            .filter_map(|entry| entry.get("name").and_then(|v| v.as_str()))
            .map(ToString::to_string)
            .collect(),
    )
}

fn wayland_status_smoke_json(status: Result<&serde_json::Value, &String>) -> serde_json::Value {
    match status {
        Ok(data) => serde_json::json!({
                "available": true,
                "backend_family": data.get("backend_family").and_then(|v| v.as_str()).unwrap_or("unknown"),
                "outputs": data.get("outputs").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                "windows": data.get("windows").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
                "protocol_catalog": data
                    .get("protocols")
                    .and_then(|v| v.get("catalog"))
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0),
                "capture": data.get("capture").is_some_and(|v| !v.is_null()),
                "render_decisions": data.get("render_decisions").is_some_and(|v| !v.is_null()),
                "output_management": data.get("output_management").is_some_and(|v| !v.is_null()),
                "presentation_timing": data.get("presentation_timing").is_some_and(|v| !v.is_null()),
                "xwayland": data.get("xwayland").cloned().unwrap_or(serde_json::Value::Null),
                "metrics_snapshot": data.get("metrics").cloned().unwrap_or(serde_json::Value::Null),
                "render_decisions_snapshot": data.get("render_decisions").cloned().unwrap_or(serde_json::Value::Null),
                "capture_snapshot": data.get("capture").cloned().unwrap_or(serde_json::Value::Null),
                "presentation_timing_snapshot": data.get("presentation_timing").cloned().unwrap_or(serde_json::Value::Null),
        }),
        Err(e) => serde_json::json!({
            "available": false,
            "error": e,
        }),
    }
}

fn smoke_log_summary_json() -> serde_json::Value {
    let path = log_file();
    let tail = tail_lines(&path, 20).unwrap_or_default();
    serde_json::json!({
        "path": path.display().to_string(),
        "exists": path.exists(),
        "tail_line_count": tail.len(),
        "tail": tail,
    })
}

fn smoke_artifacts_json() -> serde_json::Value {
    serde_json::json!({
        "screenshot_hashes": {
            "mode": "schema_reserved",
            "invasive_runner_required": true,
            "hash_algorithm": "sha256",
            "entries": [],
            "entry_schema": {
                "target": "smoke target name",
                "client": "launched command",
                "output": "output name or monitor index",
                "width": "captured width",
                "height": "captured height",
                "sha256": "hex digest of RGBA or PNG bytes",
            },
        },
        "gui_runner": {
            "implemented": false,
            "reason": "current wayland-smoke is non-invasive and does not launch GUI clients",
        },
    })
}

fn smoke_ci_profile_json(
    env_info: &serde_json::Value,
    status: Result<&serde_json::Value, &String>,
) -> serde_json::Value {
    let backend = status
        .ok()
        .and_then(|data| data.get("backend_family"))
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");
    let session_type = env_info
        .get("xdg_session_type")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");
    let nested_wayland = env_info
        .get("wayland_display")
        .and_then(|value| value.as_str())
        .is_some();

    serde_json::json!({
        "nested_wayland_available": nested_wayland,
        "recommended_backend": if nested_wayland { "wayland-winit" } else { "wayland-udev" },
        "current_backend_family": backend,
        "session_type": session_type,
        "kms_required_for_full_coverage": true,
        "notes": [
            "Use wayland-winit for nested CI protocol/client preflight when DRM/KMS is unavailable.",
            "Keep manual KMS runs for modeset, VRR, direct scanout, HDR metadata, and output-management rollback.",
        ],
    })
}

fn smoke_manual_kms_checklist_json() -> serde_json::Value {
    serde_json::json!([
        {
            "id": "kms-output-transaction",
            "area": "output",
            "command": "jwm-tool wayland-status --json",
            "evidence": "output_management.last_transaction, failed_outputs, rollback fields, outputs_before/after",
        },
        {
            "id": "direct-scanout-game",
            "area": "game",
            "command": "jwm-tool wayland-status --json",
            "evidence": "direct_scanout and render_decisions.direct_scanout blockers/active state",
        },
        {
            "id": "vrr-tearing",
            "area": "game",
            "command": "jwm-tool wayland-status --json",
            "evidence": "render_decisions.vrr, render_decisions.tearing (active vs client_demand, per-output blockers), get_tearing_hints outputs, presentation_timing outputs",
        },
        {
            "id": "hdr-color",
            "area": "color",
            "command": "jwm-tool wayland-status --json",
            "evidence": "outputs[].hdr_metadata, color_management.session_policy (hdr_active, hdr_enable_refusals), get_hdr_status enable_refusals, render_decisions.color_pipeline",
        },
        {
            "id": "capture-dmabuf",
            "area": "capture",
            "command": "jwm-tool wayland-smoke --save",
            "evidence": "capture snapshot queue counters, dmabuf_advertised, dmabuf_format_count",
        },
        {
            "id": "xwayland-fullscreen",
            "area": "xwayland",
            "command": "jwm-tool wayland-smoke --save",
            "evidence": "xwayland readiness, mapped_window_count, fullscreen/game target availability",
        }
    ])
}

fn default_smoke_report_dir() -> PathBuf {
    runtime_dir().join("jwm-smoke")
}

fn smoke_report_path(dir: &Path) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    dir.join(format!("jwm-smoke-{stamp}.json"))
}

fn nested_smoke_report_path(dir: &Path) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    dir.join(format!("jwm-nested-smoke-{stamp}.json"))
}

/// Resolve the jwm binary under test: explicit flag, then the sibling of this
/// jwm-tool executable, then plain `jwm` from PATH.
fn resolve_nested_smoke_jwm_binary(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    if let Ok(current) = env::current_exe() {
        if let Some(dir) = current.parent() {
            let sibling = dir.join("jwm");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from("jwm")
}

fn parse_nested_smoke_backends(
    requested: Option<&str>,
) -> io::Result<Vec<nested_smoke::NestedBackendKind>> {
    let display = env::var("DISPLAY").ok();
    let wayland_display = env::var("WAYLAND_DISPLAY").ok();
    let eligible = nested_smoke::eligible_backends(
        display.as_deref(),
        wayland_display.as_deref(),
        nested_smoke::xephyr_available(),
    );
    let keep = |wanted: nested_smoke::NestedBackendKind| -> Vec<nested_smoke::NestedBackendKind> {
        eligible
            .iter()
            .copied()
            .filter(|kind| *kind == wanted)
            .collect()
    };
    match requested {
        None | Some("all") => Ok(eligible),
        Some("winit") | Some("wayland-winit") => Ok(keep(nested_smoke::NestedBackendKind::Winit)),
        Some("x11") | Some("wayland-x11") => Ok(keep(nested_smoke::NestedBackendKind::X11)),
        Some("x11rb") => Ok(keep(nested_smoke::NestedBackendKind::X11rb)),
        Some("xcb") => Ok(keep(nested_smoke::NestedBackendKind::Xcb)),
        // Both X11 transports plus the differential comparison between them.
        Some("x11-transports") | Some("differential") => Ok(eligible
            .into_iter()
            .filter(|kind| {
                matches!(
                    kind,
                    nested_smoke::NestedBackendKind::X11rb | nested_smoke::NestedBackendKind::Xcb
                )
            })
            .collect()),
        Some(other) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unknown nested backend '{other}'; expected \
                 winit | x11 | x11rb | xcb | x11-transports | all"
            ),
        )),
    }
}

fn run_nested_smoke_command(
    backend: Option<&str>,
    json_output: bool,
    save: Option<Option<PathBuf>>,
    jwm_binary: Option<PathBuf>,
    client: Option<&str>,
    keep: bool,
) -> io::Result<i32> {
    let backends = parse_nested_smoke_backends(backend)?;
    if backends.is_empty() {
        eprintln!(
            "nested-smoke: no eligible nested backend on this host \
             (need DISPLAY and/or WAYLAND_DISPLAY)"
        );
        return Ok(2);
    }
    let options = nested_smoke::NestedSmokeOptions {
        backends,
        jwm_binary: resolve_nested_smoke_jwm_binary(jwm_binary),
        client: client.map(|command| {
            command
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        }),
        keep_artifacts: keep,
    };
    if !json_output {
        println!(
            "nested-smoke: testing {} with {}",
            options
                .backends
                .iter()
                .map(|kind| kind.jwm_backend_value())
                .collect::<Vec<_>>()
                .join(", "),
            options.jwm_binary.display()
        );
    }

    let report = nested_smoke::run_nested_smoke(&options);

    let saved_path = if let Some(dir) = save {
        let dir = dir.unwrap_or_else(default_smoke_report_dir);
        let path = nested_smoke_report_path(&dir);
        let value = serde_json::to_value(&report)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        save_wayland_smoke_snapshot_at(&value, &path)?;
        Some(path)
    } else {
        None
    };

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
        );
    } else {
        for run in &report.runs {
            println!();
            println!(
                "[{}] {}",
                run.backend.jwm_backend_value(),
                match run.result {
                    nested_smoke::RunResult::Pass => "PASS",
                    nested_smoke::RunResult::Fail => "FAIL",
                }
            );
            for step in &run.steps {
                let status = match step.status {
                    nested_smoke::StepStatus::Pass => "pass",
                    nested_smoke::StepStatus::Fail => "FAIL",
                    nested_smoke::StepStatus::Skip => "skip",
                    nested_smoke::StepStatus::NotRun => "not-run",
                };
                println!(
                    "  {:<20} {:<7} {:>6} ms  {}",
                    step.name, status, step.duration_ms, step.detail
                );
                if let Some(action) = &step.action {
                    println!("  {:<20} {:<7} {:>9}  -> {}", "", "", "", action);
                }
            }
            if let Some(artifacts) = &run.artifacts_dir {
                println!("  artifacts: {artifacts}");
            }
        }
        if let Some(differential) = &report.differential {
            println!();
            println!(
                "[differential x11rb vs xcb] {}  {}",
                match differential.status {
                    nested_smoke::DifferentialStatus::Pass => "PASS",
                    nested_smoke::DifferentialStatus::Fail => "FAIL",
                    nested_smoke::DifferentialStatus::Skip => "skip",
                },
                differential.detail
            );
            if let Some(action) = &differential.action {
                println!("  -> {action}");
            }
        }
        if let Some(path) = &saved_path {
            println!();
            println!("report saved: {}", path.display());
        }
    }
    Ok(nested_smoke::matrix_exit_code(&report))
}

fn save_wayland_smoke_snapshot_at(snapshot: &serde_json::Value, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::File::create(&path)?;
    serde_json::to_writer_pretty(&mut file, snapshot)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    writeln!(file)?;
    Ok(())
}

fn wayland_smoke_snapshot() -> serde_json::Value {
    let path_dirs = env::var("PATH")
        .map(|path| split_path_list(&path))
        .unwrap_or_default();
    let wayland_status = query_wayland_status_data();
    let published_protocols = wayland_status
        .as_ref()
        .ok()
        .and_then(published_protocols_from_status);
    let xwayland_status = wayland_status
        .as_ref()
        .ok()
        .and_then(|status| status.get("xwayland"));
    let targets = WAYLAND_SMOKE_TARGETS
        .iter()
        .map(|target| {
            smoke_target_json(
                target,
                &path_dirs,
                published_protocols.as_ref(),
                xwayland_status,
            )
        })
        .collect::<Vec<_>>();
    let available = targets
        .iter()
        .filter(|target| {
            target
                .get("available")
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
        })
        .count();
    let protocols_known = published_protocols.is_some();
    let protocol_satisfied = targets
        .iter()
        .filter(|target| {
            target
                .get("protocols")
                .and_then(|value| value.get("satisfied"))
                .and_then(|value| value.as_bool())
                == Some(true)
        })
        .count();
    let protocol_missing_targets = if protocols_known {
        targets.len().saturating_sub(protocol_satisfied)
    } else {
        0
    };
    let xwayland_target_count = targets
        .iter()
        .filter(|target| target.get("area").and_then(|value| value.as_str()) == Some("xwayland"))
        .count();
    let xwayland_ready_targets = targets
        .iter()
        .filter(|target| target.get("area").and_then(|value| value.as_str()) == Some("xwayland"))
        .filter(|target| {
            target
                .get("xwayland")
                .and_then(|value| value.get("satisfied"))
                .and_then(|value| value.as_bool())
                == Some(true)
        })
        .count();

    let environment = serde_json::json!({
        "wayland_display": env::var("WAYLAND_DISPLAY").ok(),
        "display": env::var("DISPLAY").ok(),
        "xdg_session_type": env::var("XDG_SESSION_TYPE").ok(),
        "xdg_current_desktop": env::var("XDG_CURRENT_DESKTOP").ok(),
        "xdg_runtime_dir": env::var("XDG_RUNTIME_DIR").ok(),
        "ipc_socket": ipc_socket_path(),
        "ipc_socket_exists": ipc_socket_path().exists(),
    });
    let ci_profile = smoke_ci_profile_json(&environment, wayland_status.as_ref());

    serde_json::json!({
        "generated_at": Local::now().to_rfc3339(),
        "environment": environment,
        "summary": {
            "target_count": targets.len(),
            "available_count": available,
            "missing_count": targets.len().saturating_sub(available),
            "protocols_known": protocols_known,
            "protocol_satisfied_count": protocol_satisfied,
            "protocol_missing_target_count": protocol_missing_targets,
            "xwayland_target_count": xwayland_target_count,
            "xwayland_ready_target_count": xwayland_ready_targets,
        },
        "jwm_status": wayland_status_smoke_json(wayland_status.as_ref()),
        "logs": smoke_log_summary_json(),
        "artifacts": smoke_artifacts_json(),
        "ci_profile": ci_profile,
        "manual_kms_checklist": smoke_manual_kms_checklist_json(),
        "targets": targets,
    })
}

fn print_wayland_smoke(json_output: bool, save: Option<Option<PathBuf>>) -> io::Result<()> {
    let mut snapshot = wayland_smoke_snapshot();
    let saved_path = if let Some(dir) = save {
        let dir = dir.unwrap_or_else(default_smoke_report_dir);
        let path = smoke_report_path(&dir);
        if let Some(object) = snapshot.as_object_mut() {
            if let Some(artifacts) = object
                .get_mut("artifacts")
                .and_then(|value| value.as_object_mut())
            {
                artifacts.insert(
                    "report_path".to_string(),
                    serde_json::json!(path.display().to_string()),
                );
            }
        }
        save_wayland_smoke_snapshot_at(&snapshot, &path)?;
        Some(path)
    } else {
        None
    };
    if json_output {
        println!("{}", serde_json::to_string_pretty(&snapshot).unwrap());
        if let Some(path) = saved_path {
            eprintln!("saved: {}", path.display());
        }
        return Ok(());
    }

    println!("=== JWM Wayland Smoke Matrix ===");
    println!(
        "generated_at: {}",
        snapshot["generated_at"].as_str().unwrap_or("")
    );
    let env_info = &snapshot["environment"];
    println!(
        "session: wayland_display={} display={} xdg_session_type={} ipc_socket_exists={}",
        env_info["wayland_display"].as_str().unwrap_or("none"),
        env_info["display"].as_str().unwrap_or("none"),
        env_info["xdg_session_type"].as_str().unwrap_or("none"),
        env_info["ipc_socket_exists"].as_bool().unwrap_or(false)
    );
    let summary = &snapshot["summary"];
    println!(
        "targets: available={}/{} missing={} protocol_satisfied={} protocol_missing_targets={} protocols_known={} xwayland_ready={}/{}",
        summary["available_count"].as_u64().unwrap_or(0),
        summary["target_count"].as_u64().unwrap_or(0),
        summary["missing_count"].as_u64().unwrap_or(0),
        summary["protocol_satisfied_count"].as_u64().unwrap_or(0),
        summary["protocol_missing_target_count"]
            .as_u64()
            .unwrap_or(0),
        summary["protocols_known"].as_bool().unwrap_or(false),
        summary["xwayland_ready_target_count"].as_u64().unwrap_or(0),
        summary["xwayland_target_count"].as_u64().unwrap_or(0)
    );
    let jwm_status = &snapshot["jwm_status"];
    println!(
        "jwm_status: available={} backend={} outputs={} protocols={} render_decisions={} capture={}",
        jwm_status["available"].as_bool().unwrap_or(false),
        jwm_status["backend_family"].as_str().unwrap_or("unknown"),
        jwm_status["outputs"].as_u64().unwrap_or(0),
        jwm_status["protocol_catalog"].as_u64().unwrap_or(0),
        jwm_status["render_decisions"].as_bool().unwrap_or(false),
        jwm_status["capture"].as_bool().unwrap_or(false)
    );
    if let Some(path) = saved_path {
        println!("saved: {}", path.display());
    }
    let logs = &snapshot["logs"];
    println!(
        "logs: exists={} tail_lines={} path={}",
        logs["exists"].as_bool().unwrap_or(false),
        logs["tail_line_count"].as_u64().unwrap_or(0),
        logs["path"].as_str().unwrap_or("unknown")
    );
    let artifacts = &snapshot["artifacts"];
    println!(
        "artifacts: screenshot_hashes={} gui_runner_implemented={}",
        artifacts
            .get("screenshot_hashes")
            .and_then(|value| value.get("mode"))
            .and_then(|value| value.as_str())
            .unwrap_or("unknown"),
        artifacts
            .get("gui_runner")
            .and_then(|value| value.get("implemented"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    );
    let ci_profile = &snapshot["ci_profile"];
    println!(
        "ci_profile: recommended_backend={} nested_wayland={} kms_required={}",
        ci_profile
            .get("recommended_backend")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown"),
        ci_profile
            .get("nested_wayland_available")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        ci_profile
            .get("kms_required_for_full_coverage")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    );
    println!(
        "manual_kms_checklist: items={}",
        snapshot["manual_kms_checklist"]
            .as_array()
            .map(|items| items.len())
            .unwrap_or(0)
    );

    if let Some(targets) = snapshot["targets"].as_array() {
        for target in targets {
            let status = if target["available"].as_bool().unwrap_or(false) {
                "ok"
            } else {
                "missing"
            };
            let found = target
                .get("found")
                .and_then(|found| found.get("command"))
                .and_then(|command| command.as_str())
                .unwrap_or("-");
            let protocols = target.get("protocols").unwrap_or(&serde_json::Value::Null);
            let protocol_status = match protocols.get("satisfied").and_then(|value| value.as_bool())
            {
                Some(true) => "proto=ok".to_string(),
                Some(false) => {
                    let missing = protocols
                        .get("missing")
                        .and_then(|value| value.as_array())
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(|value| value.as_str())
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default();
                    format!("proto=missing({missing})")
                }
                None => "proto=unknown".to_string(),
            };
            let xwayland_status = if target["area"].as_str() == Some("xwayland") {
                match target
                    .get("xwayland")
                    .and_then(|value| value.get("satisfied"))
                    .and_then(|value| value.as_bool())
                {
                    Some(true) => " xwayland=ready".to_string(),
                    Some(false) => " xwayland=not-ready".to_string(),
                    None => " xwayland=unknown".to_string(),
                }
            } else {
                String::new()
            };
            println!(
                "{}.{:<18} {:<7} found={} {}{} coverage={}",
                target["area"].as_str().unwrap_or("unknown"),
                target["name"].as_str().unwrap_or("unknown"),
                status,
                found,
                protocol_status,
                xwayland_status,
                target["coverage"].as_str().unwrap_or("")
            );
        }
    }

    Ok(())
}

// --- main ---

#[derive(Subcommand)]
enum PerfAction {
    /// 只读采集原生 Wayland 各输出的实际翻页和回退计数，输出 JSON
    Kms {
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=3600))]
        seconds: u32,
        /// 仅报告指定输出，如 DP-1。仍检查整个会话的输出拓扑
        #[arg(long, value_name = "NAME", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        output: Option<String>,
        /// 若采样期间没有新提交且确认完成的客户端直出帧则返回非零
        #[arg(long)]
        require_direct: bool,
        /// 若采样期间没有新提交且确认完成的异步帧则返回非零
        #[arg(long)]
        require_async: bool,
    },
    /// 只读采集空闲 CPU/RSS/主线程切换计数；不启动渲染基准
    Idle {
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=3600))]
        seconds: u32,
        /// 显式追加已知组件 PID；仅合计实际采样的进程
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        component_pid: Vec<u32>,
    },
    /// 从活跃 JWM 会话采集一份带系统标签的性能基线
    Record {
        /// 输出文件（默认 perf/baselines/<label>.json）
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
        /// 基准采样帧数
        #[arg(long, default_value_t = 300)]
        frames: u32,
        /// 预热帧数
        #[arg(long, default_value_t = 60)]
        warmup: u32,
        /// 空闲场景采样秒数
        #[arg(long, default_value_t = 10)]
        idle_seconds: u32,
        /// 基准窗口期间开启 waterlily 动画作为确定性负载
        #[arg(long)]
        waterlily_workload: bool,
    },
    /// 按预算对比候选结果与基线（系统标签必须完全一致）
    Compare {
        /// 参照基线 JSON
        baseline: PathBuf,
        /// 候选结果 JSON
        candidate: PathBuf,
        /// 输出机器可读 JSON 判定
        #[arg(long)]
        json: bool,
    },
    /// 打印契约场景与回归预算
    Budgets {
        /// 输出机器可读 JSON
        #[arg(long)]
        json: bool,
    },
}

fn wallpaper_pack(folder: Option<PathBuf>, output: Option<PathBuf>) -> io::Result<()> {
    use jwm::backend::compositor_common::dynamic_wallpaper::pack_hourly_folder;
    use jwm::jwm::features::wallpaper::bundled_wallpaper_directory;

    let default_directory = || {
        let home = dirs::home_dir().ok_or_else(|| io::Error::other("no home directory"))?;
        Ok(bundled_wallpaper_directory(
            &home,
            env::var_os("XDG_CONFIG_HOME").as_deref(),
        ))
    };
    if let Some(folder) = folder {
        println!(
            "{}",
            pack_hourly_folder(&folder, output.as_deref(), default_directory)?.display()
        );
        return Ok(());
    }
    let choice = Command::new("zenity")
        .args([
            "--file-selection",
            "--directory",
            "--title=Choose a folder of 24 hourly images",
        ])
        .output()
        .map_err(|e| {
            io::Error::other(format!(
                "could not start Zenity: {e}. Supply a folder on the command line."
            ))
        })?;
    if choice.status.code() == Some(1) {
        return Ok(());
    }
    if !choice.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&choice.stderr).into_owned(),
        ));
    }
    use std::os::unix::ffi::OsStrExt;
    let folder = Path::new(std::ffi::OsStr::from_bytes(
        choice.stdout.strip_suffix(b"\n").unwrap_or(&choice.stdout),
    ));
    let mut progress = Command::new("zenity")
        .args([
            "--progress",
            "--pulsate",
            "--auto-close",
            "--no-cancel",
            "--title=Dynamic wallpaper",
            "--text=Packing 24 hourly images…",
        ])
        .stdin(Stdio::piped())
        .spawn()?;
    let result = pack_hourly_folder(folder, output.as_deref(), default_directory);
    drop(progress.stdin.take());
    let _ = progress.wait();
    let (dialog, message) = match &result {
        Ok(path) => (
            "--info",
            format!("Saved {}\nOpen Alt+Ctrl+W to select it.", path.display()),
        ),
        Err(error) => ("--error", error.to_string()),
    };
    Command::new("zenity")
        .args([
            dialog,
            "--no-markup",
            "--title=Dynamic wallpaper",
            "--text",
            &message,
        ])
        .status()?;
    result.map(|_| ())
}

fn main() -> io::Result<()> {
    let cli = Cli::parse();

    match cli.cmd {
        Commands::WallpaperPack { folder, output } => wallpaper_pack(folder, output)?,
        Commands::Daemon {
            jwm_binary,
            backend,
        } => {
            let jwm_bin = jwm_binary
                .or_else(|| env::var("JWM_BINARY").ok())
                .unwrap_or_else(|| "/usr/local/bin/jwm".to_string());
            let backend = backend.or_else(|| env::var("JWM_BACKEND").ok());
            run_daemon(PathBuf::from(jwm_bin), backend)?;
        }

        Commands::Restart => send_command("restart")?,
        Commands::Stop => send_command("stop")?,
        Commands::Start => send_command("start")?,
        Commands::Quit => send_command("quit")?,
        Commands::Status => send_command("status")?,
        Commands::Health { json } => run_health(json)?,
        Commands::Capabilities { json } => run_capabilities(json)?,

        Commands::Rebuild { jwm_dir } => {
            rebuild_and_restart(&jwm_dir)?;
        }

        Commands::Install { jwm_dir } => {
            install_jwm(&jwm_dir)?;
        }

        Commands::DaemonCheck => {
            // A check reports through its exit status, so scripts can run
            // `jwm-tool daemon-check || jwm-tool daemon-restart`.
            if !check_daemon() {
                std::process::exit(1);
            }
        }
        Commands::DaemonRestart => {
            let _ = force_restart_daemon()?;
        }

        Commands::Debug => debug_info(),

        Commands::Perf { action } => match action {
            PerfAction::Kms {
                seconds,
                output,
                require_direct,
                require_async,
            } => perf::kms::run(seconds, output.as_deref(), require_direct, require_async)?,
            PerfAction::Idle {
                seconds,
                component_pid,
            } => perf::run_idle(seconds, &component_pid)?,
            PerfAction::Record {
                out,
                frames,
                warmup,
                idle_seconds,
                waterlily_workload,
            } => perf::run_record(&perf::RecordOptions {
                out,
                frames,
                warmup,
                idle_seconds,
                waterlily_workload,
            })?,
            PerfAction::Compare {
                baseline,
                candidate,
                json,
            } => perf::run_compare(&baseline, &candidate, json)?,
            PerfAction::Budgets { json } => perf::run_budgets(json)?,
        },

        Commands::WaylandAudit { markdown } => print_wayland_audit(markdown),

        Commands::WaylandStatus { json } => {
            let code = run_wayland_status(json)?;
            if code != 0 {
                std::process::exit(code);
            }
        }

        Commands::WaylandSmoke { json, save } => print_wayland_smoke(json, save)?,

        Commands::NestedSmoke {
            backend,
            json,
            save,
            jwm_binary,
            client,
            keep,
        } => {
            let code = run_nested_smoke_command(
                backend.as_deref(),
                json,
                save,
                jwm_binary,
                client.as_deref(),
                keep,
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }

        Commands::WaylandGestureConfig { toml } => print_wayland_gesture_config(toml),

        Commands::Msg {
            name,
            args,
            subscribe,
            raw,
        } => {
            run_ipc_msg(&name, &args, subscribe.as_deref(), raw)?;
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// IPC msg subcommand
// ---------------------------------------------------------------------------

fn ipc_socket_path() -> PathBuf {
    match jwm::ipc_server::validated_socket_path() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("Refusing unsafe JWM IPC endpoint: {error}");
            PathBuf::from("/dev/null/jwm-runtime-unavailable/jwm-ipc.sock")
        }
    }
}

fn parse_msg_args(args: &str) -> io::Result<serde_json::Value> {
    serde_json::from_str(args).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid JSON passed to --args: {error}"),
        )
    })
}

fn parse_subscription_topics(topics: &str) -> io::Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut parsed = Vec::new();
    for topic in topics
        .split(',')
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
    {
        if seen.insert(topic.to_string()) {
            parsed.push(topic.to_string());
        }
    }
    if parsed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--subscribe 至少需要一个非空主题",
        ));
    }
    Ok(parsed)
}

fn validate_ipc_response(line: &str) -> io::Result<()> {
    let response: serde_json::Value = serde_json::from_str(line).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("JWM 返回了无效 JSON: {error}"),
        )
    })?;
    if response.get("success").and_then(|value| value.as_bool()) == Some(false) {
        let message = response
            .get("error")
            .and_then(|value| value.as_str())
            .unwrap_or("IPC request failed");
        return Err(io::Error::new(io::ErrorKind::Other, message.to_string()));
    }
    Ok(())
}

fn ipc_request(name: &str, args: serde_json::Value) -> serde_json::Value {
    if name.starts_with("get_") || jwm::ipc::is_supported_query(name) {
        serde_json::json!({ "query": name, "args": args })
    } else {
        serde_json::json!({ "command": name, "args": args })
    }
}

fn ensure_ipc_response_succeeded(response: &str) -> io::Result<()> {
    if serde_json::from_str::<serde_json::Value>(response.trim()).is_err() {
        // Preserve compatibility with legacy/plain-text server responses.
        return Ok(());
    }
    validate_ipc_response(response)
}

/// Print subscription events until the compositor closes the stream.
///
/// Only a close at a frame boundary is a normal end. A corrupt, oversized or
/// truncated event, or a stalled partial frame, is returned as an error so the
/// exit status tells a supervising script that the stream broke.
fn pump_subscription(
    reader: &mut IpcLineReader,
    out: &mut impl Write,
    raw: bool,
) -> io::Result<()> {
    loop {
        match reader.read_subscription_line(IPC_RESPONSE_TIMEOUT) {
            Ok(line) => {
                if raw {
                    writeln!(out, "{}", line.trim())?;
                } else {
                    match serde_json::from_str::<serde_json::Value>(line.trim()) {
                        Ok(value) => writeln!(
                            out,
                            "{}",
                            serde_json::to_string_pretty(&value).unwrap_or(line)
                        )?,
                        Err(_) => writeln!(out, "{}", line.trim())?,
                    }
                }
                out.flush()?;
            }
            Err(error)
                if error.kind() == io::ErrorKind::UnexpectedEof && reader.at_frame_boundary() =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        }
    }
}

fn run_ipc_msg(name: &str, args_str: &str, subscribe: Option<&str>, raw: bool) -> io::Result<()> {
    // Validate --args before touching the socket. Subscription requests do not
    // consume the value, but malformed input is still a CLI usage error.
    let args = parse_msg_args(args_str)?;
    let request = if let Some(topics) = subscribe {
        let topic_list = parse_subscription_topics(topics)?;
        serde_json::json!({ "subscribe": topic_list })
    } else {
        ipc_request(name, args)
    };

    let sock_path = ipc_socket_path();
    if !sock_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "IPC socket not found at {}; is JWM running?",
                sock_path.display()
            ),
        ));
    }

    let mut stream = jwm::ipc_connection::connect(&sock_path, IPC_RESPONSE_TIMEOUT)?;

    let mut line = serde_json::to_string(&request)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    line.push('\n');
    jwm::ipc_connection::write_all_with_timeout(
        &mut stream,
        line.as_bytes(),
        IPC_RESPONSE_TIMEOUT,
    )?;
    let mut reader = IpcLineReader::new(stream);

    // Handle subscribe mode
    if subscribe.is_some() {
        // Read subscription confirmation
        let resp = reader.read_line_until(Instant::now() + IPC_RESPONSE_TIMEOUT)?;
        ensure_ipc_response_succeeded(&resp)?;
        if !raw {
            eprintln!("Subscribed: {}", resp.trim());
        }

        pump_subscription(&mut reader, &mut io::stdout().lock(), raw)?;
        eprintln!("Connection closed");
        return Ok(());
    }

    // Read response
    let resp = reader.read_line_until(Instant::now() + IPC_RESPONSE_TIMEOUT)?;
    if raw {
        print!("{resp}");
    } else {
        match serde_json::from_str::<serde_json::Value>(resp.trim()) {
            Ok(value) => match serde_json::to_string_pretty(&value) {
                Ok(pretty) => println!("{pretty}"),
                Err(_) => print!("{resp}"),
            },
            Err(_) => print!("{resp}"),
        }
    }

    ensure_ipc_response_succeeded(&resp)
}

#[cfg(test)]
// The CLI keeps protocol parsing tests beside the message implementation;
// later functions belong to independent smoke/reporting commands.
#[allow(clippy::items_after_test_module)]
mod tests {
    #[test]
    fn managed_child_exit_clears_both_ownership_fields() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        let mut manager = JwmManager::new(PathBuf::from("unused"), None);
        manager.jwm_pid = Some(pid);
        manager.jwm_child = Some(child);
        assert!(!manager.is_running());
        assert!(manager.jwm_pid.is_none());
        assert!(manager.jwm_child.is_none());
    }

    #[test]
    fn unconfirmed_stop_keeps_ownership_and_reports_failure() {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut manager = JwmManager::new(PathBuf::from("unused"), None);
        manager.jwm_pid = Some(pid);
        manager.jwm_child = Some(child);
        let mut phases = Vec::new();
        // Only the status query touches this owned child. The injected phases
        // model failed/unknown termination without changing process limits.
        let result = manager.stop_with(|_, observed_pid, signal| {
            assert_eq!(observed_pid, pid);
            phases.push(signal);
            false
        });
        let retained = manager.jwm_child.as_ref().map(std::process::Child::id);
        // Always reap our own fixture before asserting the result.
        if let Some(mut child) = manager.jwm_child.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(retained, Some(pid as u32));
        assert_eq!(manager.jwm_pid, Some(pid));
        assert_eq!(phases, [super::Signal::SIGTERM, super::Signal::SIGKILL]);
        assert!(!manager.unexpected_exit);
    }

    #[test]
    fn managed_child_status_does_not_adopt_an_unrelated_live_pid() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let mut manager = JwmManager::new(PathBuf::from("unused"), None);
        // Model PID reuse deterministically without allocating PIDs or sending
        // a signal: the authoritative Child has already cached its exit.
        manager.jwm_pid = Some(std::process::id() as i32);
        manager.jwm_child = Some(child);
        assert!(!manager.is_running());
        assert!(manager.jwm_pid.is_none());
    }

    use super::{
        Cli, Commands, DEBUG_JWM_PROCESS_GREP_ARGS, InstallPlanEntry, IpcLineReader, JwmManager,
        MAX_DAEMON_CMDLINE_BYTES, MAX_DAEMON_PIDFILE_BYTES, MAX_IPC_FRAME_BYTES, SmokeTarget,
        WaylandStatusCompleteness, WaylandStatusCoverage, acquire_daemon_lock_at,
        acquire_response_lock, aggregated_wayland_status_data, append_log_with_rotation,
        capabilities_output_lines, daemon_command_response, ensure_ipc_response_succeeded,
        grep_command, health_output_lines, input_timing_summary, ipc_request, jwm_install_plan,
        legacy_daemon_metadata_matches, mkfifo_safe, parse_boot_id, parse_daemon_pidfile,
        parse_legacy_daemon_pidfile, parse_linux_proc_stat_identity, parse_msg_args,
        parse_subscription_topics, parse_v1_daemon_pidfile, process_identity,
        process_identity_matches, pump_subscription, read_bounded_regular_file,
        read_bounded_text_file, read_legacy_response_lock_owner, response_data,
        response_flock_path, response_lock_path, rotated_log_path,
        should_attempt_wayland_status_fallback, smoke_artifacts_json, smoke_ci_profile_json,
        smoke_manual_kms_checklist_json, smoke_target_json, split_path_list, successful_query_data,
        validate_daemon_response, validate_ipc_response, write_fifo_nonblock,
    };
    use clap::Parser;
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    struct TempLogDir(PathBuf);

    impl TempLogDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("jwm-tool-log-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempLogDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_pair(stream: &UnixStream, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let written = nix::unistd::write(stream, bytes).unwrap();
            bytes = &bytes[written..];
        }
    }

    #[test]
    fn daemon_pidfile_reads_reject_fifo_oversize_and_invalid_text() {
        let dir = TempLogDir::new("pidfile-input");
        let path = dir.0.join("pid");
        let lock_path = dir.0.join("legacy-lock");
        fs::write(&lock_path, b"123\n").unwrap();
        assert_eq!(read_legacy_response_lock_owner(&lock_path), Some(123));
        // A valid owner followed by padding must not be accepted merely
        // because a truncated prefix still parses as that owner.
        let mut oversized_owner = b"123".to_vec();
        oversized_owner.resize(MAX_DAEMON_PIDFILE_BYTES + 1, b' ');
        fs::write(&lock_path, oversized_owner).unwrap();
        assert_eq!(read_legacy_response_lock_owner(&lock_path), None);
        fs::remove_file(&lock_path).unwrap();
        nix::unistd::mkfifo(
            &lock_path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert_eq!(read_legacy_response_lock_owner(&lock_path), None);
        fs::write(&path, b"v1 123 42\n").unwrap();
        assert_eq!(
            read_bounded_text_file(&path, MAX_DAEMON_PIDFILE_BYTES).unwrap(),
            "v1 123 42\n"
        );
        fs::write(&path, vec![b' '; MAX_DAEMON_PIDFILE_BYTES + 1]).unwrap();
        assert_eq!(
            read_bounded_text_file(&path, MAX_DAEMON_PIDFILE_BYTES)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        fs::write(&path, [0xff]).unwrap();
        assert_eq!(
            read_bounded_text_file(&path, MAX_DAEMON_PIDFILE_BYTES)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        fs::remove_file(&path).unwrap();
        nix::unistd::mkfifo(
            &path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert_eq!(
            read_bounded_text_file(&path, MAX_DAEMON_PIDFILE_BYTES)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn daemon_cmdline_read_preserves_nuls_and_enforces_actual_byte_limit() {
        let dir = TempLogDir::new("cmdline-input");
        let path = dir.0.join("cmdline");
        let mut argv = b"jwm-tool\0daemon\0".to_vec();
        argv.resize(MAX_DAEMON_CMDLINE_BYTES, 0);
        fs::write(&path, &argv).unwrap();
        assert_eq!(
            read_bounded_regular_file(&path, MAX_DAEMON_CMDLINE_BYTES).unwrap(),
            argv
        );
        argv.push(0);
        fs::write(&path, argv).unwrap();
        assert_eq!(
            read_bounded_regular_file(&path, MAX_DAEMON_CMDLINE_BYTES)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        // Real procfs cmdline has zero metadata length despite readable bytes.
        let own = PathBuf::from(format!("/proc/{}/cmdline", std::process::id()));
        assert_eq!(fs::metadata(&own).unwrap().len(), 0);
        assert!(
            !read_bounded_regular_file(&own, MAX_DAEMON_CMDLINE_BYTES)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn daemon_response_file_reads_accept_boundary_and_reject_fifo_or_overflow() {
        let dir = TempLogDir::new("response-input");
        let path = dir.0.join("response");
        fs::write(&path, vec![b'a'; MAX_IPC_FRAME_BYTES]).unwrap();
        assert_eq!(
            read_bounded_text_file(&path, MAX_IPC_FRAME_BYTES)
                .unwrap()
                .len(),
            MAX_IPC_FRAME_BYTES
        );
        fs::write(&path, vec![b'a'; MAX_IPC_FRAME_BYTES + 1]).unwrap();
        assert_eq!(
            read_bounded_text_file(&path, MAX_IPC_FRAME_BYTES)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        fs::remove_file(&path).unwrap();
        nix::unistd::mkfifo(
            &path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert_eq!(
            read_bounded_text_file(&path, MAX_IPC_FRAME_BYTES)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn daemon_log_rotates_at_the_bound_and_keeps_at_most_two_generations() {
        let dir = TempLogDir::new("rotate");
        let path = dir.0.join("jwm_daemon.log");
        let rotated = rotated_log_path(&path);
        assert_eq!(rotated.file_name().unwrap(), "jwm_daemon.log.1");

        // 低于上限时只追加，不轮转。
        append_log_with_rotation(&path, "first", 64).unwrap();
        append_log_with_rotation(&path, "second", 64).unwrap();
        assert!(!rotated.exists());

        // 达到上限后当前文件成为上一代，新行进入新的当前文件。
        let filler = "x".repeat(80);
        append_log_with_rotation(&path, &filler, 64).unwrap();
        append_log_with_rotation(&path, "after-rotation", 64).unwrap();
        let previous = fs::read_to_string(&rotated).unwrap();
        assert!(previous.contains("first") && previous.contains(&filler));
        let current = fs::read_to_string(&path).unwrap();
        assert!(current.contains("after-rotation") && !current.contains("first"));

        // 再次轮转会替换上一代：总占用始终限制在两代以内。
        let filler2 = "y".repeat(80);
        append_log_with_rotation(&path, &filler2, 64).unwrap();
        append_log_with_rotation(&path, "third-generation", 64).unwrap();
        let previous = fs::read_to_string(&rotated).unwrap();
        assert!(previous.contains(&filler2) && !previous.contains("first"));
        assert_eq!(
            fs::read_dir(&dir.0).unwrap().count(),
            2,
            "rotation must never accumulate more than two log files"
        );
    }

    #[test]
    fn daemon_log_append_creates_missing_directories() {
        let dir = TempLogDir::new("mkdir");
        let path = dir.0.join("nested").join("jwm_daemon.log");
        append_log_with_rotation(&path, "hello", 1024).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("hello"));
    }

    #[test]
    fn kms_sampler_is_bounded_and_async_evidence_is_opt_in() {
        assert!(matches!(
            Cli::try_parse_from(["jwm-tool", "perf", "kms"])
                .unwrap()
                .cmd,
            Commands::Perf {
                action: crate::PerfAction::Kms {
                    seconds: 10,
                    output: None,
                    require_direct: false,
                    require_async: false
                }
            }
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "jwm-tool",
                "perf",
                "kms",
                "--seconds",
                "1",
                "--output",
                "DP-1",
                "--require-direct",
                "--require-async"
            ])
            .unwrap()
            .cmd,
            Commands::Perf {
                action: crate::PerfAction::Kms {
                    seconds: 1,
                    output: Some(name),
                    require_direct: true,
                    require_async: true
                }
            } if name == "DP-1"
        ));
        assert!(Cli::try_parse_from(["jwm-tool", "perf", "kms", "--output", ""]).is_err());
        for invalid in ["0", "3601", "nan"] {
            assert!(
                Cli::try_parse_from(["jwm-tool", "perf", "kms", "--seconds", invalid]).is_err()
            );
        }
    }

    #[test]
    fn idle_profile_cli_is_bounded_and_does_not_need_a_frame_benchmark() {
        assert!(
            matches!(Cli::try_parse_from(["jwm-tool","perf","idle","--seconds","30","--component-pid","123"])
            .unwrap().cmd, Commands::Perf { action: crate::PerfAction::Idle {seconds:30,component_pid} } if component_pid==[123])
        );
        for args in [
            vec!["jwm-tool", "perf", "idle", "--seconds", "0"],
            vec!["jwm-tool", "perf", "idle", "--seconds", "3601"],
            vec!["jwm-tool", "perf", "idle", "--component-pid", "0"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn cli_accepts_health_and_capabilities_json_without_changing_status() {
        assert!(matches!(
            Cli::try_parse_from(["jwm-tool", "health", "--json"])
                .unwrap()
                .cmd,
            Commands::Health { json: true }
        ));
        assert!(matches!(
            Cli::try_parse_from(["jwm-tool", "capabilities", "--json"])
                .unwrap()
                .cmd,
            Commands::Capabilities { json: true }
        ));
        assert!(matches!(
            Cli::try_parse_from(["jwm-tool", "status"]).unwrap().cmd,
            Commands::Status
        ));
        assert!(matches!(
            Cli::try_parse_from(["jwm-tool", "wayland-status", "--json"])
                .unwrap()
                .cmd,
            Commands::WaylandStatus { json: true }
        ));
    }

    #[test]
    fn unknown_and_empty_input_timings_are_never_printed_as_zero_latency() {
        let mut metrics = serde_json::json!({"input_latency_p95_ms": 0.0});
        assert_eq!(input_timing_summary(&metrics), "input_p95_ms=n/a");
        metrics["input_latency_measurement"] = serde_json::json!("x11_pointer_to_swap_return");
        metrics["input_latency_samples"] = serde_json::json!(0);
        assert_eq!(input_timing_summary(&metrics), "input_p95_ms=n/a");
        metrics["input_latency_samples"] = serde_json::json!(3);
        assert_eq!(
            input_timing_summary(&metrics),
            "input_p95_ms=0.00 input_kind=x11_pointer_to_swap_return samples=3"
        );
    }

    #[test]
    fn scanout_output_shows_unknown_and_composited_separately() {
        let mut output = serde_json::json!({
            "output_name": "DP-2", "eligible": true, "reason": "eligible",
        });
        assert!(super::format_scanout_output(&output).is_none());
        output["active"] = serde_json::Value::Null;
        output["scanout_count"] = serde_json::json!(12);
        output["bypass_time_ms"] = serde_json::json!(340);
        let line = super::format_scanout_output(&output).unwrap();
        assert!(line.contains("output=DP-2 eligible=true active=unknown"));
        assert!(line.contains("sessions=12 bypass_ms=340"));
        output["active"] = serde_json::json!(false);
        assert!(
            super::format_scanout_output(&output)
                .unwrap()
                .contains("active=false")
        );
        output["active"] = serde_json::json!(true);
        output["current_window"] = serde_json::json!(7);
        assert!(
            super::format_scanout_output(&output)
                .unwrap()
                .contains("active=true window=7")
        );
    }

    #[test]
    fn flip_timing_prints_only_measured_modes_and_supports_old_servers() {
        let mut output = serde_json::json!({
            "output_name": "DP-2",
            "redraw_deferred": true, "coalesced_redraws": 6, "resumed_redraws": 2,
            "cursor_reuses": 8,
            "direct_repaints": 5,
            "flips": {
                "queued": 9, "completed": 7, "async_accepted": 0,
                "async_fallbacks": 1, "last_async_errno": 22,
                "synchronous": { "samples": 7, "p50_us": 4200, "p95_us": 8800, "p99_us": 8800 },
                "asynchronous": null
            }
        });
        let line = super::format_flip_timing(&output).unwrap();
        assert!(line.contains("output=DP-2 measured=7/9"));
        assert!(line.contains("async_accepted=0 fallback=1"));
        assert!(line.contains("errno=22"));
        assert!(line.contains("deferred=true coalesced=6 resumed=2"));
        assert!(line.contains("cursor_reuses=8"));
        assert!(line.contains("direct_repaints=5"));
        assert!(line.contains("sync=[7 samples 4200/8800/8800] async=[n/a]"));
        assert!(line.contains("blocking_repaints=- watchdog_repolls=-"));
        output["flips"]["unmeasured"] = serde_json::json!(2);
        output["flips"]["blocking_repaints"] = serde_json::json!(1);
        output["flips"]["watchdog_repolls"] = serde_json::json!(3);
        let line = super::format_flip_timing(&output).unwrap();
        assert!(line.contains("measured=7/9"));
        assert!(line.contains("unmeasured=2 blocking_repaints=1 watchdog_repolls=3"));
        assert!(super::format_flip_timing(&serde_json::json!({"output_name": "old"})).is_none());
    }

    #[test]
    fn wayland_status_cli_fails_when_every_fallback_query_fails() {
        let responses = serde_json::json!({
            "get_version": {"success": false, "error": "unavailable"},
            "get_monitors": {"success": false, "error": "unavailable"},
        });
        let coverage = WaylandStatusCoverage::from_responses(responses.as_object().unwrap());

        assert_eq!(
            coverage.completeness,
            WaylandStatusCompleteness::Unavailable
        );
        assert_eq!(coverage.successful_queries, 0);
        assert_eq!(coverage.failed_query_names.len(), 2);
        assert_ne!(coverage.completeness.exit_code(), 0);
        assert_eq!(coverage.summary_json()["status"], "unavailable");
    }

    #[test]
    fn wayland_status_cli_keeps_partial_fallback_results_as_degraded_success() {
        let responses = serde_json::json!({
            "get_version": {"success": true, "data": {"version": "0.2.0"}},
            "get_blur_status": {"success": false, "error": "unsupported"},
        });
        let coverage = WaylandStatusCoverage::from_responses(responses.as_object().unwrap());

        assert_eq!(coverage.completeness, WaylandStatusCompleteness::Degraded);
        assert_eq!(coverage.successful_queries, 1);
        assert_eq!(coverage.failed_query_names, ["get_blur_status"]);
        assert_eq!(coverage.completeness.exit_code(), 0);
        assert_eq!(coverage.summary_json()["status"], "degraded");
        let probe = coverage.legacy_fallback_json("aggregate query unsupported");
        assert_eq!(probe["mode"], "legacy_fallback");
        assert_eq!(probe["fallback_reason"], "aggregate query unsupported");
    }

    #[test]
    fn wayland_status_cli_reports_complete_fallback_success() {
        let responses = serde_json::json!({
            "get_version": {"success": true, "data": {"version": "0.2.0"}},
            "get_monitors": {"success": true, "data": []},
        });
        let coverage = WaylandStatusCoverage::from_responses(responses.as_object().unwrap());

        assert_eq!(coverage.completeness, WaylandStatusCompleteness::Complete);
        assert_eq!(coverage.successful_queries, 2);
        assert!(coverage.failed_query_names.is_empty());
        assert_eq!(coverage.completeness.exit_code(), 0);
        assert_eq!(coverage.summary_json()["status"], "complete");
    }

    #[test]
    fn wayland_status_cli_rejects_success_without_usable_data() {
        let responses = serde_json::json!({
            "missing_data": {"success": true},
            "null_data": {"success": true, "data": null},
            "scalar_data": {"success": true, "data": "malformed"},
        });
        let coverage = WaylandStatusCoverage::from_responses(responses.as_object().unwrap());

        assert_eq!(
            coverage.completeness,
            WaylandStatusCompleteness::Unavailable
        );
        assert_eq!(coverage.successful_queries, 0);
        assert_eq!(
            coverage.failed_query_names,
            ["missing_data", "null_data", "scalar_data"]
        );
        assert_ne!(coverage.completeness.exit_code(), 0);

        assert!(aggregated_wayland_status_data(&serde_json::json!({"success": true})).is_none());
        assert!(
            aggregated_wayland_status_data(&serde_json::json!({
                "success": true,
                "data": null
            }))
            .is_none()
        );
        assert!(
            aggregated_wayland_status_data(&serde_json::json!({
                "success": true,
                "data": []
            }))
            .is_none()
        );
        assert!(
            aggregated_wayland_status_data(&serde_json::json!({
                "success": true,
                "data": {}
            }))
            .is_some()
        );

        assert!(should_attempt_wayland_status_fallback(
            &std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "legacy close")
        ));
        assert!(should_attempt_wayland_status_fallback(
            &std::io::Error::new(std::io::ErrorKind::InvalidData, "legacy response")
        ));
        assert!(!should_attempt_wayland_status_fallback(
            &std::io::Error::new(std::io::ErrorKind::NotFound, "no compositor")
        ));
        assert!(!should_attempt_wayland_status_fallback(
            &std::io::Error::new(std::io::ErrorKind::TimedOut, "hung compositor")
        ));
    }

    #[test]
    fn insight_output_helpers_render_status_and_reject_failed_queries() {
        let status = serde_json::json!({
            "schema_version": 1,
            "version": "0.2.0",
            "backend": "wayland-winit",
            "uptime_ms": 1234,
            "health": {"status": "degraded", "reasons": ["no monitors are available"]},
            "counts": {"windows": 2, "monitors": 0, "workspaces": 0},
            "config": {
                "path": "/tmp/config.toml",
                "diagnostics": {"error_count": 0, "warning_count": 1}
            },
            "features": {"overview": true, "recording": false},
            "compositor_metrics": null
        });
        let lines = health_output_lines(&status);
        assert!(lines.iter().any(|line| line == "backend: wayland-winit"));
        assert!(lines.iter().any(|line| line == "active_features: overview"));
        assert!(
            lines
                .iter()
                .any(|line| line == "reason: no monitors are available")
        );
        assert!(!lines.iter().any(|line| line.starts_with("show_bar:")));

        let with_bar = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "show_bar": {
                "monitor": 0,
                "tag": 1,
                "prev_tag": 2,
                "selected_id": 42,
                "sel_tags": 0,
                "previous_tags": 2,
                "active_tags": 1,
                "window_count": 3,
                "on_view_count": 2,
                "floating_count": 1,
                "minimized_count": 1,
                "sticky_count": 1,
                "urgent_count": 1,
                "fullscreen_count": 1,
                "pip_count": 1,
                "maximized_count": 1,
                "above_count": 1,
                "below_count": 1,
                "scratchpad_count": 1,
                "tabbed_count": 2,
                "dock_count": 1,
                "desktop_count": 1,
                "never_focus_count": 1,
                "skip_taskbar_count": 1,
                "skip_pager_count": 1,
                "no_decorations_count": 1,
                "drag_float_count": 1,
                "swallowed_count": 1,
                "demands_attention_count": 1,
                "fixed_count": 1,
                "strut_count": 1,
                "maximize_promoted_count": 1,
                "status_bar_count": 1,
                "closed_placement_count": 1,
                "layout": "[]=",
                "prev_layout": "|||",
                "gap": 6,
                "mfact": 0.55,
                "nmaster": 1,
                "show_bar": true,
                "bar_visible": false,
                "has_visible_fullscreen": true,
                "owns_output_count": 1,
                "connector": "DP-1"
            }
        });
        let bar_lines = health_output_lines(&with_bar);
        assert!(bar_lines.iter().any(|line| {
            line == "show_bar: monitor=0 tag=1 prev_tag=2 selected=42 sel_tags=0 previous_tags=0x2 active_tags=0x1 windows=3 on_view=2 floating=1 minimized=1 sticky=1 urgent=1 fullscreen_count=1 pip=1 maximized=1 above=1 below=1 scratchpad=1 tabbed=2 dock=1 desktop=1 never_focus=1 skip_taskbar=1 skip_pager=1 no_decorations=1 drag_float=1 swallowed=1 demands_attention=1 fixed=1 strut=1 maximize_promoted=1 status_bar=1 closed_placement=1 layout=[]= prev_layout=||| gap=6 mfact=0.55 nmaster=1 preference=true visible=false fullscreen=true owns_output=1 connector=DP-1"
        }));
        assert!(
            !bar_lines
                .iter()
                .any(|line| line.starts_with("closed_placement: monitor="))
        );

        let with_compact_cp = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "closed_placement": {
                "monitor": 0,
                "closed_placement_count": 2,
                "connector": "DP-1"
            }
        });
        let cp_lines = health_output_lines(&with_compact_cp);
        assert!(
            cp_lines
                .iter()
                .any(|line| { line == "closed_placement: monitor=0 count=2 connector=DP-1" })
        );
        assert!(
            !cp_lines
                .iter()
                .any(|line| line.starts_with("prev_layout: monitor="))
        );

        let with_compact_prev = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "prev_layout": {
                "monitor": 0,
                "prev_layout": "|||",
                "connector": "DP-1"
            }
        });
        let prev_lines = health_output_lines(&with_compact_prev);
        assert!(
            prev_lines
                .iter()
                .any(|line| { line == "prev_layout: monitor=0 layout=||| connector=DP-1" })
        );
        assert!(!prev_lines.iter().any(|line| line.starts_with("cfact:")));

        let with_compact_cfact = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "cfact": {
                "id": 42,
                "client_fact": 1.25,
                "connector": "DP-1"
            }
        });
        let cfact_lines = health_output_lines(&with_compact_cfact);
        assert!(
            cfact_lines
                .iter()
                .any(|line| { line == "cfact: id=42 client_fact=1.25 connector=DP-1" })
        );
        assert!(!cfact_lines.iter().any(|line| line.starts_with("gaps:")));

        let with_compact_gaps = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "gaps": {
                "monitor": 0,
                "gap": 8,
                "connector": "DP-1"
            }
        });
        let gaps_lines = health_output_lines(&with_compact_gaps);
        assert!(
            gaps_lines
                .iter()
                .any(|line| { line == "gaps: monitor=0 gap=8 connector=DP-1" })
        );
        assert!(!gaps_lines.iter().any(|line| line.starts_with("mfact:")));

        let with_compact_mfact = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "mfact": {
                "monitor": 0,
                "m_fact": 0.55,
                "connector": "DP-1"
            }
        });
        let mfact_lines = health_output_lines(&with_compact_mfact);
        assert!(
            mfact_lines
                .iter()
                .any(|line| { line == "mfact: monitor=0 m_fact=0.55 connector=DP-1" })
        );
        assert!(!mfact_lines.iter().any(|line| line.starts_with("nmaster:")));

        let with_compact_nmaster = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "nmaster": {
                "monitor": 0,
                "n_master": 2,
                "connector": "DP-1"
            }
        });
        let nmaster_lines = health_output_lines(&with_compact_nmaster);
        assert!(
            nmaster_lines
                .iter()
                .any(|line| { line == "nmaster: monitor=0 n_master=2 connector=DP-1" })
        );
        assert!(
            !nmaster_lines
                .iter()
                .any(|line| line.starts_with("layout: monitor="))
        );

        let with_compact_layout = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "layout": {
                "monitor": 0,
                "layout": "[]="
            }
        });
        let layout_lines = health_output_lines(&with_compact_layout);
        assert!(
            layout_lines
                .iter()
                .any(|line| { line == "layout: monitor=0 layout=[]=" })
        );
        assert!(!layout_lines.iter().any(|line| line.starts_with("tabs:")));

        let with_compact_tabs = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "tabs": {
                "monitor": 0,
                "reserved": 28,
                "window_count": 3,
                "selected_id": 42
            }
        });
        let tabs_lines = health_output_lines(&with_compact_tabs);
        assert!(
            tabs_lines
                .iter()
                .any(|line| { line == "tabs: monitor=0 reserved=28 windows=3 selected=42" })
        );
        assert!(!tabs_lines.iter().any(|line| line.starts_with("selected:")));

        let with_compact_selected = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "selected": {
                "id": 99
            }
        });
        let selected_lines = health_output_lines(&with_compact_selected);
        assert!(selected_lines.iter().any(|line| line == "selected: id=99"));
        assert!(
            !selected_lines
                .iter()
                .any(|line| line.starts_with("struts:"))
        );

        let with_compact_struts = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "struts": {
                "monitor_count": 2
            }
        });
        let struts_lines = health_output_lines(&with_compact_struts);
        assert!(struts_lines.iter().any(|line| line == "struts: monitors=2"));
        assert!(
            !struts_lines
                .iter()
                .any(|line| line.starts_with("scratchpads:"))
        );

        let with_compact_scratchpads = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "scratchpads": {
                "count": 4
            }
        });
        let scratchpads_lines = health_output_lines(&with_compact_scratchpads);
        assert!(
            scratchpads_lines
                .iter()
                .any(|line| line == "scratchpads: count=4")
        );
        assert!(
            !scratchpads_lines
                .iter()
                .any(|line| line.starts_with("focused:"))
        );

        let with_compact_focused = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "focused": {
                "id": 77
            }
        });
        let focused_lines = health_output_lines(&with_compact_focused);
        assert!(focused_lines.iter().any(|line| line == "focused: id=77"));
        assert!(
            !focused_lines
                .iter()
                .any(|line| line.starts_with("monitors:"))
        );

        let with_compact_monitors = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "monitors": {
                "count": 2,
                "focused": 1
            }
        });
        let monitors_lines = health_output_lines(&with_compact_monitors);
        assert!(
            monitors_lines
                .iter()
                .any(|line| line == "monitors: count=2 focused=1")
        );
        assert!(
            !monitors_lines
                .iter()
                .any(|line| line.starts_with("workspaces:"))
        );

        let with_compact_workspaces = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "workspaces": {
                "count": 9,
                "focused_count": 1
            }
        });
        let workspaces_lines = health_output_lines(&with_compact_workspaces);
        assert!(
            workspaces_lines
                .iter()
                .any(|line| line == "workspaces: count=9 focused=1")
        );
        assert!(
            !workspaces_lines
                .iter()
                .any(|line| line.starts_with("windows: count="))
        );

        let with_compact_windows = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "windows": {
                "count": 5,
                "focused_id": 42
            }
        });
        let windows_lines = health_output_lines(&with_compact_windows);
        assert!(
            windows_lines
                .iter()
                .any(|line| line == "windows: count=5 focused=42")
        );
        assert!(!windows_lines.iter().any(|line| line.starts_with("tree:")));

        let with_compact_tree = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "tree": {
                "monitor_count": 2,
                "window_count": 7
            }
        });
        let tree_lines = health_output_lines(&with_compact_tree);
        assert!(
            tree_lines
                .iter()
                .any(|line| line == "tree: monitors=2 windows=7")
        );
        assert!(!tree_lines.iter().any(|line| line.starts_with("effects:")));

        let with_compact_effects = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "effects": {
                "overview": false,
                "expose": true,
                "magnifier": false,
                "peek": false,
                "annotation": false,
                "layout_picker": false,
                "debug_hud": true
            }
        });
        let effects_lines = health_output_lines(&with_compact_effects);
        assert!(effects_lines.iter().any(|line| {
            line == "effects: overview=false expose=true magnifier=false peek=false annotation=false layout_picker=false debug_hud=true"
        }));
        assert!(!effects_lines.iter().any(|line| line.starts_with("mic:")));

        let with_compact_mic = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "mic": {
                "muted": true
            }
        });
        let mic_lines = health_output_lines(&with_compact_mic);
        assert!(mic_lines.iter().any(|line| line == "mic: muted=true"));
        assert!(!mic_lines.iter().any(|line| line.starts_with("bench:")));

        let with_compact_bench = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "bench": {
                "ready": false
            }
        });
        let bench_lines = health_output_lines(&with_compact_bench);
        assert!(bench_lines.iter().any(|line| line == "bench: ready=false"));
        assert!(!bench_lines.iter().any(|line| line.starts_with("floating:")));

        let with_compact_floating = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "floating": {
                "count": 3,
                "focused_id": 11
            }
        });
        let floating_lines = health_output_lines(&with_compact_floating);
        assert!(
            floating_lines
                .iter()
                .any(|line| line == "floating: count=3 focused=11")
        );
        assert!(
            !floating_lines
                .iter()
                .any(|line| line.starts_with("minimized:"))
        );

        let with_compact_minimized = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "minimized": {
                "count": 2,
                "focused_id": 22
            }
        });
        let minimized_lines = health_output_lines(&with_compact_minimized);
        assert!(
            minimized_lines
                .iter()
                .any(|line| line == "minimized: count=2 focused=22")
        );
        assert!(
            !minimized_lines
                .iter()
                .any(|line| line.starts_with("sticky:"))
        );

        let with_compact_sticky = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "sticky": {
                "count": 1,
                "focused_id": 33
            }
        });
        let sticky_lines = health_output_lines(&with_compact_sticky);
        assert!(
            sticky_lines
                .iter()
                .any(|line| line == "sticky: count=1 focused=33")
        );
        assert!(!sticky_lines.iter().any(|line| line.starts_with("urgent:")));

        let with_compact_urgent = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "urgent": {
                "count": 4,
                "focused_id": 44
            }
        });
        let urgent_lines = health_output_lines(&with_compact_urgent);
        assert!(
            urgent_lines
                .iter()
                .any(|line| line == "urgent: count=4 focused=44")
        );
        assert!(
            !urgent_lines
                .iter()
                .any(|line| line.starts_with("fullscreen:"))
        );

        let with_compact_fullscreen = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "fullscreen": {
                "count": 1,
                "focused_id": 55
            }
        });
        let fullscreen_lines = health_output_lines(&with_compact_fullscreen);
        assert!(
            fullscreen_lines
                .iter()
                .any(|line| line == "fullscreen: count=1 focused=55")
        );
        assert!(!fullscreen_lines.iter().any(|line| line.starts_with("pip:")));

        let with_compact_pip = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "pip": {
                "count": 1,
                "focused_id": 66
            }
        });
        let pip_lines = health_output_lines(&with_compact_pip);
        assert!(
            pip_lines
                .iter()
                .any(|line| line == "pip: count=1 focused=66")
        );
        assert!(
            !pip_lines
                .iter()
                .any(|line| line.starts_with("notifications:"))
        );

        let with_compact_notifications = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "notifications": {
                "count": 2,
                "center_open": true,
                "do_not_disturb": false
            }
        });
        let notifications_lines = health_output_lines(&with_compact_notifications);
        assert!(
            notifications_lines
                .iter()
                .any(|line| { line == "notifications: count=2 center_open=true dnd=false" })
        );
        assert!(
            !notifications_lines
                .iter()
                .any(|line| line.starts_with("blur:"))
        );

        let with_compact_blur = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "blur": {
                "config_enabled": true,
                "current_strength": 0.5,
                "temporal_enabled": false,
                "status_bar_frosted": true
            }
        });
        let blur_lines = health_output_lines(&with_compact_blur);
        assert!(
            blur_lines.iter().any(|line| {
                line == "blur: enabled=true strength=0.5 temporal=false frosted=true"
            })
        );
        assert!(!blur_lines.iter().any(|line| line.starts_with("hdr:")));

        let with_compact_hdr = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "hdr": {
                "config_enabled": true,
                "config_peak_nits": 1000,
                "outputs_total": 2,
                "outputs_capable": 1
            }
        });
        let hdr_lines = health_output_lines(&with_compact_hdr);
        assert!(
            hdr_lines
                .iter()
                .any(|line| { line == "hdr: enabled=true peak_nits=1000 outputs=2 capable=1" })
        );
        assert!(!hdr_lines.iter().any(|line| line.starts_with("dnd:")));

        let with_compact_dnd = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "dnd": {
                "enabled": true
            }
        });
        let dnd_lines = health_output_lines(&with_compact_dnd);
        assert!(dnd_lines.iter().any(|line| line == "dnd: enabled=true"));
        assert!(!dnd_lines.iter().any(|line| line.starts_with("system_ui:")));

        let with_compact_system_ui = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "system_ui": {
                "active": true,
                "kind": "launcher"
            }
        });
        let system_ui_lines = health_output_lines(&with_compact_system_ui);
        assert!(
            system_ui_lines
                .iter()
                .any(|line| line == "system_ui: active=true kind=launcher")
        );
        assert!(!system_ui_lines.iter().any(|line| line.starts_with("idle:")));

        let with_compact_idle = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "idle": {
                "inhibited": false,
                "caffeine": true,
                "dimmed": false,
                "screen_off": false,
                "locked": false,
                "idle_for": 12
            }
        });
        let idle_lines = health_output_lines(&with_compact_idle);
        assert!(idle_lines.iter().any(|line| {
            line == "idle: inhibited=false caffeine=true dimmed=false screen_off=false locked=false idle_for=12"
        }));
        assert!(!idle_lines.iter().any(|line| line.starts_with("clipboard:")));

        let with_compact_clipboard = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "clipboard": {
                "enabled": true,
                "count": 3,
                "capacity": 50
            }
        });
        let clipboard_lines = health_output_lines(&with_compact_clipboard);
        assert!(
            clipboard_lines
                .iter()
                .any(|line| { line == "clipboard: enabled=true count=3 capacity=50" })
        );
        assert!(
            !clipboard_lines
                .iter()
                .any(|line| line.starts_with("session_lock:"))
        );

        let with_compact_session_lock = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "session_lock": {
                "locked": true,
                "lock_surface_count": 2
            }
        });
        let session_lock_lines = health_output_lines(&with_compact_session_lock);
        assert!(
            session_lock_lines
                .iter()
                .any(|line| { line == "session_lock: locked=true surfaces=2" })
        );
        assert!(
            !session_lock_lines
                .iter()
                .any(|line| line.starts_with("tearing:"))
        );

        let with_compact_tearing = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "tearing": {
                "active_surface_count": 1,
                "tearing_outputs": 1,
                "outputs": 2
            }
        });
        let tearing_lines = health_output_lines(&with_compact_tearing);
        assert!(
            tearing_lines
                .iter()
                .any(|line| { line == "tearing: active_surfaces=1 tearing_outputs=1 outputs=2" })
        );
        assert!(
            !tearing_lines
                .iter()
                .any(|line| line.starts_with("xwayland:"))
        );

        let with_compact_xwayland = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "xwayland": {
                "available": true,
                "wm_ready": true,
                "display": ":2",
                "mapped_window_count": 3,
                "pending_association_count": 1
            }
        });
        let xwayland_lines = health_output_lines(&with_compact_xwayland);
        assert!(xwayland_lines.iter().any(|line| {
            line == "xwayland: available=true wm_ready=true display=:2 mapped=3 pending=1"
        }));
        assert!(
            !xwayland_lines
                .iter()
                .any(|line| line.starts_with("scrolling:"))
        );

        let with_compact_scrolling = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "scrolling": {
                "active_monitor_count": 1,
                "monitors": 2
            }
        });
        let scrolling_lines = health_output_lines(&with_compact_scrolling);
        assert!(
            scrolling_lines
                .iter()
                .any(|line| { line == "scrolling: active_monitors=1 monitors=2" })
        );
        assert!(
            !scrolling_lines
                .iter()
                .any(|line| line.starts_with("color_management:"))
        );

        let with_compact_color_management = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "color_management": {
                "surface_count": 4,
                "hdr_surface_count": 1
            }
        });
        let color_management_lines = health_output_lines(&with_compact_color_management);
        assert!(
            color_management_lines
                .iter()
                .any(|line| { line == "color_management: surfaces=4 hdr_surfaces=1" })
        );

        assert!(
            !color_management_lines
                .iter()
                .any(|line| line.starts_with("night_light:"))
        );

        let with_compact_night_light = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "night_light": {
                "active": true,
                "override": "on",
                "temp": 4500
            }
        });
        let night_light_lines = health_output_lines(&with_compact_night_light);
        assert!(
            night_light_lines
                .iter()
                .any(|line| { line == "night_light: active=true override=on temp=4500" })
        );

        assert!(
            !night_light_lines
                .iter()
                .any(|line| line.starts_with("magnifier:"))
        );

        let with_compact_magnifier = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "magnifier": {
                "enabled": true,
                "zoom": 2.5,
                "radius": 120
            }
        });
        let magnifier_lines = health_output_lines(&with_compact_magnifier);
        assert!(
            magnifier_lines
                .iter()
                .any(|line| { line == "magnifier: enabled=true zoom=2.5 radius=120" })
        );

        assert!(!magnifier_lines.iter().any(|line| line.starts_with("peek:")));

        let with_compact_peek = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "peek": {
                "active": true,
                "compositor_active": true
            }
        });
        let peek_lines = health_output_lines(&with_compact_peek);
        assert!(
            peek_lines
                .iter()
                .any(|line| { line == "peek: active=true compositor=true" })
        );

        assert!(!peek_lines.iter().any(|line| line.starts_with("expose:")));

        let with_compact_expose = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "expose": {
                "active": true
            }
        });
        let expose_lines = health_output_lines(&with_compact_expose);
        assert!(
            expose_lines
                .iter()
                .any(|line| { line == "expose: active=true" })
        );

        assert!(!expose_lines.iter().any(|line| line.starts_with("gesture:")));

        let with_compact_gesture = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "gesture": {
                "binding_count": 4,
                "scrolling_binding_count": 2
            }
        });
        let gesture_lines = health_output_lines(&with_compact_gesture);
        assert!(
            gesture_lines
                .iter()
                .any(|line| { line == "gesture: bindings=4 scrolling=2" })
        );

        assert!(
            !gesture_lines
                .iter()
                .any(|line| line.starts_with("wayland:"))
        );

        let with_compact_wayland = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "wayland": {
                "backend_family": "wayland-udev",
                "outputs": 2
            }
        });
        let wayland_lines = health_output_lines(&with_compact_wayland);
        assert!(
            wayland_lines
                .iter()
                .any(|line| { line == "wayland: family=wayland-udev outputs=2" })
        );

        assert!(
            !wayland_lines
                .iter()
                .any(|line| line.starts_with("recording:"))
        );

        let with_compact_recording = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "recording": {
                "active": true,
                "selecting_region": false,
                "elapsed_secs": 12.5
            }
        });
        let recording_lines = health_output_lines(&with_compact_recording);
        assert!(
            recording_lines
                .iter()
                .any(|line| { line == "recording: active=true selecting=false elapsed=12.5" })
        );

        assert!(
            !recording_lines
                .iter()
                .any(|line| line.starts_with("audio_recording:"))
        );

        let with_compact_audio_recording = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "audio_recording": {
                "active": true,
                "finalizing": false,
                "elapsed_ms": 900
            }
        });
        let audio_recording_lines = health_output_lines(&with_compact_audio_recording);
        assert!(audio_recording_lines.iter().any(|line| {
            line == "audio_recording: active=true finalizing=false elapsed_ms=900"
        }));

        assert!(
            !audio_recording_lines
                .iter()
                .any(|line| line.starts_with("capture:"))
        );

        let with_compact_capture = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "capture": {
                "screencopy_enabled": true,
                "image_copy_capture_enabled": false,
                "dmabuf_advertised": true
            }
        });
        let capture_lines = health_output_lines(&with_compact_capture);
        assert!(
            capture_lines
                .iter()
                .any(|line| { line == "capture: screencopy=true image_copy=false dmabuf=true" })
        );

        assert!(
            !capture_lines
                .iter()
                .any(|line| line.starts_with("waterlily:"))
        );

        let with_compact_waterlily = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "waterlily": {
                "enabled": true,
                "active": true,
                "worker_connected": false
            }
        });
        let waterlily_lines = health_output_lines(&with_compact_waterlily);
        assert!(
            waterlily_lines
                .iter()
                .any(|line| { line == "waterlily: enabled=true active=true worker=false" })
        );

        assert!(
            !waterlily_lines
                .iter()
                .any(|line| line.starts_with("audio:"))
        );

        let with_compact_audio = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "audio": {
                "output_count": 2,
                "input_count": 1,
                "pending": false
            }
        });
        let audio_lines = health_output_lines(&with_compact_audio);
        assert!(
            audio_lines
                .iter()
                .any(|line| { line == "audio: outputs=2 inputs=1 pending=false" })
        );

        assert!(
            !audio_lines
                .iter()
                .any(|line| line.starts_with("wallpaper:"))
        );

        let with_compact_wallpaper = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "wallpaper": {
                "enabled": true,
                "pending": false
            }
        });
        let wallpaper_lines = health_output_lines(&with_compact_wallpaper);
        assert!(
            wallpaper_lines
                .iter()
                .any(|line| { line == "wallpaper: enabled=true pending=false" })
        );

        assert!(
            !wallpaper_lines
                .iter()
                .any(|line| line.starts_with("bluetooth:"))
        );

        let mut separate_wallpaper = with_compact_wallpaper.clone();
        separate_wallpaper["wallpaper"] = serde_json::json!({
            "enabled": false,
            "colors_enabled": false,
            "image_enabled": true,
            "rotation": "daily",
            "pending": false
        });
        assert!(
            health_output_lines(&separate_wallpaper)
                .iter()
                .any(|line| line
                    == "wallpaper: images=true colors=false rotation=daily pending=false")
        );

        let with_compact_bluetooth = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "bluetooth": {
                "active": true
            }
        });
        let bluetooth_lines = health_output_lines(&with_compact_bluetooth);
        assert!(
            bluetooth_lines
                .iter()
                .any(|line| { line == "bluetooth: active=true" })
        );

        assert!(
            !bluetooth_lines
                .iter()
                .any(|line| line.starts_with("resources:"))
        );

        let with_compact_resources = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "resources": {
                "cpu_present": true,
                "cpu_percent": 12.5
            }
        });
        let resources_lines = health_output_lines(&with_compact_resources);
        assert!(
            resources_lines
                .iter()
                .any(|line| { line == "resources: cpu_present=true cpu_percent=12.5" })
        );

        assert!(
            !resources_lines
                .iter()
                .any(|line| line.starts_with("connectivity:"))
        );

        let with_compact_connectivity = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "connectivity": {
                "network": {"present": true, "wifi_enabled": true},
                "bluetooth": {"powered": false}
            }
        });
        let connectivity_lines = health_output_lines(&with_compact_connectivity);
        assert!(
            connectivity_lines
                .iter()
                .any(|line| { line == "connectivity: wifi=true bt_powered=false" })
        );

        assert!(
            !connectivity_lines
                .iter()
                .any(|line| line.starts_with("power:"))
        );

        let with_compact_power = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "power": {
                "battery": {"present": true, "percent": 88}
            }
        });
        let power_lines = health_output_lines(&with_compact_power);
        assert!(
            power_lines
                .iter()
                .any(|line| { line == "power: battery_present=true percent=88" })
        );

        assert!(!power_lines.iter().any(|line| line.starts_with("media:")));

        let with_compact_media = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "media": {
                "active": true
            }
        });
        let media_lines = health_output_lines(&with_compact_media);
        assert!(
            media_lines
                .iter()
                .any(|line| { line == "media: active=true" })
        );

        assert!(
            !media_lines
                .iter()
                .any(|line| line.starts_with("version_info:"))
        );

        let with_compact_version_info = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "version_info": {
                "version": "0.2.0",
                "backend": "wayland-udev"
            }
        });
        let version_info_lines = health_output_lines(&with_compact_version_info);
        assert!(
            version_info_lines
                .iter()
                .any(|line| { line == "version_info: version=0.2.0 backend=wayland-udev" })
        );

        assert!(
            !version_info_lines
                .iter()
                .any(|line| line.starts_with("metrics:"))
        );

        let with_compact_metrics = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "metrics": {
                "available": true
            }
        });
        let metrics_lines = health_output_lines(&with_compact_metrics);
        assert!(
            metrics_lines
                .iter()
                .any(|line| { line == "metrics: available=true" })
        );

        assert!(
            !metrics_lines
                .iter()
                .any(|line| line.starts_with("ipc_caps:"))
        );

        let with_compact_ipc_caps = serde_json::json!({
            "health": {"status": "healthy", "reasons": []},
            "counts": {"windows": 0, "monitors": 1, "workspaces": 1},
            "config": {"path": "/tmp/config.toml", "diagnostics": {"error_count": 0, "warning_count": 0}},
            "features": {},
            "capabilities": {
                "schema_version": 1,
                "queries": ["a", "b", "c"],
                "commands": ["x", "y"]
            }
        });
        let ipc_caps_lines = health_output_lines(&with_compact_ipc_caps);
        assert!(
            ipc_caps_lines
                .iter()
                .any(|line| { line == "ipc_caps: schema=1 queries=3 commands=2" })
        );

        let capabilities = serde_json::json!({
            "schema_version": 1,
            "commands": ["focusstack", "reload_config"],
            "queries": ["get_status"],
            "subscription_topics": ["window"]
        });
        let lines = capabilities_output_lines(&capabilities);
        assert!(lines[1].contains("reload_config"));
        assert!(lines[2].contains("get_status"));
        assert!(lines.iter().any(|line| line.contains("bar->monitor/bar")));
        assert!(lines.iter().any(|line| line.contains("query aliases:")));

        assert!(
            successful_query_data(
                "get_status",
                serde_json::json!({"success": false, "error": "not ready"})
            )
            .is_err()
        );
        assert!(successful_query_data("get_status", serde_json::json!({"success": true})).is_err());
        assert!(
            successful_query_data(
                "get_status",
                serde_json::json!({"success": true, "data": null})
            )
            .is_err()
        );
        let failed_with_data = serde_json::json!({
            "get_status": {
                "success": false,
                "error": "stale",
                "data": {"version": "must-not-render"}
            }
        });
        assert!(response_data(&failed_with_data, "get_status").is_none());
    }

    #[test]
    fn install_plan_routes_desktops_to_their_session_types() {
        let root = Path::new("/src/jwm");

        assert_eq!(
            jwm_install_plan(root, &root.join("target")),
            vec![
                InstallPlanEntry {
                    name: "jwm",
                    source: PathBuf::from("/src/jwm/target/release/jwm"),
                    destination_dir: "/usr/local/bin/",
                    mode: "0755",
                },
                InstallPlanEntry {
                    name: "jwm-tool",
                    source: PathBuf::from("/src/jwm/target/release/jwm-tool"),
                    destination_dir: "/usr/local/bin/",
                    mode: "0755",
                },
                InstallPlanEntry {
                    name: "jwm-support",
                    source: PathBuf::from("/src/jwm/target/release/jwm-support"),
                    destination_dir: "/usr/local/bin/",
                    mode: "0755",
                },
                InstallPlanEntry {
                    name: "jwm-x11rb.desktop",
                    source: PathBuf::from("/src/jwm/jwm-x11rb.desktop"),
                    destination_dir: "/usr/share/xsessions/",
                    mode: "0644",
                },
                InstallPlanEntry {
                    name: "jwm-xcb.desktop",
                    source: PathBuf::from("/src/jwm/jwm-xcb.desktop"),
                    destination_dir: "/usr/share/xsessions/",
                    mode: "0644",
                },
                InstallPlanEntry {
                    name: "jwm-wayland.desktop",
                    source: PathBuf::from("/src/jwm/jwm-wayland.desktop"),
                    destination_dir: "/usr/share/wayland-sessions/",
                    mode: "0644",
                },
            ]
        );
    }

    #[test]
    fn msg_args_reject_invalid_json_as_invalid_input() {
        let error = parse_msg_args("{not-json").unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("invalid JSON passed to --args"));
    }

    #[test]
    fn msg_request_preserves_command_and_query_shapes() {
        assert_eq!(
            ipc_request("view", serde_json::json!({ "tag": 2 })),
            serde_json::json!({ "command": "view", "args": { "tag": 2 } })
        );
        assert_eq!(
            ipc_request("get_windows", serde_json::Value::Null),
            serde_json::json!({ "query": "get_windows", "args": null })
        );
    }

    #[test]
    fn msg_response_reports_server_failure() {
        let error = ensure_ipc_response_succeeded(r#"{"success":false,"error":"unknown command"}"#)
            .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(error.to_string().contains("unknown command"));
    }

    #[test]
    fn msg_response_keeps_success_and_legacy_responses_compatible() {
        for response in [
            r#"{"success":true,"data":null}"#,
            r#"{"data":{"windows":[]}}"#,
            "legacy_ok",
        ] {
            ensure_ipc_response_succeeded(response).unwrap();
        }
    }

    #[test]
    fn split_path_list_ignores_empty_entries() {
        let dirs = split_path_list(":/bin::/usr/bin:");

        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[0].to_string_lossy(), "/bin");
        assert_eq!(dirs[1].to_string_lossy(), "/usr/bin");
    }

    #[test]
    fn smoke_target_json_reports_missing_without_path_dirs() {
        let target = SmokeTarget {
            area: "native",
            name: "demo",
            commands: &["definitely-not-a-jwm-smoke-test-command"],
            required_protocols: &["xdg_wm_base"],
            coverage: "test coverage",
        };

        let value = smoke_target_json(&target, &[], None, None);

        assert_eq!(value["available"], false);
        assert!(value["found"].is_null());
        assert_eq!(value["protocols"]["known"], false);
        assert!(value["protocols"]["satisfied"].is_null());
    }

    #[test]
    fn smoke_target_json_reports_missing_protocols() {
        let target = SmokeTarget {
            area: "capture",
            name: "demo",
            commands: &["definitely-not-a-jwm-smoke-test-command"],
            required_protocols: &["xdg_wm_base", "zwlr_screencopy_manager_v1"],
            coverage: "test coverage",
        };
        let protocols = HashSet::from(["xdg_wm_base".to_string()]);

        let value = smoke_target_json(&target, &[], Some(&protocols), None);

        assert_eq!(value["protocols"]["known"], true);
        assert_eq!(value["protocols"]["satisfied"], false);
        assert_eq!(
            value["protocols"]["missing"],
            serde_json::json!(["zwlr_screencopy_manager_v1"])
        );
    }

    #[test]
    fn smoke_target_json_reports_xwayland_readiness() {
        let target = SmokeTarget {
            area: "xwayland",
            name: "xterm",
            commands: &["definitely-not-a-jwm-smoke-test-command"],
            required_protocols: &["xwayland_keyboard_grab"],
            coverage: "test coverage",
        };
        let protocols = HashSet::from(["xwayland_keyboard_grab".to_string()]);
        let xwayland = serde_json::json!({
            "wm_ready": true,
            "display": ":42",
            "mapped_window_count": 2,
        });

        let value = smoke_target_json(&target, &[], Some(&protocols), Some(&xwayland));

        assert_eq!(value["xwayland"]["known"], true);
        assert_eq!(value["xwayland"]["wm_ready"], true);
        assert_eq!(value["xwayland"]["display"], ":42");
        assert_eq!(value["xwayland"]["satisfied"], true);
    }

    #[test]
    fn smoke_artifacts_reserve_screenshot_hash_schema() {
        let artifacts = smoke_artifacts_json();

        assert_eq!(artifacts["screenshot_hashes"]["mode"], "schema_reserved");
        assert_eq!(artifacts["screenshot_hashes"]["hash_algorithm"], "sha256");
        assert!(
            artifacts["screenshot_hashes"]["entries"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(artifacts["gui_runner"]["implemented"], false);
    }

    #[test]
    fn smoke_ci_profile_prefers_winit_when_nested_wayland_exists() {
        let env_info = serde_json::json!({
            "wayland_display": "wayland-1",
            "xdg_session_type": "wayland",
        });
        let status = serde_json::json!({
            "backend_family": "wayland",
        });

        let profile = smoke_ci_profile_json(&env_info, Ok(&status));

        assert_eq!(profile["nested_wayland_available"], true);
        assert_eq!(profile["recommended_backend"], "wayland-winit");
        assert_eq!(profile["kms_required_for_full_coverage"], true);
    }

    #[test]
    fn smoke_manual_kms_checklist_covers_core_drm_paths() {
        let checklist = smoke_manual_kms_checklist_json();
        let ids = checklist
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("id").and_then(|value| value.as_str()))
            .collect::<HashSet<_>>();

        assert!(ids.contains("kms-output-transaction"));
        assert!(ids.contains("direct-scanout-game"));
        assert!(ids.contains("vrr-tearing"));
        assert!(ids.contains("hdr-color"));
        assert!(ids.contains("capture-dmabuf"));
        assert!(ids.contains("xwayland-fullscreen"));
    }

    #[test]
    fn invalid_msg_json_is_rejected_instead_of_becoming_null() {
        let error = parse_msg_args("{not-json").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn subscription_topics_drop_empty_and_duplicate_entries() {
        assert_eq!(
            parse_subscription_topics("window, ,window,tag").unwrap(),
            ["window", "tag"]
        );
        assert!(parse_subscription_topics(" , ").is_err());
    }

    #[test]
    fn ipc_failure_response_becomes_a_cli_error() {
        assert!(validate_ipc_response(r#"{"success":true}"#).is_ok());
        let error = validate_ipc_response(r#"{"success":false,"error":"unknown command: nope"}"#)
            .unwrap_err();
        assert!(error.to_string().contains("unknown command"));
    }

    #[test]
    fn daemon_start_failures_are_not_reported_as_success() {
        let response = daemon_command_response(
            "start",
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "binary missing",
            )),
        );
        assert_eq!(response, "start_error: binary missing");
        assert!(validate_daemon_response(&response).is_err());
        assert!(validate_daemon_response("start_done").is_ok());
    }

    #[test]
    fn response_lock_serializes_control_clients() {
        let pipe = std::env::temp_dir().join(format!("jwm-tool-lock-test-{}", std::process::id()));
        let lock_path = response_lock_path(&pipe);
        let flock_path = response_flock_path(&pipe);
        let _ = std::fs::remove_file(&lock_path);
        let _ = std::fs::remove_file(&flock_path);

        let first = acquire_response_lock(&pipe, std::time::Duration::from_millis(50)).unwrap();
        assert!(acquire_response_lock(&pipe, std::time::Duration::from_millis(20)).is_err());
        drop(first);
        let second = acquire_response_lock(&pipe, std::time::Duration::from_millis(50)).unwrap();
        drop(second);
        assert!(!lock_path.exists());
        assert!(flock_path.exists());
        std::fs::remove_file(flock_path).unwrap();
    }

    #[test]
    fn quit_response_survives_cleanup_until_the_client_reads_it() {
        let response = std::env::temp_dir().join(format!(
            "jwm-tool-final-response-test-{}",
            std::process::id()
        ));
        let temporary = response.with_extension("tmp");
        std::fs::write(&response, "quit_done\n").unwrap();
        std::fs::write(&temporary, "unfinished").unwrap();
        super::cleanup_response_files(&response, true);
        // Model a client whose next poll happens strictly after cleanup.
        let reply = std::fs::read_to_string(&response).unwrap();
        validate_daemon_response(reply.trim()).unwrap();
        assert!(!temporary.exists());
        super::cleanup_response_files(&response, false);
        assert!(!response.exists());
    }

    fn exited_manager() -> JwmManager {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 17"])
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        let mut manager = JwmManager::new(PathBuf::from("unused"), None);
        manager.jwm_pid = Some(pid);
        manager.jwm_child = Some(child);
        manager
    }

    #[test]
    fn x11_abnormal_exit_keeps_recovery_control_and_can_start_again() {
        for backend in ["xcb", "x11rb"] {
            let mut manager = exited_manager();
            manager.backend = Some(backend.into());
            assert!(!super::handle_unexpected_child_exit(
                &mut manager,
                false,
                |_| { panic!("a WM failure must not end the X11 login session") }
            ));
            assert_eq!(manager.last_exit, Some(super::ManagedChildExit::Code(17)));
            assert!(!manager.unexpected_exit);
            assert!(manager.jwm_child.is_none());
            // Further polls must neither exit nor repeatedly report the crash.
            assert!(!super::handle_unexpected_child_exit(
                &mut manager,
                false,
                |_| { panic!("idle recovery state must retain the daemon") }
            ));
            // Use the existing manager with a real replacement child; /bin/cat
            // exits cleanly on the daemon's null stdin, so no process leaks.
            manager.jwm_binary = PathBuf::from("/bin/cat");
            manager.start().unwrap();
            assert!(manager.wait_for_exit(std::time::Duration::from_secs(2)));
            assert!(super::handle_unexpected_child_exit(
                &mut manager,
                false,
                |_| {}
            ));
        }
    }

    #[test]
    fn x11_signal_or_unknown_status_is_not_logout_but_clean_exit_is() {
        for outcome in [
            super::ManagedChildExit::Code(0),
            super::ManagedChildExit::Code(1),
            super::ManagedChildExit::Signal {
                number: libc::SIGSEGV,
                core_dumped: false,
            },
            super::ManagedChildExit::UnavailableEchild,
        ] {
            let mut manager = JwmManager::new(PathBuf::from("unused"), Some("xcb".into()));
            manager.unexpected_exit = true;
            manager.last_exit = Some(outcome);
            let mut cleaned = false;
            let exited = super::handle_unexpected_child_exit(&mut manager, true, |preserve| {
                assert!(preserve);
                cleaned = true;
            });
            assert_eq!(exited, outcome == super::ManagedChildExit::Code(0));
            assert_eq!(cleaned, exited);
        }
    }

    #[test]
    fn non_x11_abnormal_exit_keeps_existing_session_policy() {
        for backend in [None, Some("wayland-udev"), Some("wayland-winit")] {
            let mut manager = exited_manager();
            manager.backend = backend.map(str::to_owned);
            let mut cleaned = false;
            assert!(super::handle_unexpected_child_exit(
                &mut manager,
                false,
                |_| {
                    cleaned = true;
                }
            ));
            assert!(cleaned);
        }
    }

    #[test]
    fn unexpected_exit_preserves_the_final_status_response() {
        let dir = TempLogDir::new("exit-status-response");
        let pipe = dir.0.join("control");
        mkfifo_safe(&pipe).unwrap();
        let response = super::response_path(&pipe);
        let temporary = response.with_extension("tmp");
        let mut manager = exited_manager();
        let status = manager.status_str();
        assert_eq!(status, "JWM未运行");
        assert!(manager.unexpected_exit);
        let published = super::write_response(&response, &status);
        assert!(published);
        fs::write(&temporary, "unfinished").unwrap();
        assert!(super::handle_unexpected_child_exit(
            &mut manager,
            published,
            |preserve| {
                fs::remove_file(&pipe).unwrap();
                super::cleanup_response_files(&response, preserve);
            }
        ));
        // The client may poll only after daemon cleanup has finished.
        let received = fs::read_to_string(&response).unwrap();
        assert_eq!(received, status);
        validate_daemon_response(&received).unwrap();
        assert!(!pipe.exists());
        assert!(!temporary.exists());
        assert!(manager.jwm_child.is_none());
    }

    #[test]
    fn unexpected_exit_without_a_new_reply_removes_stale_responses() {
        let dir = TempLogDir::new("exit-stale-response");
        let response = dir.0.join("response");
        let temporary = response.with_extension("tmp");
        for stale_response in [false, true] {
            let mut manager = exited_manager();
            if stale_response {
                fs::write(&response, "old response").unwrap();
            }
            fs::write(&temporary, "unfinished").unwrap();
            assert!(super::handle_unexpected_child_exit(
                &mut manager,
                false,
                |preserve| super::cleanup_response_files(&response, preserve)
            ));
            assert!(!response.exists());
            assert!(!temporary.exists());
        }
    }

    #[test]
    fn unexpected_exit_does_not_keep_an_old_reply_when_publication_fails() {
        let dir = TempLogDir::new("exit-failed-response");
        let response = dir.0.join("response");
        let temporary = response.with_extension("tmp");
        fs::write(&response, "old response").unwrap();
        fs::create_dir(&temporary).unwrap();
        let mut manager = exited_manager();
        let published = super::write_response(&response, &manager.status_str());
        assert!(!published);
        assert_eq!(fs::read_to_string(&response).unwrap(), "old response");
        assert!(super::handle_unexpected_child_exit(
            &mut manager,
            published,
            |preserve| super::cleanup_response_files(&response, preserve)
        ));
        assert!(!response.exists());
        assert!(temporary.is_dir());
    }

    #[test]
    fn an_unremovable_stale_response_sentinel_fails_without_spinning() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-tool-stale-lock-directory-{}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let pipe = directory.join("control");
        let sentinel = response_lock_path(&pipe);
        std::fs::create_dir(&sentinel).unwrap();
        std::fs::File::open(&sentinel)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        let started = std::time::Instant::now();
        let result = acquire_response_lock(&pipe, std::time::Duration::from_millis(50));
        let elapsed = started.elapsed();
        let preserved = sentinel.is_dir();
        std::fs::remove_dir_all(directory).unwrap();
        assert!(result.is_err());
        assert!(preserved, "cleanup must not remove a directory sentinel");
        assert!(elapsed < std::time::Duration::from_secs(1));
    }

    #[test]
    fn response_lock_waits_for_a_live_legacy_create_new_owner() {
        let pipe =
            std::env::temp_dir().join(format!("jwm-tool-legacy-lock-test-{}", std::process::id()));
        let lock_path = response_lock_path(&pipe);
        let flock_path = response_flock_path(&pipe);
        let _ = std::fs::remove_file(&lock_path);
        let _ = std::fs::remove_file(&flock_path);
        std::fs::write(&lock_path, format!("{}\n", std::process::id())).unwrap();

        let error = acquire_response_lock(&pipe, std::time::Duration::from_millis(20)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);

        std::fs::remove_file(lock_path).unwrap();
        if flock_path.exists() {
            std::fs::remove_file(flock_path).unwrap();
        }
    }

    #[test]
    fn daemon_runtime_lock_allows_only_one_owner() {
        let lock_path =
            std::env::temp_dir().join(format!("jwm-tool-daemon-lock-{}", std::process::id()));
        let _ = std::fs::remove_file(&lock_path);

        let first = acquire_daemon_lock_at(&lock_path).unwrap();
        let error = acquire_daemon_lock_at(&lock_path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        drop(first);
        drop(acquire_daemon_lock_at(&lock_path).unwrap());

        std::fs::remove_file(lock_path).unwrap();
    }

    #[test]
    fn daemon_pidfile_binds_pid_to_linux_process_start_time() {
        let stat = "123 (odd ) process) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 424242 20";
        assert_eq!(parse_linux_proc_stat_identity(stat), Some(('S', 424242)));
        assert!(parse_linux_proc_stat_identity("malformed").is_none());
        assert!(parse_daemon_pidfile("123").is_none());
        assert_eq!(
            parse_v1_daemon_pidfile("v1 123 424242\n"),
            Some((123, 424242))
        );
        assert_eq!(parse_legacy_daemon_pidfile("123\n"), Some(123));
        assert!(parse_legacy_daemon_pidfile("123 456").is_none());

        let identity = process_identity(std::process::id() as i32).expect("current identity");
        let encoded = format!(
            "v2 {} {} {}\n",
            identity.pid,
            identity.start_time,
            super::format_boot_id(identity.boot_id)
        );
        assert_eq!(parse_daemon_pidfile(&encoded), Some(identity));
        assert_eq!(
            parse_boot_id("00112233-4455-6677-8899-aabbccddeeff"),
            Some([
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff,
            ])
        );
        assert!(process_identity_matches(identity));
        assert!(!process_identity_matches(super::ProcessIdentity {
            start_time: identity.start_time + 1,
            ..identity
        }));
    }

    #[test]
    fn legacy_daemon_metadata_accepts_a_replaced_tool_binary_only_for_daemon_mode() {
        let old_executable = Path::new("/usr/local/bin/jwm-tool (deleted)");
        let current_executable = Path::new("/usr/local/bin/jwm-tool");
        assert!(legacy_daemon_metadata_matches(
            b"/usr/local/bin/jwm-tool\0daemon\0--backend\0xcb\0",
            old_executable,
            Some(current_executable),
        ));
        assert!(!legacy_daemon_metadata_matches(
            b"/usr/local/bin/jwm-tool\0status\0",
            old_executable,
            Some(current_executable),
        ));
        assert!(!legacy_daemon_metadata_matches(
            b"/usr/bin/sleep\0daemon\0",
            Path::new("/usr/bin/sleep"),
            Some(current_executable),
        ));
    }

    #[test]
    fn fifo_control_write_returns_promptly_without_a_reader() {
        let fifo =
            std::env::temp_dir().join(format!("jwm-tool-fifo-no-reader-{}", std::process::id()));
        let _ = std::fs::remove_file(&fifo);
        mkfifo_safe(&fifo).unwrap();

        let started = std::time::Instant::now();
        let error = write_fifo_nonblock(&fifo, b"status\n").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(nix::libc::ENXIO));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        std::fs::remove_file(fifo).unwrap();
    }

    #[test]
    fn a_broken_subscription_stream_is_an_error_and_a_clean_close_is_not() {
        let (reader_stream, writer) = UnixStream::pair().unwrap();
        write_pair(&writer, b"{\"event\":\"window/new\"}\n");
        drop(writer);
        let mut reader = IpcLineReader::new(reader_stream);
        let mut out = Vec::new();
        pump_subscription(&mut reader, &mut out, true).expect("close at a frame boundary");
        assert_eq!(out, b"{\"event\":\"window/new\"}\n");

        for broken in [
            &b"{\"event\":\"\xff\"}\n"[..],
            &b"{\"event\":\"window/n"[..],
        ] {
            let (reader_stream, writer) = UnixStream::pair().unwrap();
            write_pair(&writer, b"{\"event\":\"tag/view\"}\n");
            write_pair(&writer, broken);
            drop(writer);
            let mut reader = IpcLineReader::new(reader_stream);
            let mut out = Vec::new();
            let error = pump_subscription(&mut reader, &mut out, true)
                .expect_err("a corrupt or truncated event must not exit 0");
            assert!(matches!(
                error.kind(),
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof
            ));
            assert_eq!(
                out, b"{\"event\":\"tag/view\"}\n",
                "earlier events still print"
            );
        }
    }

    #[test]
    fn ipc_line_reader_preserves_frames_read_in_one_chunk() {
        let (reader_stream, writer) = UnixStream::pair().unwrap();
        write_pair(&writer, b"first\nsecond\n");
        let mut reader = IpcLineReader::new(reader_stream);

        assert_eq!(
            reader
                .read_line_until(Instant::now() + Duration::from_secs(1))
                .unwrap(),
            "first"
        );
        assert_eq!(
            reader
                .read_subscription_line(Duration::from_millis(50))
                .unwrap(),
            "second"
        );
    }

    #[test]
    fn ipc_line_reader_rejects_invalid_utf8_in_responses_and_events() {
        for subscription in [false, true] {
            let (reader_stream, writer) = UnixStream::pair().unwrap();
            write_pair(&writer, b"{\"data\":\"\xff\"}\n");
            let mut reader = IpcLineReader::new(reader_stream);
            let result = if subscription {
                reader.read_subscription_line(Duration::from_secs(1))
            } else {
                reader.read_line_until(Instant::now() + Duration::from_secs(1))
            };
            assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn ipc_line_reader_preserves_unicode_across_reads() {
        let (reader_stream, writer) = UnixStream::pair().unwrap();
        let expected = "{\"data\":\"窗口 🦀\"}";
        // Place a multi-byte character across the reader's chunk boundary.
        let prefix = " ".repeat(8191 - "{\"data\":\"".len());
        let payload = format!("{prefix}{expected}\n");
        write_pair(&writer, payload.as_bytes());
        let mut reader = IpcLineReader::new(reader_stream);
        assert_eq!(
            reader
                .read_line_until(Instant::now() + Duration::from_secs(1))
                .unwrap(),
            format!("{prefix}{expected}")
        );
    }

    #[test]
    fn ipc_line_reader_rejects_an_unbounded_frame() {
        let (reader_stream, writer) = UnixStream::pair().unwrap();
        let writer_thread = std::thread::spawn(move || {
            let payload = vec![b'x'; MAX_IPC_FRAME_BYTES + 1];
            write_pair(&writer, &payload);
        });
        let mut reader = IpcLineReader::new(reader_stream);

        let error = reader
            .read_line_until(Instant::now() + Duration::from_secs(2))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        drop(reader);
        writer_thread.join().unwrap();
    }

    #[test]
    fn ipc_line_reader_accepts_the_limit_between_other_frames() {
        let (reader_stream, writer) = UnixStream::pair().unwrap();
        let writer_thread = std::thread::spawn(move || {
            let mut frames = b"short\n".to_vec();
            frames.resize(frames.len() + MAX_IPC_FRAME_BYTES, b'x');
            frames.extend_from_slice(b"\ntail\n");
            write_pair(&writer, &frames);
        });
        let mut reader = IpcLineReader::new(reader_stream);
        let deadline = Instant::now() + Duration::from_secs(5);

        assert_eq!(reader.read_line_until(deadline).unwrap(), "short");
        let large = reader.read_line_until(deadline).unwrap();
        assert_eq!(large.len(), MAX_IPC_FRAME_BYTES);
        assert!(large.as_bytes().iter().all(|byte| *byte == b'x'));
        assert_eq!(reader.read_line_until(deadline).unwrap(), "tail");
        writer_thread.join().unwrap();
    }

    #[test]
    fn ipc_subscription_bounds_a_partial_frame_after_its_first_byte() {
        let (reader_stream, writer) = UnixStream::pair().unwrap();
        write_pair(&writer, b"{");
        let mut reader = IpcLineReader::new(reader_stream);

        let error = reader
            .read_subscription_line(Duration::from_millis(40))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        drop(writer);
    }

    #[test]
    fn ipc_query_times_out_when_no_response_bytes_arrive() {
        let (reader_stream, writer) = UnixStream::pair().unwrap();
        let mut reader = IpcLineReader::new(reader_stream);

        let error = reader
            .read_line_until(Instant::now() + Duration::from_millis(40))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        drop(writer);
    }

    #[test]
    fn ipc_line_reader_rejects_eof_before_newline() {
        let (reader_stream, writer) = UnixStream::pair().unwrap();
        write_pair(&writer, b"unterminated");
        drop(writer);
        let mut reader = IpcLineReader::new(reader_stream);

        let error = reader
            .read_line_until(Instant::now() + Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// JWM asks its daemon to quit on a normal exit only when
    /// `DAEMON_PID_ENV` names its direct parent. Without the marker on the
    /// launch command a daemon-managed session would never send that quit.
    #[test]
    fn the_managed_jwm_is_told_which_daemon_launched_it() {
        use std::ffi::OsStr;

        let manager = JwmManager::new(PathBuf::from("/nonexistent/jwm"), Some("xcb".into()));
        let command = manager.launch_command();
        assert_eq!(command.get_program(), OsStr::new("/nonexistent/jwm"));
        let daemon_pid = std::process::id().to_string();
        let envs: Vec<_> = command.get_envs().collect();
        assert!(
            envs.contains(&(
                OsStr::new(jwm::application::DAEMON_PID_ENV),
                Some(OsStr::new(&daemon_pid))
            )),
            "launch environment {envs:?} lacks the daemon marker"
        );
        assert!(
            envs.contains(&(OsStr::new("JWM_BACKEND"), Some(OsStr::new("xcb")))),
            "the backend choice still reaches the child: {envs:?}"
        );

        // A blank backend is still not forwarded, and the marker is.
        let command =
            JwmManager::new(PathBuf::from("/nonexistent/jwm"), Some("  ".into())).launch_command();
        let names: Vec<_> = command.get_envs().map(|(name, _)| name).collect();
        assert_eq!(names, [OsStr::new(jwm::application::DAEMON_PID_ENV)]);
    }

    #[test]
    fn debug_jwm_process_grep_argv_keeps_flag_and_pattern_separate() {
        // `ps_grep` runs grep without a shell: shell quoting would reach grep
        // verbatim and a flag glued to its pattern becomes an option cluster.
        let command = grep_command(DEBUG_JWM_PROCESS_GREP_ARGS);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["-E", "jwm([^_]|$)"]);
        for arg in DEBUG_JWM_PROCESS_GREP_ARGS {
            assert!(!arg.contains(['"', '\'']), "shell quoting in {arg:?}");
            if arg.starts_with('-') {
                assert!(
                    !arg.contains(char::is_whitespace),
                    "flag {arg:?} carries a second word"
                );
            }
        }
    }

    #[test]
    fn debug_jwm_process_check_lists_jwm_lines_through_real_grep() {
        use std::io::Write;
        use std::process::Stdio;

        const PS_AUX: &str = "\
USER PID %CPU %MEM VSZ RSS TTY STAT START TIME COMMAND
yj 1201 0.5 1.0 123456 7890 ? Ssl 10:00 0:05 /usr/local/bin/jwm
yj 1202 0.1 0.2 23456 1890 ? Sl 10:00 0:01 jwm --backend udev
yj 1203 0.0 0.1 12345 990 ? S 10:00 0:00 /usr/bin/xbar
yj 1204 0.0 0.0 5432 700 pts/0 S+ 10:01 0:00 tail -f /run/user/1000/jwm_daemon.log
";
        let mut child = match grep_command(DEBUG_JWM_PROCESS_GREP_ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            // Degrade honestly on a host without grep; the argv shape is still
            // pinned by the pure test above.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping: grep is not installed: {error}");
                return;
            }
            Err(error) => panic!("spawn grep: {error}"),
        };
        // Dropping the handle at the end of the statement closes grep's stdin.
        child
            .stdin
            .take()
            .unwrap()
            .write_all(PS_AUX.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();

        assert!(
            output.status.success(),
            "grep rejected the debug argv: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        // A bare `jwm` ends the line, so it only matches through `$`; the
        // `jwm_daemon.log` tail stays out through `[^_]`.
        assert_eq!(
            stdout.lines().collect::<Vec<_>>(),
            [
                "yj 1201 0.5 1.0 123456 7890 ? Ssl 10:00 0:05 /usr/local/bin/jwm",
                "yj 1202 0.1 0.2 23456 1890 ? Sl 10:00 0:01 jwm --backend udev",
            ]
        );
    }
}

fn send_ipc_query(name: &str) -> io::Result<serde_json::Value> {
    let sock_path = ipc_socket_path();
    if !sock_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("IPC socket not found at {}", sock_path.display()),
        ));
    }

    let mut stream = jwm::ipc_connection::connect(&sock_path, IPC_RESPONSE_TIMEOUT)?;

    let msg = serde_json::json!({ "query": name, "args": serde_json::Value::Null });
    let mut line = serde_json::to_string(&msg).unwrap();
    line.push('\n');
    jwm::ipc_connection::write_all_with_timeout(
        &mut stream,
        line.as_bytes(),
        IPC_RESPONSE_TIMEOUT,
    )?;

    let mut reader = IpcLineReader::new(stream);
    let resp = reader.read_line_until(Instant::now() + IPC_RESPONSE_TIMEOUT)?;
    serde_json::from_str::<serde_json::Value>(resp.trim())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{name}: {e}")))
}

fn successful_query_data(name: &str, response: serde_json::Value) -> io::Result<serde_json::Value> {
    if response.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        let error = response
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("IPC query failed");
        return Err(io::Error::other(format!("{name}: {error}")));
    }
    query_response_data(&response).cloned().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{name}: successful response did not contain structured data"),
        )
    })
}

fn query_response_data(response: &serde_json::Value) -> Option<&serde_json::Value> {
    if response.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }

    response
        .get("data")
        .filter(|data| data.is_object() || data.is_array())
}

fn aggregated_wayland_status_data(response: &serde_json::Value) -> Option<&serde_json::Value> {
    query_response_data(response).filter(|data| data.is_object())
}

fn input_timing_summary(metrics: &serde_json::Value) -> String {
    let Some(kind) = metrics["input_latency_measurement"].as_str() else {
        return "input_p95_ms=n/a".into();
    };
    let count = metrics["input_latency_samples"]
        .as_u64()
        .unwrap_or_default();
    match metrics["input_latency_p95_ms"]
        .as_f64()
        .filter(|v| *v >= 0.0 && count > 0)
    {
        Some(ms) => format!("input_p95_ms={ms:.2} input_kind={kind} samples={count}"),
        None => "input_p95_ms=n/a".into(),
    }
}

fn health_output_lines(status: &serde_json::Value) -> Vec<String> {
    let health = status["health"]["status"].as_str().unwrap_or("unknown");
    let backend = status["backend"].as_str().unwrap_or("unknown");
    let version = status["version"].as_str().unwrap_or("unknown");
    let uptime_ms = status["uptime_ms"].as_u64().unwrap_or(0);
    let windows = status["counts"]["windows"].as_u64().unwrap_or(0);
    let monitors = status["counts"]["monitors"].as_u64().unwrap_or(0);
    let workspaces = status["counts"]["workspaces"].as_u64().unwrap_or(0);
    let config = &status["config"];
    let config_path = config["path"].as_str().unwrap_or("unknown");
    let config_errors = config["diagnostics"]["error_count"].as_u64().unwrap_or(0);
    let config_warnings = config["diagnostics"]["warning_count"].as_u64().unwrap_or(0);

    let mut active_features = status["features"]
        .as_object()
        .map(|features| {
            features
                .iter()
                .filter(|(_, enabled)| enabled.as_bool() == Some(true))
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    active_features.sort_unstable();

    let mut lines = vec![
        "=== JWM Health ===".to_string(),
        format!("status: {health}"),
        format!("version: {version}"),
        format!("backend: {backend}"),
        format!("uptime_ms: {uptime_ms}"),
        format!("windows: {windows}  monitors: {monitors}  workspaces: {workspaces}"),
        format!("config: {config_path} (errors={config_errors}, warnings={config_warnings})"),
        format!(
            "active_features: {}",
            if active_features.is_empty() {
                "none".to_string()
            } else {
                active_features.join(",")
            }
        ),
    ];

    let metrics = &status["compositor_metrics"];
    if let Some(fps) = metrics["fps"].as_f64() {
        lines.push(format!(
            "compositor: fps={fps:.1} {}",
            input_timing_summary(metrics)
        ));
    }

    if let Some(bar) = status
        .get("show_bar")
        .and_then(serde_json::Value::as_object)
    {
        let preference = bar
            .get("show_bar")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let visible = bar
            .get("bar_visible")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let owns = bar
            .get("owns_output_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let fullscreen = bar
            .get("has_visible_fullscreen")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let tag = bar
            .get("tag")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let layout = bar
            .get("layout")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("-")
            .to_string();
        let prev_layout = bar
            .get("prev_layout")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("-")
            .to_string();
        let gap = bar
            .get("gap")
            .and_then(serde_json::Value::as_i64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let mfact = bar
            .get("mfact")
            .and_then(serde_json::Value::as_f64)
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "-".into());
        let nmaster = bar
            .get("nmaster")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let prev_tag = bar
            .get("prev_tag")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let selected = bar
            .get("selected_id")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let sel_tags = bar
            .get("sel_tags")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let previous_tags = bar
            .get("previous_tags")
            .and_then(serde_json::Value::as_u64)
            .map(|value| format!("0x{value:x}"))
            .unwrap_or_else(|| "-".into());
        let active_tags = bar
            .get("active_tags")
            .and_then(serde_json::Value::as_u64)
            .map(|value| format!("0x{value:x}"))
            .unwrap_or_else(|| "-".into());
        let windows = bar
            .get("window_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let on_view = bar
            .get("on_view_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let floating = bar
            .get("floating_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let minimized = bar
            .get("minimized_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let sticky = bar
            .get("sticky_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let urgent = bar
            .get("urgent_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let fullscreen_count = bar
            .get("fullscreen_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let pip = bar
            .get("pip_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let maximized = bar
            .get("maximized_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let above = bar
            .get("above_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let below = bar
            .get("below_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let scratchpad = bar
            .get("scratchpad_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let tabbed = bar
            .get("tabbed_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let dock = bar
            .get("dock_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let desktop = bar
            .get("desktop_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let never_focus = bar
            .get("never_focus_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let skip_taskbar = bar
            .get("skip_taskbar_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let skip_pager = bar
            .get("skip_pager_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let no_decorations = bar
            .get("no_decorations_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let drag_float = bar
            .get("drag_float_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let swallowed = bar
            .get("swallowed_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let demands_attention = bar
            .get("demands_attention_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let fixed = bar
            .get("fixed_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let strut = bar
            .get("strut_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let maximize_promoted = bar
            .get("maximize_promoted_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let status_bar = bar
            .get("status_bar_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let closed_placement = bar
            .get("closed_placement_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let monitor = bar
            .get("monitor")
            .and_then(serde_json::Value::as_i64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "show_bar: monitor={monitor} tag={tag} prev_tag={prev_tag} selected={selected} sel_tags={sel_tags} previous_tags={previous_tags} active_tags={active_tags} windows={windows} on_view={on_view} floating={floating} minimized={minimized} sticky={sticky} urgent={urgent} fullscreen_count={fullscreen_count} pip={pip} maximized={maximized} above={above} below={below} scratchpad={scratchpad} tabbed={tabbed} dock={dock} desktop={desktop} never_focus={never_focus} skip_taskbar={skip_taskbar} skip_pager={skip_pager} no_decorations={no_decorations} drag_float={drag_float} swallowed={swallowed} demands_attention={demands_attention} fixed={fixed} strut={strut} maximize_promoted={maximize_promoted} status_bar={status_bar} closed_placement={closed_placement} layout={layout} prev_layout={prev_layout} gap={gap} mfact={mfact} nmaster={nmaster} preference={preference} visible={visible} fullscreen={fullscreen} owns_output={owns}"
        ));
        if let Some(connector) = bar.get("connector").and_then(serde_json::Value::as_str) {
            if let Some(line) = lines.last_mut() {
                line.push_str(&format!(" connector={connector}"));
            }
        }
    }

    if let Some(cp) = status
        .get("closed_placement")
        .and_then(serde_json::Value::as_object)
    {
        let monitor = cp
            .get("monitor")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let count = cp
            .get("closed_placement_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let mut line = format!("closed_placement: monitor={monitor} count={count}");
        if let Some(connector) = cp.get("connector").and_then(serde_json::Value::as_str) {
            line.push_str(&format!(" connector={connector}"));
        }
        lines.push(line);
    }

    if let Some(prev) = status
        .get("prev_layout")
        .and_then(serde_json::Value::as_object)
    {
        let monitor = prev
            .get("monitor")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let prev_layout = prev
            .get("prev_layout")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("-");
        let mut line = format!("prev_layout: monitor={monitor} layout={prev_layout}");
        if let Some(connector) = prev.get("connector").and_then(serde_json::Value::as_str) {
            line.push_str(&format!(" connector={connector}"));
        }
        lines.push(line);
    }

    if let Some(cfact) = status.get("cfact").and_then(serde_json::Value::as_object) {
        let id = cfact
            .get("id")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let client_fact = cfact
            .get("client_fact")
            .and_then(serde_json::Value::as_f64)
            .map(|value| format!("{value}"))
            .unwrap_or_else(|| "-".into());
        let mut line = format!("cfact: id={id} client_fact={client_fact}");
        if let Some(connector) = cfact.get("connector").and_then(serde_json::Value::as_str) {
            line.push_str(&format!(" connector={connector}"));
        }
        lines.push(line);
    }

    if let Some(gaps) = status.get("gaps").and_then(serde_json::Value::as_object) {
        let monitor = gaps
            .get("monitor")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let gap = gaps
            .get("gap")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let mut line = format!("gaps: monitor={monitor} gap={gap}");
        if let Some(connector) = gaps.get("connector").and_then(serde_json::Value::as_str) {
            line.push_str(&format!(" connector={connector}"));
        }
        lines.push(line);
    }

    if let Some(mfact) = status.get("mfact").and_then(serde_json::Value::as_object) {
        let monitor = mfact
            .get("monitor")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let m_fact = mfact
            .get("m_fact")
            .and_then(serde_json::Value::as_f64)
            .map(|value| format!("{value}"))
            .unwrap_or_else(|| "-".into());
        let mut line = format!("mfact: monitor={monitor} m_fact={m_fact}");
        if let Some(connector) = mfact.get("connector").and_then(serde_json::Value::as_str) {
            line.push_str(&format!(" connector={connector}"));
        }
        lines.push(line);
    }

    if let Some(nmaster) = status.get("nmaster").and_then(serde_json::Value::as_object) {
        let monitor = nmaster
            .get("monitor")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let n_master = nmaster
            .get("n_master")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let mut line = format!("nmaster: monitor={monitor} n_master={n_master}");
        if let Some(connector) = nmaster.get("connector").and_then(serde_json::Value::as_str) {
            line.push_str(&format!(" connector={connector}"));
        }
        lines.push(line);
    }

    if let Some(layout) = status.get("layout").and_then(serde_json::Value::as_object) {
        let monitor = layout
            .get("monitor")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let symbol = layout
            .get("layout")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("-");
        lines.push(format!("layout: monitor={monitor} layout={symbol}"));
    }

    if let Some(tabs) = status.get("tabs").and_then(serde_json::Value::as_object) {
        let monitor = tabs
            .get("monitor")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let reserved = tabs
            .get("reserved")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let window_count = tabs
            .get("window_count")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let selected_id = tabs
            .get("selected_id")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "tabs: monitor={monitor} reserved={reserved} windows={window_count} selected={selected_id}"
        ));
    }

    if let Some(selected) = status
        .get("selected")
        .and_then(serde_json::Value::as_object)
    {
        let id = selected
            .get("id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("selected: id={id}"));
    }

    if let Some(struts) = status.get("struts").and_then(serde_json::Value::as_object) {
        let monitor_count = struts
            .get("monitor_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("struts: monitors={monitor_count}"));
    }

    if let Some(scratchpads) = status
        .get("scratchpads")
        .and_then(serde_json::Value::as_object)
    {
        let count = scratchpads
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("scratchpads: count={count}"));
    }

    if let Some(focused) = status.get("focused").and_then(serde_json::Value::as_object) {
        let id = focused
            .get("id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("focused: id={id}"));
    }

    if let Some(monitors) = status
        .get("monitors")
        .and_then(serde_json::Value::as_object)
    {
        let count = monitors
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused = monitors
            .get("focused")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("monitors: count={count} focused={focused}"));
    }

    if let Some(workspaces) = status
        .get("workspaces")
        .and_then(serde_json::Value::as_object)
    {
        let count = workspaces
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused_count = workspaces
            .get("focused_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("workspaces: count={count} focused={focused_count}"));
    }

    if let Some(windows) = status.get("windows").and_then(serde_json::Value::as_object) {
        let count = windows
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused_id = windows
            .get("focused_id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("windows: count={count} focused={focused_id}"));
    }

    if let Some(tree) = status.get("tree").and_then(serde_json::Value::as_object) {
        let monitor_count = tree
            .get("monitor_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let window_count = tree
            .get("window_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "tree: monitors={monitor_count} windows={window_count}"
        ));
    }

    if let Some(effects) = status.get("effects").and_then(serde_json::Value::as_object) {
        let flag = |name: &str| {
            effects
                .get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        lines.push(format!(
            "effects: overview={} expose={} magnifier={} peek={} annotation={} layout_picker={} debug_hud={}",
            flag("overview"),
            flag("expose"),
            flag("magnifier"),
            flag("peek"),
            flag("annotation"),
            flag("layout_picker"),
            flag("debug_hud")
        ));
    }

    if let Some(mic) = status.get("mic").and_then(serde_json::Value::as_object) {
        let muted = mic
            .get("muted")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("mic: muted={muted}"));
    }

    if let Some(bench) = status.get("bench").and_then(serde_json::Value::as_object) {
        let ready = bench
            .get("ready")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("bench: ready={ready}"));
    }

    if let Some(floating) = status
        .get("floating")
        .and_then(serde_json::Value::as_object)
    {
        let count = floating
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused_id = floating
            .get("focused_id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("floating: count={count} focused={focused_id}"));
    }

    if let Some(minimized) = status
        .get("minimized")
        .and_then(serde_json::Value::as_object)
    {
        let count = minimized
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused_id = minimized
            .get("focused_id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("minimized: count={count} focused={focused_id}"));
    }

    if let Some(sticky) = status.get("sticky").and_then(serde_json::Value::as_object) {
        let count = sticky
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused_id = sticky
            .get("focused_id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("sticky: count={count} focused={focused_id}"));
    }

    if let Some(urgent) = status.get("urgent").and_then(serde_json::Value::as_object) {
        let count = urgent
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused_id = urgent
            .get("focused_id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("urgent: count={count} focused={focused_id}"));
    }

    if let Some(fullscreen) = status
        .get("fullscreen")
        .and_then(serde_json::Value::as_object)
    {
        let count = fullscreen
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused_id = fullscreen
            .get("focused_id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("fullscreen: count={count} focused={focused_id}"));
    }

    if let Some(pip) = status.get("pip").and_then(serde_json::Value::as_object) {
        let count = pip
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let focused_id = pip
            .get("focused_id")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_u64().or_else(|| v.as_i64().map(|n| n as u64))
                }
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("pip: count={count} focused={focused_id}"));
    }

    if let Some(notifications) = status
        .get("notifications")
        .and_then(serde_json::Value::as_object)
    {
        let count = notifications
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let center_open = notifications
            .get("center_open")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let do_not_disturb = notifications
            .get("do_not_disturb")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "notifications: count={count} center_open={center_open} dnd={do_not_disturb}"
        ));
    }

    if let Some(blur) = status.get("blur").and_then(serde_json::Value::as_object) {
        let config_enabled = blur
            .get("config_enabled")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let current_strength = blur
            .get("current_strength")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    v.as_f64().or_else(|| v.as_u64().map(|n| n as f64))
                }
            })
            .map(|value| format!("{value}"))
            .unwrap_or_else(|| "-".into());
        let temporal_enabled = blur
            .get("temporal_enabled")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let status_bar_frosted = blur
            .get("status_bar_frosted")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "blur: enabled={config_enabled} strength={current_strength} temporal={temporal_enabled} frosted={status_bar_frosted}"
        ));
    }

    if let Some(hdr) = status.get("hdr").and_then(serde_json::Value::as_object) {
        let config_enabled = hdr
            .get("config_enabled")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let config_peak_nits = hdr
            .get("config_peak_nits")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let outputs_total = hdr
            .get("outputs_total")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let outputs_capable = hdr
            .get("outputs_capable")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "hdr: enabled={config_enabled} peak_nits={config_peak_nits} outputs={outputs_total} capable={outputs_capable}"
        ));
    }

    if let Some(dnd) = status.get("dnd").and_then(serde_json::Value::as_object) {
        let enabled = dnd
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("dnd: enabled={enabled}"));
    }

    if let Some(system_ui) = status
        .get("system_ui")
        .and_then(serde_json::Value::as_object)
    {
        let active = system_ui
            .get("active")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let kind = system_ui
            .get("kind")
            .and_then(|v| if v.is_null() { None } else { v.as_str() })
            .unwrap_or("-");
        lines.push(format!("system_ui: active={active} kind={kind}"));
    }

    if let Some(idle) = status.get("idle").and_then(serde_json::Value::as_object) {
        let flag = |name: &str| {
            idle.get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        let idle_for = idle
            .get("idle_for")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "idle: inhibited={} caffeine={} dimmed={} screen_off={} locked={} idle_for={}",
            flag("inhibited"),
            flag("caffeine"),
            flag("dimmed"),
            flag("screen_off"),
            flag("locked"),
            idle_for
        ));
    }

    if let Some(clipboard) = status
        .get("clipboard")
        .and_then(serde_json::Value::as_object)
    {
        let enabled = clipboard
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let count = clipboard
            .get("count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let capacity = clipboard
            .get("capacity")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "clipboard: enabled={enabled} count={count} capacity={capacity}"
        ));
    }

    if let Some(session_lock) = status
        .get("session_lock")
        .and_then(serde_json::Value::as_object)
    {
        let locked = session_lock
            .get("locked")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let lock_surface_count = session_lock
            .get("lock_surface_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "session_lock: locked={locked} surfaces={lock_surface_count}"
        ));
    }

    if let Some(tearing) = status.get("tearing").and_then(serde_json::Value::as_object) {
        let active_surfaces = tearing
            .get("active_surface_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let tearing_outputs = tearing
            .get("tearing_outputs")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let outputs = tearing
            .get("outputs")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "tearing: active_surfaces={active_surfaces} tearing_outputs={tearing_outputs} outputs={outputs}"
        ));
    }

    if let Some(xwayland) = status
        .get("xwayland")
        .and_then(serde_json::Value::as_object)
    {
        let flag = |name: &str| {
            xwayland
                .get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        let display = xwayland
            .get("display")
            .and_then(|v| if v.is_null() { None } else { v.as_str() })
            .unwrap_or("-");
        let mapped = xwayland
            .get("mapped_window_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let pending = xwayland
            .get("pending_association_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "xwayland: available={} wm_ready={} display={display} mapped={mapped} pending={pending}",
            flag("available"),
            flag("wm_ready")
        ));
    }

    if let Some(scrolling) = status
        .get("scrolling")
        .and_then(serde_json::Value::as_object)
    {
        let active_monitors = scrolling
            .get("active_monitor_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let monitors = scrolling
            .get("monitors")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "scrolling: active_monitors={active_monitors} monitors={monitors}"
        ));
    }

    if let Some(color_management) = status
        .get("color_management")
        .and_then(serde_json::Value::as_object)
    {
        let surfaces = color_management
            .get("surface_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let hdr_surfaces = color_management
            .get("hdr_surface_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "color_management: surfaces={surfaces} hdr_surfaces={hdr_surfaces}"
        ));
    }

    if let Some(night_light) = status
        .get("night_light")
        .and_then(serde_json::Value::as_object)
    {
        let active = night_light
            .get("active")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let override_v = night_light
            .get("override")
            .and_then(|v| if v.is_null() { None } else { v.as_str() })
            .unwrap_or("-");
        let temp = night_light
            .get("temp")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "night_light: active={active} override={override_v} temp={temp}"
        ));
    }

    if let Some(magnifier) = status
        .get("magnifier")
        .and_then(serde_json::Value::as_object)
    {
        let enabled = magnifier
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let zoom = magnifier
            .get("zoom")
            .and_then(|v| v.as_f64())
            .map(|value| format!("{value}"))
            .unwrap_or_else(|| "-".into());
        let radius = magnifier
            .get("radius")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "magnifier: enabled={enabled} zoom={zoom} radius={radius}"
        ));
    }

    if let Some(peek) = status.get("peek").and_then(serde_json::Value::as_object) {
        let flag = |name: &str| {
            peek.get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        lines.push(format!(
            "peek: active={} compositor={}",
            flag("active"),
            flag("compositor_active")
        ));
    }

    if let Some(expose) = status.get("expose").and_then(serde_json::Value::as_object) {
        let active = expose
            .get("active")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("expose: active={active}"));
    }

    if let Some(gesture) = status.get("gesture").and_then(serde_json::Value::as_object) {
        let binding_count = gesture
            .get("binding_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let scrolling_binding_count = gesture
            .get("scrolling_binding_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "gesture: bindings={binding_count} scrolling={scrolling_binding_count}"
        ));
    }

    if let Some(wayland) = status.get("wayland").and_then(serde_json::Value::as_object) {
        let backend_family = wayland
            .get("backend_family")
            .and_then(|v| if v.is_null() { None } else { v.as_str() })
            .unwrap_or("-");
        let outputs = wayland
            .get("outputs")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "wayland: family={backend_family} outputs={outputs}"
        ));
    }

    if let Some(recording) = status
        .get("recording")
        .and_then(serde_json::Value::as_object)
    {
        let flag = |name: &str| {
            recording
                .get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        let elapsed_secs = recording
            .get("elapsed_secs")
            .and_then(|v| v.as_f64())
            .map(|value| format!("{value}"))
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "recording: active={} selecting={} elapsed={elapsed_secs}",
            flag("active"),
            flag("selecting_region")
        ));
    }

    if let Some(audio_recording) = status
        .get("audio_recording")
        .and_then(serde_json::Value::as_object)
    {
        let flag = |name: &str| {
            audio_recording
                .get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        let elapsed_ms = audio_recording
            .get("elapsed_ms")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "audio_recording: active={} finalizing={} elapsed_ms={elapsed_ms}",
            flag("active"),
            flag("finalizing")
        ));
    }

    if let Some(capture) = status.get("capture").and_then(serde_json::Value::as_object) {
        let flag = |name: &str| {
            capture
                .get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        lines.push(format!(
            "capture: screencopy={} image_copy={} dmabuf={}",
            flag("screencopy_enabled"),
            flag("image_copy_capture_enabled"),
            flag("dmabuf_advertised")
        ));
    }

    if let Some(waterlily) = status
        .get("waterlily")
        .and_then(serde_json::Value::as_object)
    {
        let flag = |name: &str| {
            waterlily
                .get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        lines.push(format!(
            "waterlily: enabled={} active={} worker={}",
            flag("enabled"),
            flag("active"),
            flag("worker_connected")
        ));
    }

    if let Some(audio) = status.get("audio").and_then(serde_json::Value::as_object) {
        let output_count = audio
            .get("output_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let input_count = audio
            .get("input_count")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let pending = audio
            .get("pending")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "audio: outputs={output_count} inputs={input_count} pending={pending}"
        ));
    }

    if let Some(wallpaper) = status
        .get("wallpaper")
        .and_then(serde_json::Value::as_object)
    {
        let flag = |name: &str| {
            wallpaper
                .get(name)
                .and_then(serde_json::Value::as_bool)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".into())
        };
        if wallpaper.contains_key("colors_enabled") {
            let rotation = wallpaper
                .get("rotation")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            lines.push(format!(
                "wallpaper: images={} colors={} rotation={} pending={}",
                flag("image_enabled"),
                flag("colors_enabled"),
                rotation,
                flag("pending")
            ));
        } else {
            lines.push(format!(
                "wallpaper: enabled={} pending={}",
                flag("enabled"),
                flag("pending")
            ));
        }
    }

    if let Some(bluetooth) = status
        .get("bluetooth")
        .and_then(serde_json::Value::as_object)
    {
        let active = bluetooth
            .get("active")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("bluetooth: active={active}"));
    }

    if let Some(resources) = status
        .get("resources")
        .and_then(serde_json::Value::as_object)
    {
        let cpu_present = resources
            .get("cpu_present")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let cpu_percent = resources
            .get("cpu_percent")
            .and_then(|v| v.as_f64())
            .map(|value| format!("{value}"))
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "resources: cpu_present={cpu_present} cpu_percent={cpu_percent}"
        ));
    }

    if let Some(connectivity) = status
        .get("connectivity")
        .and_then(serde_json::Value::as_object)
    {
        let wifi = connectivity
            .get("network")
            .and_then(|v| v.as_object())
            .and_then(|n| n.get("wifi_enabled").or_else(|| n.get("present")))
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let bt_powered = connectivity
            .get("bluetooth")
            .and_then(|v| v.as_object())
            .and_then(|b| b.get("powered"))
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("connectivity: wifi={wifi} bt_powered={bt_powered}"));
    }

    if let Some(power) = status.get("power").and_then(serde_json::Value::as_object) {
        let battery = power.get("battery").and_then(|v| v.as_object());
        let battery_present = battery
            .and_then(|b| b.get("present"))
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let percent = battery
            .and_then(|b| b.get("percent"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_i64().map(|n| n as u64))
                    .or_else(|| v.as_f64().map(|n| n as u64))
            })
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "power: battery_present={battery_present} percent={percent}"
        ));
    }

    if let Some(media) = status.get("media").and_then(serde_json::Value::as_object) {
        let active = media
            .get("active")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("media: active={active}"));
    }

    if let Some(version_info) = status
        .get("version_info")
        .and_then(serde_json::Value::as_object)
    {
        let version = version_info
            .get("version")
            .and_then(|v| if v.is_null() { None } else { v.as_str() })
            .unwrap_or("-");
        let backend = version_info
            .get("backend")
            .and_then(|v| if v.is_null() { None } else { v.as_str() })
            .unwrap_or("-");
        lines.push(format!("version_info: version={version} backend={backend}"));
    }

    if let Some(metrics) = status.get("metrics").and_then(serde_json::Value::as_object) {
        let available = metrics
            .get("available")
            .and_then(serde_json::Value::as_bool)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!("metrics: available={available}"));
    }

    if let Some(ipc_caps) = status
        .get("capabilities")
        .and_then(serde_json::Value::as_object)
    {
        let schema_version = ipc_caps
            .get("schema_version")
            .and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n as u64)))
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into());
        let queries = ipc_caps
            .get("queries")
            .and_then(|v| v.as_array())
            .map(|a| a.len().to_string())
            .unwrap_or_else(|| "-".into());
        let commands = ipc_caps
            .get("commands")
            .and_then(|v| v.as_array())
            .map(|a| a.len().to_string())
            .unwrap_or_else(|| "-".into());
        lines.push(format!(
            "ipc_caps: schema={schema_version} queries={queries} commands={commands}"
        ));
    }

    if let Some(reasons) = status["health"]["reasons"].as_array() {
        lines.extend(
            reasons
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(|reason| format!("reason: {reason}")),
        );
    }
    lines
}

fn capabilities_output_lines(capabilities: &serde_json::Value) -> Vec<String> {
    let names = |field: &str| {
        capabilities[field]
            .as_array()
            .map(|values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default()
    };
    vec![
        format!(
            "JWM IPC capabilities (schema {})",
            capabilities["schema_version"].as_u64().unwrap_or(0)
        ),
        format!("commands: {}", names("commands")),
        format!("queries: {}", names("queries")),
        format!("subscription_topics: {}", names("subscription_topics")),
        "aliases: bar->monitor/bar, workspace->tag".to_string(),
        "query aliases: get_bar,get_bar_visible,get_owns_output,get_vf,get_visible_fullscreen -> get_show_bar".to_string(),
        "query aliases: get_cp -> get_closed_placement".to_string(),
        "query aliases: get_pl -> get_prev_layout".to_string(),
        "query aliases: get_cf -> get_cfact".to_string(),
        "query aliases: get_gap -> get_gaps".to_string(),
        "query aliases: get_mf -> get_mfact".to_string(),
        "query aliases: get_nm -> get_nmaster".to_string(),
        "query aliases: get_lt -> get_layout".to_string(),
        "query aliases: get_tab,get_tabs -> get_tab_bar".to_string(),
        "query aliases: get_sel -> get_selected".to_string(),
        "query aliases: get_strut -> get_struts".to_string(),
        "query aliases: get_pads,get_scratch -> get_scratchpads".to_string(),
        "query aliases: get_fw -> get_focused_window".to_string(),
        "query aliases: get_mons,get_outputs -> get_monitors".to_string(),
        "query aliases: get_ws,get_tags,get_desktops -> get_workspaces".to_string(),
        "query aliases: get_wins,get_clients,get_cli -> get_windows".to_string(),
        "query aliases: get_fx,get_effects -> get_effect_status".to_string(),
        "query aliases: get_mic,get_mute -> get_mic_mute".to_string(),
        "query aliases: get_bench,get_bm -> benchmark_report".to_string(),
        "query aliases: get_ui -> get_system_ui".to_string(),
        "query aliases: get_lock,get_sess -> get_session_lock".to_string(),
        "query aliases: get_tearing,get_th -> get_tearing_hints".to_string(),
        "query aliases: get_xwayland,get_xw -> get_xwayland_status".to_string(),
        "query aliases: get_scrolling,get_scroll -> get_scrolling_status".to_string(),
        "query aliases: get_cm -> get_color_management_status".to_string(),
        "query aliases: get_nl -> get_night_light".to_string(),
        "query aliases: get_mag -> get_magnifier".to_string(),
        "query aliases: get_pk -> get_peek".to_string(),
        "query aliases: get_gest -> get_gesture".to_string(),
        "query aliases: get_wl -> get_wayland".to_string(),
        "query aliases: get_rec -> get_recording".to_string(),
        "query aliases: get_arec -> get_audio_recording".to_string(),
        "query aliases: get_cap -> get_capture".to_string(),
        "query aliases: get_wly -> get_waterlily".to_string(),
        "query aliases: get_devices -> get_audio".to_string(),
        "query aliases: get_wall -> get_wallpaper".to_string(),
        "query aliases: get_bt -> get_bluetooth".to_string(),
        "query aliases: get_res -> get_resources".to_string(),
        "query aliases: get_network -> get_connectivity".to_string(),
        "query aliases: get_clip -> get_clipboard".to_string(),
        "query aliases: get_idl -> get_idle".to_string(),
        "query aliases: get_notif -> get_notifications".to_string(),
        "query aliases: get_dnd -> get_do_not_disturb".to_string(),
        "query aliases: get_pair -> get_bluetooth".to_string(),
        "query aliases: get_conn -> get_connectivity".to_string(),
        "query aliases: get_power -> get_power_status".to_string(),
        "query aliases: get_media -> get_media_status".to_string(),
        "query aliases: get_ver -> get_version".to_string(),
        "query aliases: get_perf -> get_metrics".to_string(),
        "query aliases: get_caps -> get_capabilities".to_string(),
        "query aliases: get_cfg -> get_config_status".to_string(),
        "query aliases: get_conf -> get_config".to_string(),
        "query aliases: get_st -> get_status".to_string(),
        "query aliases: get_tr -> get_tree".to_string(),
        "query aliases: get_win -> get_window".to_string(),
    ]
}

fn run_health(json_output: bool) -> io::Result<()> {
    let response = send_ipc_query("get_status")?;
    let status = successful_query_data("get_status", response)?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&status).unwrap());
    } else {
        for line in health_output_lines(&status) {
            println!("{line}");
        }
    }
    Ok(())
}

fn run_capabilities(json_output: bool) -> io::Result<()> {
    let response = send_ipc_query("get_capabilities")?;
    let capabilities = successful_query_data("get_capabilities", response)?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&capabilities).unwrap());
    } else {
        for line in capabilities_output_lines(&capabilities) {
            println!("{line}");
        }
    }
    Ok(())
}

/// One line per output for the tearing/VRR verdicts, plus the demand count.
///
/// The count alone was the whole report before the compositor had a
/// presentation policy, and it said nothing about *why* a client asking to
/// tear was not tearing. Each output now carries its own named blocker.
fn print_tearing_hints(tearing: &serde_json::Value) {
    let count = tearing
        .get("active_surface_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    println!("tearing_hints: active_surface_count={}", count);
    let Some(outputs) = tearing.get("outputs").and_then(|v| v.as_array()) else {
        return;
    };
    for output in outputs {
        println!(
            "  {}: asked={} tearing={} vrr={} blocker={}",
            output
                .get("output")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
            output
                .get("client_asked_to_tear")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            output
                .get("tearing")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            output.get("vrr").and_then(|v| v.as_bool()).unwrap_or(false),
            output
                .get("blocker")
                .and_then(|v| v.as_str())
                .unwrap_or("none"),
        );
    }
}

fn response_data<'a>(
    responses: &'a serde_json::Value,
    name: &str,
) -> Option<&'a serde_json::Value> {
    responses.get(name).and_then(query_response_data)
}

fn response_array_len(responses: &serde_json::Value, name: &str) -> usize {
    response_data(responses, name)
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaylandStatusCompleteness {
    Complete,
    Degraded,
    Unavailable,
}

impl WaylandStatusCompleteness {
    fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Degraded => "degraded",
            Self::Unavailable => "unavailable",
        }
    }

    fn exit_code(self) -> i32 {
        match self {
            Self::Complete | Self::Degraded => 0,
            Self::Unavailable => 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WaylandStatusCoverage {
    completeness: WaylandStatusCompleteness,
    successful_queries: usize,
    total_queries: usize,
    failed_query_names: Vec<String>,
}

impl WaylandStatusCoverage {
    fn from_responses(responses: &serde_json::Map<String, serde_json::Value>) -> Self {
        let successful_queries = responses
            .values()
            .filter(|response| query_response_data(response).is_some())
            .count();
        let failed_query_names = responses
            .iter()
            .filter(|(_, response)| query_response_data(response).is_none())
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        let total_queries = responses.len();
        let completeness = if successful_queries == 0 {
            WaylandStatusCompleteness::Unavailable
        } else if failed_query_names.is_empty() {
            WaylandStatusCompleteness::Complete
        } else {
            WaylandStatusCompleteness::Degraded
        };

        Self {
            completeness,
            successful_queries,
            total_queries,
            failed_query_names,
        }
    }

    fn summary_json(&self) -> serde_json::Value {
        serde_json::json!({
            "status": self.completeness.as_str(),
            "successful_queries": self.successful_queries,
            "failed_queries": self.failed_query_names.len(),
            "total_queries": self.total_queries,
            "failed_query_names": self.failed_query_names,
        })
    }

    fn legacy_fallback_json(&self, fallback_reason: &str) -> serde_json::Value {
        let mut summary = self.summary_json();
        let object = summary
            .as_object_mut()
            .expect("coverage summaries are JSON objects");
        object.insert("mode".into(), serde_json::json!("legacy_fallback"));
        object.insert(
            "fallback_reason".into(),
            serde_json::Value::String(fallback_reason.to_owned()),
        );
        summary
    }
}

fn format_scanout_output(output: &serde_json::Value) -> Option<String> {
    let active = match output.get("active")?.as_bool() {
        None => "unknown",
        Some(false) => "false",
        Some(true) => "true",
    };
    let fallback = output
        .get("fallback_reason")
        .and_then(|v| v.as_str())
        .map_or_else(String::new, |reason| format!(" fallback={reason:?}"));
    Some(format!(
        "scanout: output={} eligible={} active={active} window={} sessions={} bypass_ms={} reason={:?}{fallback}",
        output.get("output_name")?.as_str()?,
        output.get("eligible")?.as_bool()?,
        output
            .get("current_window")
            .and_then(|v| v.as_u64())
            .map_or_else(|| "-".into(), |w| w.to_string()),
        output.get("scanout_count")?.as_u64()?,
        output.get("bypass_time_ms")?.as_u64()?,
        output.get("reason")?.as_str()?,
    ))
}

fn format_flip_timing(output: &serde_json::Value) -> Option<String> {
    let flips = output.get("flips")?.as_object()?;
    let name = output.get("output_name")?.as_str()?;
    let count = |key| {
        flips
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .map_or_else(|| "-".to_owned(), |n| n.to_string())
    };
    let latency = |mode: &str| {
        let stats = flips.get(mode)?.as_object()?;
        Some(format!(
            "{} samples {}/{}/{}",
            stats.get("samples")?.as_u64()?,
            stats.get("p50_us")?.as_u64()?,
            stats.get("p95_us")?.as_u64()?,
            stats.get("p99_us")?.as_u64()?
        ))
    };
    let mut redraw = match (
        output.get("redraw_deferred").and_then(|v| v.as_bool()),
        output.get("coalesced_redraws").and_then(|v| v.as_u64()),
        output.get("resumed_redraws").and_then(|v| v.as_u64()),
    ) {
        (Some(deferred), Some(coalesced), Some(resumed)) => {
            format!(" deferred={deferred} coalesced={coalesced} resumed={resumed}")
        }
        _ => String::new(),
    };
    if let Some(reuses) = output.get("cursor_reuses").and_then(|v| v.as_u64()) {
        redraw.push_str(&format!(" cursor_reuses={reuses}"));
    }
    if let Some(frames) = output.get("direct_repaints").and_then(|v| v.as_u64()) {
        redraw.push_str(&format!(" direct_repaints={frames}"));
    }
    Some(format!(
        "flips: output={name} measured={}/{} cancelled={} unmeasured={} blocking_repaints={} watchdog_repolls={} stale={} failures={} async_accepted={} fallback={} timeout={} errno={} async_completed={} direct_completed={} modesets={} queue_to_event_us(p50/p95/p99) sync=[{}] async=[{}]{redraw}",
        count("completed"),
        count("queued"),
        count("cancelled"),
        count("unmeasured"),
        count("blocking_repaints"),
        count("watchdog_repolls"),
        count("stale_events"),
        count("queue_failures"),
        count("async_accepted"),
        count("async_fallbacks"),
        count("async_timeouts"),
        count("last_async_errno"),
        count("async_completed"),
        count("direct_completed"),
        count("modesets"),
        latency("synchronous").as_deref().unwrap_or("n/a"),
        latency("asynchronous").as_deref().unwrap_or("n/a"),
    ))
}

fn print_unified_wayland_status(status: &serde_json::Value) {
    let version = status
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let backend = status
        .get("backend_family")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let output_count = status
        .get("outputs")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let workspace_count = status
        .get("workspaces")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let window_count = status
        .get("windows")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    println!("=== JWM Wayland Status ===");
    println!("version: {}", version);
    println!("backend: {}", backend);
    println!("socket: {}", ipc_socket_path().display());
    println!("monitors: {}", output_count);
    println!("workspaces: {}", workspace_count);
    println!("windows: {}", window_count);

    if let Some(config) = status.get("config").filter(|v| !v.is_null()) {
        let path = config
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let exists = config
            .get("exists")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let reload = config.get("reload").unwrap_or(&serde_json::Value::Null);
        let attempts = reload
            .get("attempt_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let last_success = reload
            .get("last_success")
            .and_then(|v| v.as_bool())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into());
        let last_error = reload
            .get("last_error")
            .and_then(|v| v.as_str())
            .unwrap_or("none");
        println!(
            "config: path={} exists={} reload_attempts={} last_success={} last_error=\"{}\"",
            path, exists, attempts, last_success, last_error
        );
    }

    if let Some(first_output) = status
        .get("outputs")
        .and_then(|v| v.as_array())
        .and_then(|outputs| outputs.first())
    {
        let name = first_output
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let stable_key = first_output
            .get("identity")
            .and_then(|v| v.get("stable_key"))
            .and_then(|v| v.as_str())
            .unwrap_or(name);
        let monitor_name = first_output
            .get("identity")
            .and_then(|v| v.get("monitor_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        println!(
            "first_output: name={} monitor_name={} stable_key={}",
            name, monitor_name, stable_key
        );
    }

    if let Some(metrics) = status.get("metrics").filter(|v| !v.is_null()) {
        let fps = metrics.get("fps").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let direct_scanout = metrics
            .get("direct_scanout_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        println!(
            "metrics: fps={fps:.1} {} direct_scanout={direct_scanout}",
            input_timing_summary(metrics)
        );
    }

    if let Some(scanout) = status.get("direct_scanout").filter(|v| !v.is_null()) {
        let active = scanout
            .get("active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let reason = scanout
            .get("compositor_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let first_kms = scanout
            .get("kms_outputs")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|v| {
                Some(format!(
                    "{}: {}",
                    v.get("output_name")?.as_str()?,
                    v.get("reason")?.as_str()?
                ))
            });
        match first_kms {
            Some(kms) => println!(
                "direct_scanout: active={} compositor_reason=\"{}\" kms=\"{}\"",
                active, reason, kms
            ),
            None => println!(
                "direct_scanout: active={} compositor_reason=\"{}\"",
                active, reason
            ),
        }
        if let Some(outputs) = scanout.get("kms_outputs").and_then(|v| v.as_array()) {
            for line in outputs.iter().filter_map(format_scanout_output) {
                println!("{line}");
            }
        }
    }

    if let Some(decisions) = status.get("render_decisions").filter(|v| !v.is_null()) {
        let scanout = decisions
            .get("direct_scanout")
            .unwrap_or(&serde_json::Value::Null);
        let blur = decisions.get("blur").unwrap_or(&serde_json::Value::Null);
        let hdr = decisions.get("hdr").unwrap_or(&serde_json::Value::Null);
        let tearing = decisions.get("tearing").unwrap_or(&serde_json::Value::Null);
        let vrr = decisions.get("vrr").unwrap_or(&serde_json::Value::Null);
        let color = decisions
            .get("color_pipeline")
            .unwrap_or(&serde_json::Value::Null);
        // render_decisions schema v2 split what a client asked for from what
        // the compositor did: `tearing.active` is now the outcome and
        // `tearing.client_demand` the request. Printing only the outcome
        // would hide a client waiting on a refusal, so both are shown.
        println!(
            "render_decisions: scanout={}({}) blur={}({}) hdr={}({}) tearing={}(demand={} {}) vrr={} shader_fallback_outputs={}",
            scanout
                .get("active")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            scanout
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
            blur.get("active")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            blur.get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
            hdr.get("active").and_then(|v| v.as_bool()).unwrap_or(false),
            hdr.get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
            tearing
                .get("active")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            tearing
                .get("client_demand")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            tearing
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
            vrr.get("active").and_then(|v| v.as_bool()).unwrap_or(false),
            color
                .get("shader_fallback_output_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        );
    }

    if let Some(timing) = status.get("presentation_timing").filter(|v| !v.is_null()) {
        let pending = timing
            .get("any_frame_pending")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let first_output = timing
            .get("outputs")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first());
        if let Some(output) = first_output {
            let name = output
                .get("output_name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let refresh = output
                .get("refresh_interval_ms")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let last_vblank = output
                .get("last_vblank_ago_ms")
                .and_then(|v| v.as_u64())
                .map(|v| v.to_string())
                .unwrap_or_else(|| "never".into());
            let pending_for = output
                .get("frame_pending_for_ms")
                .and_then(|v| v.as_u64())
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into());
            println!(
                "presentation: pending={} first_output={} refresh_ms={:.2} last_vblank_ago_ms={} pending_for_ms={}",
                pending, name, refresh, last_vblank, pending_for
            );
        } else {
            println!("presentation: pending={} outputs=0", pending);
        }
        if let Some(outputs) = timing.get("outputs").and_then(|v| v.as_array()) {
            for line in outputs.iter().filter_map(format_flip_timing) {
                println!("{line}");
            }
        }
    }

    if let Some(output_mgmt) = status.get("output_management").filter(|v| !v.is_null()) {
        let pending = output_mgmt
            .get("pending_ack_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let soft_disabled = output_mgmt
            .get("soft_disabled_outputs")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let last = output_mgmt.get("last_transaction");
        match last {
            Some(tx) if !tx.is_null() => {
                let id = tx.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
                let success = tx.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
                let failures = tx
                    .get("failed_outputs")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let rollback = tx
                    .get("rollback_attempted")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let first_failure = tx
                    .get("failed_outputs")
                    .and_then(|v| v.as_array())
                    .and_then(|failures| failures.first());
                let failure_detail = first_failure
                    .map(|failure| {
                        let output = failure
                            .get("output_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let field = failure
                            .get("field")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let prop = failure
                            .get("drm_property")
                            .and_then(|v| v.as_str())
                            .unwrap_or("-");
                        let value = failure
                            .get("requested_value")
                            .and_then(|v| v.as_str())
                            .unwrap_or("-");
                        format!("{output}:{field}/{prop}={value}")
                    })
                    .unwrap_or_else(|| "none".into());
                let before_outputs = tx
                    .get("outputs_before")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let after_outputs = tx
                    .get("outputs_after")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let before_enabled = tx
                    .get("outputs_before")
                    .and_then(|v| v.as_array())
                    .map(|outputs| {
                        outputs
                            .iter()
                            .filter(|output| {
                                output.get("enabled").and_then(|v| v.as_bool()) == Some(true)
                            })
                            .count()
                    })
                    .unwrap_or(0);
                let after_enabled = tx
                    .get("outputs_after")
                    .and_then(|v| v.as_array())
                    .map(|outputs| {
                        outputs
                            .iter()
                            .filter(|output| {
                                output.get("enabled").and_then(|v| v.as_bool()) == Some(true)
                            })
                            .count()
                    })
                    .unwrap_or(0);
                println!(
                    "output_mgmt: pending_ack={} soft_disabled={} last_tx={} success={} failures={} first_failure={} rollback_attempted={} outputs={}/{} enabled={}/{}",
                    pending,
                    soft_disabled,
                    id,
                    success,
                    failures,
                    failure_detail,
                    rollback,
                    before_outputs,
                    after_outputs,
                    before_enabled,
                    after_enabled
                );
            }
            _ => println!(
                "output_mgmt: pending_ack={} soft_disabled={} last_tx=none",
                pending, soft_disabled
            ),
        }
        if let Some(rejected) = output_mgmt.get("last_rejected").filter(|v| !v.is_null()) {
            let action = rejected
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let output = rejected
                .get("output_name")
                .and_then(|v| v.as_str())
                .unwrap_or("*");
            let field = rejected
                .get("field")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let prop = rejected
                .get("drm_property")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let value = rejected
                .get("requested_value")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let reason = rejected
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            println!(
                "output_mgmt_rejected: action={} output={} field={} drm_property={} requested={} reason={}",
                action, output, field, prop, value, reason
            );
        }
    }

    if let Some(capture) = status.get("capture").filter(|v| !v.is_null()) {
        let screencopy_pending = capture
            .get("screencopy")
            .and_then(|v| v.get("pending_frames"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let image_pending = capture
            .get("image_copy_capture")
            .and_then(|v| v.get("pending_frames"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let dmabuf = capture
            .get("dmabuf_advertised")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let formats = capture
            .get("dmabuf_format_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let policy = capture
            .get("policy")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let last_failure = capture
            .get("last_failure_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("none");
        let queued_total = capture
            .get("screencopy_queued_total")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            + capture
                .get("image_copy_queued_total")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        let failed_total = capture
            .get("screencopy_failed_total")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            + capture
                .get("image_copy_failed_total")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        let fulfilled_total = capture
            .get("screencopy_fulfilled_total")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            + capture
                .get("image_copy_fulfilled_total")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        let render_failed_total = capture
            .get("screencopy_render_failed_total")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            + capture
                .get("image_copy_render_failed_total")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        println!(
            "capture: screencopy_pending={} image_pending={} queued_total={} fulfilled_total={} failed_total={} render_failed_total={} dmabuf={} formats={} policy={} last_failure=\"{}\"",
            screencopy_pending,
            image_pending,
            queued_total,
            fulfilled_total,
            failed_total,
            render_failed_total,
            dmabuf,
            formats,
            policy,
            last_failure
        );
    }

    if let Some(scrolling) = status.get("scrolling").filter(|v| !v.is_null()) {
        let active = scrolling
            .get("active_monitor_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let stored = scrolling
            .get("stored_state_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let width_rules = scrolling
            .get("column_width_rule_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let stored_tags = scrolling
            .get("stored_states")
            .and_then(|v| v.as_array())
            .map(|states| {
                states
                    .iter()
                    .filter_map(|state| {
                        let monitor = state
                            .get("monitor")
                            .and_then(|v| v.as_i64())
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "?".into());
                        let tag_mask = state.get("tag_mask").and_then(|v| v.as_u64())?;
                        Some(format!("{}:{:#x}", monitor, tag_mask))
                    })
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".into());
        let first_active = scrolling
            .get("monitors")
            .and_then(|v| v.as_array())
            .and_then(|monitors| {
                monitors.iter().find(|monitor| {
                    monitor
                        .get("active")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                })
            });
        if let Some(monitor) = first_active {
            let mon_num = monitor.get("monitor").and_then(|v| v.as_u64()).unwrap_or(0);
            let columns = monitor
                .get("column_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let focused_column = monitor
                .get("focused_column")
                .and_then(|v| v.as_u64())
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into());
            let viewport = monitor
                .get("viewport_x")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let strip_columns = monitor
                .get("overview_strip")
                .and_then(|v| v.get("column_count"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let strip_focus = monitor
                .get("overview_strip")
                .and_then(|v| v.get("focused_column"))
                .and_then(|v| v.as_u64())
                .map(|v| v.to_string())
                .unwrap_or_else(|| "none".into());
            let overview_order = monitor
                .get("overview_strip")
                .and_then(|v| v.get("overview_order"))
                .and_then(|v| v.as_array())
                .map(|v| v.len())
                .unwrap_or(0);
            println!(
                "scrolling: active_monitors={} stored_states={} width_rules={} stored_tags={} first_monitor={} columns={} focused_column={} viewport_x={:.1} strip_columns={} strip_focus={} overview_order={}",
                active,
                stored,
                width_rules,
                stored_tags,
                mon_num,
                columns,
                focused_column,
                viewport,
                strip_columns,
                strip_focus,
                overview_order
            );
        } else {
            println!(
                "scrolling: active_monitors={} stored_states={} width_rules={} stored_tags={}",
                active, stored, width_rules, stored_tags
            );
        }
    }

    if let Some(gestures) = status.get("gestures").filter(|v| !v.is_null()) {
        let threshold = gestures
            .get("swipe_threshold")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let bindings = gestures
            .get("binding_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let scrolling_bindings = gestures
            .get("scrolling_binding_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let fingers = gestures
            .get("intercepted_fingers")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64())
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".into());
        let missing_recommended = gestures
            .get("recommended_scrolling_swipes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|entry| {
                        !entry
                            .get("configured")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                    })
                    .count()
            })
            .unwrap_or(0);
        println!(
            "gestures: swipe_bindings={} scrolling_bindings={} intercepted_fingers={} threshold={:.1} missing_recommended_scrolling={}",
            bindings, scrolling_bindings, fingers, threshold, missing_recommended
        );
    }

    if let Some(hdr) = status.get("hdr") {
        let enabled = hdr
            .get("config_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let capable = hdr
            .get("capable_output_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!(
            "hdr: config_enabled={} capable_outputs={}",
            enabled, capable
        );
    }

    if let Some(protocols) = status.get("protocols") {
        let optional = protocols
            .get("optional")
            .and_then(|v| v.as_array())
            .map(|a| {
                let enabled = a
                    .iter()
                    .filter(|p| p.get("enabled").and_then(|v| v.as_bool()) == Some(true))
                    .count();
                let config_enabled = a
                    .iter()
                    .filter(|p| p.get("config_enabled").and_then(|v| v.as_bool()) == Some(true))
                    .count();
                let env_enabled = a
                    .iter()
                    .filter(|p| p.get("env_enabled").and_then(|v| v.as_bool()) == Some(true))
                    .count();
                (enabled, a.len(), config_enabled, env_enabled)
            })
            .unwrap_or((0, 0, 0, 0));
        println!(
            "optional_protocols: enabled={}/{} config_enabled={} env_enabled={}",
            optional.0, optional.1, optional.2, optional.3
        );

        if let Some(catalog) = protocols.get("catalog").and_then(|v| v.as_array()) {
            let published = catalog
                .iter()
                .filter(|p| p.get("published").and_then(|v| v.as_bool()) == Some(true))
                .count();
            let tracked = catalog
                .iter()
                .filter(|p| p.get("bind_count_tracked").and_then(|v| v.as_bool()) == Some(true))
                .count();
            let bound = catalog
                .iter()
                .filter(|p| p.get("bind_count").and_then(|v| v.as_u64()).unwrap_or(0) > 0)
                .count();
            let total_binds: u64 = catalog
                .iter()
                .filter_map(|p| p.get("bind_count").and_then(|v| v.as_u64()))
                .sum();
            let busiest = catalog
                .iter()
                .filter_map(|p| {
                    Some((
                        p.get("name")?.as_str()?,
                        p.get("bind_count").and_then(|v| v.as_u64()).unwrap_or(0),
                    ))
                })
                .max_by_key(|(_, count)| *count)
                .filter(|(_, count)| *count > 0)
                .map(|(name, count)| format!("{}={}", name, count))
                .unwrap_or_else(|| "none".into());
            let latest = catalog
                .iter()
                .filter_map(|p| {
                    Some((
                        p.get("name")?.as_str()?,
                        p.get("last_bound_unix_ms")?.as_u64()?,
                    ))
                })
                .max_by_key(|(_, ts)| *ts)
                .map(|(name, ts)| format!("{}@{}", name, ts))
                .unwrap_or_else(|| "none".into());
            println!(
                "protocol_binds: published={} tracked={} bound={} total_binds={} busiest={} latest={}",
                published, tracked, bound, total_binds, busiest, latest
            );
        }
    }

    if let Some(tearing) = status.get("tearing") {
        print_tearing_hints(tearing);
    }

    if let Some(lock) = status.get("session_lock") {
        let locked = lock
            .get("locked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let surfaces = lock
            .get("lock_surface_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!("session_lock: locked={} surfaces={}", locked, surfaces);
    }

    if let Some(xwayland) = status.get("xwayland").filter(|v| !v.is_null()) {
        let available = xwayland
            .get("available")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let wm_ready = xwayland
            .get("wm_ready")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let display = xwayland
            .get("display")
            .and_then(|v| v.as_str())
            .unwrap_or("none");
        let mapped = xwayland
            .get("mapped_window_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let pending = xwayland
            .get("pending_association_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!(
            "xwayland: available={} wm_ready={} display={} mapped_windows={} pending_assoc={}",
            available, wm_ready, display, mapped, pending
        );
    }

    if let Some(color) = status.get("color_management") {
        let count = color
            .get("surface_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let advanced = color
            .get("advanced_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let render_path = color
            .get("render_path_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let output_count = color
            .get("output_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let hdr_surfaces = color
            .get("hdr_surface_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let transfer_functions = color
            .get("transfer_functions")
            .and_then(|v| v.as_object())
            .map(|counts| {
                counts
                    .iter()
                    .map(|(name, count)| format!("{}:{}", name, count.as_u64().unwrap_or(0)))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".into());
        let primaries = color
            .get("primaries")
            .and_then(|v| v.as_object())
            .map(|counts| {
                counts
                    .iter()
                    .map(|(name, count)| format!("{}:{}", name, count.as_u64().unwrap_or(0)))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".into());
        let max_lum = color
            .get("max_luminance_peak")
            .and_then(|v| v.as_u64())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into());
        let policy = color
            .get("session_policy")
            .filter(|v| !v.is_null())
            .map(|policy| {
                let sdr_on_hdr = policy
                    .get("sdr_on_hdr_policy")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let mixed = policy
                    .get("mixed_hdr_policy")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let hdr_outputs = policy
                    .get("hdr_output_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let sdr_outputs = policy
                    .get("sdr_output_count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                format!(
                    "sdr_on_hdr={} mixed={} hdr_outputs={} sdr_outputs={}",
                    sdr_on_hdr, mixed, hdr_outputs, sdr_outputs
                )
            })
            .unwrap_or_else(|| "unknown".into());
        let first_surface = color
            .get("surface_samples")
            .and_then(|v| v.as_array())
            .and_then(|surfaces| surfaces.first())
            .map(|surface| {
                let id = surface
                    .get("surface_object_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let tf = surface
                    .get("transfer_function")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let prim = surface
                    .get("primaries")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let hdr = surface
                    .get("hdr")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                format!("{id}:{tf}/{prim}/hdr={hdr}")
            })
            .unwrap_or_else(|| "none".into());
        let shader_fallback_outputs = status
            .get("outputs")
            .and_then(|v| v.as_array())
            .map(|outputs| {
                outputs
                    .iter()
                    .filter(|output| {
                        output
                            .get("color_management")
                            .and_then(|v| v.get("shader_fallback_required"))
                            .and_then(|v| v.as_bool())
                            == Some(true)
                    })
                    .count()
            })
            .unwrap_or(0);
        println!(
            "color_management: surfaces={} hdr_surfaces={} advanced={} render_path={} outputs={} shader_fallback_outputs={} tf=[{}] primaries=[{}] max_lum={} policy=[{}] first_surface={}",
            count,
            hdr_surfaces,
            advanced,
            render_path,
            output_count,
            shader_fallback_outputs,
            transfer_functions,
            primaries,
            max_lum,
            policy,
            first_surface
        );
    }

    match status.get("blur").filter(|v| !v.is_null()) {
        Some(blur) => {
            let strength = blur
                .get("current_strength")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let reuse = blur
                .get("temporal_reuse_rate_pct")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            println!(
                "blur: strength={} temporal_reuse={:.1}% {}",
                strength,
                reuse,
                blur_frost_summary(blur)
            );
        }
        None => println!("blur: unavailable"),
    }
}

/// Frost half of the blur line: whether the bar is in the frost path and
/// whether a captured glass backdrop is live. Both are recent additions, so a
/// payload without them prints `unknown` rather than a confident `no`.
fn blur_frost_summary(blur: &serde_json::Value) -> String {
    fn tri_state(blur: &serde_json::Value, key: &str) -> &'static str {
        match blur.get(key).and_then(|value| value.as_bool()) {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        }
    }
    format!(
        "status_bar_frosted={} glass_backdrop={}",
        tri_state(blur, "status_bar_frosted"),
        tri_state(blur, "glass_backdrop_valid")
    )
}

fn should_attempt_wayland_status_fallback(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::InvalidData
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
    )
}

fn run_wayland_status(json_output: bool) -> io::Result<i32> {
    let fallback_reason = match send_ipc_query("get_wayland_status") {
        Ok(resp) if aggregated_wayland_status_data(&resp).is_some() => {
            let status = aggregated_wayland_status_data(&resp)
                .cloned()
                .expect("guard requires an object data payload");
            let snapshot = serde_json::json!({
                "generated_at": Local::now().to_rfc3339(),
                "socket": ipc_socket_path(),
                "probe": {
                    "mode": "aggregated_query",
                    "status": "complete",
                    "successful_queries": 1,
                    "failed_queries": 0,
                    "total_queries": 1,
                    "failed_query_names": [],
                },
                "wayland_status": status,
            });

            if json_output {
                println!("{}", serde_json::to_string_pretty(&snapshot).unwrap());
            } else {
                print_unified_wayland_status(&snapshot["wayland_status"]);
                println!("ipc: complete (1/1 query succeeded)");
            }
            return Ok(0);
        }
        Ok(resp) => {
            // Connected to an older compositor that does not know
            // get_wayland_status yet, or received an invalid aggregate;
            // fall through to the bounded legacy query fan-out while keeping
            // the reason visible in the resulting diagnostic envelope.
            if resp.get("success").and_then(serde_json::Value::as_bool) == Some(true) {
                "get_wayland_status returned success without an object data payload".to_string()
            } else {
                let error = resp
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("query was rejected without an error message");
                format!("get_wayland_status failed: {error}")
            }
        }
        Err(e) if should_attempt_wayland_status_fallback(&e) => {
            format!("get_wayland_status returned an incompatible response: {e}")
        }
        Err(e) => {
            let snapshot = serde_json::json!({
                "generated_at": Local::now().to_rfc3339(),
                "socket": ipc_socket_path(),
                "success": false,
                "probe": {
                    "mode": "aggregated_query",
                    "status": "unavailable",
                    "successful_queries": 0,
                    "failed_queries": 1,
                    "total_queries": 1,
                    "failed_query_names": ["get_wayland_status"],
                },
                "error": e.to_string(),
            });
            if json_output {
                println!("{}", serde_json::to_string_pretty(&snapshot).unwrap());
            } else {
                println!("=== JWM Wayland Status ===");
                println!("version: unknown");
                println!("socket: {}", ipc_socket_path().display());
                println!("ipc: unavailable ({})", e);
            }
            return Ok(WaylandStatusCompleteness::Unavailable.exit_code());
        }
    };

    let queries = [
        "get_version",
        "get_monitors",
        "get_workspaces",
        "get_windows",
        "get_scrolling_status",
        "get_gesture_status",
        "get_config_status",
        "get_metrics",
        "get_hdr_status",
        "get_tearing_hints",
        "get_session_lock",
        "get_xwayland_status",
        "get_color_management_status",
        "get_capture_status",
        "get_blur_status",
    ];

    let mut responses = serde_json::Map::new();
    for query in queries {
        let value = match send_ipc_query(query) {
            Ok(value) => value,
            Err(e) => serde_json::json!({
                "success": false,
                "error": e.to_string(),
            }),
        };
        responses.insert(query.to_string(), value);
    }

    let coverage = WaylandStatusCoverage::from_responses(&responses);
    let probe = coverage.legacy_fallback_json(&fallback_reason);
    let snapshot = serde_json::json!({
        "generated_at": Local::now().to_rfc3339(),
        "socket": ipc_socket_path(),
        "probe": probe,
        "queries": responses,
    });

    if json_output {
        println!("{}", serde_json::to_string_pretty(&snapshot).unwrap());
        return Ok(coverage.completeness.exit_code());
    }

    let queries = &snapshot["queries"];
    let version = response_data(queries, "get_version")
        .and_then(|v| v.get("version"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    println!("=== JWM Wayland Status ===");
    println!("version: {}", version);
    println!("socket: {}", ipc_socket_path().display());
    println!("probe: legacy fallback ({fallback_reason})");

    if coverage.completeness == WaylandStatusCompleteness::Unavailable {
        let first_error = queries
            .as_object()
            .and_then(|m| m.values().find_map(|v| v.get("error")))
            .and_then(|v| v.as_str())
            .unwrap_or("no successful IPC queries");
        println!("ipc: unavailable ({})", first_error);
        return Ok(coverage.completeness.exit_code());
    }

    if coverage.completeness == WaylandStatusCompleteness::Degraded {
        println!(
            "ipc: degraded ({}/{} queries succeeded; failed={})",
            coverage.successful_queries,
            coverage.total_queries,
            coverage.failed_query_names.join(",")
        );
    } else {
        println!(
            "ipc: complete ({}/{} queries succeeded)",
            coverage.successful_queries, coverage.total_queries
        );
    }

    println!("monitors: {}", response_array_len(queries, "get_monitors"));
    println!(
        "workspaces: {}",
        response_array_len(queries, "get_workspaces")
    );
    println!("windows: {}", response_array_len(queries, "get_windows"));

    if let Some(config) = response_data(queries, "get_config_status") {
        let path = config
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let exists = config
            .get("exists")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let reload = config.get("reload").unwrap_or(&serde_json::Value::Null);
        let attempts = reload
            .get("attempt_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let last_success = reload
            .get("last_success")
            .and_then(|v| v.as_bool())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".into());
        let last_error = reload
            .get("last_error")
            .and_then(|v| v.as_str())
            .unwrap_or("none");
        println!(
            "config: path={} exists={} reload_attempts={} last_success={} last_error=\"{}\"",
            path, exists, attempts, last_success, last_error
        );
    }

    if let Some(scrolling) = response_data(queries, "get_scrolling_status") {
        let active = scrolling
            .get("active_monitor_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let stored = scrolling
            .get("stored_state_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!(
            "scrolling: active_monitors={} stored_states={}",
            active, stored
        );
    }

    if let Some(gestures) = response_data(queries, "get_gesture_status") {
        let bindings = gestures
            .get("binding_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let scrolling_bindings = gestures
            .get("scrolling_binding_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let missing_recommended = gestures
            .get("recommended_scrolling_swipes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|entry| {
                        !entry
                            .get("configured")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                    })
                    .count()
            })
            .unwrap_or(0);
        println!(
            "gestures: swipe_bindings={} scrolling_bindings={} missing_recommended_scrolling={}",
            bindings, scrolling_bindings, missing_recommended
        );
    }

    if let Some(metrics) = response_data(queries, "get_metrics") {
        let fps = metrics.get("fps").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let direct_scanout = metrics
            .get("direct_scanout_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        println!(
            "metrics: fps={fps:.1} {} direct_scanout={direct_scanout}",
            input_timing_summary(metrics)
        );
    }

    if let Some(hdr) = response_data(queries, "get_hdr_status") {
        let enabled = hdr
            .get("config_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let hdr_outputs = hdr
            .get("outputs")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|o| {
                        o.get("hdr_capable")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                    })
                    .count()
            })
            .unwrap_or(0);
        println!(
            "hdr: config_enabled={} capable_outputs={}",
            enabled, hdr_outputs
        );
        // Why each output is or is not signalling. `config_enabled` is a
        // post-process policy flag, not the signal, so without this the
        // report says nothing about whether HDR is actually reaching a
        // display or what is stopping it.
        if let Some(refusals) = hdr.get("enable_refusals").and_then(|v| v.as_array()) {
            for entry in refusals {
                println!(
                    "  {}: {}",
                    entry
                        .get("output")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown"),
                    entry
                        .get("refusal")
                        .and_then(|v| v.as_str())
                        .unwrap_or("signalling permitted"),
                );
            }
        }
    }

    if let Some(tearing) = response_data(queries, "get_tearing_hints") {
        print_tearing_hints(tearing);
    }

    if let Some(lock) = response_data(queries, "get_session_lock") {
        let locked = lock
            .get("locked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let surfaces = lock
            .get("lock_surface_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!("session_lock: locked={} surfaces={}", locked, surfaces);
    }

    if let Some(color) = response_data(queries, "get_color_management_status") {
        let count = color
            .get("surface_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let hdr_surfaces = color
            .get("hdr_surface_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let transfer_functions = color
            .get("transfer_functions")
            .and_then(|v| v.as_object())
            .map(|counts| {
                counts
                    .iter()
                    .map(|(name, count)| format!("{}:{}", name, count.as_u64().unwrap_or(0)))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".into());
        println!(
            "color_management: surfaces={} hdr_surfaces={} tf=[{}]",
            count, hdr_surfaces, transfer_functions
        );
    }

    if let Some(capture) = response_data(queries, "get_capture_status") {
        let screencopy_pending = capture
            .get("screencopy")
            .and_then(|v| v.get("pending_frames"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let image_pending = capture
            .get("image_copy_capture")
            .and_then(|v| v.get("pending_frames"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let dmabuf = capture
            .get("dmabuf_advertised")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let queued_total = capture
            .get("screencopy_queued_total")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            + capture
                .get("image_copy_queued_total")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        println!(
            "capture: screencopy_pending={} image_pending={} queued_total={} dmabuf={}",
            screencopy_pending, image_pending, queued_total, dmabuf
        );
    }

    match response_data(queries, "get_blur_status") {
        Some(blur) => {
            let strength = blur
                .get("current_strength")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let reuse = blur
                .get("temporal_reuse_rate_pct")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            println!(
                "blur: strength={} temporal_reuse={:.1}% {}",
                strength,
                reuse,
                blur_frost_summary(blur)
            );
        }
        None => {
            let err = queries
                .get("get_blur_status")
                .and_then(|v| v.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or("unavailable");
            println!("blur: {}", err);
        }
    }

    Ok(coverage.completeness.exit_code())
}

struct IpcLineReader {
    stream: UnixStream,
    buf: Vec<u8>,
    start: usize,
    scan: usize,
}

impl IpcLineReader {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            buf: Vec::with_capacity(4096),
            start: 0,
            scan: 0,
        }
    }

    /// Read one complete frame before an absolute deadline. A deadline covers
    /// the whole frame, rather than restarting after every successful read.
    fn read_line_until(&mut self, deadline: Instant) -> io::Result<String> {
        self.read_line(Some(deadline), None)
    }

    /// Wait indefinitely for an idle subscription, then bound completion of a
    /// frame once its first byte has arrived.
    fn read_subscription_line(&mut self, frame_timeout: Duration) -> io::Result<String> {
        self.read_line(None, Some(frame_timeout))
    }

    /// No partial frame is buffered: an end of stream here split nothing.
    fn at_frame_boundary(&self) -> bool {
        self.start == self.buf.len()
    }

    fn read_line(
        &mut self,
        mut deadline: Option<Instant>,
        timeout_after_first_byte: Option<Duration>,
    ) -> io::Result<String> {
        let mut chunk = [0u8; 8192];
        'read_frame: loop {
            let scan_start = self.scan.max(self.start);
            if let Some(relative_newline) = self.buf[scan_start..]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                let end = scan_start + relative_newline;
                if end - self.start > MAX_IPC_FRAME_BYTES {
                    return Err(frame_too_large());
                }
                // Keep the existing CLI contract: consume the delimiter but
                // omit it from the response returned to single-shot --raw.
                let line = String::from_utf8(self.buf[self.start..end].to_vec())
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                self.start = end + 1;
                self.scan = self.start;
                self.compact();
                return Ok(line);
            }
            self.scan = self.buf.len();
            if self.buf.len() - self.start > MAX_IPC_FRAME_BYTES {
                return Err(frame_too_large());
            }

            if deadline.is_none() && self.buf.len() > self.start {
                deadline = timeout_after_first_byte.map(|timeout| Instant::now() + timeout);
            }
            let poll_timeout = match deadline {
                Some(deadline) => {
                    let remaining = deadline
                        .checked_duration_since(Instant::now())
                        .filter(|remaining| !remaining.is_zero())
                        .ok_or_else(frame_timed_out)?;
                    // poll(2) accepts whole milliseconds. Round up so a
                    // sub-millisecond remainder does not become a busy poll.
                    let millis = remaining.as_millis().saturating_add(1);
                    PollTimeout::try_from(millis).unwrap_or(PollTimeout::MAX)
                }
                None => PollTimeout::NONE,
            };
            let ready = {
                let mut descriptors = [PollFd::new(self.stream.as_fd(), PollFlags::POLLIN)];
                match poll(&mut descriptors, poll_timeout) {
                    Ok(ready) => ready,
                    Err(nix::errno::Errno::EINTR) => continue 'read_frame,
                    Err(error) => return Err(io::Error::from(error)),
                }
            };
            if ready == 0 {
                return Err(frame_timed_out());
            }

            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed before a complete IPC frame",
                    ));
                }
                Ok(read) => {
                    let was_empty = self.buf.len() == self.start;
                    self.buf.extend_from_slice(&chunk[..read]);
                    if deadline.is_none() && was_empty {
                        deadline = timeout_after_first_byte.map(|timeout| Instant::now() + timeout);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn compact(&mut self) {
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
            self.scan = 0;
        } else if self.start >= 64 * 1024 || self.start >= self.buf.len() / 2 {
            let consumed = self.start;
            self.buf.copy_within(consumed.., 0);
            self.buf.truncate(self.buf.len() - consumed);
            self.start = 0;
            self.scan = self.scan.saturating_sub(consumed);
        }
    }
}

fn frame_too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("JWM IPC frame exceeds {MAX_IPC_FRAME_BYTES} bytes"),
    )
}

fn frame_timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "timed out waiting for a complete JWM IPC frame",
    )
}

#[cfg(test)]
mod daemon_owner_stop_tests {
    use super::*;
    use std::cell::Cell;

    fn identity(start_time: u64) -> ProcessIdentity {
        ProcessIdentity {
            pid: 42,
            start_time,
            boot_id: [1; 16],
        }
    }

    #[test]
    fn owner_can_finish_child_cleanup_before_restart_proceeds() {
        let clock = Cell::new(Duration::ZERO);
        let signals = Cell::new(0);
        let expected = identity(1);
        stop_daemon_owner_with(
            expected,
            || Ok((clock.get() < Duration::from_secs(3)).then_some(expected)),
            || {
                signals.set(signals.get() + 1);
                Ok(())
            },
            || clock.get(),
            |delay| clock.set(clock.get() + delay),
        )
        .unwrap();
        assert_eq!(signals.get(), 1);
        assert_eq!(clock.get(), Duration::from_secs(3));
    }

    #[test]
    fn unconfirmed_owner_never_receives_a_kill_or_allows_cleanup() {
        let clock = Cell::new(Duration::ZERO);
        let signals = Cell::new(0);
        let expected = identity(1);
        let error = stop_daemon_owner_with(
            expected,
            || Ok(Some(expected)),
            || {
                signals.set(signals.get() + 1);
                Ok(())
            },
            || clock.get(),
            |delay| clock.set(clock.get() + delay),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(signals.get(), 1);
        assert_eq!(clock.get(), DAEMON_STOP_TIMEOUT);
    }

    #[test]
    fn mismatched_or_reused_pids_and_unreadable_identity_fail_closed() {
        for changed_after_signal in [false, true] {
            let signals = Cell::new(0);
            let expected = identity(1);
            let error = stop_daemon_owner_with(
                expected,
                || {
                    Ok(Some(if changed_after_signal && signals.get() == 0 {
                        expected
                    } else {
                        identity(2)
                    }))
                },
                || {
                    signals.set(signals.get() + 1);
                    Ok(())
                },
                || Duration::ZERO,
                |_| {},
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(signals.get(), i32::from(changed_after_signal));
        }
        assert!(
            stop_daemon_owner_with(
                identity(1),
                || Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                || panic!("must not signal an unverified process"),
                || Duration::ZERO,
                |_| {}
            )
            .is_err()
        );
        assert!(
            stop_daemon_owner_with(
                identity(1),
                || Ok(None),
                || panic!("must not signal a gone process"),
                || Duration::ZERO,
                |_| {}
            )
            .is_ok()
        );
        assert!(daemon_record_cleanup_allowed(&Some("old".into()), &None));
        assert!(daemon_record_cleanup_allowed(
            &Some("old".into()),
            &Some("old".into())
        ));
        assert!(!daemon_record_cleanup_allowed(
            &Some("old".into()),
            &Some("new".into())
        ));
        assert!(!daemon_record_cleanup_allowed(&None, &Some("new".into())));
    }
}

#[cfg(test)]
mod executable_probe_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn smoke_discovery_matches_effective_launch_permission() {
        struct Directory(PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let directory = Directory(env::temp_dir().join(format!(
                "jwm-tool-exec-probe-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        fs::create_dir(&directory.0).unwrap();
        let program = directory.0.join("probe-program");
        fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
        for mode in [0o600, 0o610, 0o700] {
            fs::set_permissions(&program, fs::Permissions::from_mode(mode)).unwrap();
            let launched = Command::new(&program)
                .status()
                .is_ok_and(|status| status.success());
            assert_eq!(is_executable_file(&program), launched, "mode {mode:o}");
            assert_eq!(
                executable_in_dirs("probe-program", std::slice::from_ref(&directory.0)).is_some(),
                launched
            );
        }
    }
}

#[cfg(test)]
mod daemon_diagnostics_tests {
    use super::{
        JwmManager, ManagedChildExit,
        child_diagnostics::{Capture, LOG_BYTES, RotatingLog},
        rotated_log_path,
    };
    use std::fs;
    use std::io::{self, Write};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };
    use std::thread;
    use std::time::{Duration, Instant};

    struct PrivateDir(PathBuf);
    impl PrivateDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jwm-child-diagnostic-{}-{label}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
        fn log(&self) -> PathBuf {
            self.0.join("stderr.log")
        }
    }
    impl Drop for PrivateDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn wait_child(child: &mut Child) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "private child blocked",
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn output_files(path: &Path) -> Vec<u8> {
        let mut bytes = fs::read(rotated_log_path(path)).unwrap_or_default();
        bytes.extend(fs::read(path).unwrap());
        bytes
    }

    #[test]
    fn rotation_strictly_bounds_two_generations_and_private_permissions() {
        let dir = PrivateDir::new("rotation");
        let path = dir.log();
        let mut log = RotatingLog::open(&path, 1024).unwrap();
        let data: Vec<_> = (0..3077).map(|i| (i % 251) as u8).collect();
        log.write_all(&data).unwrap();
        drop(log);
        assert_eq!(fs::metadata(&path).unwrap().len(), 5);
        assert_eq!(fs::metadata(rotated_log_path(&path)).unwrap().len(), 1024);
        assert_eq!(output_files(&path), data[data.len() - 1029..]);
        for file in [&path, &rotated_log_path(&path)] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    }

    #[test]
    fn unsafe_or_oversized_existing_logs_do_not_escape_the_bound() {
        let dir = PrivateDir::new("existing");
        let target = dir.0.join("unrelated");
        fs::write(&target, b"unchanged").unwrap();
        symlink(&target, dir.log()).unwrap();
        assert!(RotatingLog::open(&dir.log(), 1024).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"unchanged");
        fs::remove_file(dir.log()).unwrap();
        fs::write(dir.log(), vec![b'x'; 3000]).unwrap();
        fs::write(rotated_log_path(&dir.log()), vec![b'y'; 3000]).unwrap();
        let mut log = RotatingLog::open(&dir.log(), 1024).unwrap();
        log.write_all(b"new").unwrap();
        drop(log);
        assert!(fs::metadata(dir.log()).unwrap().len() <= 1024);
        assert!(fs::metadata(rotated_log_path(&dir.log())).unwrap().len() <= 1024);
    }

    struct StalledWriter(Arc<AtomicBool>);
    impl Write for StalledWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            while !self.0.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn unterminated_stderr_flood_never_waits_for_a_stalled_log_writer() {
        let release = Arc::new(AtomicBool::new(false));
        let capture = Capture::with_writer(
            StalledWriter(Arc::clone(&release)),
            PathBuf::from("private-test-stalled-writer"),
        )
        .unwrap();
        let mut child = Command::new("sh")
            .args(["-c", "head -c 16777216 /dev/zero >&2"])
            .stdout(Stdio::null())
            .stderr(capture.stdio().unwrap())
            .spawn()
            .unwrap();
        let result = wait_child(&mut child);
        let dropped = capture.stats.dropped_bytes.load(Ordering::Relaxed);
        release.store(true, Ordering::Release);
        drop(capture);
        assert!(result.unwrap().success());
        assert!(
            dropped > 0,
            "bounded queue must discard rather than wait on the writer"
        );
    }

    struct FailedWriter;
    impl Write for FailedWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(nix::libc::ENOSPC))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn logging_io_failure_keeps_draining_the_child() {
        let capture =
            Capture::with_writer(FailedWriter, PathBuf::from("private-test-full-log")).unwrap();
        let stats = Arc::clone(&capture.stats);
        let mut child = Command::new("sh")
            .args(["-c", "head -c 2097152 /dev/zero >&2"])
            .stdout(Stdio::null())
            .stderr(capture.stdio().unwrap())
            .spawn()
            .unwrap();
        let result = wait_child(&mut child);
        drop(capture);
        assert!(result.unwrap().success());
        assert!(stats.write_failed.load(Ordering::Acquire));
    }

    #[test]
    fn actual_pipe_capture_bounds_long_unterminated_input() {
        let dir = PrivateDir::new("flood");
        let path = dir.log();
        // The bounded capture queue may legitimately discard most of a flood.
        // Seed exactly one generation synchronously so the first accepted
        // chunk must rotate, independent of how much the logger can retain.
        let mut seed = RotatingLog::open(&path, LOG_BYTES).unwrap();
        seed.write_all(&vec![0; LOG_BYTES as usize]).unwrap();
        drop(seed);
        assert_eq!(fs::metadata(&path).unwrap().len(), LOG_BYTES);
        let capture = Capture::start(&path).unwrap();
        let mut child = Command::new("sh")
            .args(["-c", "head -c 4194304 /dev/zero >&2"])
            .stdout(Stdio::null())
            .stderr(capture.stdio().unwrap())
            .spawn()
            .unwrap();
        assert!(wait_child(&mut child).unwrap().success());
        drop(capture);
        let current = fs::metadata(&path).unwrap();
        let previous = fs::metadata(rotated_log_path(&path)).unwrap();
        assert!(current.len() <= LOG_BYTES && previous.len() <= LOG_BYTES);
        assert_eq!(current.permissions().mode() & 0o777, 0o600);
        assert_eq!(previous.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn production_launcher_preserves_stderr_across_selfexec_and_multiple_children() {
        let dir = PrivateDir::new("selfexec");
        let script = dir.0.join("jwm");
        let source = concat!(
            "#!/bin/sh\n",
            "printf 'before=%s\\n' \"$$\" >&2\n",
            "exec /bin/sh -c 'printf \"after=%s\\n\" \"$$\" >&2; exit 23'\n",
        );
        // Create the executable outside the parallel test process. A writer
        // opened here could survive in another thread's forked child until
        // that child execs, causing ETXTBSY even after fs::write returned.
        assert!(
            Command::new("/bin/sh")
                .args([
                    "-eu",
                    "-c",
                    r#"printf '%s' "$2" > "$1"; /bin/chmod 0755 -- "$1""#,
                    "write-private-fixture",
                ])
                .arg(&script)
                .arg(source)
                .status()
                .unwrap()
                .success()
        );
        let mut manager = JwmManager::new(script, Some("x11rb".into()));
        manager.child_stderr = Some(Capture::start(&dir.log()).unwrap());
        let mut pids = Vec::new();
        for _ in 0..2 {
            let mut child = manager.launch_command().spawn().unwrap();
            pids.push(child.id());
            assert_eq!(wait_child(&mut child).unwrap().code(), Some(23));
        }
        drop(manager);
        let text = String::from_utf8(output_files(&dir.log())).unwrap();
        for pid in pids {
            assert!(text.contains(&format!("before={pid}\n")), "{text}");
            assert!(text.contains(&format!("after={pid}\n")), "{text}");
        }
    }

    fn manager_after(mut child: Child) -> JwmManager {
        let mut manager = JwmManager::new(PathBuf::from("unused-private-fixture"), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        manager.jwm_pid = Some(child.id() as i32);
        manager.jwm_child = Some(child);
        while manager.is_running() {
            if Instant::now() > deadline {
                child = manager.jwm_child.take().unwrap();
                let _ = child.kill();
                let _ = child.wait();
                panic!("private manager fixture did not exit");
            }
            thread::sleep(Duration::from_millis(5));
        }
        manager
    }
    #[test]
    fn child_exit_code_signal_and_echild_remain_distinct() {
        let exit = Command::new("sh").args(["-c", "exit 37"]).spawn().unwrap();
        let mut manager = manager_after(exit);
        assert_eq!(manager.last_exit, Some(ManagedChildExit::Code(37)));
        assert!(!manager.is_running());
        assert_eq!(manager.last_exit, Some(ManagedChildExit::Code(37)));
        let signaled = Command::new("sleep").arg("30").spawn().unwrap();
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(signaled.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        let manager = manager_after(signaled);
        assert_eq!(
            manager.last_exit,
            Some(ManagedChildExit::Signal {
                number: 15,
                core_dumped: false
            })
        );
        let reaped = Command::new("sh").args(["-c", "exit 19"]).spawn().unwrap();
        nix::sys::wait::waitpid(nix::unistd::Pid::from_raw(reaped.id() as i32), None).unwrap();
        let manager = manager_after(reaped);
        assert_eq!(manager.last_exit, Some(ManagedChildExit::UnavailableEchild));
    }
}
