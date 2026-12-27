# JWM Files SOTA 缺口审计

审计日期为 2026-12-01，源码基线为 `1b3907f236`。范围来自用户指定的 [JWM Files SOTA 方案](https://chatgpt.com/share/6b0e7e42-ce50-83e9-965c-ebb1e05e3562)，包含其十个工程方向、FILES-001–014 和 Phase 0–6。本文记录完整目标的现状，后续实现和验收须逐项更新证据。

## 证据规则

“已实现”需要生产入口和实现源码。“隔离验证”需要具体提交、命令、环境和结果。“真实桌面验收”需要目标桌面会话、应用版本和实际行为回执。测试文件存在只证明可执行检查已经编写。历史结果仅覆盖记录的提交和环境。本次执行结果以机器可读验收报告为准。

仓库已有四个独立 Files 工作区 `jwm_file_core`、`jwm_file_index`、`jwm_files`、`jwm_markdown`。后续模块边界应复用这些实现，遵循[架构依赖规则](../architecture.md)。本轮审计未将方案中建议的十个 crate 名称作为必须一次性搬迁的要求。

## 现有能力与差距

| 领域 | 已实现的生产能力 | 可核查的隔离证据 | 尚需完成的产品证据或实现 |
| --- | --- | --- | --- |
| 本地目录与文件树 | `local/progressive.rs`、`scan_worker.rs` 的分阶段扫描、取消、generation、有限待处理槽，GTK 虚拟列表/网格与树 | NVMe/ext4 暖目录五档至百万，私有 X11 和 Wayland 的首行、滚动、峰值 RSS 与零过期切换结果。[原始报告](../../benchmarks/baselines/2026-12-02/directory-scale/README.md) | 16.7 ms 滚动目标，冷缓存、多种存储、物理显示与持续资源边界 |
| 复制、移动、Trash | 持有目录 FD 的操作、no-replace 提交、跨挂载复制校验、取消、队列、copy journal、move intent、Trash 与专用撤销 | core 操作测试、`move-intent-ext4.sh`、`volume-trash-ext4.sh`、GTK 队列/恢复测试 | 跨全部操作的统一持久状态机、可重复恢复协议、统一 Undo/Redo，断电与掉盘验证 |
| 崩溃记录 | `copy_journal.rs` 的 Prepared/Published 观察、managed journal、`move_intent` 审查与存储 | 对应 core 单元测试与 ext4 测试工具 | 每个可恢复阶段的明确恢复路径，10000 次随机故障、1000 次竞争、1000 次恢复；元数据吻合只构成观察证据 |
| 文件身份和权限 | `DirectoryHandle`、设备/inode 观察、nofollow、基于持有 FD 的权限修改、GTK 权限矩阵 | [权限安全验收](../files-permissions-security-acceptance-2026-12-01.md)记录普通 UID 的 10 项通过及基线 3 项错误目标变更复现 | 原生 GTK 执行在该报告中待运行，跨内核/procfs 能力、ACL 编辑、锁信息、特殊权限位编辑及统一安全矩阵 |
| 预览 | 有界文本、位图、缩放 JPEG、缓存/预取、EXIF、波形与归档条目预览，查找和图片导航。[详情侧栏](INSPECTOR.md)按最后选区读取，限制并发、目录计数和归档摘录，复核原生条目 | core preview 测试、`preview_race.py`、像素回归工具、GTK held-completion 测试和侧栏快速切换验收 | 统一 handler 协议和解码进程隔离、超时/内存硬限，PDF/视频/Office/Hex、SVG/HEIC/RAW 等格式覆盖 |
| 文件管理工作流 | 多窗口、标签、书签、会话、路径补全、目录对照、哈希比较、批量改名、大小统计、ZIP/TAR 操作 | GTK 原生 acceptance 模块和 core rename/archive 测试 | 两个可写独立导航栏，正则/日期改名，持久标签/颜色和统一任务中心 |
| [本地空间工具](STORAGE_TOOLS.md) | `Alt+U` 按目录与文件类型比较逻辑大小、已分配块；`Alt+D` 只读查重并定位原生名称 | [私有 GTK 验收](../../crates/jwm_files/src/ui_upgrade_acceptance/storage.rs) 覆盖稀疏文件、取消、分组浏览、部分结果与替换后的定位拒绝，另有 Core 的硬链接和完整摘要测试 | 多种文件系统与真实硬件的性能矩阵，物理设备弹出验证，压缩与共享区块的独占成本 |
| 索引与搜索 | 内存 SQLite FTS5 文件名索引保留原始名称字节；另有显式启用、可撤销、按文档类型筛选的持久正文索引 | [隔离 X11 的 10K/100K 文件名搜索对比](../../docs/benchmarks/files-search/2026-12-02/ci-46915381526/README.md)；正文索引入口与源码边界见 [验收矩阵](SOTA_ACCEPTANCE_MATRIX.json) | 扩展日期/大小/标签结构化查询、自定义排除与资源策略、正文持续更新、语义检索；正文索引和真实桌面未纳入上述性能排名 |
| Provider/VFS | `Location::Local(PathBuf)` 与本地 provider，GIO 原生挂载/弹出入口 | 本地 provider 测试、device release 和 ext4 工具 | SFTP/SMB/WebDAV/GVfs/Archive 统一 location，capabilities、认证、断线/取消、跨 provider 操作和缓存一致性 |
| 桌面集成 | FileManager1、GIO 打开、desktop entry、URI 拖放、默认关联事务及持久关闭/恢复 | [默认管理器设计与回执](../jwm-files-default-manager-design.md)、两份 session defaults JSON、X11/Wayland/portal smoke | GNOME/Plasma/Xfce/JWM 的真实会话矩阵，GTK/Qt/Electron/浏览器及登录/升级/卸载/掉电生命周期 |
| 交互与可访问性 | Ctrl+K 中英文命令面板、按工作区匹配快捷键、异步书签、GTK 选区与焦点控制、网格缩放、可读标签和书签无障碍信息 | [命令面板验收](../../crates/jwm_files/src/command_palette/acceptance.rs)检查慢速书签、关闭取消、原生路径和快捷键覆盖，另有 GTK 导航、预览及标签测试 | 可定制侧边栏、统一任务中心、屏幕阅读器、高对比度、RTL、多显示器真实验收 |
| AI 文件工作空间 | JWM 另有 Eva/Companion 能力，Files 本地操作具有可复用边界 | Files 源码审计尚未发现统一受控 AI 文件操作入口及对应端到端回执 | 只读自然语言检索、证据计划、逐文件审批、受控执行/取消、审计与恢复、本地敏感内容保护 |

源码均位于 `crates/jwm_file_core/src`、`crates/jwm_file_index/src` 和 `crates/jwm_files/src`。具体命令、原生测试名称和历史行为边界见 [File Workspace](../file-workspace.md) 与 [File Workspace CI](../../.github/workflows/file-workspace.yml)。

## 已确认的安全问题及当前状态

初始本地 `31b8b6a7` 的权限 ACCESS 分支在 `statat(parent, leaf)` 后按路径 `chmodat`，并发替换可将修改导向其他 inode。更新后的审计基线已包含 `fe1b2847` 修复，通过存活的 O_PATH FD 的 procfs magic link 修改原 inode，失败时返回 I/O 错误。已有报告记录普通 UID、无 capabilities 的受控替换测试通过。[实现与复现证据](../files-permissions-security-acceptance-2026-12-01.md)

早期远端权限工作流的 lint 与普通 UID core 检查成功，原生私有 X11 检查在查找折叠 Expander 内的 `jwm-files-perm-u-r` 子控件时失败。原生 Properties 交互验收仍待修复和完整重跑。PR #464 的后续修复运行在核查时排队，须按最终 commit 与实际 job 状态更新结论。[master 运行与原生 job](https://github.com/beamiter/jwm/actions/runs/46596435342/job/142466605407) · [修复 PR](https://github.com/beamiter/jwm/pull/464) · [后续运行](https://github.com/beamiter/jwm/actions/runs/46603252587)

本地复验已采用 PR #464 的控件查找修复，并隔离 D-Bus 服务自动启动。随后，`d5374c92` 的 [主线权限验收](https://github.com/beamiter/jwm/actions/runs/46992191537/job/143861873621) 通过 10 项无特权核心检查及私有 X11 Properties 测试，覆盖 `0000` 恢复、过期选择和符号链接；这不是目标桌面的原机验收。[本地验证基线](SOTA_BASELINE.md)

Phase 1 已实现跨挂载源删除前后的目录同步及不确定结果反馈，覆盖普通文件、目录和符号链接。GTK 的普通复制、剪切粘贴、重命名、移入回收站和恢复使用同一 SQLite WAL 操作服务。批量操作按实际执行的项目记录。已签发请求不会重放，未完成记录保留。重启后可只读核查记录的目标，现有重命名撤销和回收站撤销也会记录反向尝试。[跨挂载 PR #467](https://github.com/beamiter/jwm/pull/467) · [操作服务说明](../../crates/jwm_file_ops/README.md)

同一事务服务已覆盖目录与符号链接复制、保留两份和显式托管复制、新建文件/目录/链接、压缩解压及属性权限编辑。日志 v4 记录发布候选、暂存身份和跨挂载源保留路径。日志 v5 进一步绑定工作进程租约与源保留目录。用户确认后，可以结束未发布的中断操作，或把删除尚未开始的保留源移回空闲的原位置。旧记录可继续只读核查。其他中断阶段、部分数据续传和实际断电验证仍待实施。[当前验证记录](SOTA_BASELINE.md)

日志 v6 将已验证的重命名和同挂载移动与各次撤销、重做关联。历史界面显示反向路径并请求确认。执行时核对两个父目录、当前项目和空闲目标，以 no-replace 重命名写入。回执不确定时暂停该操作的后续撤销与重做。跨挂载移动、回收站等其他类型和快捷键仍待纳入统一入口。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v7 为新的反向操作保存发布候选与同步后的回执。持有原操作和反向操作的确切租约并再次核对记录后，可结束未发布操作，或补记已同步操作的完成状态。两项均由用户确认，只写日志。仅保存发布候选的中断操作仍需核查当前目标。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v8 记录普通文件复制的私有暂存身份、源凭据及已同步字节数。续传经用户确认后使用原操作 ID 和租约，逐字节核对已同步前缀，再继续写入并按原目标名称提交。目录复制、跨挂载移动和其他中断阶段仍需补齐恢复路径。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v9 在普通文件复制完成输出核验和目录同步后，先保存回执，再记录完成状态。用户可凭回执补记日志，或在完整暂存仍位于原私有目录时重新确认发布。后者核对原件、完整暂存内容和空闲目标。仅有发布记录且暂存已经消失的情况仍需复核。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v10 将私有暂存的已同步字节、目标同步回执和源删除同步回执纳入跨挂载普通文件移动。确认后可以沿原操作续传、发布完整暂存、从已同步目标继续移除原件，或只补记完成状态。源保留目录的恢复沿用原有入口。目录与符号链接的续传、缺少退役回执的中断删除及物理故障仍需验收。[操作服务说明](../../crates/jwm_file_ops/README.md)

跨挂载普通文件移动可沿原操作续移已绑定的源保留位置。删除前可选择恢复原位或继续完成移动。日志 v15 在删除前保存保留原件见证、目录身份及已核验的 SHA-256。若进程在移除原件后退出，恢复需核对原保留目录确实为空及目标身份和完整内容，然后同步源目录并保存回执。仅有旧删除标记且保留原件缺失的记录仍待复核。[操作服务说明](../../crates/jwm_file_ops/README.md)

普通文件删除后的恢复已通过隔离块设备试验。卸载临时 ext4 目标后，设备映射器使直接块读取返回 EIO。操作保持待恢复，重新挂载同一个卷后可确认完成，目标 inode 和内容相同。物理拔盘和突然掉电仍待验收。[块设备验收报告](../../tests/acceptance/baselines/2026-12-01/regular-unlink-block-fault.json)

日志 v16 记录跨挂载符号链接的原始目标字节、私有暂存目录及发布候选。恢复可继续同一个暂存链接，或对已发布的同一链接重新核验并同步。删除原链接前绑定保留目录和原件见证。删除后中断时，以保留目录、已发布链接及原始字节重新核验，再同步并保存回执。[操作服务说明](../../crates/jwm_file_ops/README.md)

暂存目录丢失时，已有确切发布门禁的普通文件、符号链接和完整目录可以按原目标重新核验并保存新的同步回执。恢复沿用原操作和发布候选，重新核对原件、目标身份和内容。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v18 支持在旧暂存和目标都缺失时明确确认重新暂存。源仍在原位置时，恢复验证原件见证和目录身份。第一个新暂存检查点归档旧绑定，沿用原操作 ID 和租约并推进代次。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v19 支持从已绑定的完整保留原件重新发布跨挂载移动，适用于源删除尚未开始且旧目标和暂存都缺失的情况。Files 核对普通文件已保存的 SHA-256、目录的原清单或符号链接的原始目标字节，保留原路径上后来出现的条目。新目标核验并同步后才重新绑定原保留位置并继续删除。普通文件尚无摘要时，可按原流程恢复到空闲原路径。缺失旧目标和暂存且源删除已经开始的记录仍需复核。[操作服务说明](../../crates/jwm_file_ops/README.md)

符号链接源删除后的恢复也通过隔离块设备试验。ext4 目标卷离线时，操作保持待恢复。重新挂载同一卷后可继续，目标链接 inode 和原始路径字节一致。[块设备验收报告](../../tests/acceptance/baselines/2026-12-01/symlink-unlink-block-fault.json)

日志 v11 为普通文件夹复制绑定源清单摘要、私有暂存和已同步成员。用户确认后可沿原操作核对已完成前缀，继续复制目录、普通文件和符号链接。根目录发布同步后的回执支持补记完成。未知暂存条目仍需复核。[操作服务说明](../../crates/jwm_file_ops/README.md)

文件夹复制也可继续已经记录根发布门禁的操作。绑定暂存仍完整时可按原候选发布。目标已出现时，可在核对完整源清单、目标树的 inode 和内容、原暂存目录后重新同步并记录回执。只有目标名称或部分证据的结果仍需复核。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v12 为文件夹内正在复制的普通文件增加独立字节进度、成员发布门禁和同步回执。用户确认后可沿原操作和暂存 inode 核对已同步前缀并继续。成员同步之后，日志才将其交接给目录成员发布阶段。未知暂存和物理故障验收仍待完成。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v13 为跨挂载文件夹移动绑定完整树暂存和原目录见证。源仍在原位置时，可以继续成员续传、根发布或在核对已同步目标后完成源删除。删除同步回执可用于补记完成。已保留且删除尚未开始的完整原目录仍可恢复原位。[操作服务说明](../../crates/jwm_file_ops/README.md)

文件夹移动也可通过已绑定的源保留目录继续。删除前可以沿用同一个空保留目录移入确切原件，或从已移入的完整原件继续。只有全树删除标记的旧记录需要完整原件才能继续。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v14 在首次删除前封存源和目标清单。每次只记录一个待删除成员，删除并同步其父目录后才推进回执。用户确认后，恢复验证剩余源树、整棵目标树和待确认成员。根目录也有独立门禁和同步回执。清单丢失、无法解释的成员缺失和目标变化继续待复核。无法使用私有暂存的共享目标、真实断电和设备断开仍待验收。[操作服务说明](../../crates/jwm_file_ops/README.md)

日志 v17 为目录复制记录硬链接组，组内名称共享同一个新 inode。恢复核对组内身份和链接计数，移动时同步推进目录游标及受影响组的删除回执。所选目录外的硬链接路径保持原样。已按旧格式独立复制的目录仍可继续复制。移动核对出源和目标的硬链接组不一致时，原件保留待复核。[操作服务说明](../../crates/jwm_file_ops/README.md)

当前用户或 root 拥有、启用 sticky 位的共享目标可使用原暂存和恢复协议。续移重新检查目标权限。只有已发布树中的目录和普通文件均受保护，跨挂载移动才会在共享目标上继续删除原件。缺少保护的共享目标和突然掉电仍待补齐。[操作服务说明](../../crates/jwm_file_ops/README.md)

隔离的 root-owned `01777` tmpfs 上，普通用户续传目录复制通过。另一个有写权限的 UID 可以创建自己的条目，改名或删除复制用户拥有的受保护测试目录时均收到 EPERM。[跨 UID 验收报告](../../tests/acceptance/baselines/2026-12-01/root-owned-sticky-target.json)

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
| FILES-006 | P0 | Directory Scan Benchmark。本地 provider、X11 和 Wayland 暖缓存证据覆盖 100/1K/10K/100K/1M、1000 次切换、P50/P95/P99、RSS 和原始样本 | 冷缓存、多种存储、物理显示和帧时间目标。[基线与原始数据](../../benchmarks/baselines/2026-12-02/directory-scale/README.md) |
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

完整 SOTA 发布仍待统一事务/恢复、VFS、预览格式/隔离、正文索引策略与语义检索、AI 客户端和完整真实桌面矩阵。发布前须同时证明数据丢失问题为零、全部可恢复状态有路径、P0/P1 安全缺陷清零、性能目标达标、预览资源/异常门禁通过、目标桌面兼容、24/72 小时压力、键盘/屏幕阅读器/多显示器和 AI 权限审计。各阶段依赖和独立交付见[路线图](SOTA_ROADMAP.md)。
