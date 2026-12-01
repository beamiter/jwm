# JWM Files SOTA 缺口审计

审计日期为 2026-12-01，源码基线为 `1b3907f236`。范围来自用户指定的 [JWM Files SOTA 方案](https://chatgpt.com/share/6b0e7e42-ce50-83e9-965c-ebb1e05e3562)，包含其十个工程方向、FILES-001–014 和 Phase 0–6。本文记录完整目标的现状，后续实现和验收须逐项更新证据。

## 证据规则

“已实现”需要生产入口和实现源码。“隔离验证”需要具体提交、命令、环境和结果。“真实桌面验收”需要目标桌面会话、应用版本和实际行为回执。测试文件存在只证明可执行检查已经编写。历史结果仅覆盖记录的提交和环境。本次执行结果以机器可读验收报告为准。

仓库已有四个独立 Files 工作区 `jwm_file_core`、`jwm_file_index`、`jwm_files`、`jwm_markdown`。后续模块边界应复用这些实现，遵循[架构依赖规则](../architecture.md)。本轮审计未将方案中建议的十个 crate 名称作为必须一次性搬迁的要求。

## 现有能力与差距

| 领域 | 已实现的生产能力 | 可核查的隔离证据 | 尚需完成的产品证据或实现 |
| --- | --- | --- | --- |
| 本地目录与文件树 | `local/progressive.rs`、`scan_worker.rs` 的分阶段扫描、取消、generation、有限待处理槽，GTK 虚拟列表/网格与树 | `directory.rs`、scan worker 单元测试，`bench_ui.rs`，历史[目录基准原始 CSV 与方法](../benchmarks/files-listing-2026-11-30/README.md) | 百万条目、1000 次切换、滚动帧时间、冷缓存、峰值 RSS 和多种存储的统一运行结果 |
| 复制、移动、Trash | 持有目录 FD 的操作、no-replace 提交、跨挂载复制校验、取消、队列、copy journal、move intent、Trash 与专用撤销 | core 操作测试、`move-intent-ext4.sh`、`volume-trash-ext4.sh`、GTK 队列/恢复测试 | 跨全部操作的统一持久状态机、可重复恢复协议、统一 Undo/Redo，断电与掉盘验证 |
| 崩溃记录 | `copy_journal.rs` 的 Prepared/Published 观察、managed journal、`move_intent` 审查与存储 | 对应 core 单元测试与 ext4 测试工具 | 每个可恢复阶段的明确恢复路径，10000 次随机故障、1000 次竞争、1000 次恢复；元数据吻合只构成观察证据 |
| 文件身份和权限 | `DirectoryHandle`、设备/inode 观察、nofollow、基于持有 FD 的权限修改、GTK 权限矩阵 | [权限安全验收](../files-permissions-security-acceptance-2026-12-01.md)记录普通 UID 的 10 项通过及基线 3 项错误目标变更复现 | 原生 GTK 执行在该报告中待运行，跨内核/procfs 能力、ACL 编辑、锁信息、特殊权限位编辑及统一安全矩阵 |
| 预览 | 有界文本、位图、缩放 JPEG、缓存/预取、EXIF、波形与归档条目预览，查找和图片导航 | core preview 测试、`preview_race.py`、像素回归工具、GTK held-completion 测试 | 统一 handler 协议和解码进程隔离、超时/内存硬限，PDF/视频/Office/Hex、SVG/HEIC/RAW 等格式覆盖 |
| 文件管理工作流 | 多窗口、标签、书签、会话、路径补全、目录对照、哈希比较、批量改名、大小统计、ZIP/TAR 操作 | GTK 原生 acceptance 模块和 core rename/archive 测试 | 两个可写独立导航栏，正则/日期改名，持久标签/颜色，完整空间可视化和统一任务中心 |
| 索引与搜索 | `NameIndex::memory()`、SQLite FTS5 trigram 文件名索引、native byte key、增量目录更新和有界查询 | `jwm_file_index` 单元测试、`index_native_name_acceptance.rs`、搜索基准工具 | 持久内容索引、结构化 type/time/size/content/tag 查询、排除/隐私/CPU/空间策略、语义索引 |
| Provider/VFS | `Location::Local(PathBuf)` 与本地 provider，GIO 原生挂载/弹出入口 | 本地 provider 测试、device release 和 ext4 工具 | SFTP/SMB/WebDAV/GVfs/Archive 统一 location，capabilities、认证、断线/取消、跨 provider 操作和缓存一致性 |
| 桌面集成 | FileManager1、GIO 打开、desktop entry、URI 拖放、默认关联事务及持久关闭/恢复 | [默认管理器设计与回执](../jwm-files-default-manager-design.md)、两份 session defaults JSON、X11/Wayland/portal smoke | GNOME/Plasma/Xfce/JWM 的真实会话矩阵，GTK/Qt/Electron/浏览器及登录/升级/卸载/掉电生命周期 |
| 交互与可访问性 | GTK 键盘快捷键、选区/焦点控制、网格缩放、可读标签和书签无障碍信息 | 原生 GTK 导航、选区、预览及标签交互测试 | Ctrl+K 命令面板、可定制侧边栏、统一任务中心、屏幕阅读器、高对比度、RTL、多显示器真实验收 |
| AI 文件工作空间 | JWM 另有 Eva/Companion 能力，Files 本地操作具有可复用边界 | Files 源码审计尚未发现统一受控 AI 文件操作入口及对应端到端回执 | 只读自然语言检索、证据计划、逐文件审批、受控执行/取消、审计与恢复、本地敏感内容保护 |

源码均位于 `crates/jwm_file_core/src`、`crates/jwm_file_index/src` 和 `crates/jwm_files/src`。具体命令、原生测试名称和历史行为边界见 [File Workspace](../file-workspace.md) 与 [File Workspace CI](../../.github/workflows/file-workspace.yml)。

## 已确认的安全问题及当前状态

初始本地 `31b8b6a7` 的权限 ACCESS 分支在 `statat(parent, leaf)` 后按路径 `chmodat`，并发替换可将修改导向其他 inode。更新后的审计基线已包含 `fe1b2847` 修复，通过存活的 O_PATH FD 的 procfs magic link 修改原 inode，失败时返回 I/O 错误。已有报告记录普通 UID、无 capabilities 的受控替换测试通过。[实现与复现证据](../files-permissions-security-acceptance-2026-12-01.md)

当前远端权限工作流的 lint 与普通 UID core 检查成功，原生私有 X11 检查在查找折叠 Expander 内的 `jwm-files-perm-u-r` 子控件时失败。原生 Properties 交互验收仍待修复和完整重跑。PR #464 的后续修复运行在核查时排队，须按最终 commit 与实际 job 状态更新结论。[master 运行与原生 job](https://github.com/beamiter/jwm/actions/runs/46596435342/job/142466605407) · [修复 PR](https://github.com/beamiter/jwm/pull/464) · [后续运行](https://github.com/beamiter/jwm/actions/runs/46603252587)

本地复验已采用 PR #464 的控件查找修复，并隔离 D-Bus 服务自动启动。私有 X11 Properties 检查通过。当前 master 和真实桌面各自需要独立回执。[本地验证基线](SOTA_BASELINE.md)

## 可执行审计入口

统一基准入口为 `benchmarks/jwm-files-benchmark`，统一验收入口为 `tests/acceptance/jwm-files-acceptance`。参数和可选报告路径以各工具的 `--help` 为准。结果应保存精确提交、环境、原始输出和每项状态，并与 [SOTA_ACCEPTANCE_MATRIX.json](SOTA_ACCEPTANCE_MATRIX.json) 对照。完整模式与选定用例运行的覆盖范围须在报告中保留，后续阶段持续扩充实际检查。

## 独立工程项

优先级沿用原方案的工程清单，P0 解决正确性与验收基础，P1 完成性能和产品能力，P2 完成 AI 差异化。各项保留独立验收范围。

| ID | 优先级 | 范围与现状 | 完成证据 |
| --- | --- | --- | --- |
| FILES-001 | P0 | SOTA 基线与差距审计。本报告、架构、路线和机器矩阵固化范围，现有功能已逐类定位 | 完整源码版本、可运行工具、真实运行报告，矩阵与原方案逐项对应 |
| FILES-002 | P0 | Operation Transaction Engine。已有专用操作和队列，需统一持久操作 ID、状态、提交、取消、幂等、结果和 Undo/Redo | 经 UI 正常入口执行各操作，重复/并发调用保持一致，跨挂载提交与源删除各阶段有回执 |
| FILES-003 | P0 | Crash Recovery。复用 copy journal/move intent/Trash，补齐全操作恢复状态 | 在创建、半复制、fsync 前后、目标提交、源删除前后故障并重启，校验哈希/树/权限与恢复幂等 |
| FILES-004 | P0 | File Identity Security。复用 FD 相对操作，审计覆盖/删除/目录替换/挂载点/外部写入/Provider 身份失效 | 确定性攻击与并发测试证明替换对象未被修改，能力失败返回明确错误 |
| FILES-005 | P0 | Permissions Race Tests。FD 修复和普通 UID 受控竞态已具备历史通过证据 | 原生 GTK Properties、0000、父目录/符号链接替换及错误 UI 回执，平台限制有记录 |
| FILES-006 | P0 | Directory Scan Benchmark。复用 provider/GTK 首屏基准，扩充统一结果与环境信息 | 1K/10K/100K/1M，1000 次切换，P50/P95/P99、RSS、冷/热、原始样本 |
| FILES-007 | P1 | Virtualized File Tree。复用已有扫描协调器和虚拟模型，依测量优化 | generation 污染为零，有限并发，首屏及滚动目标达标，list/grid/tree 的交互和内存回归 |
| FILES-008 | P1 | Preview Engine。统一 handlers、格式和资源隔离，保留已有 JPEG/缓存优化 | 1080p/4K/8K，1K/10K 缩略图，异常/超时/取消/内存/编辑冲突及像素验证 |
| FILES-009 | P1 | Unified VFS。统一 provider capabilities 和 location | 本地↔SFTP/SMB/WebDAV/GVfs/Archive 的列表/传输/断线/取消/部分成功，能力差异真实返回 |
| FILES-010 | P1 | Search and Index。复用 FTS5 名称索引，扩充持久内容与结构化查询 | 10K/100K/1M 查询、watch 溢出恢复、暂停/删除/排除/隐私/资源限制 |
| FILES-011 | P1 | Advanced File Operations。双栏、改名正则/日期、标签、归档和空间分析，复用已有工作流 | 预览/冲突/撤销及真实窗口间拖放，ZIP/7z/TAR/Zstandard，任务中心和键盘流程 |
| FILES-012 | P1 | Desktop Integration。保留默认关联事务与后续用户选择，补足 VM 和 UX 矩阵 | Wayland/X11、GTK/Qt/Electron/浏览器/portal、登录/重启/升级/卸载及无障碍回执 |
| FILES-013 | P2 | AI File Workspace。受控只读查询和审批后的事务客户端 | 明确文件清单/差异、拒绝未授权写入、无任意 shell、可取消、可审计、可恢复，敏感内容本地策略 |
| FILES-014 | P0 | SOTA Acceptance Suite。统一已有工具并覆盖故障、规模、桌面和发布门禁 | 10000 故障/1000 竞争/1000 恢复，24/72 小时压力，矩阵全覆盖及原始报告 |

## 性能与可靠性目标

目标来自分享方案，均需对应环境的实际结果证明。

| 端点 | 验收目标 |
| --- | --- |
| 普通目录可见首屏 | P95 ≤ 100 ms |
| 10K 目录可见首屏 | P95 ≤ 500 ms |
| 100K 目录可见首屏 | P95 ≤ 1500 ms |
| 目录切换 | 连续 1000 次，旧 generation 结果污染为 0 |
| 可见区域滚动 | P95 帧耗时 ≤ 16.7 ms，另测 60/120/144 Hz 输入与帧时间 |
| 树/搜索 | 1K/10K/100K/1M 树，10K/100K/1M 搜索，保留 P50/P95/P99 |
| 传输 | 1/10/100 GB 大文件，10K/100K 小文件，1/4/8/16 任务，吞吐/CPU/RSS |
| 远程与预览 | 多种网络延迟，1080p/4K/8K 预览，1K/10K 缩略图 |
| 故障与长期运行 | 至少 10000 次随机故障、1000 次竞争、1000 次恢复，24/72 小时压力 |

所有性能报告应保留硬件、CPU、内存、存储、文件系统、内核、GTK、编译模式、数据集、缓存状态及原始样本。历史 warm provider 和私有显示首屏基准可以作为各自端点的基线。发布性能结论需要同机交错运行和真实显示验收。

## 发布状态

完整 SOTA 发布仍待统一事务/恢复、VFS、预览格式/隔离、内容/语义索引、AI 客户端和完整真实桌面矩阵。发布前须同时证明数据丢失问题为零、全部可恢复状态有路径、P0/P1 安全缺陷清零、性能目标达标、预览资源/异常门禁通过、目标桌面兼容、24/72 小时压力、键盘/屏幕阅读器/多显示器和 AI 权限审计。各阶段依赖和独立交付见[路线图](SOTA_ROADMAP.md)。
