# JWM

**JWM is a tag-based window manager and compositor with Compiz-style aesthetics
and a built-in desktop shell.** The primary production surface is Wayland DRM/KMS
(`wayland-udev`); X11 (`x11rb` / `xcb`) remains a first-class compatibility
surface with the same policy and IPC. Nested Wayland backends exist for CI and
development only.

It combines tag-based tiling, multiple layouts, multi-monitor control, animations
and compositor effects with a JSON IPC control plane that is designed to be
diagnosable (`doctor`, `health`, `capabilities`, support bundles).

> **Release status:** JWM has not published a stable release. The manifest
> version identifies development builds, not a production-support commitment.
> See [compatibility](docs/compatibility.md), the tested
> [upgrade/rollback lifecycle](docs/upgrade.md), the maintainer
> [release process](docs/release-process.md), and the
> [hardware validation gate](docs/hardware-validation.md) for the first release.

## Why JWM (comparison)

| | Reliability | Built-in shell | Effects |
| --- | --- | --- | --- |
| **JWM** | Doctor / health / capabilities / support bundles; dual X11 + Wayland | Control center, notifications, launcher, lock, clipboard, idle | Cube/prism, expose, wobbly, glow — damage-aware |
| Hyprland | Large community daily-drive | Typically external (Quickshell, …) | Strong visual polish |
| niri | Focused scrollable model | Typically external | Clean, lighter chrome |
| Sway | Protocol maturity and trust | External | Minimal by design |

JWM's bet is **shell + effects + control-plane hardness** on one policy tree —
not a new tiling paradigm and not a feature-count race.

## Highlights

- **Production backend:** direct Wayland DRM/KMS (`wayland-udev`). Bare `jwm`
  selects it when compiled in (`JWM_BACKEND` / `--backend` still override).
- X11RB and XCB window-manager backends with an integrated X11 compositor
  (equal policy parity; not the default session).
- Nested X11 and nested winit Wayland backends with XWayland for development.
- Tile, monocle, floating, scrolling, grid, deck, fibonacci, centered-master,
  bstack, three-column, tatami, fullscreen, and vertical-stack layouts.
- Tags, per-monitor state, overview/expose, display layout UI, screenshots,
  screen/audio recording, session restore, gestures, accessibility filters,
  HDR/VRR/color-management plumbing, and direct-scanout diagnostics.
- [Frame pacing and presentation](docs/wayland/frame-pacing.md) with
  per-output KMS completion timings, experimental mixed-refresh scheduling
  and opt-in asynchronous flips. Both X11 backends follow RandR refresh
  changes and report [swap and input timings](docs/performance.md).
- [Music and video playback](docs/media-playback.md) from the Shell Hub, with
  searchable local libraries, playlists, a native player window, and shared
  media keys / now-playing controls (`mpv` runtime).
- Opt-in, data-only [desktop visual extensions](docs/desktop-visual.md): any
  program can publish bounded RGBA images through the independent SDK/protocol.
- Full-screen WaterLily.jl simulation frames on composited X11 (x11rb/xcb)
  and native Wayland (DRM/KMS),
  produced by [juliafun/waterlily](https://github.com/beamiter/juliafun/tree/master/waterlily) on CPU, CUDA, or ROCm (no Julia dependency in JWM).
- Live configuration reload and a newline-delimited JSON IPC API exposed through
  `jwm-tool`.
- Authenticated JWM-to-JWM remote viewing and control over SSH, a
  trusted LAN or a [self-hosted Internet relay](docs/remote-control.md#internet-relay)
  through `jwm-remote` (x11rb, xcb and [Wayland DRM/KMS](docs/remote-wayland-desktop.zh-CN.md) sessions).
- [Phone browser remote](docs/remote-control.md#phone-browser) over a trusted
  LAN or your own [Internet relay](docs/remote-control.md#phone-relay),
  with a one-time PIN and optional touch and keyboard control.
- Read-only startup health checks, semantic configuration diagnostics, and
  privacy-aware support bundles.

## Everyday keyboard workflows

| Task | How to do it |
| --- | --- |
| [Find unpinned desktop apps](docs/launcher.md#filter-applications) | In **Alt+R**, type `apps: is:desktop -is:pinned name:studio`. Press **Ctrl+P** to pin a result. |
| [Check several workspaces](docs/launcher.md#find-a-window-by-location-or-state) | In **Alt+R**, try `/tag:=1,3` for exactly workspaces 1 and 3, `/tag:1-3,5 is:urgent,minimized`, `/tag:focused -is:focused`, `/is:sameapp -is:focused`, `/tag:other` or `窗口：工作区：当前 状态：最小化`. |
| [Find copied JSON](docs/clipboard.md#find-json-copies) | In **Ctrl+Alt+V**, type `is:array` to find an **F6** result or `is:object age:<1h` for recent objects. With no marks, **F4** formats the selected JSON, **F5** compacts it and **Enter** copies the original. |
| [Find duplicate lines](docs/clipboard.md#find-a-copy) | In **Ctrl+Alt+V**, try `is:duplicates lines:3-20` or `状态：重复行 行数：３－２０`. With no marks, **F3** copies the first occurrence of each line. |
| [Collect recent snippets](docs/clipboard.md#filter-by-position-length-or-size) | In **Ctrl+Alt+V**, type `pos:1-5 lines:1` and press **Ctrl+A** to mark single-line text among the last five copies. Add `words:2-4` to select two to four whitespace-separated words. |
| [Review copies before pasting](docs/clipboard.md#review-marked-copies) | Clear the filter with **Ctrl+U**, then type `is:marked` or `状态：已标记`. The row numbers show the paste order. |
| [Control JWM Video](crates/jwm_video/README.md) | **Ctrl+O** opens a file, **Ctrl+L** opens a URL and **Ctrl+P** plays or pauses. In **Ctrl+K**, try `key:Ctrl+L` or `打开网址`. |
| [Find an app command by shortcut](docs/file-workspace.md#command-palette) | In Files, press **Ctrl+K** and try `key:Alt inspector` or `快捷键：Ｃｔｒｌ＋Ｆ`. In Video, try `"open video" -network`. |
| [Look up a shortcut](docs/keyboard-shortcuts.md) | Open **Alt+Shift+/** and try `key:ctrl+alt+v`, `alt record -audio` or `操作：剪贴板`. **Ctrl+Tab** cycles through [groups](docs/keyboard-shortcuts.md#browse-shortcut-groups) while keeping your search. |
| [Compare up to six cities](docs/launcher.md#meeting-planner) | In **Alt+R**, try `time: 09:00 New York to London, Tokyo` or `时间：北京、伦敦、纽约`. Use **Left/Right** for 15-minute steps, **Page Up/Down** for local days or **Shift+Page Up/Down** for weeks. **Home** resets the plan. |
| [Calculate a result](docs/launcher.md#arithmetic) | In **Alt+R**, try `sqrt(3^2 + 4^2)`, `avg(10,20,30) min to s` or `平方根（８１）米转厘米`. **Enter** copies the number. |
| [Convert an integer](docs/launcher.md#convert-an-integer) | In **Alt+R**, type `base: 255 to hex` or `进制：２５５转十六进制`. Press **Enter** to copy `0xFF`. |
| [Convert a meeting time](docs/launcher.md#world-clock) | Press **Alt+R** and enter `time: 2026-07-14 5:30pm Los Angeles to Tokyo` or `时间：明天 上午9点 北京到纽约`. **Enter** copies the destination time with its date and UTC offset. |
| [Check text contrast](docs/launcher.md#color-contrast) | In **Alt+R**, enter `contrast: #172554 on #dbeafe` or `对比度：＃７７７ ＃ｆｆｆ`. **Enter** copies the contrast ratio. Add `to AA` to [copy a passing text color](docs/launcher.md#find-a-passing-text-color). |
| [Pin a favorite app](docs/launcher.md#pin-an-application) | In **Alt+R**, highlight an application and press **Ctrl+P** or right-click it. From All, press **Ctrl+Shift+Tab** for Pinned. |
| [Compare two windows](docs/expose.md#compare-two-live-windows) | In **Alt+E**, press **F2** or **Shift+click** a window to hold it in view. Use the arrows to compare it with other matches. **Esc** restores the grid. |
| [Group windows by app](docs/window-switcher.md#group-windows-by-app) | Hold **Alt** after **Alt+Tab**, press **F3** and use **Tab** to browse apps. Backtick cycles through the windows on a card. |
| [Filter open windows](docs/window-switcher.md#find-a-window-while-switching) | Hold **Alt** after **Alt+Tab** and type `"sales report" -draft`. Release **Alt** to switch. With no matches, focus stays put. |
| [Isolate an app while switching](docs/window-switcher.md#isolate-the-highlighted-app) | Hold **Alt** in **Alt+Tab**. Highlight a window and press **F2** to see only that app. Press **F2** again to restore all matches. |
| [Arrange pinned apps](docs/launcher.md#arrange-pinned-applications) | Open **Alt+R**, press **Ctrl+Shift+Tab** for Pinned and move an app with **Ctrl+Up** or **Ctrl+Down**. |
| [Combine text copies](docs/clipboard.md#combine-text-copies) | In **Ctrl+Alt+V**, mark entries with **Ctrl+Space** or **Shift+click**. **Ctrl+A** adds all matching text. **Ctrl+R** reverses the selection. **Ctrl+Up/Down** moves a marked entry one place. Add **Shift** to [move it to the start or end](docs/clipboard.md#reorder-marked-copies). **F1**, **F2** and **F3** choose newlines, spaces or commas. [Use **F4** for tabs or **F5** for a CSV row](docs/clipboard.md#copy-a-table-row). [**F6** creates a JSON array](docs/clipboard.md#copy-a-json-array). **Enter** copies the marked texts in order. |
| [Clean up multiline text](docs/clipboard.md#join-lines-or-remove-shared-indentation) | In **Ctrl+Alt+V**, choose a multiline copy. **F1** joins lines, **F2** removes shared indentation and **F3** removes duplicate lines. **Enter** keeps the original. |
| [Copy a clean link](docs/clipboard.md#copy-a-clean-link-or-host) | Select a web link in **Ctrl+Alt+V**. **F1** removes recognized tracking fields when available. **F2** copies the host. **Enter** keeps the original. |
| [Explore Earth after sunset](docs/astronomy-wallpaper.md#earth-after-sunset) | Press **Ctrl+Alt+W**, search for **Earth** and apply it. Close the picker, drag the globe towards the night side and zoom in with the wheel. |
| [Find the Orion Nebula](docs/astronomy-wallpaper.md#find-a-constellation-or-nebula) | Press **Ctrl+Alt+W**, type `M42` and choose **Orion Nebula**. Close the picker, drag to orbit the 3D model and right-click to see its place in the Milky Way panorama. |
| [Browse wallpapers](docs/wallpaper.md#browse-by-category) | Open **Ctrl+Alt+W** and press **Ctrl+Tab** for Images, then again for Scenes. Type to filter the current category. |
| [Preview a time of day](docs/wallpaper.md#preview-a-time-of-day) | Open **Ctrl+Alt+W** and highlight a timed HEIC image. Click or drag along the timeline to preview an hour. Click **Live** to return to the running clock. |
| [Count days or shift a date](docs/launcher.md#calendar-dates) | Press **Alt+R** and try `date: 2024-060` for leap day, `date: 2024-01-31 +1mo +1wd`, [`date: end of next month +1wd`](docs/launcher.md#find-period-boundaries) or `日期：本周一到下周五`. [`date: weekdays last Sun to this Fri`](docs/launcher.md#count-weekdays-in-a-range) counts Monday through Friday. |
| [Copy a color](docs/clipboard.md#copy-a-color-in-another-format) | In **Ctrl+Alt+V**, select a color and use **F1** for HEX, **F2** for RGB or **F3** for HSL. **Enter** keeps the original text. |
| [Compare appearance settings](docs/ui-theme.md#appearance-settings) | Press **Alt+F10**, then **T**. Use **Ctrl+Tab** to switch categories and **Space** to preview a choice. |
| [Go to a setting](docs/launcher.md#find-a-control) | In **Alt+R**, search for `settings: bar size` and press **Enter**. Use the arrow keys to adjust it or **Esc** to return to your search. |
| [Browse a workspace’s windows](docs/tags-overview.md#browse-windows-on-one-workspace) | In **Alt+O**, highlight a workspace and press **F2**, or right-click its cell. **Enter** focuses a window and **Esc** returns to the grid. |
| [Find a workspace](docs/tags-overview.md#find-a-workspace) | Open **Alt+O**, type `title:"sales report" -draft` and use **Tab** to choose a workspace. **Ctrl+Tab** previews its matching windows. **Ctrl+Enter** restores and focuses your choice. |
| [Read one sender’s notifications](docs/notifications.md#browse-one-sender) | In **Alt+F11**, press **F4** on a message, then type to search that sender. **Esc** restores the previous view. |
| [Find a notification button](docs/notifications.md#notification-center) | In **Alt+F11**, press **Ctrl+F** and type `action:retry age:<1h` or `操作：重试 距今：＜１小时`. **Enter** invokes the highlighted button. |
| [Pause alerts for a meeting](docs/notifications.md#do-not-disturb) | In **Alt+F11**, press **F2** for 30 minutes of quiet. Press **Q** in the same panel to end it early. |
| [Copy a date](docs/calendar.md) | Press **Alt+F9**, select a day or use **Shift** with the arrow keys, then press **Enter** to copy it in ISO format. |
| [Copy a whole week](docs/calendar.md#select-a-whole-week) | In **Alt+F9**, press **W** or click a week number. Use **Ctrl+Up** or **Ctrl+Down** to change weeks and **Enter** to copy the range. |
| [Copy a month or quarter](docs/calendar.md#select-a-whole-month-or-quarter) | In **Alt+F9**, press **M** for the whole month or **Q** for the quarter. Use **Ctrl+Page Up** for the previous quarter, then **Enter** to copy the range. |
| [Browse a year](docs/calendar.md#browse-a-year) | In **Alt+F9**, press **Y** or click the month heading. Move with the arrow keys, use **Enter** to open a month or **Esc** to go back. |
| [Copy a date range](docs/calendar.md#copy-a-date-range) | In **Alt+F9**, press **Space** to mark a date, then use **Shift** with the arrow keys to extend the range. **Enter** copies both dates in chronological order. |
| [Find a control](docs/control-center.md#finding-controls) | Press **Alt+F10**, then **Ctrl+F**. Type `dnd` or `勿扰` and press **Enter** to toggle Do Not Disturb. |
| [Browse one app’s windows](docs/expose.md#seeing-one-application) | In **Alt+E**, highlight a window and press **Ctrl+Tab**. Press **Ctrl+Tab** again to restore your search and selection. |
| [Browse layout pages](docs/layout-picker.md#browse-layout-pages) | On a narrow screen, press **Alt+Space**, release **Alt** and use **Page Up** or **Page Down** to see the next set of layouts. |
| [Compare window layouts](docs/layout-picker.md#compare-two-layouts) | Press **Alt+Space**, release **Alt** and try **1–9**. Press **C** or **Ctrl+Tab** to pause and switch between the original and the preview. **Esc** restores the original. |
| [Browse occupied workspaces](docs/tags-overview.md) | Press **Alt+O**, then **Tab** to skip empty workspaces. Press **Enter** to switch. |
| [Change search scope](docs/launcher.md#search-scopes) | In **Alt+R**, type a name and press **Ctrl+Tab** to cycle through applications, windows and other results. |
| [Find alerts in a group](docs/notifications.md#notification-center) | In **Alt+F11**, press **U** for urgent messages or **A** for messages with actions. |
| [Move a focused window](docs/tags-overview.md) | Press **Alt+O**, select a workspace with the arrows and press **Shift+Enter**. Use **Enter** to follow or **Esc** to stay. |
| [Switch within one application](docs/window-switcher.md#windows-of-the-current-application) | Hold **Super** and tap **grave** (backtick). Inside **Alt+Tab**, backtick cycles through the highlighted app’s windows. |
| [Add or subtract quantities](docs/launcher.md#add-or-subtract-quantities) | In **Alt+R**, try `1h30min + 45min to min` or `２公里－３５０米转米`. **Enter** copies `135` or `1650`. |
| [Calculate a discount](docs/launcher.md#percentages-and-discounts) | In **Alt+R**, type `15% off 240` or `调整（２４０，－１５）`. Press **Enter** to copy `204`. |
| [Find a weekday within a month](docs/launcher.md#find-a-weekday-within-a-month) | Try `date: last Fri of month` in **Alt+R** for this month's last Friday, [`date: last Fri of 2024-02`](docs/launcher.md#look-up-a-specific-month) for February 2024 or `日期：本月最后一个工作日` for the last weekday (Monday through Friday). |
| [Find windows on several workspaces](docs/launcher.md#find-a-window-by-location-or-state) | In **Alt+R**, type `/is:multitag` or `窗口：状态：多工作区`. Use `/tagcount:2` or `窗口：工作区数：２` for exactly two workspaces. |
| [Find recent copies](docs/clipboard.md#find-copies-by-age) | In **Ctrl+Alt+V**, type `age:<15m` for items copied in the past 15 minutes. |
| [Calculate travel time, distance or speed](docs/launcher.md#calculate-travel-time-distance-or-speed) | In **Alt+R**, try `150 km at 60 km/h to min`, `90 km/h for 1h30min to km` or `５公里用时２５分钟转公里／小时`. |
| [Estimate a file transfer](docs/launcher.md#estimate-a-file-transfer) | In **Alt+R**, try `1 GB at 100 Mbps to s` or `８兆比特每秒持续１分３０秒转兆字节`. |
| [Find links by site](docs/clipboard.md#find-links-by-site) | In **Ctrl+Alt+V**, try `domain:example.org is:cleanable` to find links you can clean with **F1**. |
| [Convert units](docs/launcher.md#unit-conversions) | Press **Alt+R** and type `5 ft 10 in to cm`, `1小时30分转秒` or `90 km/h to m/s`. Press **Enter** to copy the number. |
| [Find a copied link](docs/clipboard.md#find-a-copy) | Press **Ctrl+Alt+V**, type `guide` and choose **Links** or press **Ctrl+Tab** twice. Press **Enter** to copy the selected link. |
| [Quiet one notification sender](docs/notifications.md#notification-center) | Press **Alt+F11**, select a message and press **m** for one hour of quiet. Press it again to resume. |
| [Find files](docs/file-workspace.md) | Press **Ctrl+F** in a folder or **Ctrl+Shift+F** for subfolders. Try `all: budget 2026 -draft` or `组合：预算 2026 -草稿`. |
| [Go to a line in Notes](docs/native-apps.md#go-to-line) | Press **Ctrl+G**, type `12` or `12:3` for a line and column, then press **Enter**. |
| [Navigate Markdown in Notes](docs/native-apps.md#document-outline) | Press **Ctrl+Shift+O**, search for a heading, then press **Enter** to jump to it. |

The table uses default bindings. Existing custom key tables stay in effect.

## Build and verify

JWM requires the normal Linux X11, Wayland, DRM/GBM, libinput, libseat, EGL/GL,
ALSA, D-Bus, and font/rendering development packages for your distribution.
The built-in MP4 recorder additionally requires the `ffmpeg` and `ffprobe`
executables (the `ffmpeg` package on Debian/Ubuntu).
The core workspace supports Rust 1.89 with its committed `Cargo.lock`. This minimum
is declared in `Cargo.toml` and checked in CI.

On Debian/Ubuntu releases with the required library versions,
`scripts/bootstrap_deps.sh` installs the native dependencies plus Rust via
rustup. It does not upgrade a distribution's GTK version:

```bash
bash scripts/bootstrap_deps.sh              # apt packages + Rust + default bar prerequisites
JWM_CN_MIRROR=1 bash scripts/bootstrap_deps.sh # China: rustup + cargo via rsproxy.cn
bash scripts/bootstrap_deps.sh --help       # options include --with-portal, --with-tauri, --cn
```

The default [`winit_softbuffer_bar`](bars/README.md#official-bar) uses
Winit with Cairo/Pango and Softbuffer software presentation. The optional
`relm_bar` requires GTK 4.14 or newer and libadwaita development files;
the source installer checks that prerequisite when Relm is selected.
The optional
[`gpui_kit_bar`](bars/gpui_kit_bar/README.md) uses Rust 1.100.
The installer runs Cargo in the bar directory so rustup selects its toolchain.
For optional Tauri bars, run
`bash scripts/bootstrap_deps.sh --with-tauri` and follow the
[WebKitGTK and frontend prerequisites](bars/README.md#optional-tauri-bars).

`--with-portal` (or `JWM_WITH_PORTAL=1`) adds the PipeWire headers needed by the
screencast portal. On non-Debian distros the script prints the required library
groups to map to your package manager. Then build:

```bash
cargo build --locked --release
cargo test --locked --lib --bins --tests
```

The release build produces `jwm`, `jwm-tool`, `jwm-support`, and `jwm-remote`.
Before starting a display backend, inspect the environment and configuration:

```bash
target/release/jwm --backend wayland-udev --doctor
target/release/jwm --backend x11rb --doctor --json
```

Doctor is the **daily-drive gate**: a blocking error means do not treat the
session as production-ready. See [hardware validation](docs/hardware-validation.md).

## Configure and run

To update a directory of projects from GitHub or an SSH host, see
[the repository updater](docs/git-update-all.md).

X11 and Wayland use separate files under `~/.config/jwm`. Prefer a Wayland
session for day-to-day use:

```bash
target/release/jwm --update-config
target/release/jwm --backend wayland-udev --check-config
target/release/jwm --backend x11rb --check-config

# Primary production session (also the CLI default when compiled in):
target/release/jwm --backend wayland-udev
# X11 compatibility:
target/release/jwm --backend x11rb
```

Supported backend names are `x11rb`, `xcb`, `wayland-udev`, `wayland-x11`, and
`wayland-winit`. See [startup and configuration](docs/startup.md) for aliases,
logging, benchmarking, restart behavior, and doctor output.

IPC `set_config` and `set_config_batch` apply the same whole-configuration
semantic validation before publishing hot-tunable values. A single update also
fails if an unrelated validation error would remain. Use a batch for correlated
hot-tunable changes that must become valid together; non-hot-tunable values must
be edited in the configuration file.

The installation helper builds JWM, the Eva voice service, the independent
`jwm-shell` host, and the selected status bar (`winit_softbuffer_bar` by default,
use `--bar` to choose another crate under `bars/`), installs
the session files (Wayland session recommended), and checks both configuration
templates against their last installed versions. The records are stored beside
each config as `.config_x11.toml.installed-defaults` and
`.config_wayland.toml.installed-defaults`. Existing configs without a record are
adopted unchanged. Values, comments, ordering, and user-added optional settings
keep the existing configuration. Added, removed, or renamed template fields
trigger a backup and replacement unless the config already has the new fields.
The replacement keeps user-added shortcuts such as Super+R when their key
combinations are free in both the old and new defaults. Missing configs are
created. The installer's `--gen-config` option uses this
same policy. To explicitly reset both files, run `jwm --gen-config`.
An ordinary reinstall keeps a customized `status_bar.name`; an explicit
`--bar NAME` also updates that setting in both files.

Eva follows the selected debug/release profile, jobs and build cache, and is
installed to the login user's `~/.local/bin/jwm-eva`. Existing `eva.toml` is
preserved. The installer enables and restarts the user service when the user
service manager and graphical session are active; otherwise it installs the
files and prints the commands to enable the service after login. Use `--skip-eva` to omit Eva, or
`--skip-jwm` for a bar-only installation. Eva can also be updated independently
with `bash scripts/install-eva.sh`; see [Eva setup](eva/README.md).

To update the file manager independently, run
`./scripts/install-jwm.sh --files-only`. This builds and installs
`jwm-files`, `jwm-contentd`, the `jwm-files-default` helper and the Files
desktop entry under `/usr/local`. It leaves JWM, the bar, Eva, Video, user
configuration and directory associations alone. Close all Files windows
and reopen Files to use the updated program. See [Files installation](docs/file-workspace.md#installation-and-application-menu-launcher).

The source installer includes native **JWM Notes** (`jwm-notes`) and
**JWM Image Viewer** (`jwm-image-viewer`). Both share the sidebars' Cairo/Pango
self-drawn GUI route, with native X11/Wayland windows and no GTK dependency.
Notes provides searchable, automatically saved notes and a UTF-8 code editor.
It includes find/replace with Unicode case and word modes, format-aware outlines,
and adjustable offline previews for Markdown, HTML, TSX/JSX and checksum manifests.
Markdown writing tools offer eight formatting actions, and F8 opens read-only
reading. Paste images with Ctrl+V, view pictures, audio waveforms and video
first frames inline, attach media and record voice notes. Media controls include
playback, pause, seeking and image zoom. External files use explicit saves.
Notebook notes autosave.
The viewer supports PNG, JPEG, WebP, GIF (first frame), BMP,
TIFF, ICO and portable bitmaps, with zoom, rotation, fullscreen, drag and drop,
and browsing adjacent images. See [native applications](docs/native-apps.md).

The source installer makes these the default text/image applications alongside
JWM Music and JWM Video for audio/video, only in JWM sessions.
It writes `~/.config/jwm-mimeapps.list` (or
`$XDG_CONFIG_HOME/jwm-mimeapps.list`), leaving the shared `mimeapps.list` and
Ubuntu/GNOME defaults unchanged. Existing unrelated JWM associations are kept;
a changed JWM-specific file is backed up as `jwm-mimeapps.list.bak`. Both X11
and Wayland session entries set `XDG_CURRENT_DESKTOP=jwm`; log out and select
the updated JWM session after installing if your current session lacks it.

The full source installer builds [JWM Desktop Clock](crates/jwm_desktop_clock/README.md)
when the GTK4, X11, JSON-GLib and ICU development libraries are available.
JWM starts a transparent clock behind application windows on each monitor.
All monitors share one countdown and alarm. Right-click a clock
to switch to Liquid Glass. Click the sunset, countdown or alarm controls to
choose a location, set a duration or schedule a reminder. Use
`jwm-desktop-clock --desktop-disable`
to hide it or `--desktop-enable` to restore it. Wayland desktop mode also
requires `gtk4-layer-shell-0` at build time.

The source installer also builds **JWM Files**, its index service
`jwm-contentd`, and the native `jwm-video` executable used to reopen Knowledge
citations with selected audio or subtitle tracks. These use the checked-out
source and each crate's lockfile. The Debian/Ubuntu bootstrap installs the
GStreamer development libraries and playback plugins, Poppler tools, and qpdf.

JWM can initialize **JWM Files** as its local-folder default when a JWM session
starts and Files is installed. The folder preference lives in `jwm-mimeapps.list`.
Existing user directory choices take precedence. Turning automatic association
off, or selecting another manager later, persists across restarts, logins and
upgrades; explicitly enable Files to choose it again.
See [JWM Files defaults](docs/file-workspace.md#automatic-default-in-a-jwm-session)
for the session scope and recovery commands.

```bash
scripts/install-jwm.sh --help
```

If a transparent Tauri bar develops old glyph trails or pale rectangles during
metric updates with WebKitGTK 2.50.4 or 2.52.3, see the [upstream bitmap-copy fix and native
regression test](vendor/webkitgtk/README.md). This is a WebKit backing-store bug;
changing CSS opacity or clearing the GTK window does not fix its source pixels.
WebKitGTK 2.52.6 includes the fix. The bar installer preserves an installed
private runtime through its launcher when rebuilding a Tauri frontend.
All six Linux `tauri_*_bar` builds require the `pkg-config` WebKitGTK development
SDK to be version 2.52.6 or newer; older or missing SDKs fail before the Tauri
build proceeds.

All 29 status-bar frontends can keep their own top bar while JWM supervises one
`jwm-shell` process for the shared left, right and bottom panels. These panels
are enabled by default in hover mode; changing `status_bar.name`
then replaces only the top bar. See the [configuration and rollback guide](docs/shared-desktop-shell.md)
and [implementation acceptance record](docs/shared-shell-delivery.md). Native
Wayland physical-output acceptance is tracked separately from nested tests.

The source installer copies a static PNG and two 24-hour HEIC scenes (cloud sea and alpine lake) into
`~/.config/jwm/wallpapers/` (or `$XDG_CONFIG_HOME/jwm/wallpapers/`). Open the
wallpaper picker with **Alt+Ctrl+W**. Highlight either HEIC and use **←** and **→**
to preview different hours. Press **F6** once from local time to play a day
in one hour. **Enter** applies the scene with the selected clock.
Choose **Import 24-hour wallpaper folder…** to pack 24 images into a
[time-based Dynamic Desktop HEIC](docs/wallpaper.md#24-hour-dynamic-desktop).
To install or refresh the bundled wallpapers without compiling, run

```bash
bash scripts/install-wallpapers.sh
bash scripts/test-wallpaper-install.sh  # offline regression test
```

Reinstalls update JWM-managed images only while their content is unchanged;
custom or edited images are never replaced, and existing wallpaper settings are
preserved. See [wallpaper installation](docs/wallpaper.md#bundled-wallpapers).

The installer uses `CARGO_TARGET_DIR` when set (relative paths are resolved from
the project root), otherwise `target/`. Native bar installation uses a separate
`bar-install/<bar>` cache and the bar's committed dependency lock. If Cargo
reports a missing generated XCB source such as `out/randr.rs`, the helper cleans
only XCB artifacts for the selected build profile and retries once. Other build
failures retain their exit status.

Native bars need only the default bootstrap dependencies. Selecting a Tauri web
bar also needs the Tauri 2 Linux libraries (`bootstrap_deps.sh --with-tauri`) and
builds its frontend: React/Solid/Svelte/Vue variants require Node.js plus
`pnpm`; Leptos/Yew variants require `trunk`, Tauri CLI 2, and the
`wasm32-unknown-unknown` Rust target. The helper checks these prerequisites up
front and prints the exact install command for anything missing.

The source installer rejects unknown options, missing option values, and
non-positive or malformed `--jobs` values before building or installing.
The bridge activation file uses the target login user's data directory when
run through sudo. Both the bridge and portal installers honor an absolute
`XDG_DATA_HOME`; the portal also honors an absolute `XDG_CONFIG_HOME`.
After installing the bridge, the installer reloads a replaced `jwm-bridge`
process belonging to the desktop user. Replacing its executable alone leaves
the old D-Bus owner running and can make applications wait 25 seconds during
notification discovery. Other notification servers and an already-current
bridge are left alone; staged release installs never touch the live session.

### NVIDIA DRM KMS and blank Tauri bars

Enable NVIDIA DRM kernel modesetting before using the physical Wayland backend.
The setting also matters under X11: WebKit's DMA-BUF renderer needs working GBM
buffer allocation. With NVIDIA DRM KMS disabled, a Tauri bar can start, map its
transparent window and initialize its frontend, yet display no contents. A
verified NVIDIA 570 / WebKitGTK 2.50.4 case fell back to Mesa's `kms_swrast`
allocator and logged:

```text
KMS: DRM_IOCTL_MODE_CREATE_DUMB failed: Permission denied
Failed to create GBM buffer of size 2550x42: Permission denied
```

This error alone does not establish missing user/group permissions: it can occur
even when the login user already has read/write ACLs on the DRM devices. Check
the **loaded** NVIDIA module setting:

```bash
sudo cat /sys/module/nvidia_drm/parameters/modeset
```

`Y` means enabled; `N` means disabled. If the path is absent, first check that
the NVIDIA DRM module and driver are installed and loaded. NVIDIA documents the
[GBM requirement for DRM KMS](https://bugs.webkit.org/show_bug.cgi?id=261874#c66)
and the [persistent activation steps](https://nvidia.custhelp.com/app/answers/detail/a_id/5737).

On Debian/Ubuntu with `initramfs-tools`, first resolve any conflicting NVIDIA
`modeset=0` module option or `nvidia-drm.modeset=0` / `nomodeset` kernel argument.
Then add the module option and rebuild the initramfs for installed kernels:

```bash
echo 'options nvidia-drm modeset=1' | sudo tee /etc/modprobe.d/nvidia-drm-modeset.conf
sudo update-initramfs -u -k all
```

If you edited GRUB's kernel arguments, also run `sudo update-grub`. Save your
work and reboot the machine to load the new module setting:

```bash
sudo reboot
```

After reboot, repeat the `sudo cat` check above and confirm `Y`. Restarting JWM
or logging out alone does not reload the NVIDIA module. Recheck WebKit rendering
after enabling KMS; this setting does not rule out other driver/GBM problems.

For compatibility, JWM defaults to `WEBKIT_DMABUF_RENDERER_FORCE_SHM=1` for
managed Tauri bars in NVIDIA X11 sessions. This retains WebKit's accelerated
compositor and transfers frames through shared memory. Enabling KMS does not
automatically remove this compatibility default. To test the DMA-BUF hardware
transport after confirming `Y`, set `WEBKIT_DMABUF_RENDERER_FORCE_SHM=0` in the
environment used to launch a future JWM X11 session. See the
[bar transport and override notes](bars/README.md#official-bar).

## Control JWM

Native Wayland touchpad settings and per-device diagnostics are documented in
[touchpad input](docs/touchpad-input.md); use `jwm-tool msg get_inputs` to see
requested, supported and effective settings. Workspace swipe behavior is
documented in [touchpad gestures](docs/touchpad-gestures.md).

`jwm-tool` sends typed JSON commands and queries over JWM's private Unix socket:

```bash
jwm-tool msg get_windows
jwm-tool msg get_show_bar
jwm-tool msg get_vf
jwm-tool msg get_cp
jwm-tool msg get_pl
jwm-tool msg view --args '{"tag":2}'
jwm-tool msg setlayout --args '{"layout":"scrolling"}'
jwm-tool msg spawn --args '{"cmd":["alacritty"]}'
jwm-tool msg '' --subscribe 'window,tag,layout,bar'
jwm-tool health
jwm-tool health --json
jwm-tool capabilities --json
```

`get_show_bar` occupancy JSON includes `tag`, `prev_tag`, `layout`, `gap`,
`mfact`, `nmaster`, and `selected_id`.
It also includes `sel_tags`, `previous_tags`, and `active_tags`.
It also includes `window_count`.
It also includes `on_view_count`.
It also includes `floating_count`.
It also includes `minimized_count`.
It also includes `sticky_count`.
It also includes `urgent_count`.
It also includes `fullscreen_count`.
It also includes `pip_count`.
It also includes `maximized_count`.
It also includes `above_count`.
It also includes `below_count`.
It also includes `scratchpad_count`.
It also includes `tabbed_count`.
It also includes `dock_count`.
It also includes `desktop_count`.
It also includes `never_focus_count`.
It also includes `skip_taskbar_count`.
It also includes `skip_pager_count`.
It also includes `no_decorations_count`.
It also includes `drag_float_count`.
It also includes `swallowed_count`.
It also includes `demands_attention_count`.
It also includes `fixed_count`.
It also includes `strut_count`.
It also includes `maximize_promoted_count`.
It also includes `status_bar_count`.
It also includes `prev_layout`.
It also includes `closed_placement_count`.
`jwm-tool health` also prints a compact `closed_placement` line from
`get_status.closed_placement` (`get_cp`).
It also prints a compact `prev_layout` line from `get_status.prev_layout`
(`get_pl`).
It also prints compact `cfact` / `gaps` / `mfact` / `nmaster` lines from the
matching `get_status` nests.
It also prints a compact `layout` line from `get_status.layout` (`get_lt`).
It also prints a compact `tabs` line from `get_status.tabs` (`get_tab`).
It also prints a compact `selected` line from `get_status.selected` (`get_sel`).
It also prints a compact `struts` line from `get_status.struts` (`get_strut`).
It also prints a compact `scratchpads` line from `get_status.scratchpads` (`get_pads`).
It also prints a compact `focused` line from `get_status.focused` (`get_fw`).
It also prints a compact `monitors` line from `get_status.monitors` (`get_mons`).
It also prints a compact `workspaces` line from `get_status.workspaces` (`get_ws`).
It also prints a compact `windows` line from `get_status.windows` (`get_wins`).
It also prints a compact `tree` line from `get_status.tree` (`get_tree`).
It also prints a compact `effects` line from `get_status.effects` (`get_fx`).
It also prints a compact `mic` line from `get_status.mic` (`get_mute`).
It also prints a compact `bench` line from `get_status.bench` (`get_bench`, `get_bm`).
It also prints a compact `floating` line from `get_status.floating`.
It also prints a compact `minimized` line from `get_status.minimized`.
It also prints a compact `sticky` line from `get_status.sticky`.
It also prints a compact `urgent` line from `get_status.urgent`.
It also prints a compact `fullscreen` line from `get_status.fullscreen`.
It also prints a compact `pip` line from `get_status.pip`.
It also prints a compact `notifications` line from `get_status.notifications` (`get_notif`).
It also prints a compact `blur` line from `get_status.blur`.
It also prints a compact `hdr` line from `get_status.hdr`.
It also prints a compact `dnd` line from `get_status.dnd` (`get_dnd`).
It also prints a compact `system_ui` line from `get_status.system_ui` (`get_ui`).
It also prints a compact `idle` line from `get_status.idle` (`get_idl`).
It also prints a compact `clipboard` line from `get_status.clipboard` (`get_clip`).
It also prints a compact `session_lock` line from `get_status.session_lock` (`get_lock`).
It also prints a compact `tearing` line from `get_status.tearing` (`get_th`).
It also prints a compact `xwayland` line from `get_status.xwayland` (`get_xw`).
It also prints a compact `scrolling` line from `get_status.scrolling` (`get_scroll`).
It also prints a compact `color_management` line from `get_status.color_management` (`get_cm`).
It also prints a compact `night_light` line from `get_status.night_light` (`get_nl`).
It also prints a compact `magnifier` line from `get_status.magnifier` (`get_mag`).
It also prints a compact `peek` line from `get_status.peek` (`get_pk`).
It also prints a compact `expose` line from `get_status.expose`.
It also prints a compact `gesture` line from `get_status.gesture` (`get_gest`).
It also prints a compact `wayland` line from `get_status.wayland` (`get_wl`).
It also prints a compact `recording` line from `get_status.recording` (`get_rec`).
It also prints a compact `audio_recording` line from `get_status.audio_recording` (`get_arec`).
It also prints a compact `capture` line from `get_status.capture` (`get_cap`).
It also prints a compact `waterlily` line from `get_status.waterlily` (`get_wly`).
It also prints a compact `audio` line from `get_status.audio` (`get_devices`).
It also prints a compact `wallpaper` line from `get_status.wallpaper` (`get_wall`).
It also prints a compact `bluetooth` line from `get_status.bluetooth` (`get_bt`).
It also prints a compact `resources` line from `get_status.resources` (`get_res`).
It also prints a compact `connectivity` line from `get_status.connectivity` (`get_conn`).
It also prints a compact `power` line from `get_status.power`.
It also prints a compact `media` line from `get_status.media`.
It also prints a compact `version_info` line from `get_status.version_info`.
It also prints a compact `metrics` line from `get_status.metrics`.
It also prints a compact `ipc_caps` line from `get_status.capabilities`.

Malformed JSON, invalid argument types, overflow, empty spawn commands, unknown
commands, and `{ "success": false }` responses produce a non-zero exit status,
so the tool is safe to use from scripts.

A subscription is acknowledged before the event stream starts with
`{"success": true, "data": {"unknown_topics": [...], "subscribed": [...],
"dropped": [...], "dropped_total": N}}`. These fields are additive — the
acknowledgement used to carry no data — so a client that ignores `data` is
unaffected. `unknown_topics` lists up to 16 requested topics whose first `/`
segment is not a registered subscription topic (see `subscription_topics` in
`get_capabilities`), such as a mistyped `windows`: they are kept, but no event
can ever match them. `subscribed` is the list the server stored, trimmed and
deduplicated, in request order (`bar` is stored as `monitor/bar`,
`workspace` as `tag`). `dropped` names up to 16 topics it did not
store as `{"topic": ..., "reason": ...}` entries, the reason being `empty`,
`too_long` (over 128 bytes), `duplicate` or `limit` (past 64 topics), and
`dropped_total` counts every dropped topic, including those past the first 16.

`health` is a backend-neutral live snapshot of the running JWM instance. Its
versioned JSON includes the actual selected backend, uptime, configuration
health, window/monitor/workspace counts, active features, and compositor metrics
when the backend exposes them. `capabilities` discovers the supported IPC
commands, queries, and subscription topics. The older `jwm-tool status` command
retains its existing meaning: it reports the optional process supervisor rather
than querying JWM's live IPC socket.

`save_session` writes a private, atomic snapshot under
`$XDG_STATE_HOME/jwm/session.json` (normally
`~/.local/state/jwm/session.json`); restore also recognizes the legacy cache
location. `restore_session` reapplies monitor, tag, per-monitor tiling order,
and floating-window state.

## Create a support bundle

`jwm-support` combines the offline startup doctor with optional live health and
capability queries in a versioned JSON document:

```bash
jwm-support --backend wayland-udev --output jwm-support.json
jwm-support --backend x11rb --offline --output jwm-support.json
jwm-support --strict --compact > jwm-support.json
```

File output is private (`0600`) and atomically replaced. The collector uses a
small environment allowlist and redacts configuration, executable, runtime,
and IPC error details; it excludes HOME, PATH, D-Bus addresses, process command
lines, window titles, and arbitrary environment variables. Review
[support bundles](docs/support-bundles.md) before attaching a
report to a public issue.

## Share one terminal tab with people and agents

Keep a Codex tab running in Frost and open the same live process in Anvil,
Forge, Ember and Aether. Any of the five can host. On Linux, use the existing
terminal phone service or start `jwm-remote terminal session serve --allow-input`
in a separate terminal. Omit `--allow-input` for viewing and proposals only.

**From the tab menu**, right-click the source tab and choose **Share to Pool /
Manage…**. Check the selected pane and preview. For editing, choose `3`, type
`edit` to confirm and press Enter to accept the default name. The management
page shows online names, input focus, proposal count and time left. Click
**5** to open missing mirrors, or choose **Ember** for one new Ember window.
You can also use the arrow keys and Enter, or type the number or app name.
Keep the source tab open. To join, choose **Probe Session Pool…** on another tab.
Press **/** to filter by title, app, access or availability. For example,
`app:frost role:edit is:free` finds Frost shares with editing access and room
for another connection. Use **m** to select across pages, **s** to review
and **o** to open up to eight sessions in separate windows. **r** keeps
available selections with the same source, publication and permissions.
Use `jterm-phone session probe --filter 'app:frost is:free' --json` in
scripts or apply the same filter to `session pool`.

With a paired desktop, publish for viewing (**v**), proposals (**t**) or
editing (**w**). Check the device name before confirming. One publication
supports up to four concurrent mirrors when both ends are updated.
Individual invitation files still allow one connection at a time.
**x** withdraws the publication while keeping local mirrors connected.

Each mirror can reuse unchanged rows as output scrolls. Updated editors and
agents can receive the next screen with the input receipt, saving a round
trip. Older peers keep their existing synchronization mode. Scripts reading
`watch` or `agent` still receive complete JSON snapshots.

### Open the other four terminals from the command line

Use another shell on the same graphical desktop under the same Linux account.
`jterm-phone session` is shorthand for `jwm-remote terminal session`.
Run `jterm-phone session list` and match the app, window PID and pane number.
If several tabs share a PID, check the preview in the source tab menu.
Replace `PANE_ID` below with the chosen pane's ID. This Bash example uses
`jq` and grants command execution as the source user for up to two hours.
Use `--role view` for read-only access or `--role propose` for suggestions.

```bash
pane='PANE_ID'
sid=$(jterm-phone session share "$pane" --role edit --minutes 120 \
  --title 'Frost · Codex' --json | jq -er '.id') &&
  jterm-phone session open "$sid" --json
```

If `share` reports `terminal busy`, refresh `jterm-phone session list` and
retry sharing only if the pane is still unshared. With one local share,
`jterm-phone session open` is enough to restore missing windows. With several,
pass a unique source app, session ID or unambiguous prefix of six or more
characters. Check the connections without printing terminal output or drafts.

```bash
jterm-phone session status "$sid" --json
```

Look for Anvil, Forge, Ember and Aether in `members`. The default `--to missing`
skips online display names, including relay guests with matching names. Names
are self-reported. Use `--to ember` to force a new Ember window or `--to all`
for four new ones. The JSON report lists `opened` processes and `failed`
launches, plus `skipped` and `pending` when present. Give pending windows a
moment to join and check `status` before retrying.

Check the top bar before typing. In an editable mirror, keys go directly to
the source process. **Ctrl+O** shows members and shortcuts. Press **Tab** on
that page to block terminal input from this window while keeping proposals
available. Press **Esc** to return. This local setting survives reconnection
and leaves everyone else's permissions unchanged. **Ctrl+T**
reserves shared input until release, disconnect or 30 seconds without typing.
**Ctrl+G** toggles the proposal board. **Ctrl+Q** detaches one mirror.
Use **Ctrl+]** if the terminal intercepts Ctrl+Q.
`jterm-phone session stop "$sid"` ends the share and keeps the source running.
Mirrors try to rejoin for 15 seconds after a connection loss. Check the
recovered screen and press Ctrl+G to resume.

**Ctrl+N** replays recent screens, including full-screen programs that have
already exited. Step with ← and → or use **/** to search across all retained
frames. Press Enter to jump to the original row and column. Ctrl+F searches
just the current frame. Esc returns from replay to live output. Each window
keeps up to two minutes or 256 frames in memory with a budget of about 8 MiB.
Replay pauses capture. Ctrl+U clears older frames outside search.

**Ctrl+B** freezes the local viewport while the source and other mirrors
keep running. Use the arrows to scroll, PgUp to load older history and
End or Esc to return to live output. **Ctrl+F** searches this view or the
live grid, up to 1024 rows. Tab toggles ASCII case matching. Use ↑ and ↓
to select a match and Ctrl+Y to quote the full line into an empty proposal
draft. Check the draft before pressing Enter to publish it.

**Ctrl+P** opens a list of proposals, newest first. Enter opens the selected
proposal on the board. Ctrl+Y copies it into an empty draft. Neither action
sends terminal input. Esc closes the list. When returning to direct input,
wait for the live header before typing. Keys buffered during the transition
are discarded. Editable mirrors support modified arrows such as Shift+Left,
function keys and Alt+letter on current terminal builds.

To reserve input for one connected editor, open **g** then **w** on the
source management page. Check their connection number against **Ctrl+O**
on the mirror and confirm with `writer`. Choose **a** and type `edit` on
the members page to let editors take turns again. Disconnecting the writer
automatically pauses shared input. Assigning a writer keeps a pause in force.

From the source management page, choose **g** then **l** to block new joins
and reconnects. Existing members keep their permissions. Select a connection
by number and confirm with `remove` to disconnect it. Use **u** then `open`
on the members page to reopen access. Valid invitations and publications
will work again, including for previously removed members.

To keep the screen and proposals live while taking back shared input, run
`jterm-phone session pause "$sid"` or select **p** in the management tab.
The local keyboard and paired phone remain independent. Choose **u** and
confirm with `edit`, or run `jterm-phone session resume "$sid"`. Check the
restored mirror and press Ctrl+G before typing. Use **+** or
`jterm-phone session extend "$sid" --minutes 30` to add time to a live share.
Up to 24 hours may remain. Existing invitations follow the new expiry.

The `join` command opens the board and `agent` streams JSON in both directions.
You can also issue a separate, revocable invitation to each relay guest. See
[五终端共享会话](docs/terminal-session.zh-CN.md) for pane selection, JWM tiling
and relay setup.

## Control terminal tabs from a phone

A single mobile page can list live Anvil, Forge, Ember, Frost and Aether
tabs on multiple Linux machines. The phone receives a bounded text grid.
Input targets the selected PTY even when another desktop window has focus.
Scroll away from the latest output or tap **历史** to browse the terminal's
retained history. New output won't move your reading position. Tap the
magnifier to search the loaded rows, then **回到实时** for a fresh frame.
Review the live target before enabling input. For **Shift+Left**, tap
**组合 → Shift → ←**. Stack **Ctrl**, **Alt** and **Shift** in any order.
The next key releases them. Tap **连续** to keep them selected for several
keys, or hold a modifier with one finger and tap a key with another.
The keyboard menu also pins arrows and paging controls. See the
[phone keyboard guide](docs/terminal-remote.zh-CN.md#组合键) for examples
and compatibility with older windows.

Use updated terminal binaries. Start with read-only access on trusted Wi-Fi.

```bash
jwm-remote terminal serve --apps all --allow-lan
```

Add `--allow-input` to allow commands as the terminal owner. Confirm the
target on the phone before typing. The command works on Wayland and X11.
On X11, `--gui` shows the QR code and a stop control. For one bookmark
across several machines, use `terminal invite` and `terminal host` with a
dedicated JWM phone route. See [五终端手机遥控](docs/terminal-remote.zh-CN.md).
With the updated binary on your PATH, `scripts/jterm-phone` guides you
through sharing, invitations and revocation in Chinese.

On a JWM X11 desktop with automatic phone access already enabled, use the
existing relay and HTTPS port with a second, terminal-only browser pairing.
Run the upgraded desktop service, then open the local management window.

```bash
jwm-remote terminal access manage
```

The phone bookmarks `/terminal/connect` on the same origin as the desktop
bookmark `/connect`. The terminal service starts at login after pairing.
`terminal access status` shows the address and permissions. `disable` stops
automatic sharing and retains the pairing. `forget` removes it. To allow
terminals while JWM stays locked, explicitly choose that permission during
setup. The PC must stay awake, signed in and online.

## Control JWM from a phone

The [native iPhone and iPad app](ios/README.md) uses the same desktop
sharing window and permissions as the phone browser. Build it in Xcode 16
or later for iOS 17 or later. With control enabled, tap **键盘** for
live typing. Switch languages with the iOS globe key and select Chinese
candidates on the phone. Use **整行** to review a line before sending it
without pressing Enter on the desktop.

On the X11 desktop, open **Remote Control** and press **Ctrl+P**. Choose
**Trusted Wi-Fi** on the same network or **Internet relay** for mobile data.
The relay needs a [phone port](docs/remote-control.md#phone-relay). Use
**Test phone relay…** to check HTTPS without sharing the screen. On a
multi-monitor desktop, choose one screen or the whole desktop. Select
**View only** (default) or **Allow control** for this session.

Scan the QR code and verify the HTTPS certificate. **Internet relay**
pairs this browser automatically. Bookmark the resulting page to reconnect
to the same computer. Use **One-time relay** or **Trusted Wi-Fi** for an
eight-digit PIN session. Tap the power icon at the upper left to disconnect.
Stop sharing on the computer, or use **Forget paired phone** to revoke
access. **Reopen** lets you share a saved display again after confirming
this session’s permissions.

With control enabled, swipe with one or two fingers to scroll a page or
terminal at any zoom level. In portrait, you can also swipe in the scroll
area below the picture without covering the text or sending a click.
Swipe down to read earlier output. For one-handed zoom, slide from the
percentage or magnifying glass onto the desktop map. Lift to zoom in
or slide back to cancel. You can also pinch from 1× to 5×, then lift
your fingers before scrolling. Tap **平移** to move the magnified view
and **平移中** to resume scrolling. Tap the percentage to return to 1×.

Tap **拖动** to drag once. In **触控板**, use a long stroke to move
the crosshair, then a short one to fine-tune your aim. Tap to click
or swipe with two fingers to scroll there. On JWM, swipe
left or right with three fingers to switch workspaces by default. Tap the
device name or the info icon to see the configured gestures.

For fullscreen reading, tap **阅读**. Swipe to scroll Frost or a page.
The tools hide as soon as you swipe. Tap anywhere to bring them back
without clicking on the computer. Choose **铺满** to fill the screen
or **退出** to return to the controls. The four-corners button keeps
desktop clicks available in fullscreen when you have control.

Tap **快捷键** or **更多** above the keyboard for navigation and editing shortcuts. Copy
and paste use the remote computer's clipboard. With the browser's
[clipboard permission](docs/remote-control.md#optional-browser-permissions)
enabled, tap **传输 → 从电脑复制到手机** to copy text to the phone.

This terminal command starts a controllable session on a trusted LAN.

```bash
jwm-remote phone --allow-lan --allow-input
```

For a configured relay, supply your own phone ID, address and relay key path.

```bash
jwm-remote phone --relay home@relay.example.org:48221 --relay-key-file relay.key --remember --allow-input
```

Add `--gui` to either command for a pairing window. Omit `--allow-input`
for viewing only. Keep the relay key off the phone. Press **Ctrl+C** in
the terminal to stop.
[Pairing and gestures](docs/remote-control.md#phone-browser)
· [手机遥控指南](docs/remote-phone.zh-CN.md)

## Remote control between JWM desktops

If you can SSH to the other machine, one command is enough. It starts a
loopback-only host there for this session, with a fresh key handed over the
SSH channel, and opens it here through an SSH tunnel:

```bash
jwm-remote ssh user@desktop --wayland-desktop --grab-input   # JWM Wayland
jwm-remote ssh user@desktop --grab-input                     # X11
jwm-remote ssh user@desktop --grab-input --monitor DP-0
jwm-remote ssh user@desktop --receive-clipboard     # copy there, paste here
```

Choose **SSH · Wayland** in the connection picker or add `--wayland-desktop`
to request a remote JWM Wayland session. On the computer being shared, press
**Ctrl+Shift+F12** on its keyboard within 30 seconds to approve, **Esc** to
decline, or **Ctrl+Shift+F12** again to stop. SSH viewing also needs approval.
The local viewer follows your current desktop automatically.

Click the viewer to take control. Press **Ctrl+Super+F12** (Super is the Win
key) to release the local keyboard and pointer.

Press **Super+R** in JWM or open **Remote Control** from the launcher.
Existing shortcuts take priority. Type to search, then press **Enter** to
connect or **Ctrl+Enter** for one view-only session with clipboard sharing
off. Press **F3** to [receive new remote copies](docs/remote-control.md#clipboard-sharing)
while keeping your local clipboard private. Press **F4** for two-way copy
and paste. This may send your current clipboard when you connect.
Both shortcuts apply to one connection and require desktop permission.
**F1** shows the shortcuts. **F5** checks which saved relay IDs
are ready or busy. Older relays report only online or offline.
Use **F2** to diagnose or manage
a saved connection and **Left/Right** to adjust its image quality.
Combine search terms with `is:ready`, `is:busy`, `is:online`, `is:offline` or `is:unknown` to
filter saved computers by the last relay check. Try `in:saved via:relay`
to find saved relay connections or `in:tools phone` to start phone sharing.
See the [Remote Control Hub guide](docs/remote-control.md#remote-control-hub).

For [multiple monitors](docs/remote-control.md#multiple-displays-over-a-relay),
choose **Shared displays → All displays** on the host. In the viewer, use
**Displays** at the top center or press **Super+Shift+R** to switch.

Closing the SSH viewer stops its temporary host. Both machines need compatible
`jwm-remote` versions.

**Adding a desktop to your relay?** In Remote Control, press **Ctrl+J**
on the controller and choose **Invite a new desktop…**. Transfer the
encrypted `.jwminvite` and its passphrase separately. On the new computer,
press **Ctrl+J**, choose **Join as a desktop…** and review the sharing
options. Joining leaves the desktop private until you start sharing.
[Add a computer](docs/remote-control.md#add-a-computer) ·
[新电脑加入指南](docs/remote-onboarding.zh-CN.md)

For a standalone X11 build, use the [desktop and server packages](docs/remote-packages.zh-CN.md).
The desktop installer needs no administrator access. The server package
keeps relay keys and phone routes outside the archive.

**Moving to a new controller?** In Remote Control, choose **Back up** (Ctrl+B)
on the old machine. Copy the encrypted `.jwmremote` file to Downloads on the new
machine and choose **Restore** (Ctrl+R). One passphrase restores all saved
desktops for that relay. [Controller migration](docs/remote-control.md#move-to-another-controller) ·
[换机指南](docs/remote-relay-server.zh-CN.md#控制端换机)

**On different networks, including behind NAT**, run a private relay on a
server both desktops can reach. Both desktops connect outbound. Generate two
different keys with `jwm-remote keygen --output PATH`. Share `relay.key` with
all three machines and keep `desktop.key` on the two desktops only.
[Setup and key distribution](docs/remote-control.md#internet-relay) ·
[Ubuntu 公网中继部署指南](docs/remote-relay-server.zh-CN.md)

```bash
# Public server
jwm-remote relay --listen 0.0.0.0:48221 --relay-key-file relay.key
# Desktop being shared
jwm-remote host --relay home@relay.example.org --relay-key-file relay.key --key-file desktop.key --allow-input
# Viewer, after the host registers
jwm-remote connect --relay home@relay.example.org --relay-key-file relay.key --key-file desktop.key --grab-input
```

Replace `relay.example.org` with your server. The Remote Control Hub also
supports **Add connection… → Internet relay**.

**On a trusted LAN**, generate and securely copy one private key, explicitly
expose the host on the LAN, then connect from the other JWM machine:

```bash
# Managed release bundle only; source installs already use /usr/local/bin.
export PATH="/usr/local/lib/jwm/current/bin:$PATH"

jwm-remote keygen --output ~/.config/jwm/remote.key
jwm-remote host --listen 0.0.0.0:48221 --allow-lan --allow-input \
  --key-file ~/.config/jwm/remote.key
jwm-remote connect 192.168.1.50:48221 --grab-input \
  --key-file ~/.config/jwm/remote.key
```

Direct and relayed desktop sessions use transport v3 with an ephemeral Noise handshake to protect
independent ChaCha20-Poly1305 traffic keys. Later PSK disclosure alone does not
reveal recorded v3 sessions, but a compromised key still permits impersonation:
rotate it, or use the independently authenticated SSH channel. See the complete setup, security boundary, tuning, and
current limits in [JWM remote control](docs/remote-control.md).

Experimental [native Wayland seamless input](docs/remote-seamless-input.md#experimental-native-wayland-jwm-udev)
is a separate, default-off JWM udev mode, not general Wayland support. Its
nonrenewable budget defaults to 30 seconds. Longer sessions require both the
client's explicit `--wayland-control-duration SECONDS` and the host's independent
`--max-wayland-control-duration SECONDS` approval (30 through 300 seconds); the guide gives complete
commands and protocol requirements. A larger host limit never increases a
client's request, and requests over that limit are refused. Both helpers must
use application protocol v35. Software tests are not physical-desktop acceptance.

The default modifier is Alt (`Mod1`). Useful built-in bindings include:

| Binding | Action |
| --- | --- |
| Alt+Shift+Return | Launch terminal |
| Alt+R | [Search apps and windows](docs/launcher.md). Type `/` for windows or try `/screen:other tag:3 is:minimized` |
| Alt+F11 | [Notification history](docs/notifications.md). Press Ctrl+F or `/` and try `app:mail has:actions` |
| Alt+Control+V | [Clipboard history](docs/clipboard.md). Ctrl+P pins a copy. Find pinned screenshots with `is:pinned type:image`. Ctrl+Shift+Delete offers to clear unpinned entries |
| Alt+Shift+R | Restart JWM; X11 preserves live windows’ tags, output placement, and [per-tag layouts](docs/restart-state.md) |
| Alt+Control+Escape | Lock screen |
| Alt+Shift+Escape | Session menu; logging out requires confirmation |
| Alt+Control+O | Display layout |
| Alt+Shift+F1–F9 | Send the focused window to tag 1–9 on the next unlocked monitor and keep both current views |
| Alt+F10 / Alt+Shift+F10 | Control center / Bluetooth picker |
| Alt+Control+Shift+M / V | Open the music / video library |
| Alt+Control+Shift+, / . | [Exchange all tags, windows and layouts](docs/monitor-swap.md) with the previous / next monitor; stay on this output |
| Ctrl+Super+F12 | Toggle keyboard shortcut passthrough for the focused remote desktop window |
| Super+Shift+B | Toggle enabled shared sidebars between auto-hide and pinned mode; save the selection |
| Alt+S / Alt+Shift+S | Interactive / immediate desktop screenshot |
| Alt+Control+R | Interactively choose a source and start/stop screen recording |
| Print / Shift+Print | Interactive / immediate desktop screenshot |
| Control+Print | Start/stop screen recording |
| Control+Shift+Print | Move, resize, or replace the active recording source |
| XF86AudioMicMute | Toggle the default microphone's mute (labeled OSD confirms) |
| Alt+Shift+C | Close focused client |
| Alt+N | Minimize focused client |
| Alt+Control+N | Choose a minimized window to restore; Enter or click restores it, Escape cancels |
| Alt+Control+Return | Toggle maximize for the focused tiled or floating window |
| Alt+Control+Space | Toggle the focused window between tiled and floating |
| Alt+Control+Left / Right | Shrink / grow focused window width (2.5%) |
| Alt+Control+Up / Down | Shrink / grow it vertically (2.5%) |
| Alt+Control+Home | Reset layout-local resized dimensions |
| Alt+H / L | Decrease / increase the master area's share by 2.5 percentage points |
| Alt+Shift+H / L | Grow / shrink height (2.5%; preserves the former factor-key signs) |
| Alt+J / K | Next / previous window; within-column focus in scrolling |
| Super+Left / Right / Up / Down | [Focus a window in that direction](docs/keyboard-shortcuts.md#directional-window-focus) on the same monitor |
| Super+Shift+Left / Right / Up / Down | [Exchange the focused tile](docs/keyboard-shortcuts.md#exchange-two-tiles) with its neighbour and keep keyboard focus |
| Super+Ctrl+Arrow | [Focus the monitor](docs/keyboard-shortcuts.md#navigate-between-monitors) in that physical direction |
| Super+Ctrl+Shift+Arrow | Send the selected window to that monitor and keep focus on the source screen |
| Alt+Left / Right | Focus the left / right column in scrolling (no-op in other layouts) |
| Alt+Shift+Left / Alt+Shift+Right | Snap the focused floating window to that half of its monitor's work area |
| Alt+Shift+Up | Toggle maximize of the focused floating window (fills the work area; press again to restore) |
| Alt+Shift+Down | [Restore a snapped or maximized window](docs/window-placement.md#restore-a-snapped-window) to its previous size and position |

In an existing key list, set the F1–F9 bindings you want to `tagmon_to_tag` and
use the one-based destination tag number. For example, this binding sends the
focused window to tag 5 on the next monitor.

```toml
[[keybindings.keys]]
modifier = ["Mod1", "Shift"]
key = "F5"
function = "tagmon_to_tag"
argument = 5
```

Older key lists gain `Alt+Control+N` in memory when `restore_preview` has no
configured key or chord binding and that shortcut is unused as a key or chord
leader. See [restoring minimized windows](docs/minimized-dock.md#restoring-a-window).

For Sunlogin / 向日葵 and other remote desktop clients, focus the remote
session window and press **Ctrl+Super+F12** (Super is the Win key) to pass JWM keyboard shortcuts to
that window. Press the same key again, or focus another window, to restore
local shortcuts. Returning to the remote window requires enabling it again.
The toggle itself stays local; other keyboard bindings, including the chord
leader, go to the client. Mouse bindings are unchanged. Existing key lists gain
this binding in memory if it is free. A custom direct
`toggle_shortcut_passthrough` binding replaces the default; a chord alone
cannot serve as the exit. See [remote shortcut passthrough](docs/remote-control.md#third-party-remote-desktop-shortcuts).

Focused-window resizing also works with a single client, in every layout. Alt+right-drag
keeps a master tiled; larger masters reallocate neighbouring space. See
[layout resizing](docs/layout-resizing.md) for singleton centering, custom
bindings, size-hint limits and the explicit floating-resize compatibility action.
Existing configuration files keep their own key list; upgrading does not rewrite
old H/L bindings. The linked guide includes replacement TOML and reload steps.

The top bar keeps tags **1–9** in place and outlines empty tags. Hold **Alt**
and drag a window with the left mouse button onto a tag to move it there.
You can drop on another unlocked monitor's bar. Both views stay in place.

Outside the tag buttons, dragging a floating window to a side edge
snaps it to that half of the work area (bar, docks and tab bar excluded),
dropping it at the top edge performs the same real maximize as `Alt+Shift+Up`,
and dropping it into a corner quarters it there.
The quarters have no default bindings, but `snap_window top-left` /
`top-right` / `bottom-left` / `bottom-right` are bindable and scriptable over
IPC like the three defaults. `Alt+Control+Return` (`togglemaximize`)
toggles the focused window's maximize as well, and also takes a tiled
window out of the layout while it is maximized; toggling again puts it back.
See [window placement](docs/window-placement.md#maximize).

| Binding | Action |
| --- | --- |
| Alt+Control+C | Calculator scratchpad |
| Alt+Control+S | Toggle sticky window |
| Alt+Shift+/ | Show all key and touchpad-gesture bindings (click outside to close) |

These are generated defaults; existing key lists retain their configured keys.
See [keyboard upgrades](docs/startup.md#keyboard-defaults-and-upgrades) for the
binding changes and adoption steps. WaterLily is launched and controlled with
[`scripts/waterlily.sh`](scripts/waterlily.sh) instead of default shortcuts.

During interactive screenshot or recording selection, hover highlights the
window under the pointer with an outside-dim veil (same blue language as the
screenshot editor); a left click picks that window. A bottom-center hint chip lists the mode and primary actions (and the hovered
window title while soft-probing). Press `G`, `W`, `M`, or `D` to choose a
dragged region, window mode, the monitor under the pointer, or the entire
desktop. `Tab` and `Shift+Tab` cycle the same choices; middle-click is the
pointer twin of `Tab`. Dragging still draws a free region; a near-zero click
over empty desktop leaves selection armed. Recording shows resize handles only
after a source is armed, and the cursor switches to move/resize intents over
those handles (a hand while soft-probing a window). `Enter` or `Space` saves a
screenshot or starts/commits recording (and nudges with a toast if nothing is
selected yet). Double-click inside an armed recording region also starts
capture. Double-click a screenshot crop to save it in crop mode. With a
drawing tool selected, double-click the dimmed area outside the crop to save.
Both clicks must be within 400 ms and 8 px. Dragging a handle or moving the
crop clears the first click. Arrow keys nudge a committed selection. Hold
`Shift` for 10-pixel steps. Right-click or press `Escape` to cancel.

### The screenshot editor

Drag inside the selected area to move the crop and all its marks. Drag an
edge or corner to trim the image. Marks stay in place as you trim and reappear
if you extend the edge again. During a drag, `Escape` restores the previous
crop and keeps the editor open.

The toolbar sits below or above the selection. Click its **pixel dimensions**
or press `V` to return to the crop after drawing. For precision, use
`Alt+Left/Right` to move the right edge and `Alt+Up/Down` to move the bottom
edge. Add `Ctrl` to adjust the left or top edge. Hold `Shift` to change the
step from one pixel to ten.

The pointer shows the available action over the canvas, handles and buttons.
Each drawing tool also has a keyboard shortcut.

| Tool | Key | Draws |
|---|---|---|
| Pencil | `P` / `F` | Freehand stroke |
| Line | `L` | Straight line |
| Arrow | `A` | Line with a head |
| Rectangle | `R` | Hollow rectangle |
| Filled rectangle | `B` | Solid redaction bar |
| Ellipse | `C` / `O` | Hollow ellipse |
| Marker | `H` | Translucent highlighter |
| Text | `T` | Typed label — click, then type |
| Counter | `N` | Auto-numbered bubble; click to place the next one |
| Pixelate | `X` | Drag a region down to blocks |
| Invert | `I` | Invert a region's colors |

The rest of the strip is the selection's pixel size, the stroke controls, the
ink swatch, and the four ways out:

| Control | Key |
|---|---|
| Thinner / thicker stroke | `-` / `+`, `Ctrl+Down` / `Ctrl+Up`, or the wheel |
| Ink (8-colour ring) | `1`…`8`, or click the swatch to step |
| Undo / redo | `Ctrl+Z`, `Backspace` / `Ctrl+Shift+Z`, `Ctrl+Y` |
| Long screenshot | `S`, or the downward-arrow page button |
| Record GIF using this crop | `Ctrl+G`, or the GIF button |
| Save to file | `Enter` or `Ctrl+S` |
| Copy to clipboard | `Ctrl+C` |
| Cancel | `Escape` |

For an annotated selection, the built-in compositors pass pixels directly
to the editor's background worker. It draws the marks before publishing the
PNG, so a folder watcher can import the first file it sees. An existing file
at the destination is never overwritten.

For a browser long screenshot, press `Alt+S`, drag a region around the page's
scrolling content, then press `S` or click the long-screenshot button. Wait for
the pixel-size hint, move the pointer into the page and scroll down slowly.
JWM samples the live region and stitches overlapping viewports, removing the
repeated content. Pause between scrolls and retain at least a quarter of the
previous viewport. `Enter` / `Space` / `Ctrl+S` saves the combined PNG;
`Ctrl+C` copies it, and `Escape` cancels. Capture starts at the current page
position, so scroll to the top before `Alt+S` to capture the whole page.

This uses the current browser session without an extension or remote-debugging
port, on X11 and native Wayland. Exclude browser chrome, fixed headers, sticky
sidebars and video from the region; the content must move together vertically.
If a scroll is too large or the overlap is ambiguous, the hint asks you to
scroll back up; the last accepted image stays intact and saving waits for a
matching final viewport. Marks made before starting are retained on the first
viewport. During scrolling the pointer belongs to the browser and the toolbar
is hidden; finish or cancel with the keyboard. Output is bounded to 65,535
pixels high and the existing 512 MiB RGBA / 64 MiB clipboard PNG limits.

While a text label is open every key is text; `Enter` commits it, `Escape`
drops it, and switching tools commits it. A control with nothing to do — undo
with an empty history, thinner at the minimum width — is dimmed rather than
removed, so the row never reflows under the pointer. The strip itself eases
in when the editor appears: one blank frame after it is published, then a
120 ms ease-out fade to full opacity carrying the track, the button chips
and the icons together — a pointer moving across the buttons does not
restart it, withdrawing the strip is instant, and with animations disabled
it is at full opacity from its first frame, rendering no extra frames.
Hovering a button eases its wash in over 120 ms instead of flipping it on;
the leave is still instant, settled states are exactly what they were, and
the hit geometry is unchanged.

The status bars' screenshot pill drives exactly this editor over the control
socket (the `take_screenshot` IPC command) rather than launching an external
grabber. Clipboard PNG offers prefer a native owner: X11 uses JWM's ICCCM/INCR
path; Wayland uses the compositor data-device selection
(`Backend::set_clipboard_png`). `wl-copy` remains a last-resort helper only when
neither native path is available. `take_screenshot_fullscreen` captures the
whole desktop with no interaction.

Screenshot admission is bounded across all queues and PNG writers to four
concurrent captures. Additional requests return a busy error. A single CPU RGBA
readback is limited to 512 MiB, with checked dimensions and fallible allocation;
oversized captures fail without attempting a giant readback.

Clipboard captures use a one-result in-memory PNG channel, never a private
PNG file in `/tmp`. Encoded clipboard PNGs are limited to 64 MiB (a new limit
below the native X11 offer limit); oversized output fails explicitly without
reducing image quality. The existing per-capture RGBA limit remains 512 MiB.
These are per-buffer limits, not a total process-memory budget: annotation
work retains the original PNG plus its RGBA image and replacement PNG, and
native clipboard offers may need a PNG copy. Up to four completion watchers
can retain results; the original capture RGBA is released before publishing
its PNG to an annotation worker. A timeout, refused watcher or committed
shutdown/restart cancels the private destination, so late results are dropped.
Cancellation prevents new native-offer enqueue operations after it returns;
it does not retract an offer already queued with the clipboard owner.
Unsupported memory capture fails rather than falling back to a temporary file.
Explicitly saved screenshots retain atomic no-clobber file publication.

A finished capture announces itself: a toast carries the saved path (or
confirms the clipboard copy), and a failed one surfaces even while Do Not
Disturb is on. While a recording runs, a small `REC` chip with the running
time sits in the bottom-right corner of the recorded output — drawn after
the frame's pixels are read, so it never lands in the video or in
screenshots — and starting and stopping both raise a toast with the output
path. Standalone audio recording (`Alt+Ctrl+M`) gets the same cue: a red
dot and a static `MIC` label take the corner while the recorder runs —
stacking directly above the `REC` chip when both run together — appearing
only once the recorder actually started and clearing on stop, success or
failure.

For an animated GIF, press `Alt+Ctrl+R`, choose a region or window, then click
**GIF** or press `F` (`V` selects MP4). `Enter`, `Space`, or the **REC** button
starts capture; `Alt+Ctrl+R` again stops it. MP4 is the initial default and the
last format choice is remembered across restarts. The screenshot editor's
**GIF** button / `Ctrl+G` opens the same recorder with its crop already selected.

GIF capture has no audio and leaves a standalone microphone recording running.
On stop, a background worker creates a looping, palette-optimized GIF at 15 fps,
up to 960 pixels wide, without enlarging small captures. A **GIF saved** toast
announces the completed `.gif` in the recording output directory. If capture or
export fails, its source video is preserved for recovery; partial GIFs are not
published and existing files are not overwritten. See
[GIF recording](docs/audio-recording.md#recording-a-gif) for IPC and output details.

The X11 compositor freezes the desktop behind the interactive selector/editor
by default. To keep clients and animations live instead, set this in the
`[behavior]` section; config reload and `set_config` take effect immediately:

```toml
[behavior]
screenshot_freeze_enabled = false
```

Source-install configuration synchronization requires Python 3.11+ (`tomllib`)
or Python 3 with `tomli` already installed. It refuses to rewrite a symlinked
configuration or an edit that changes values other than `status_bar.name`;
set that one key manually when synchronization is refused. Existing binaries
and configuration remain available on build or validation failure.

## Portal and diagnostics

The optional `portal/` crate provides JWM's screencast portal backend. Its
installer builds the independent manifest, installs a per-user D-Bus activation
service with the correct home path, and restarts an older activated backend:

```bash
scripts/install-portal.sh
scripts/test-portal.sh
```

Source selection requires consent: the backend auto-detects an installed `rofi`
or `wofi`, or uses `JWM_PORTAL_PICKER=rofi|wofi|/path/to/custom-picker` from its
D-Bus activation environment. If no picker is available, cannot start, or is
cancelled, the request is cancelled. The installer does not install a picker or
change the session environment. Configure that environment before activating the
portal; variables set only on the requesting application do not configure it.
For deliberately unattended sharing, `JWM_PORTAL_OUTPUT=<name-or-description>`
or `JWM_PORTAL_WINDOW=class:<app_id>` / `title:<substring>` explicitly selects
matching sources. An empty or unmatched output override, or an unmatched window
override, cancels rather than selecting another source. This replaces the earlier
MVP behavior that silently chose the first source (or all sources for multi-pick).

ScreenCast source selection shows monitors and windows in one picker. A single-source
request permits exactly one choice across both kinds. Conflicting or ambiguous
`JWM_PORTAL_OUTPUT`/`JWM_PORTAL_WINDOW` overrides cancel that request instead of
sharing multiple sources or silently choosing one. Empty overrides also cancel.

Each session follows `CreateSession` → `SelectSources` → `Start`; selection and
startup can each be attempted once. Duplicate creation and calls in the wrong
stage fail. Closing a session invalidates pending work, so a late picker or
capture result cannot reactivate that session or overwrite a new session at the
same object path. PipeWire FDs are returned only for started sessions.

PipeWire socket discovery honors `PIPEWIRE_RUNTIME_DIR`, then `XDG_RUNTIME_DIR`,
then `USERPROFILE`. Relative `PIPEWIRE_REMOTE` names are resolved in that directory;
absolute socket paths work directly. Remote FD connection attempts have a 500ms
deadline and leave the D-Bus workers available while waiting.

ScreenCast cursor compatibility: when `cursor_mode` is omitted, the portal uses the
standard Hidden mode. Applications that want the cursor included must explicitly
request Embedded mode. Earlier JWM versions incorrectly defaulted to Embedded.

Dedicated cancellable capture connections require the session’s named
`WAYLAND_DISPLAY` socket; an inherited-fd-only `WAYLAND_SOCKET` session is not
supported by this path. Closing a portal session interrupts that private
connection rather than the discovery connection.

Portal builds require PipeWire 1.2+ development files, `pkg-config`, and libclang.
The PipeWire runtime package alone does not include the headers. The installer
uses a complete system development installation when available; otherwise it
reuses or builds PipeWire 1.6.10 in `~/.cache/jwm/pipewire-prefix`, with Meson,
Ninja, Git, and a C compiler. This prefix is private to the portal build.
For a custom prefix, set `JWM_PIPEWIRE_PREFIX`; it takes priority over system
metadata. Both lib64 and multiarch layouts are supported. The installer derives
the pkg-config search path and runtime rpath, and honors `CARGO_TARGET_DIR`:

```bash
JWM_PIPEWIRE_PREFIX=/opt/pipewire-1.6.10 scripts/install-portal.sh
```

The built-in shell — the [control center](docs/control-center.md), native
[notifications](docs/notifications.md) with a freedesktop D-Bus service,
[media controls](docs/media-controls.md) driven from MPRIS, the
[calendar](docs/calendar.md), the [application launcher](docs/launcher.md),
the [wallpaper picker and its colour theming](docs/wallpaper.md),
[interactive celestial 3D wallpapers and multi-display scenes](docs/astronomy-wallpaper.md),
[clipboard history](docs/clipboard.md), the [idle policy](docs/idle.md),
the [resource rows](docs/resources.md), and the
[session menu and night light](docs/session-menu.md) — is documented per
feature. Multi-monitor desks can also put one screen behind an opaque,
password-lifted shade while the rest keeps working; see
[locking one monitor](docs/monitor-lock.md). Every status bar in `bars/` carries an entry that opens the
same [Shell Hub](docs/control-center.md#opening-the-shell-from-a-status-bar),
so a pointer-driven session reaches it without `Alt+F10`. Every panel key is a
toggle: `Alt+F10`, `Alt+F11`, `Alt+F12`, `Alt+F9` and the rest each take their
own surface back down, so nobody has to reach for `Esc`. They are mutually
exclusive too — one panel's key replaces whatever other panel is up, keeping
the grabs — and none of them replaces the lock screen.

On composited X11 and native Wayland (DRM/KMS), the **Wallpaper**
configurator (`Alt+Ctrl+W`) offers the Sun,
eight planets, Moon, Solar System 3D and a Milky Way panorama. Drag bodies or
the sky, zoom, and click a Solar System planet for an isolated close-up. Choose
**Span**, **Mirror**, or **Independent** layouts; connector-based assignments
and shared groups can give several screens one scene while another screen uses
its own theme. The picker saves these choices and includes source-backed body
facts, material provenance and orbital-clock controls. Solar distances are
compressed and bodies enlarged for navigation; see the
[celestial wallpaper guide](docs/astronomy-wallpaper.md) and
[scientific model notes](docs/astronomy-science.md). To rearrange active
displays, open [Display Layout](docs/output-layout.md#arrange-active-displays)
with `Alt+Ctrl+O`.

The Alt+Ctrl+Tab window switcher and the `cube` tag-switch transition are both
the Compiz-style lit prism documented in [cube effects](docs/cube-effects.md).
`Alt+Tab` is a hold-the-modifier MRU [window switcher](docs/window-switcher.md),
`Alt+E` spreads the visible windows into an [expose](docs/expose.md) grid,
`Alt+O` shows every tag of the monitor at once in the
[tags overview](docs/tags-overview.md), and a
monitor with two or more tiled windows shows a
[window tab strip](docs/window-tabs.md) across the top of its tiling area.
A window that comes back without JWM launching it, opened from a terminal,
by an agent inside one, or by a running application, returns to the monitor
and tag where that application was last closed; see
[window placement](docs/window-placement.md).
Alt+Space cycles layouts over a film strip of live thumbnails; see
[the layout picker](docs/layout-picker.md).
Minimized windows fold into the bar, expose a magnifying Dock shelf and show a
compositor-owned hover preview; the cross-process lifecycle is documented in
[the minimized-window Dock](docs/minimized-dock.md).
The compositor's live counters are on `Alt+Shift+F12`; see
[the debug HUD](docs/debug-hud.md).
On direct DRM/KMS sessions, `jwm-tool msg get_wayland_status` now exposes a
versioned `color_delivery` snapshot. Its `last_policy_decision` describes the
most recent composited-route selection and, when evaluated, inventories any
capture, cursor, drag, lock, or top/overlay elements still outside the common
linear tail. This is an observed diagnostic inventory, not a claim that one
listed class caused the selected route. `[]` means the inventory ran and found
none; a missing/null value means older or non-applicable status. Each output's `last_success`
records its actual route only after a page-flip/vblank confirms presentation.
The render-decisions view keeps its legacy `linear_tail_observation` field and
also reports `linear_tail_inventory_state` (`unknown`, `observed_clear`,
`observed_blocked`, or `malformed`), a stable issue code, and bounded
total/known/future counts. Future canonical blocker names remain valid; a bad
shape, duplicate, invalid name, safe/list mismatch, or over-limit inventory is
reported as malformed rather than silently becoming unknown.
Every success carries the policy sequence it was queued under, so partial or
mixed multi-output cohorts remain auditable. Hardware color-property and
participation transitions invalidate prior evidence until a replacement frame
reaches vblank. This keeps configured HDR intent, EDID capability, blocked
decisions, and JWM's KMS-tracked presentation state distinct without claiming
to measure the downstream link or panel; `get_hdr_status` and
`get_color_management_status` include the same snapshot.
HDR signalling itself — what asks for it, the reasons an output
can refuse it, and why it is withdrawn and re-asserted per frame — is
documented in [HDR and colour delivery](docs/hdr.md).
Additional operational tools are documented in [tools/README.md](tools/README.md).
The external Julia simulation worker and frame protocol are documented in
[docs/waterlily.md](docs/waterlily.md).
Architecture boundaries and the incremental migration plan are in
[docs/architecture.md](docs/architecture.md). The delivery sequence for larger
changes is tracked in [the evolution roadmap](docs/roadmap.md). Daily-drive
acceptance loops and the control-plane selling points are in
[docs/daily-drive.md](docs/daily-drive.md); remaining Wayland gaps are queued in
[docs/sota-gap-queue.md](docs/sota-gap-queue.md). First-release hardware
sign-off uses [docs/hardware-validation.md](docs/hardware-validation.md).

## Releases and versioning

Release automation accepts only `jwm-v<semver>` tags whose version exactly
matches the root `jwm` package. It builds an x86_64 Linux bundle on Ubuntu 24.04,
a tagged source archive, `SHA256SUMS`, and artifact provenance. The runner version
is not a runtime compatibility guarantee for older systems. Other systems should
build from source with the required libraries; no multi-architecture binary
support is claimed.

Monorepo components use independent SemVer. A JWM tag does not change the
version of the bridge, portal, shared protocol, bar core/providers, or bars.
See [CHANGELOG.md](CHANGELOG.md) and the config, IPC, session, backend, and
driver policies in [compatibility](docs/compatibility.md).

## Contributing and security

Before opening a pull request, read [CONTRIBUTING.md](CONTRIBUTING.md). Please
report security-sensitive problems through the private process described in
[SECURITY.md](SECURITY.md), not a public issue.

## License

jwm is distributed under the [MIT License](LICENSE). The `portal/` crate
(the xdg-desktop-portal ScreenCast backend) is covered by the same license,
as already declared in its manifest.

### Eva 语音助手

原生快捷键、独立用户服务和 API 接入步骤见 [Eva 安装与验证](eva/README.md)；实施验收证据与实机检查见 [Eva 验收账本](docs/eva-acceptance.md)。
