# JWM Content Suite 落地与验收

范围为 Image Viewer、Music、Notes、Video 四个原生应用及其 Files 集成。 [原始方案](https://chatgpt.com/share/6b0eb0dc-2c34-83e9-b6a0-3427d1368ef4)

专项设计：[大型 TIFF / JPEG 高性能区域解码](viewer-tiff-jpeg-region-design.md)（2026-12-02）。包含格式能力、统一接口、依赖、资源预算与真实像素验收协议；新增能力和目标尚待实现验证。

[验收矩阵](acceptance-matrix.json)保留方案的 P0–P5、16 个交付边界和各应用指标。实现状态按源码记录。兼容性、性能和发布门禁需检查运行环境及原始证据。

## 共享命令面板

Files、Knowledge、Music 和 Video 使用同一套 [GTK 命令面板](../../crates/jwm_content_ui/src/lib.rs)。
按 **Ctrl+K** 打开后，用方向键或 **Page Up / Page Down** 选择结果，继续输入即可缩小范围。
右上角显示当前选项和结果总数。搜索框为空时，按 **Home / End** 跳到列表首尾。有文字时，这两个键移动输入光标。
没有匹配项时，按 **Ctrl+U** 或点击“清空搜索”恢复列表。也可以按 **Tab** 选中按钮，松开 **Enter** 后焦点回到搜索框。
直接在无匹配项的搜索框按 **Enter** 会保持面板打开。按 **Esc** 关闭面板。

输入 `key:any` 或 `快捷键：有` 查看标有快捷键的结果，输入 `key:none` 或 `快捷键：无` 查找其余结果。
空格后可以继续加关键词，例如 Files 的 `key:none bookmark` 或 Music 的 `快捷键：无 均衡器`。
每次只用一个快捷键筛选条件。

完整快捷键可以直接与关键词组合，例如 `save Ctrl+S` 或 `track Ctrl+Enter`，无需加引号。
六个应用都按实际显示的修饰键和按键匹配，`save Ctrl+S` 不会仅因某个操作绑定了 **Ctrl+Shift+S** 而选中它。
支持 `Control`、`Return` 和全角写法，例如 `加入 Ｃｔｒｌ＋回车`。命令标题、文件名和别名仍可按原文字查找。

用双引号查找连续文字，在词或短语前加减号可排除结果，例如 `-草稿`、`-"old copies"`。在 Video 输入 `"open video" -network` 后按 **Enter** 可打开本地文件选择框。
也可用中文引号或全角标点，例如 `快捷键：无 “项目计划” －草稿`。每个短语或排除词都必须在一个字段内连续出现，Files 和 Knowledge 的其他词仍支持模糊匹配。
减号只在词首表示排除，查找以减号开头的名称时可输入 `"-archive"`。引号未闭合、短语为空或减号后没有内容时，按 **Enter** 不会执行命令。

Video 中按 **Ctrl+O** 打开本地视频，按 **Ctrl+L** 输入网络地址，按 **Ctrl+P** 播放或暂停。
编辑输入框、使用菜单或打开模态对话框时，这三个快捷键不会触发播放器操作。
在命令面板输入 `快捷键：有 暂停视频` 可找到播放和暂停操作，暂停后输入 `快捷键：无 下一帧` 可找到逐帧播放。

在 Files、Knowledge、Music 和 Video 中，输入 `key:Ctrl` 查看使用 Ctrl 的操作。
输入 `key:Ctrl -"Ctrl+Shift"` 可排除同时使用 Shift 的操作。排除完整快捷键时，`-"Ctrl+S"` 会保留使用 **Ctrl+Shift+S** 的操作。
例如 `key:Ctrl+Shift folder` 查找带有这两个修饰键的文件夹命令。`快捷键：Ｃｔｒｌ＋回车` 精确匹配 **Ctrl+Enter**，不会包含 **Ctrl+Shift+Enter**。
修饰键可交换顺序，也可使用 `Control` 或 `Return`。请将筛选条件放在开头，组合键内部不加空格。输入到 `key:` 或 `key:Ctrl+` 时没有可执行项。
重复条件或未输入完整的组合键时，按 **Enter** 会保持面板打开。

Files 和 Knowledge 保留中英文模糊搜索、标签页、位置和资料跳转。Music 还可搜 `加入队列`、`扫描音乐文件夹` 或 `均衡器`。
Music 和 Video 只提供当前可用的操作，执行前再次检查控件状态。
Notes 和 Image Viewer 的 [Cairo 命令面板](../native-apps.md) 也支持相同的快捷键筛选、短语和排除词。

共享检索在每次搜索期间缓存每条候选的快捷键拆分结果，供筛选、正向词和排除词复用。
缓存随该候选的评分结束而释放，下一次搜索仍读取当前快捷键。`key:any` 和 `key:none` 只检查是否绑定，无需解析组合键。
可在同一构建主机上比较修改前后的普通词、快捷键组合和中英文查询开销，运行 `cargo run --locked --release --manifest-path crates/jwm_content_core/Cargo.toml --example command_search -- 300`。
该基准为两种排序器分别校验完整结果顺序并报告每次搜索耗时，覆盖 3,072 条候选。

## 表单和设置

Files、Knowledge、Music 和 Video 共用 [GTK 表单与反馈组件](../../crates/jwm_content_ui/src/forms.rs)。
新建文件、重命名和创建符号链接会在窗口内提示无效输入。校验错误会同步到输入框的无障碍状态，修正后同时清除提示与错误标识。
撤销、重做、恢复和日志清理共用一次性确认逻辑，默认选中“取消”。关闭弹窗后，原有焦点仍可用时会恢复。移除书签、移除知识库资料和回收站操作默认聚焦“取消”。
Music 的音效面板显示各频段的增益值。Video 在输入时检查网址格式，选择“打开”后才发起连接。

在知识库中按 **Ctrl+K** 搜索 `ollama` 可进入本地模型设置。修改端口会清空表单中原端口的模型选择，并丢弃过期的扫描结果。
仅点击“扫描本地模型”才会查询本机服务。恢复默认值后需要保存才会写入配置，取消会放弃本次编辑。

## Master 基线

审计以 `c71033bbca5a648967f834fab51853a44ff1baac` 为基线。

| 范围 | 已有实现 | 方案差距 |
| --- | --- | --- |
| Image Viewer | 独立 `jwm-image-viewer`。异步解码、EXIF 方向、目录导航、HiDPI 原始像素与 X11/Wayland 回归 | 隔离进程、缩放解码、分块、ICC、HDR、图库和编辑 |
| Music | `jwm-player --music`。mpv 进程、队列、D-Bus/MPRIS 和桌面入口。Shell Hub 提供后台扫描的本地音乐选择器 | GStreamer 独立音频引擎、SQLite 增量音乐库、专辑组织、智能列表、重启恢复 |
| Notes | 独立 `jwm-notes`。原生 UTF-8 编辑、Markdown 渲染、文件冲突保护和自动保存 | 稳定文档和块 ID、事务化增量保存、索引、附件、历史和链接关系 |
| Video | `jwm-player --video`。mpv 硬解选择、轨道、变速和队列 | GStreamer 管线、独立应用、持久历史、硬件回退与音画同步验收 |
| 共享体验 | Notes 和 Viewer 复用 Cairo/Pango 组件。Music 和 Video 共用 mpv/Lua 界面。Files 使用 GTK4 | 四应用共用 GTK4 组件、主题、快捷键、状态和无障碍契约 |
| Files 与索引 | GIO 文件关联、JWM 会话 MIME 默认项、只读 Quick Preview 和内存 SQLite/FTS5 文件名索引 | 预览与正式应用共享解码和缓存，统一最近记录、可恢复的增量内容索引 |

Files 已有绑定目录 FD 和文件身份的 Quick Preview 源。JPEG 使用缩放解码并记录阶段耗时，PNG 和 PCM WAV 有独立资源限制。GTK 缩略图和预览缓存采用文件版本键。Notes 与 Files 已共用 `jwm_markdown`。这些边界提供抽取入口。抽取时保留各场景的像素、取消、内存和文件授权语义。

## P0 依赖边界

`jwm_content_core` 是独立 Rust 包，首个共享类型是 `FileVersion`。它将设备号、inode、长度和纳秒级修改时间、状态改变时间组成同一版本键。Files Quick Preview 继续持有安全打开的源，Image Viewer 在打开和解码完成时复核来源，Notes 继续将版本与 GIO etag 共同用于冲突保护。调用方负责打开方式、身份授权和写入策略。

Music 和 Video 已有独立 GTK4/GStreamer 入口与专用引擎。现有 mpv 播放器拥有 MPRIS、队列及设备回退的验收。独立应用仍需补齐这些场景与系统控件集成。两套入口通过已有的 GIO 与桌面文件机制打开本地资源。 [Music](../../crates/jwm_music/README.md) · [Video](../../crates/jwm_video/README.md)

P0 后续包括共享的有界缓存、持久索引和设计组件。先测量真实打开路径与资源，再配置尺寸、解码预算和索引范围。P1–P4 各自维护功能、格式、失败恢复和性能回归。P5 负责整合后的用户会话、真实设备、安装与回滚。

## 可运行验收

在仓库根目录构建应用并跑独立包测试。

```sh
cargo test --locked --manifest-path crates/jwm_apps/Cargo.toml --target-dir target/native-apps
cargo build --locked --manifest-path crates/jwm_apps/Cargo.toml --target-dir target/native-apps
(umask 077 && cargo test --locked --manifest-path crates/jwm_file_core/Cargo.toml)
RUN_JWM_MPV_TESTS=1 cargo test --locked -p jwm-bridge --bin jwm-player
cargo build --locked -p jwm-bridge --bin jwm-player
```

原生 UI、桌面入口与播放测试使用独立会话和合成文件。

```sh
python3 scripts/test-native-apps.py --evidence-dir artifacts/content-suite/x11
python3 scripts/test-native-apps-wayland.py --scale 1 --evidence-dir artifacts/content-suite/wayland
python3 scripts/test-native-apps-wayland.py --scale 2 --evidence-dir artifacts/content-suite/wayland
mpv --no-config --vo=null --ao=null --idle=yes --script=bridge/src/player/ui_test.lua
python3 scripts/test-player-desktop-entrypoints.py target/debug/jwm-player
python3 scripts/test-media-defaults.py
python3 scripts/test-content-gstreamer.py --output-dir artifacts/content-suite/gstreamer
```

保留原始日志、运行命令、测试数据规模、可执行文件哈希、源提交和硬件环境。隔离 X11/Wayland、空音频输出、软件解码和真实设备分别记录。冷启动与热启动目标分别采样。连续播放记录帧率、丢帧、音画时差、CPU、GPU 与内存时序。

GStreamer 探针验证生成的 PCM WAV 与 H.264/AAC MP4 可由指定软件解码器完整送入空输出。该探针为管线迁移提供运行时依赖证据。应用内播放和物理输出分别验收。

## 首批验收记录

2026-12-01 在实现提交 `ff583ede283a54fcd0e092e610ab46d9fc7bd5f7` 运行。主机为 Ubuntu 22.04、Linux 6.8、Intel i9-14900K。原生应用和 Files 使用 Rust 1.92.0，播放器使用仓库 stable 工具链。隔离测试使用 Xvfb、Sway 1.7/Pixman、mpv 0.34.1 和 GStreamer 1.20.3。

| 验证 | 结果 |
| --- | --- |
| Image Viewer 与 Notes | 106 项单测通过，私有 X11、Wayland 1× 和 2× 通过 |
| Files | Core 286 项通过、17 项跳过；索引 19 项通过；GTK 139 项通过、83 项原生场景等待独立环境 |
| Music 与 Video | 启用真实 mpv 的 35 项播放器测试通过。两种 GIO 入口、暖切换、字幕偏移、自动进轨及视频窗口退出后续播通过 |
| Bridge | 强制私有 D-Bus 的完整目标测试通过，94 项 bridge 测试与 35 项播放器测试 |
| GStreamer | PCM WAV 与 H.264/AAC MP4 的软件管线通过，实际收到空输出的音频缓冲和视频帧并到达 EOS |

本机的原始日志与哈希回执位于 `artifacts/content-suite`。Files Core 的私有目录夹具需在私有 umask 下运行。当前测量范围为功能和软件管线，性能分位数、物理输出、解码设备、掉电与发布回滚仍待验收。

## 第二批验收记录

| 范围 | 隔离验证 |
| --- | --- |
| Image Viewer | 真实解码子进程覆盖八种格式、坏文件和预算错误。测试验证超时回收、路径与套接字限制、子进程输出边界，原生 X11 与 Wayland 1×、2× 通过 |
| Notes | 原生 X11 覆盖复制稳定 ID 链接、打开目标、反向链接；单测覆盖重启、移动至子目录与重复 ID |
| Music | 独立 SQLite WAL/FTS5 目录跨进程保留。原生 GTK 验证后台扫描、搜索、键盘选曲、播放时钟、停止及窗口复用 |
| Video | 原生 GTK/GStreamer 验证实际纹理、跳转、双音轨、内外字幕像素、外置字幕加载后的音轨和暂停位置、坏文件及 EOS |
| 安装与激活 | 临时用户目录实际构建五个二进制，四个 GTK/Cairo 应用入口通过桌面文件校验。GIO 启动 Music 并为 Video 打开带空格文件名，截取实际解码画面 |

在私有显示和总线上运行新媒体用例。当前本地验证环境为 GTK 4.6.9、GStreamer 1.20.3 和 Rust 1.92.0。

```sh
cargo build --locked --manifest-path crates/jwm_music/Cargo.toml --features gtk-app
xvfb-run -a dbus-run-session -- /usr/bin/python3 crates/jwm_music/tests/gtk-smoke.py
xvfb-run -a dbus-run-session -- cargo test --locked --manifest-path crates/jwm_video/Cargo.toml \
  --test native_playback -- --ignored --nocapture
/usr/bin/python3 scripts/test-native-content-install.py
```

首内容比较使用 `c326b532` 和 `88cdb6b0` 的独立开发构建、热文件缓存、每次新进程、私有 Xvfb 和屏幕像素观察。绑定 CPU 6–11 的交错复测中，每个应用及版本有 16 个样本，失败为零。该样本数下 P95 和 P99 均取最大样本。

| 应用 | 基线 P50 / P95 / P99 | 候选 P50 / P95 / P99 |
| --- | --- | --- |
| Image Viewer | 168.20 / 194.11 / 194.11 ms | 192.03 / 240.42 / 240.42 ms |
| Notes | 125.16 / 244.67 / 244.67 ms | 123.69 / 165.43 / 165.43 ms |

首次未绑核批次的 Viewer P95 为 328.44 → 707.09 ms，Notes 为 429.12 → 506.78 ms。两批样本均保存在 `artifacts/content-suite/second`。Viewer 的候选耗时有所增加，详细归因及冷启动、真实显示、发布构建和 60 分钟内存目标待验收。

## 第三批验收记录

| 项目 | 实现与验证 |
| --- | --- |
| 共享解码与缓存 | Files Quick Preview 与缩略图继续使用缩放 JPEG 和有界 PNG 路径。Viewer 的兼容静态 PNG/JPEG 走同一解码库，保留 PNG 原始通道参与 Cairo 转换。三个入口共用按字节和条目淘汰的内存缓存实现。各入口在复用前复核文件版本 |
| Image Viewer | 解码父进程验证并私有映射密封的结果缓冲，Cairo 可在关闭 FD 后继续使用像素。受限子进程协议、常见图像格式、原始像素以及隔离 X11/Wayland 通过 |
| Notes | 后台知识索引复用持久化的未变化记录。验收覆盖外部修改、重命名和后台扫描期间继续编辑、保存及关闭。Ctrl+F 支持前置 `tag:名称` 过滤，忽略代码示例里的标签和链接 |
| 音频队列 | Music 的 SQLite 队列持久化顺序与游标，重启恢复为停止状态。实际 GTK 验收覆盖入队、EOS 自动进轨、重开和继续队列；失效文件版本拒绝播放。MPRIS Next 在后一项有效时可用，保持暂停和停止状态 |
| 桌面媒体控制 | 两个 GTK 媒体应用复用独立 MPRIS 服务。私有 D-Bus 验收覆盖真实媒体元数据、状态、跳转、Seeked、音量和退出。Video 还验证了新进程通过原生按钮恢复本地视频位置 |
| NVDEC | RTX 4090 D、驱动 570.153.02、GStreamer 1.20.3。在明确选择 `nvh264dec` 的 Video 原生门禁中，实际工厂与 NV12 caps 均有回读，GTK 显示 320×180、20 fps 样本的正确像素，暂停跳转和 EOS 通过 |

Files 私有 X11 像素验收覆盖坏文件、反向导航和关闭重开。Ubuntu 22.04 的 Python 3.10 运行该现存探针时由启动器提供了等价的流式 SHA-256 辅助函数。原始记录位于 `artifacts/content-suite/third`。

第三批安装复测还覆盖私有会话总线结束时的清理。MPRIS 在注册对象的同一连接上请求名称，连接断开后停止发信号。两个实际应用的私有总线回归和安装启动复测均通过，独立断线测试记录在 `mpris-disconnect.log`。

独立 4K60 H.264 离屏对照使用 3840×2160、180 帧的自建视频，统一经过 RGBA 转换后送入空输出。两次 NVDEC 和两次软件解码均交付 180 帧并到达 EOS。NVDEC 总 CPU 时间为 2.89–2.95 秒，软件为 3.59–3.68 秒。NVDEC 墙钟耗时 3.48–3.49 秒，软件为 2.14–2.15 秒。本次观察包含管线启动和 CPU 像素转换，GTK 的持续 4K60 呈现、零拷贝和物理设备矩阵仍待验证。

Viewer 直接转换正常 PNG 通道后，交错开发构建的热缓存首内容中位数为 160.15 ms，基线为 184.33 ms。两轮各版本 16 样本的 P95 波动较大，原始记录保存在 `first-content` 和 `first-content-optimized`。冷启动、正式发布构建及稳定性仍有独立门禁。

## 第四批验收记录

| 项目 | 本轮范围 |
| --- | --- |
| 跨进程图像缓存 | 私有 X11 启动独立 Viewer 和 Files 进程，双向复用同一 PNG 光栅并检查实际像素；替换源文件后获得新像素。单测覆盖校验损坏、权限、忙锁、空间与淘汰，JPEG 缩略图按精确解码配方缓存 |
| Music | GTK 和 MPRIS Previous 复用同一队列导航。恢复状态含曲目、位置和播放状态，过期会话写回被拒绝。私有桌面验收覆盖停播、暂停、恢复、源文件替换及显式文件打开 |
| Video | 原生 GTK paintable 支持共享 GLMemory。隔离 X11 测试注入 GL 失败，观察到保留系统内存 BGRA 的回退并继续解码。RTX 4090 D、驱动 570.153.02 的私有 Sway GLES2 环境中，H.264 样本从 NVDEC 的 NV12 GLMemory 到 GTK 的 RGBA GLMemory，验证了 3840×2160、60 fps、6 秒、360 帧、零丢帧和 EOS |
| 发布路径 | 可选套件包含四个独立原生二进制、桌面入口及安装器。私有用户目录验收覆盖版本原子切换、校验失败、路径冲突、升级、回滚及卸载后保留笔记、音乐库和 MIME 配置。 [打包说明](../../packaging/content-suite.md) |

正式优化构建比较 `fce780e3` 与 `11a74d2c`，各应用及版本 24 个热缓存新进程样本。私有 Xvfb 从首个实际内容像素取样，图像磁盘缓存关闭。

| 应用 | 基线 P50 / P95 / P99 | 候选 P50 / P95 / P99 |
| --- | --- | --- |
| Image Viewer | 91.66 / 118.76 / 160.58 ms | 93.76 / 113.97 / 117.00 ms |
| Notes | 112.09 / 130.33 / 134.75 ms | 120.81 / 143.12 / 144.99 ms |

原始记录位于 `artifacts/content-suite/fourth`。GPU 验证覆盖单设备上的短时 H.264 4K60 路径。物理刷新、其他 GPU 和编解码器、冷启动和长时间稳定性仍有独立门禁。

使用 `fce780e3` 的旧版正式构建和 `c7027174` 的候选正式构建完成了 33 项生命周期检查。四个二进制在两个版本中均不同，安装、升级和回滚共验证了 12 次实际 GIO 原生窗口启动。Music 的新播放记录进入扩展表，基础库保持 `user_version=2`。在候选程序实际初始化扩展后，回滚到旧版，旧版命令行仍能查询同一条真实索引曲目。

候选包和 SHA-256 文件位于 `artifacts/content-suite/fourth/verified-release`，同一输入连续打包的结果一致。生命周期 JSON 位于 `artifacts/content-suite/fourth/final-lifecycle/report.json`。GPU 字幕验收也保留了 GLMemory 与合成元数据，并通过实际字形像素验证，记录见 `video-gpu-wayland/presentation.json`。

## 第五批验收记录

| 项目 | 本轮范围 |
| --- | --- |
| Image Viewer | 私有 X11 验证图库可见页、键盘跨页打开、胶片条点击、退出图库时保留当前图片、外部替换后的刷新，以及旋转和翻转后的四象限像素。源图像哈希保持一致 |
| Notes | Ctrl+F 使用持久 SQLite FTS5，保留普通字面搜索和标签过滤。私有 X11 验证查询、重新打开、索引复用和现有 wiki 链接。单测覆盖过时结果、缓存不可用和文件变化 |
| Music | 兼容的本地队列使用同一播放管线衔接。GStreamer 的 appsink 对比逐样本 PCM 数据、帧数和播放时间戳。私有 GTK 验证显式打开文件会取消队列衔接。回归覆盖源替换、队列失效和停止或跳转时的清理 |
| Video | 原生界面与 MPRIS 共用 0.25×–4× 变速。GTK 验证 A/B 循环、清除标记和重启恢复速度，旧版仍可使用原有播放记录表 |

图库采样使用优化构建、热文件缓存、每次新进程及私有 X11，从按下 G 到首次可见页 24 张缩略图的实际像素全部匹配。每个样本使用 72 张图片的目录。

| 图库样本 | 次数 | P50 / P95 / P99 |
| --- | --- | --- |
| 640×400 PNG | 16 | 129.97 / 146.84 / 146.84 ms |
| 3840×2160 JPEG | 16 | 150.70 / 265.51 / 265.51 ms |

Notes 的优化构建对 1,000 篇约 1 KiB 的独立笔记执行 30 次热缓存后端查询，每次重新打开 SQLite 连接并核对文件元数据。P50/P95/P99 为 5.50/5.89/6.14 ms，首次建索引为 194.87 ms。查询界面输入到呈现的延迟另行验收。

Music 的七组 PCM16 WAV 夹具覆盖 8、44.1、48、96 和 192 kHz，包含单声道、立体声及带 50 ms 界面处理延迟的三曲队列。满足兼容条件的切换逐样本匹配源数据，播放时间戳连续。其他格式使用普通进轨。物理音频输出和压缩格式的无缝播放待验收。

Video 的 320×180、20 fps H.264 编码帧夹具在 RTX 4090 D 上使用 GStreamer 1.20.3 的 `nvh264sldec`。私有 Wayland 验证 2× 时钟、三次可见的 A/B 循环和跳转后目标帧的时间戳及实际 GTK 像素。最终回归的 12 次跳转从命令到读回匹配 GTK 像素的 P95 为 38.39 ms。另一次 H.264 4K60 运行交付 360 帧、零丢帧并到达 EOS，验证了 GLMemory 字幕图层。物理刷新、保音调和更广硬件组合待验收。

原始样本位于 `artifacts/content-suite/fifth`。其中包括 `gallery-parallel-png`、`gallery-parallel-jpeg`、`notes-fts-benchmark.log`、`music-gapless` 和 `video-controls`。物理显示、冷缓存和更广格式待验收。

## 第六批验收记录

| 项目 | 本轮范围 |
| --- | --- |
| Files 最近打开的内容 | 从「操作」打开统一入口。记录默认关闭，开启后四个原生应用共用最多 64 条本机记录。可清除记录或关闭并清空。Files 在交给系统默认应用前重新核对文件版本和类型 |
| Music 本地歌词 | 从当前音频文件旁读取 LRC 或纯文本。独立工作线程核对媒体和歌词的身份。原生测试验证暂停、前后跳转、自动进轨与文件替换后的显示。另验证两线程并发初始化新音乐库 |
| Video 逐帧与截图 | 在支持交互的解码器上，暂停后可向前推进一帧并保留变速与 A/B 标记。截图捕获实际 GTK 视频画面，以 PNG 明确另存。取消和目标已存在时保留原文件 |
| Notes 版本历史 | 管理笔记保存前记录原始字节。Ctrl+Shift+H 打开历史并预览。恢复前保存当前版本，并核对当前文件及所选快照。私有 X11 验证前后版本均可恢复，同名文件被外部替换后拒绝恢复 |

最近记录保存在 `$XDG_STATE_HOME/jwm-content-recent`，默认路径为 `~/.local/state/jwm-content-recent`。私有 X11 与 D-Bus 验证四个真实应用分别生成记录、Files 重新打开图片后的实际像素、替换同名文件后拒绝从旧记录打开，以及关闭和清除后继续浏览的隐私行为。

Video 编码帧验收在无状态 NVDEC 的私有 Wayland 会话中验证了连续画面、倍速和 A/B 标记保留，以及截图像素与当时显示帧一致。原生 X11 验收覆盖逐帧、另存、取消和播放恢复。截图的安全发布要求目标文件系统支持匿名临时文件和硬链接。

Notes 历史位于笔记目录中的 `.jwm-history` 私有目录。每篇笔记保留最多 20 个版本，目录总量上限为 2048 个版本或 256 MiB。验收覆盖原始字节、旧版备份、锁、进程中断以及外部冲突。Music 在 GStreamer 1.20 下的正式串行门禁通过，并行压力测试仍复现过旧解码组件的清理问题。

原始验收记录位于 `artifacts/content-suite/sixth`。

## 第七批验收记录

| 项目 | 本轮范围 |
| --- | --- |
| Image Viewer 非破坏裁剪 | 原生 X11 在旋转、镜像后的实际画面拖选 80×94 区域，导出 PNG 逐字节匹配参考像素和透明通道。单测覆盖全部旋转与镜像组合、取消、拒绝覆盖及原文件替换。私有 Wayland 1× 和 2× 验证键盘选区和 PNG 像素 |
| Notes 内容寻址附件 | 原生选择器插入标准 Markdown 相对链接。私有文件按 SHA-256 去重。隔离 X11 验证导入、重复导入、只读打开、符号链接拒绝，以及读取被卡住时继续编辑、保存和关闭，取消后未插入过期链接 |
| Music ReplayGain、EQ 与限幅 | GStreamer 实际渲染样本的 Track / Album RMS 分别为 0.50× / 0.25×。低频调节时 50 Hz RMS 为 3.44×，5 kHz 为 1.0002×。限幅测试峰值为 0.99999976。兼容的三曲队列在启用效果时交付 66,150 帧和两次衔接，时间戳间断为 0 ns |
| Video 保音调变速和音画同步 | 私有 PulseAudio 会话接入 ALSA S/PDIF，使用实际 PCM 和 Wayland 渲染帧验收。两轮复测在 0.5×、1×、2× 的 440 Hz 声部测得 440.00–440.42 Hz。关闭滤镜的对照组测得 220.00、440.00、882.08 Hz |

Video 早期复测在 2× 时跳过了画面转换前的连续编码帧，配对区间上界为 45.33 ms。将目标画面采样间隔缩短至 2 ms 后，两轮复测保留全部音频脉冲、实际闪帧与相邻编码帧。相同 40 ms 门限下，0.5×、1×、2× 的较大一轮配对上界为 37.92、10.49、11.48 ms。测量覆盖 ALSA 输出和 GTK 渲染帧，物理面板和扬声器的同步仍需实测。

4K60 纯视频回归保持 360 帧、零丢帧和 GPU 字幕的严格检查。早期候选复现字幕下游协商丢失 GLMemory。外置字幕重载时重建原生 sink 链后，四次严格复跑均通过，活动 NVDEC 解码器保持 GLMemory，GTK 显示了实际字幕像素。已发布基线的两次对照均交付 360 帧。另一次 GTK/MPRIS 复跑的应用断言通过，测试清理遇到断开的私有 GVfs 挂载，现已补上该挂载的清理。

多窗口打开损坏文件后退出的回归捕获到 GL 库卸载时仍在运行的上传线程。窗口关闭现在先保存续播状态，再显式将每个播放管线切到 NULL。修复后，三次原生 GTK/MPRIS 退出回归、一次 GDB 下的同场景回归及软件原生测试均通过。

用 Rust 1.92 优化构建测量 `96bc360d` 和应用候选 `34338de0`。在固定 CPU 6–11 的私有 X11 会话，使用同样的 72 张 640×400 PNG 夹具，从键盘命令量至目标图像像素确认。两版交错各跑两轮，每种操作各 64 个样本。

| 导航 | 已发布版 P50 / P95 / P99 | 候选版 P50 / P95 / P99 |
| --- | --- | --- |
| 普通连续切换 | 37.48 / 38.79 / 45.77 ms | 37.66 / 38.40 / 38.97 ms |
| 间隔 180 ms 的相邻切换 | 9.21 / 9.95 / 23.20 ms | 9.28 / 9.91 / 11.16 ms |

这组数据覆盖热文件缓存和私有显示的两类导航。冷启动、不同格式和物理显示另行验收。

原始验收记录位于 `artifacts/content-suite/seventh`。

## 第八批验收记录

| 项目 | 本轮范围 |
| --- | --- |
| Image Viewer 与 Files ICC 色彩 | 两个实际 X11 窗口显示同一份带线性 RGB 配置文件的 PNG，采样与 Little CMS 独立参考一致。输入值 `(64, 128, 16)` 对应 sRGB `(137, 188, 71)`。跨进程缓存双向命中，同名替换后更新像素。Viewer 的 TIFF 回退及裁剪 PNG 的 sRGB 标签也通过 |
| Notes 每日笔记、模板和快速记录 | 私有 X11 验证同日复用并保留光标和未保存内容，只读模板生成独立草稿，日期、时间和光标标记展开。快速记录创建单独文件。并发创建和外部文件替换测试验证原子发布及拒绝覆盖 |
| Video 队列与历史 | 原生选择器添加本地视频。到达片尾后逐项切换并实际显示红、绿、蓝画面，倍速保持。测试覆盖队列保留与恢复、拒绝已被替换的文件、从历史恢复暂停状态和 MPRIS Next。旧五列播放记录表继续支持旧版写入 |

ICC 测试覆盖 JPEG 分段配置文件、灰度配置文件、透明通道和旧缓存键失效。输出目标为 sRGB。显示器输出配置文件、HDR 和更多色彩空间仍需各自验收。

第七批 Viewer 优化构建 `34338de0` 的 60 分钟长测完成。i9-14900K 上的私有 X11 会话使用 72 张 640×400 PNG，每秒切换一次，3,600 次均确认了实际图像像素。窗口进程 RSS 前后各十个采样点的中位数分别为 36,756 KiB 和 36,824 KiB，增长 0.185%。峰值为 36,824 KiB，采样时最多一个解码子进程。切换 P50/P95/P99 为 9.14/19.94/21.96 ms。原始数据位于 `artifacts/content-suite/seventh/continuous-browsing/report.json`。

Music 交叠淡变继续在本地分支 `work/content-crossfade-p8` 的 `6b025672` 验证。该实验用真实双源混音和独立增益坡道，使首个交叠缓冲等待带文件版本与队列 epoch 校验的持久游标提交。时钟驱动试验在 1.0024 秒进入交叠，3 秒交付 144,000 帧，重开数据库保留新游标。原生播放设备和控制层接入仍在推进。

原始验收记录位于 `artifacts/content-suite/eighth`。

## 第九批验收记录

四个原生应用已接入 Ctrl+K 命令搜索。核心按标题、别名和快捷键匹配，只把类型化命令交回各应用原有的处理入口。Music 和 Video 共用 GTK 对话框，Viewer 和 Notes 使用原生 Cairo 对话框。

| 应用 | 实际交互验收 |
| --- | --- |
| Viewer | X11 验证查询、方向键和 Enter，Wayland 1×、2× 验证命令执行后实际像素由 400×200 转为 200×400 |
| Notes | X11 验证鼠标执行和 Esc 后恢复光标、保留草稿。Wayland 1×、2× 通过命令创建并保存独立笔记，原笔记内容保留 |
| Music | GTK 验证搜索后停止、继续、打开与重置音效、定位曲库搜索；取消操作保留播放与均衡状态，空队列查询不触发动作 |
| Video | GTK 验证暂停和逐帧、当前不可用动作过滤、文件对话框模态保护，以及方向键分别选择播放信息和历史 |

可选无障碍构建的 Viewer 和 Notes 均在私有 X11 与 AT-SPI 中验证了查询焦点、筛选后的语义结果、结果触发及实际画面变化。文本范围接口、语音输出和 Wayland 下的 AT-SPI 另行验收。

Music 交叠淡变的本地实验推进到 `work/content-crossfade-p8` 的 `9068a1cb`。独立 PulseAudio 服务的真实 `pulsesink` 与 `parec` 监测验证了交叠期有连续输出、替换源的输入被拒绝以及管线在退出前完成排空。播放器原生交叠控制仍在推进。

同一实验分支的 `b0cfeacf` 增加异步控制。私有 PulseAudio 空设备上，交叠前暂停 1.2 秒时没有推进持久游标，继续后完整交付 144,000 帧。暂停时停止保留原游标，后继曲目的样本没有进入监听流。播放界面、MPRIS、跳转及交叠中途控制仍需验收。

用第八批与第九批的两组实际调试构建验证了私有用户安装、升级和回滚。33 项检查与 12 次图形应用启动全部通过，覆盖并发安装及回滚、卸载重试、用户数据与 MIME 选择保留。回滚后旧 Music CLI 查询返回原曲库记录。

Video 的字幕延迟以媒体秒计，正值延后，负值提前，范围为 ±60 秒。工具栏和命令面板都能重置，打开新媒体时归零。真实渲染像素验收覆盖 Matroska 内嵌 SRT 与外置 SRT，在 1×、2× 下各验证了 −0.8、0、+0.8 秒及跳转后的字幕位置，另核对暂停、继续、隐藏字幕与重新载入外置字幕。

默认延迟的 GPU 回归在 RTX 4090 D 的私有 Wayland 中走 `nvh264sldec` 和 GLMemory。4K60 样本提交 360 帧，零丢帧，外置字幕仍以合成图层呈现并匹配实际字形像素。

Notes 的 Ctrl+K「复制当前块的稳定链接」在纳入知识索引的笔记内为当前 Markdown 顶层块写入稳定 ID。Ctrl+Enter 打开 `[[id:文档ID#块ID|标题]]` 后选中目标源码。真实 X11 验收覆盖同文档跳转、段落编辑、前方插入、笔记改名、重复标记拒绝，以及标题、列表、引用、围栏代码、缩进代码、表格和分隔线。列表和引用的子块使用所属顶层块的 ID，标记须紧邻目标块。YAML 前置元数据保留在原位置，Markdown 预览隐藏独立的块 ID 标记。

原始验收记录位于 `artifacts/content-suite/ninth`。

## 第十批验收记录

Viewer 可从工具栏、快捷键 I 或 Ctrl+K 打开图片信息。元数据由现有隔离子进程按需读取，范围为文件开头的 8 MiB。私有 X11 使用带真实 EXIF 和 ICC 的 JPEG、PNG 验证原始尺寸、方向、相机、镜头、带时区的拍摄时间、GPS 和 ICC 信息。两个格式均确认了方向变换后的实际像素、AT-SPI 描述和同名替换拒绝。

Notes 的离线 Markdown 预览支持希腊字母、常用运算符、上下标、分数和根式，并为已识别语言的围栏代码着色。原生 X11 验证了公式和高亮的实际画面、只读导航与返回编辑后的光标位置，Pango/Cairo 另在 1×、2× 核对渲染。超出支持范围的语法按源文显示。完整 TeX 排版和 Mermaid 图形各有后续门禁。

Mermaid 的本地评估用 Rust 1.92 编译固定版本 0.3.1，并验证流程图、时序图、类图、ER 图和状态图的 SVG 标签与图形。实验分支 `130f1772` 另验证五类图的 Cairo 像素、两档宽度、超时回收和八种按源文回退的场景。资源解析器拒绝外部文件、网络和 data URI 图像。Notes 的预览布局、滚动和更广语法仍需验收。

Music 交叠实验 `1ffac5d6` 验证切换前后不同的队列游标，以及保留音效和音量的跳转与下一首。真实 PulseAudio 监听覆盖交叠中暂停、继续、停止和过期队列替换。后续 `f6cec1f0` 由现有音频引擎接收带代次校验的重开请求，并用真实解码验证过期请求拒绝和用户较新的跳转。播放器接入仍在本地分支推进。

默认调试构建的首内容采样在 i9-14900K 的 CPU 24–29 和私有 X11 下进行，源码记录为 `94b02094`。两应用各启动 24 个新进程，文件缓存预热。从启动至观察到实际内容像素的 P50/P95/P99，Viewer 为 233.64/270.57/283.97 ms，Notes 为 183.61/240.21/240.80 ms。原始样本位于 `artifacts/content-suite/tenth/first-content/report.json`。

Video 修复 NVIDIA 解码器加载字幕时的内存协商。播放信息显示实际分配器，和解码器协商的 caps 一起用于复验。RTX 4090 D、驱动 570.153.02、GStreamer 1.20.3 的私有 Wayland 测试覆盖内嵌与外置 SRT 在 1×、2× 的三档延迟，以及外置字幕重载。两轮均观察到 NV12 GLMemory 与实际 GLMemoryPBO 缓冲，非 GL 缓冲计数为零。4K60 再次交付 360 帧、零丢帧。私有 X11 验证软件解码和注入 GL 故障后的系统内存回退及实际像素。

原始验收记录位于 `artifacts/content-suite/tenth`。

## 第十一批验收记录

Viewer 的 Ctrl+F 搜索当前图片集合，也可从命令面板打开。可组合 `name:`、`camera:`、`lens:`、`date:`、`gps:` 和 `icc:`，普通词匹配文件名和元数据。后台检查完整集合，先显示已匹配的结果。面板最多列出 512 项，可继续细化条件。元数据按文件版本在窗口内复用，缓存限 4 MiB、4,096 项。

私有 X11 验证相机、日期、GPS 和 ICC 的组合查询、旧查询取消、读取缓存和匹配图片的实际像素。同名文件在结果显示后被替换时，打开动作拒绝新版本。私有 Wayland 在 1×、2× 均通过 EXIF 相机搜索，并核对所选图片的 120×80 原始像素。

Notes 的普通 Markdown 预览已组合显示 Mermaid 图形和正文，每篇文档最多渲染四个顶层图块。私有 X11 核对流程图、时序图、类图、ER 图和状态图的实际像素，并验证两个图块、混合滚动、宽度变化、源文回退及编辑后回收被挂起的渲染进程。私有 Wayland 在 1×、2× 核对流程图、滚动和版本刷新。渲染由隔离子进程离线执行，使用已载入的程序映像和预先读取的本机字体。安装及回滚测试覆盖旧版载荷清单和新增的依赖声明。

Video 时间轴悬停按需显示 160×90 的实际视频帧，由独立进程从当前媒体的已打开描述符解码。文件校验、解码和超时退出由后台负责。私有 X11 在 1 秒和 3 秒分别核对了独立缩略图表面上的红色和蓝色像素，并验证播放器持续暂停、保留 2× 设置，退出窗口时回收任务，以及同名替换后清除过期预览。RTX 4090 D 上的 4K60 回归再次交付 360 帧、零丢帧。

Rust 1.92 优化构建 `9228a468` 在 i9-14900K 的 CPU 24–29 和私有 X11 下完成三组首内容测试，每组 24 个新进程样本。每次启动前均确认私有二进制和样本文件的页缓存驻留数为零。耗时包含进程启动、窗口发现和内容像素观察，系统库、合成器与存储设备的缓存可保持热状态。

| 场景 | P50 | P95 | P99 |
| --- | ---: | ---: | ---: |
| Viewer · 1920×1080 合成 PNG | 132.08 ms | 139.43 ms | 143.52 ms |
| Notes · 1,552 字节合成 Markdown | 167.08 ms | 175.29 ms | 178.55 ms |
| Viewer · 3840×2160 合成纯色 JPEG，质量 95 | 195.84 ms | 212.61 ms | 219.09 ms |

命令 `scripts/benchmark-content-native.py --cache-mode cold-owned --include-4k-jpeg` 记录每个文件的页驻留证据。原始样本位于 `artifacts/content-suite/eleventh/optimized/cold-owned-first-content/report.json`。

原始验收记录位于 `artifacts/content-suite/eleventh`。

## 第十二批验收记录

Files 的「操作 → 搜索内容」可在同一窗口查询已授权本地文件夹中的笔记正文、照片 EXIF、音频标签和视频标题。授权以目录身份为准。每个根限于同一挂载内可读取的普通非隐藏文件，最多 2,048 个内容文件、8 MiB 索引正文和元数据，可登记八个根。照片解析使用受限子进程，音视频标签由可选的 ffprobe 通过已打开的描述符读取。

索引保存在私有状态目录的 SQLite WAL 数据库，FTS5 处理较长词，短词按字面匹配。更新复用相同文件版本的条目，提交前核对授权代次。授权列表可撤销已移走的根。打开搜索结果通过现有文件版本、目录身份和默认应用检查。

私有 X11 在两个明确启用的目录中核对了四类真实字段、增量复用、符号链接排除、终止未提交的 SQLite 写进程后读回先前结果、默认应用实际读到的笔记、文件替换拒绝，以及撤销不可达目录。Files 最近内容的四应用回归也通过。

索引核心的调试构建在 i9-14900K、CPU 24–29、热文件缓存的 ext4 上测量 1,000 篇合成 Markdown。首次空库建索引耗时 270.21 ms，重扫耗时 143.89 ms 并复用全部 1,000 条内容。28 次新开 SQLite 连接的双词正文查询每次返回 50 项，P50/P95/P99 为 1.93/2.00/2.01 ms。测量不含图形交互开销。原始样本位于 `artifacts/content-suite/twelfth/content-index/index-measurement-disk.json`。

Viewer 对大型 P6 PPM 和 24 位 BMP 按可见区域读取原图像素。独立进程基于打开的描述符读取图块，缩放和平移沿用同一份源坐标。私有 X11 用两张 16,000×12,000 的合成图验证原尺寸、平移、旋转和镜像后的 2,304 个精确像素，并在切图时回收滞留进程。调试构建的 Viewer 峰值 RSS 为 54.4 MiB，解码进程每 5 ms 抽样的最高 RSS 为 16.0 MiB。样本由私有 tmpfs 生成并预热。

Video 可从窗口或命令行打开用户明确选择的直接 HTTP(S) 媒体地址。私有 X11 和本机回环测试验证了 MP4 范围跳转、无总长度的 MPEG-TS 直播、HTTPS 证书校验、404 处理及取消后恢复。播放器和缩略图子进程在创建媒体源前校验地址，回归测试中的内嵌容器引用未触发目标请求。RTX 4090 D 的本地 4K60 回归交付 360 帧、零丢帧。

原始验收记录位于 `artifacts/content-suite/twelfth`。
