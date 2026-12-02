# CI 46794398902：完整正式采样，JWM 选择几何证据缺口

本轮在隔离 Ubuntu runner 上实际执行完整矩阵：原始 JSONL 记录 **304 次查询尝试、301 次 `observed`、3 次 `failed`**，另有 **2 个 JWM reused 状态 `unsupported`**。但后续独立审计发现，JWM 的 61 条原成功记录中有 **11 条没有充分的已分配结果行几何与选择依据**。保留原始结果后，JWM 10K / fresh 仅剩 **23 条（alpha 11、beta 12）**有当前结构证据支持，100K / fresh 仅剩 **27 条（alpha 14、beta 13）**。两组都不足 30 条和每目标 15 条。

**本轮不能作为最终合格的三个应用性能比较。** 原 validator 的 301 成功、10 个 `comparative_ready` 状态以及它计算的分位数全部原样保留；它们不是独立审计认可的资格结论。当前审计保留的 290 条原成功记录也不会与后续不同源码、不同 run 的观测拼接。下面的端到端统计用于完整披露这次采样和驱动缺陷，不据此排名。

## 来源与完整证据

- [GitHub Actions run 46794398902](https://github.com/beamiter/jwm/actions/runs/46794398902)，实际执行源码 [`62f548afa77dd8d4500de736a4b78b128a737965`](https://github.com/beamiter/jwm/commit/62f548afa77dd8d4500de736a4b78b128a737965)。这里不以当前仓库 HEAD 反推旧测量的源码。
- [原始完整 artifact 15564409314](https://github.com/beamiter/jwm/actions/runs/46794398902/artifacts/15564409314)：ZIP **69868694 字节**，SHA256 `dd36f1674e5c0416826bd3598b745d9985ac1b1e59058db33515a9f83558fca0`，到期时间 `2027-01-01T02:44:35Z`。
- [evidence.tar.xz](evidence.tar.xz) 保存 **2899 个原始证据文件**，文件内容合计 **230661357 字节**；XZ **4186904 字节**，SHA256 `a2c4b54942ca298268457366ec228c764578282a835a226c80c0e38c30d54967`。包括全部 trials、trace、截图、无障碍树、查看器日志、应用日志、配置、硬件和构建记录、原 CI 审计与 OCR、组件日志及逐进程资源记录。
- 全部文件逐字节与已校验 ZIP 比对，并检查路径、重复成员和符号链接。确定性 tar 的 UID/GID/mtime 都为 0，文件排序固定。gzip 与 XZ 解压后的 **232919040 字节 tar 流完全相同**，每个文件的 SHA 再次一致；仅更换无损容器以减小体积，未删减证据。[files.sha256.json](files.sha256.json)、[archive.json](archive.json)、[lossless-container-verification.json](lossless-container-verification.json) 给出清单和验证。
- 仅排除 **120003 个可再生成语料文件**与 **173 个临时私有 profile 文件**。所有语料 manifest 和配置仍在包中；核心 receipt、截图/树、查看器记录、CPU/RSS 资源文件均已归档。

解包到一个新的空目录：

```sh
tar -xJf evidence.tar.xz
```

本页提到的 `00-jwm-files-.../...`、`pilot/...`、`index-profile-.../...` 是原证据包内的相对路径。便捷副本 [index.json](index.json)、[REPORT.md](REPORT.md) 保留原始声明，必须结合本页与后续独立复核阅读。

## 原始环境与任务

| 项目 | 实际记录 |
|---|---|
| 系统 | Ubuntu 24.04.5 LTS；Linux `7.0.0-1020-azure`；x86_64 |
| CPU / 内存 | AMD EPYC 9V45 96-Core Processor；4 个逻辑 CPU；16367492 KiB 内存 |
| 文件系统探测 | `ext2/ext3` |
| 图形环境 | 私有 Xvfb X11，1600×1000×24；`GDK_BACKEND=x11`、`GSK_RENDERER=cairo` |
| JWM Files | release，源码 `62f548af...`；二进制 SHA256 `3b855b7d00fedd2e666f29f640740e8f51168b49ba4405bf32bd2779f1fa8cff` |
| Nemo | Ubuntu 包 `6.0.2-1ubuntu2` |
| Nautilus | Ubuntu 包 `1:46.4-0ubuntu0.2` |
| 正式时限 | 查询 / 打开 60000 ms；停表后完整结果验证另计 60000 ms |
| 系统页缓存 | `unknown`；未全局清缓存 |

完整元数据在 [hardware.json](hardware.json)、[applications.json](applications.json)、[preflight.json](preflight.json)。所有 GUI 操作均发生在新建的私有显示、会话总线和临时 profile 中，基准未连接当前用户桌面。试跑与正式 run、fresh 与 reused、10K 与 100K 均分别记录；fresh 指应用/搜索表面状态，不代表系统页缓存冷态。

方法名保持 `xtest-to-atspi-visible-and-x11-capture-v3`。统一在 `search-root` 内进行递归文件名子串搜索，内容过滤为空，两个重复名称的完整相对路径必须可辨，指令目标交替覆盖 alpha 与 beta。Nemo / Nautilus 在两条目标可辨后原生打开，随后在独立时钟内核完整结果集合；JWM 先取得当前页的原生完成标记，再“在所在目录中显示”并在主窗口原生打开。内容由统一 text/plain 查看器实际读取、计算 SHA256，并在 `GdkFrameClock.after-paint` 后写出事件。

所有计时来自原始单调时钟，终点包含 AT-SPI 观察及 X11 截图成本；PNG 编码与证据文件写入放在任务时钟之后。它们不是物理显示器扫描或人眼反应时间。几何缺陷的修复仍属于 v3 原先要求的“可见且可辨”实现修正，不更改任务或计时定义；新源码运行必须另行绑定 source 和 run。

## 阶段计数与原记录统计

正式 run ID 为 `search-20261202T022423Z-3cb46cd3`。下面所有 P50/P95 仍是 **原始成功声明的诊断统计**，没有删除 11 条缺证据记录后重新制造一个“合格”结果集。`原成功 / 结构支持` 两列含义不同；JWM 两行的原始时延分位数尤其不能作为合格应用成绩。

原始 301 条成功声明的 first 和 both 端点都由同一张 `first-and-both` 图记录，因此两组分位数相等。P50 为中位数；P95 为 nearest rank。操作数只统计任务时钟内的真实输入，停表后的核验操作另记。

| 应用 | 状态 | 原尝试 | 原成功 / 结构支持 | first = both P50 / P95，ms | 原 verified open P50 / P95，ms | 操作 P50 / P95 | 原记录失败率 |
|---|---|---:|---:|---:|---:|---:|---:|
| JWM Files | 10K / fresh | 33 | 31 / 23 | 322.599 / 344.207 | 994.019 / 1070.075 | 7 / 7 | 2 / 33 (6.06%) |
| Nemo | 10K / fresh | 30 | 30 / 30 | 984.320 / 1015.519 | 1230.833 / 1263.752 | 5 / 5 | 0 / 30 (0.00%) |
| Nautilus | 10K / fresh | 30 | 30 / 30 | 1326.465 / 1361.111 | 1573.462 / 1606.688 | 4 / 4 | 0 / 30 (0.00%) |
| Nemo | 10K / reused | 30 | 30 / 30 | 955.009 / 998.363 | 1202.342 / 1247.594 | 5 / 5 | 0 / 30 (0.00%) |
| Nautilus | 10K / reused | 30 | 30 / 30 | 1216.918 / 1235.624 | 1461.529 / 1481.893 | 4 / 4 | 0 / 30 (0.00%) |
| Nautilus | 100K / fresh | 30 | 30 / 30 | 2028.630 / 2068.367 | 2273.369 / 2315.146 | 4 / 4 | 0 / 30 (0.00%) |
| JWM Files | 100K / fresh | 31 | 30 / 27 | 2871.546 / 2975.163 | 3536.696 / 3639.568 | 7 / 7 | 1 / 31 (3.23%) |
| Nemo | 100K / fresh | 30 | 30 / 30 | 2747.556 / 2860.798 | 2995.091 / 3109.446 | 5 / 5 | 0 / 30 (0.00%) |
| Nemo | 100K / reused | 30 | 30 / 30 | 2601.384 / 2818.107 | 2848.357 / 3065.566 | 5 / 5 | 0 / 30 (0.00%) |
| Nautilus | 100K / reused | 30 | 30 / 30 | 1905.915 / 1960.215 | 2150.808 / 2207.169 | 4 / 4 | 0 / 30 (0.00%) |

JWM 10K、100K 的 reused 各一条 `unsupported`，查询尝试为 0，时延、操作、错误率为 `null`。其原生 reveal 流程关闭搜索面板，重新打开会创建新的搜索表面。在原进程中新建表面是另一个状态，不能算同一搜索表面 reused，也没有在本批作为新进程 fresh 来采样。Nemo / Nautilus 四个 reused 状态各有一个独立 warmup，在每条正式查询前观察已完成的无结果重置查询；这些 **4 条 warmup 不进入正式计数**。

原失败合计 3 / 304，都是已确认的自动化选择布局竞态，不应称为应用搜索失败率。几何证据不足的 11 条原成功也没有被改写为应用失败。原始计数、分位数、操作序列和哈希由 [formal-statistics-audit.json](formal-statistics-audit.json) 独立重算；[derived-statistics.json](derived-statistics.json) 是另一份原统计提取，不能覆盖其资格限制。

## JWM 几何缺口：像素可见，不等于选择依据可靠

原始截图中，两条目标路径已经画出。独立逐张查看 **13 张唯一正式 JWM first/both 原 PNG**，再加先前审查的 2 张唯一 pilot 原 PNG，均能读出完整 alpha / beta 路径，没有省略号。因此这里不把缺陷描述为“结果没有绘出”。

问题在更早的 AT-SPI 快照：部分结果行仍是同一位置的 4×4 占位矩形，路径标签是 0×0。驱动从这些矩形构造选择点，有时得到 `(18,109)`。对 beta 的三次原失败（10K 的 013、031；100K 的 025），原生 reveal 实际到了 alpha 父目录，后续父目录检查把流程挡在打开之前。这是选择自动化的竞态证据，**不是三次已验证错误内容打开**，也不能反推原生搜索或 reveal 本身有缺陷。

11 条原成功的证据问题分为三类，不能都说成误点击：

| 类别 | 条数 | 证据含义 |
|---|---:|---|
| 由 4×4 占位行构造 alpha 选择点，碰巧打开指令内容 | 4 | 内容哈希正确，但不能证明按已分配、可辨的结果行完成选择 |
| 所选 beta 已分配，另一个 alpha 目标的几何未就绪 | 3 | 缺少 both 时点两条路径都可定位的完整依据 |
| first/both 保存树不合格，后续存在未保存完整树的观察后才点击正常坐标 | 4 | 不能仅凭早期树断言点击错误，也不能补造后续实际选择树 |

明细及所有原始 SHA 见 [jwm-selection-geometry-audit.json](jwm-selection-geometry-audit.json)、[native-failure-audit.json](native-failure-audit.json) 和 [NATIVE-FAILURE-AUDIT.md](NATIVE-FAILURE-AUDIT.md)。新版独立 auditor 对保存的 first/both 树重建两行和标签矩形、非重叠关系以及原 XTEST 点的唯一命中，拒绝同样的 11 条原成功，另报 31 项证据错误。修复后源码保存额外的 `result-selection-basis.observed_tree`，将实际选择与最新观察绑定；旧 run 没有这份新证据，不能追补。

## 图像、时钟、内容与独立审计

[独立新版审计](independent-audit-reviewed.json) 覆盖 **316 条 native 记录、876 个截图引用、137 张唯一原 PNG**，逐条复核 receipt 与嵌入字段、PNG/树哈希、输入时钟、first/both/open 重算、真实操作数、原生打开流程、完整结果后验验证、查看器实际字节 SHA，以及 `read_started ≤ after-paint ≤ event-recorded ≤ opened-capture`。原 CI 的 `independent-audit/audit.json` 和 OCR 输出仍以原字节保存在原证据包内；新版审计另名保存，返回 **exit 1 / evidence_inconsistent**。

离线英文 OCR 检查 111 张唯一端点图。原报告有 **182 个结果帧引用需要人工复核**：Nautilus 的 alpha 浅色选中行和 Nemo 100K 的长路径在整页识别中漏词。补充复核仅从已保存树取得路径区域，在原 PNG 上裁取，使用 3 倍最近邻像素重复后离线 OCR；182 个引用都恢复 alpha 与 beta。所有 **301 个正式、6 个 pilot 的 opened payload** 在原整页 OCR 中已完整识别，并与实际读取哈希独立绑定。

对全部成功 Nemo / Nautilus 的 first/both 和 complete-results 帧额外检查，共 **488 个引用、23 种唯一原像素区域**。366 个区域引用直接获得两个目标词。余下 122 个都是 Nemo complete-results 的蓝色选中行白字，合计 6 种唯一像素区域；逐一查看这些区域对应的完整原图，确认两个完整 Location 值可读。副本中的区域像素 SHA 明确说明哪些引用完全相同，不声称人工看过所有 137 张完整截图。

[manual-pixel-review.json](manual-pixel-review.json) 记录人工观察、区域等同性和 11 条拒绝列表。[independent-supplements.tar.gz](independent-supplements.tar.gz) 保存新版与先前本地审计、全部 OCR 原文、裁区派生图、原像素/树 SHA、真实样本回放、以及早期 pilot 复核；[supplements.sha256.json](supplements.sha256.json) 和 [supplements-archive.json](supplements-archive.json) 提供校验。

OCR 与人工看图都是事后证据检查，不是物理屏幕呈现测量；OCR 漏字只产生复核需求，从未把原结果改成应用失败。图像中的文本可读也不修复已拒绝的 11 条选择证据。旧源码没有后来加入的正常 cleanup completion marker，后续实现不能倒推本轮具有该额外证明。

## 真实原图示例

下面每个应用都取 **10K / fresh 原 JSONL 第一条成功**（trial 001），并非最快样本；这三条单独通过当前结构审计，但不代表整轮合格。文件按原始字节复制，没有重绘或修改像素。[examples/manifest.json](examples/manifest.json) 绑定原路径、trial、receipt 与 PNG SHA。

| 应用 | 两条目标已显示 | 实际打开 beta 内容 |
|---|---|---|
| JWM Files | [first-and-both 原图](examples/jwm-files-first-and-both.png) | [opened 原图](examples/jwm-files-opened.png) |
| Nemo | [first-and-both 原图](examples/nemo-first-and-both.png) | [opened 原图](examples/nemo-opened.png) |
| Nautilus | [first-and-both 原图](examples/nautilus-first-and-both.png) | [opened 原图](examples/nautilus-opened.png) |

## 独立的 6 次 pilot

最早的 [pilot artifact 15562408581](https://github.com/beamiter/jwm/actions/runs/46794398902/artifacts/15562408581) 为 **3392367 字节**，SHA256 `88bc8288ee50b4857612fb0cad315ff4cafab9f5e9bdb7fcf1488a67d831eaf6`，同源 `62f548af...`。6 次 10K / fresh 试跑都通过，人工检查覆盖 16 个截图引用、15 张唯一原 PNG；仍只属于诊断试跑，正式贡献数为 0。

[pilot-supplement-binding.json](pilot-supplement-binding.json) 验证早期 artifact 的 83 个非再生成文件与完整 artifact 中 `pilot/` 对应文件逐字节相同。先前的审计、人工图像说明与 OCR 保存在独立补充包 `pilot-supplemental/`，不会把它们重复计入正式矩阵。原试跑摘要另见 [pilot-index.json](pilot-index.json)、[pilot-REPORT.md](pilot-REPORT.md)、[pilot-gate.json](pilot-gate.json)。

## Index-worker attachment 组件成本

10K、100K 各 **30 个独立子进程，30 成功、0 失败**。这是 Rust `index_worker::tests::search_build_breakdown` 内部 `Instant` 的 attach / ready 组件时间，排除 GUI 输入、绘制、选择与内容打开。这 60 次真实组件观测保持有效，但不填补 GUI 样本缺口，也不作为 Nemo / Nautilus 的索引成本。

| 语料 | attachment P50 / P95，ms | 全进程 user CPU P50 / P95，ms | 全进程 system CPU P50 / P95，ms | 全进程 peak RSS P50 / P95，KiB |
|---|---:|---:|---:|---:|
| 10K | 213.6965 / 217.743 | 168.232 / 179.335 | 59.538 / 67.086 | 34976 / 34976 |
| 100K | 2241.4665 / 2265.252 | 1758.894 / 1786.977 | 509.423 / 548.779 | 56270 / 56484 |

[index-attachment-audit.json](index-attachment-audit.json) 独立核对 60 份 Rust 日志、60 份逐子进程资源 JSON 的 SHA，60 个独立 PID，语料 manifest/counts、原始 `os.wait4` CPU/RSS 换算与全部分位数，均一致。原始摘要见 [10K](index-10000-summary.json)、[100K](index-100000-summary.json)。测试二进制 SHA256 `c46f238908d21eb85e95d046f15efc255750065b0b87f470b4329519c89da151`。

CPU 包含子进程启动、测试及退出；RSS 是 Linux `ru_maxrss` 峰值 KiB，不是扣除基线后的索引增长。持久化索引文件大小和写入量没有独立测量，保持 `null`，不能把内存 SQLite 的源码属性替代为实测磁盘 0。GUI receipt 的 `index_prep_ms` 同样保留 `null` 和原因，不以组件值回填。不同 run 的硬件、页缓存和方法证据均独立保留。
