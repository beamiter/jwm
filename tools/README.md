# jwm-tool

JWM 管理工具（单二进制多子命令）。

## 构建与安装

```bash
# 通过安装脚本（推荐）
./scripts/install-jwm.sh

# 手动构建
cargo build --release
sudo install target/release/jwm-tool /usr/local/bin/
```

## 使用方法

### 启动守护进程

```bash
jwm-tool daemon

# 指定 JWM 可执行文件路径
jwm-tool daemon --jwm-binary /path/to/jwm

# 通过环境变量指定
JWM_BINARY=/path/to/jwm jwm-tool daemon

# 指定运行后端
jwm-tool daemon --backend wayland-udev

# 通过环境变量指定后端
JWM_BACKEND=wayland-udev jwm-tool daemon
```

### 控制命令

```bash
jwm-tool start      # 启动 JWM
jwm-tool stop       # 停止 JWM
jwm-tool restart    # 重启 JWM
jwm-tool status     # 查看状态
jwm-tool quit       # 退出
```

### 守护进程管理

```bash
jwm-tool daemon-check     # 守护进程存活检查；未运行时退出码为 1
jwm-tool daemon-restart   # 重启守护进程
```

### IPC 查询与订阅

```bash
jwm-tool msg get_windows
jwm-tool msg get_show_bar
jwm-tool msg get_vf
jwm-tool msg get_cp
jwm-tool msg get_pl
jwm-tool health --json
jwm-tool msg '' --subscribe 'window,tag,layout,bar' --raw
```

A subscription exits 0 when the compositor closes the stream between events
(quit or restart) and non-zero when the stream breaks: an event that is not
valid UTF-8, larger than the 1 MiB frame limit, or cut off part-way.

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
It also prints a compact `bench` line from `get_status.bench` (`get_bench`).
It also prints a compact `floating` line from `get_status.floating`.
It also prints a compact `minimized` line from `get_status.minimized`.
It also prints a compact `sticky` line from `get_status.sticky`.
It also prints a compact `urgent` line from `get_status.urgent`.
It also prints a compact `fullscreen` line from `get_status.fullscreen`.
It also prints a compact `pip` line from `get_status.pip`.
It also prints a compact `notifications` line from `get_status.notifications`.
It also prints a compact `blur` line from `get_status.blur`.
It also prints a compact `hdr` line from `get_status.hdr`.
It also prints a compact `dnd` line from `get_status.dnd`.
It also prints a compact `system_ui` line from `get_status.system_ui` (`get_ui`).
It also prints a compact `idle` line from `get_status.idle`.
It also prints a compact `clipboard` line from `get_status.clipboard`.
It also prints a compact `session_lock` line from `get_status.session_lock`.
It also prints a compact `tearing` line from `get_status.tearing`.
It also prints a compact `xwayland` line from `get_status.xwayland`.
It also prints a compact `scrolling` line from `get_status.scrolling`.
It also prints a compact `color_management` line from `get_status.color_management`.
It also prints a compact `night_light` line from `get_status.night_light`.
It also prints a compact `magnifier` line from `get_status.magnifier`.
It also prints a compact `peek` line from `get_status.peek`.
It also prints a compact `expose` line from `get_status.expose`.
It also prints a compact `gesture` line from `get_status.gesture`.
It also prints a compact `wayland` line from `get_status.wayland`.
It also prints a compact `recording` line from `get_status.recording`.
It also prints a compact `audio_recording` line from `get_status.audio_recording`.
It also prints a compact `capture` line from `get_status.capture`.
It also prints a compact `waterlily` line from `get_status.waterlily`.
It also prints a compact `audio` line from `get_status.audio`.
It also prints a compact `wallpaper` line from `get_status.wallpaper`.
It also prints a compact `bluetooth` line from `get_status.bluetooth`.
It also prints a compact `resources` line from `get_status.resources`.
It also prints a compact `connectivity` line from `get_status.connectivity`.
It also prints a compact `power` line from `get_status.power`.
It also prints a compact `media` line from `get_status.media`.
It also prints a compact `version_info` line from `get_status.version_info`.
It also prints a compact `metrics` line from `get_status.metrics`.
It also prints a compact `ipc_caps` line from `get_status.capabilities`.

IPC 使用 UTF-8 编码、换行分隔的 JSON。服务端拒绝包含非法 UTF-8 的请求，
工具也拒绝此类响应或订阅事件，避免替换损坏字节后改变原始内容。
工具按块读取并保留同一批到达的后续消息，
每条响应的正文上限为 1 MiB。普通响应和订阅确认须在开始读取后 5 秒内
完整到达；订阅可以长期空闲，但一条事件从收到首批字节起也须在 5 秒内
收齐。超长、超时或缺少结尾换行的消息会结束读取并报告错误。

### 构建并重启 JWM

```bash
jwm-tool rebuild --jwm-dir /path/to/jwm

# 或通过环境变量
JWM_DIR=/path/to/jwm jwm-tool rebuild
```

### 调试信息

```bash
jwm-tool debug
```

### 嵌套后端冒烟矩阵

在现有桌面里以私有 `XDG_RUNTIME_DIR` 启动嵌套开发后端
（`wayland-winit` / `wayland-x11`,以及 Xephyr 内的 `x11rb` /
`xcb`），按固定矩阵依次验证:启动、IPC 健康、配置重载、窗口生命
周期、截图能力、策略场景、干净退出。每一步都有显式超时;失败时保
留唯一一份日志目录并在报告中给出可执行的下一步。

每轮的 JWM 子进程只把日志写入该轮目录中的 `jwm.log`。Xephyr 下的
X11 测试会关闭宿主触控板回退，测试客户端也会清除继承的
`WAYLAND_SOCKET`，使用本轮显示服务。这些设置只对测试进程生效。

```bash
jwm-tool nested-smoke                 # 按宿主会话自动选择全部后端
jwm-tool nested-smoke --backend winit # 只测 wayland-winit
jwm-tool nested-smoke --backend x11-transports # 只测 x11rb+xcb 及差分
jwm-tool nested-smoke --json          # 版本化 JSON 报告 (schema_version 1)
jwm-tool nested-smoke --save          # 保存到 $XDG_RUNTIME_DIR/jwm-smoke
jwm-tool nested-smoke --client foot   # 指定窗口生命周期客户端
jwm-tool nested-smoke --keep          # 通过时也保留运行目录与日志
```

退出码:`0` 全部通过(跳过不算失败)、`1` 有步骤失败或传输差分不
一致、`2` 宿主会话没有可测的嵌套后端。窗口生命周期步骤按会话协议
自动探测客户端(Wayland:foot、weston-terminal、alacritty、kitty、
adwaita-1-demo、gtk4-demo;X11:xterm、xclock、xeyes);截图步骤在
Wayland 行按 `get_capture_status` 的真实能力决定执行或跳过(嵌套
后端不服务帧捕获,如实记 skip),在 X11 行用 `xwd` 抓取 Xephyr
根窗口验证像素可读。

窗口生命周期步骤记录新窗口的 ID，确认聚焦后才发送关闭命令，并验证
同一个 ID 已消失。其他窗口退出导致数量下降不会被误判为通过。
失败日志最多读取末尾 64 KiB，再提取最后几行；非 UTF-8 字节容错显示，
大日志或无换行长行也不会造成无界读取。

**x11rb vs xcb 差分**:两个 X11 传输在各自的 Xephyr 里执行同一段
固定 20 阶段 IPC 场景,截取 23 份归一化可观测状态快照(窗口
class/tags/浮动/minimized/maximized/几何/焦点 + 工作区布局/占用;传输相关 id
与异步标题按定义排除)。新增的动态阶段从 `get_windows` 选择连续两次
稳定的当前焦点窗口,发送 `minimize`,等待 `is_minimized=true`、失焦和
窗口完全停靠到桌面左侧同时收敛;随后用该传输自己的 window id 发送
`focus_window`,走与任务栏相同的 `reveal_and_focus` 路径,直到明确恢复、
重新聚焦并回到原几何。minimize 与 restore 各自产生一份快照。所有阶段
都要求连续三份语义/几何/焦点快照一致,超时不会拿瞬时末样本参与差分。
报告仍为 schema v1:版本 1 冻结顶层 envelope,而 `scenario` 按仓库既有
策略做向后兼容的 additive evolution;消费者应容忍新增快照字段与阶段,
不要把旧阶段数写死。
场景还覆盖易分歧的平铺策略面:两窗主区/栈区分割、
`setlayout`(tile/monocle)、`setmfact`、`incnmaster` 增减、`zoom`、
`focusstack`、`movestack`、`togglebar`(工作区变化)、tag 往返、
`togglemaximize` 往返、`togglepip` 往返、`togglefloating` 和 `togglesticky` 往返。
画中画从平铺窗口开始，进入时要求窗口浮动并跨标签显示，退出时要求
恢复平铺并取消跨标签显示。随后切换为浮动窗口，开启和关闭跨标签显示时
都应保持浮动。每次切换都检查同一窗口仍有焦点、未最小化、属于当前视图，
且窗口区域与至少一台显示器相交。
两个映射阶段都启动
*同一个*已解析客户端(xterm):单一可靠客户端映射两次可保证被管理
窗口集确定;异构 libXt 客户端(xclock/xeyes)启动时创建瞬时窗口会
把客户端启动时序泄漏进对比。任一快照不一致即整个矩阵失败,并指明
第几个快照、哪个部分发生分歧;每条场景命令都对 `jwm::ipc` 注册表
校验,矩阵不会与合成器脱节。

**Wayland 与 X11 的策略对照**
在有 X11 显示、Xephyr 和两种原生客户端的宿主上运行
`jwm-tool nested-smoke --backend all --json --save`。如果至少一个 X11
传输完成了场景，每个完成场景的 Wayland 后端会多出
`cross_backend_policy` 步骤。它逐份比较焦点、标签、浮动、全屏、最大化、
最小化、分轴最大化、粘性、画中画、置顶和置底、当前视图归属、窗口相对位置，以及工作区的布局和占用。不同终端的字符格会使
宽高略有差异，因此这里比较窗口的左右和上下顺序，并单独检查窗口是否
已停靠到屏幕左侧。原始坐标和尺寸仍保存在 `scenario`。任意一项策略
差异都会让矩阵失败，报告会指出发生差异的快照和后端。

### 守护进程日志

守护进程日志写入 `~/.local/share/jwm/jwm_daemon.log`，并做有界轮转：
单代上限 1 MiB，超限后当前文件重命名为 `jwm_daemon.log.1`（替换旧的
上一代）。因此磁盘占用始终限制在约两代以内，长时间运行不会无限增长。

JWM 子进程的 stderr 另存到已校验的私有运行目录
`$XDG_RUNTIME_DIR/jwm_child_stderr.log`（以及 `.1`）；每个文件最多 256 KiB，
权限为 `0600`。这是原始字节流：即使没有换行或包含非 UTF-8 内容，内存和
磁盘占用也有界。daemon 整个生命周期只保留一个读取线程、一个写入线程和
最多 8×8 KiB 的待写队列；WM 原地 `exec` 与 daemon 内 stop/start 沿用同一
stderr 通道。

读取线程不等待日志写盘。写盘跟不上时丢弃新到数据并记录丢弃量；写入失败
时明确报告并继续读取/丢弃，避免子进程因日志故障阻塞。无法建立捕获通道时
明确报告并回退到丢弃 stderr。退出时只做有期限的排空，超时会提示尾部可能
不完整；运行目录被清理后这些文件不再保留。

普通 daemon 日志同时记录被管理 PID 的真实 `exit_code`，或终止 `signal`
及 core-dump 标记。`ECHILD` 单独标为状态不可得，不推断退出码或崩溃信号。
明确选择 XCB/X11RB 时，非正常子进程退出保留 daemon 和控制入口，避免把
WM 故障直接升级为登录会话结束；修复或回滚后可用 `jwm-tool start` 恢复。
正常退出和显式 `quit` 仍结束会话。已运行的旧 daemon 不会因 WM exec 自动
获得此修复；详见[生命周期回归与验收边界](../docs/x11-session-lifetime.md)。
日志可能含应用诊断信息，请仅分享与故障相关的片段。

长期部署建议改用 journald 管理日志——由 systemd 用户服务或
`systemd-run` 启动守护进程即可，标准输出会进入 journal，并由
journald 统一负责持久化、限额与清理：

```bash
systemd-run --user --unit=jwm-daemon jwm-tool daemon
journalctl --user -u jwm-daemon -f
```

## WaterLily 着色器检查

安装 `glslangValidator` 后，可独立编译检查 X11 和原生 Wayland 共用的 WaterLily 后处理着色器。

```bash
python3 tools/validate_waterlily_shaders.py
```
