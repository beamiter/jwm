# CI 46799208311：300 次正式端到端搜索观测

**本轮 10 个支持状态全部满足正式比较要求：每状态 30 次有效观测、alpha 与 beta 各 15 次，总计 300 / 300，记录的查询错误为 0。** 原始 receipt、计时与操作重算、真实打开内容、选择几何、截图证据、重复搜索重置和正常结束标记均通过独立复核。JWM Files 的两个 reused 状态明确为 `unsupported`，不计入查询尝试或错误率分母。

最终资格在 [final-qualification.json](final-qualification.json) 中绑定原 CI audit、独立结构/几何/图像复核、native-flow 与统计审核的 SHA。原 CI audit 的 OCR 待人工复核状态没有被改写：120 个正式 Nautilus 结果帧的 alpha 漏词，已由原图与原像素区域复核解决。这里没有合并此前失败、缺证据或不同硬件 run 的样本；6 条 pilot、4 条 reused warmup、60 条 index-worker 组件观测都另列。

本结论限定于本次固定任务、实际软件版本、私有 Xvfb 环境与 v3 观察方法。计时包括到相应端点为止的应用工作、实际输入和观察成本；Nemo / Nautilus 的最终搜索完成与完整集合核验在验证打开之后另计，不能把这两项后续成本说成全部包含在打开时延中。

## 原始来源与完整证据

- [GitHub Actions run 46799208311](https://github.com/beamiter/jwm/actions/runs/46799208311)，执行源码 [`cb251428cd2c97a6883687f5845ec524307cc91c`](https://github.com/beamiter/jwm/commit/cb251428cd2c97a6883687f5845ec524307cc91c)。
- [原始完整 artifact 15567551943](https://github.com/beamiter/jwm/actions/runs/46799208311/artifacts/15567551943)：ZIP **71660115 字节**，SHA256 `326bbf5323db12ee49bafeb29215eb551132f5fc4865a4d4816c72fe2b983c02`；到期时间 `2027-01-01T03:29:17Z`。
- [evidence.tar.xz](evidence.tar.xz) 保存 **2908 个原始证据文件**，内容合计 **286475308 字节**；XZ **4420476 字节**，SHA256 `6616fcdcce73cbae216b9e8e0df5f6fc938314159a8232207056e309e00fe073`。
- 检查 ZIP 路径、重复项与符号链接；所有入选文件逐字节与原 ZIP 比对。tar 使用固定排序、mode、UID/GID/mtime，XZ preset 6 / CRC64；两次独立编码完全相同，解包后逐文件 SHA 全部一致。[files.sha256.json](files.sha256.json)、[archive.json](archive.json) 保存完整清单。
- 仅排除 **120003 个可再生成语料文件**和 **173 个临时私有 profile 文件**。所有 manifest、配置、JSONL、trace、PNG、无障碍树、查看器与应用日志、构建证据、原 CI 审计/OCR、组件日志及逐进程资源 JSON 均保留。

两个包必须解压到不同的空目录：原始包里的 `independent-audit/` 是原 CI 输出，补充包里的同名目录是下载后的独立复核。分别解包可保留两份原字节：

```sh
mkdir evidence supplemental
tar -xJf evidence.tar.xz -C evidence
tar -xzf independent-supplements.tar.gz -C supplemental
```

下文的 `00-jwm-files-.../...`、`pilot/...`、`index-profile-.../...` 路径相对于这个原始证据目录。本目录的 [index.json](index.json)、[REPORT.md](REPORT.md)、[hardware.json](hardware.json)、[applications.json](applications.json) 是原字节便捷副本。

下载后的独立复核在 [independent-supplements.tar.gz](independent-supplements.tar.gz) 中单独保存：**458 个文件、557804 字节**，SHA256 `f9fe7621edbfe82d548a2d72e5495e6383053aaa6a5bf0e2a8215c8e8fc43a7b`。它包括完整 OCR 原文与派生区域图、独立审核脚本和报告、先前 pilot 审核；它不增加任何 GUI 观测。[supplements.sha256.json](supplements.sha256.json) 与 [supplements-archive.json](supplements-archive.json) 提供校验。原 CI `independent-audit/audit.json` 在原证据包内保持原字节，新审核另存为 [independent-audit-reviewed.json](independent-audit-reviewed.json)。

## 实际环境与统一任务

| 项目 | 实际记录 |
|---|---|
| 系统 | Ubuntu 24.04.5 LTS；Linux `7.0.0-1018-aws`；x86_64 |
| CPU / 内存 | Intel Xeon 6975P-C；4 个逻辑 CPU；16078388 KiB 内存 |
| 文件系统探测 | `ext2/ext3` |
| 图形环境 | 私有 Xvfb X11，1600×1000×24；`GDK_BACKEND=x11`、`GSK_RENDERER=cairo` |
| JWM Files | release，源码 `cb251428...`；二进制 SHA256 `3b855b7d00fedd2e666f29f640740e8f51168b49ba4405bf32bd2779f1fa8cff` |
| Nemo | Ubuntu 包 `6.0.2-1ubuntu2` |
| Nautilus | Ubuntu 包 `1:46.4-0ubuntu0.2` |
| 正式时限 | 查询/打开 60000 ms；停表后完整结果验证另计 60000 ms |
| OS 页缓存 | `unknown`，未全局清缓存 |

该 runner 独立创建显示、会话总线与临时 profile，未连接当前用户桌面。GUI 应用启动与可用的初始搜索范围设置在任务计时之前；Nemo 的路径列宽准备同样作为记录在 trace 中的设置操作。每个正式查询的任务操作从原始 `search-invoked` 单调时钟开始统计。fresh 表示新的应用进程与搜索表面，不保证冷页缓存；reused 表示同一个原生窗口复用。

应用主窗口与 framebuffer 统一为 1600×1000；JWM 原生搜索 modal 保留自身 690×390 尺寸。因此统一的是显示与主窗口，不把原生 modal 描述成也有相同大小。Nemo 的 Name/Location 列由真实鼠标拖动设置，全部正式观察中的完整 Location 仍可见；本轮没有任务时钟内的列宽调整。

使用现有 10K / 100K 确定性语料与 manifest。查询为 `机房交接`，递归范围统一为 `search-root`，模式为文件名子串；内容过滤为空。两个同名文件位于 `projects/alpha/records/机房交接.txt` 与 `projects/beta/records/机房交接.txt`，真实打开内容分别是 `alpha-proof-4701`、`beta-proof-7193`，末尾换行也参与 SHA。负例包括范围外、内容匹配而名称不匹配等；最终完整结果集合必须恰为两个目标。

v3 方法 `xtest-to-atspi-visible-and-x11-capture-v3` 记录首条合格结果、双路径可辨、验证打开三端点。Nemo / Nautilus 两条目标可辨后即原生打开，不等待整次递归扫描完成；随后用单独时钟核原生完成指示和全集。JWM 的原生流程需要完成当前搜索页，选择指定路径，“在所在目录中显示”关闭 modal，再在主窗口确认目标选中并 Return 打开。三个应用都通过相同 text/plain 查看器实际读取内容、计算 SHA，并在 `GdkFrameClock.after-paint` 后记录完成。

## 正式性能结果

正式 run ID：`search-20261202T031221Z-55e6e975`。P50 为中位数，P95 为 nearest rank；每项都使用该状态全部 30 次有效观测，不挑选快样本。下面保留 first 与 both 独立列：JWM 10K 有 **28/30** 次同帧，100K 有 **29/30** 次同帧，其余三个早期首条观察需要继续等另一条结果的布局完成。

### 10,000 文件

| 应用 | 状态 | 首条可用 P50 / P95，ms | 双路径可辨 P50 / P95，ms | 验证打开 P50 / P95，ms | 任务操作 P50 / P95 | 有效 / 尝试 | 失败率 |
|---|---|---:|---:|---:|---:|---:|---:|
| JWM Files | fresh | 273.779 / 288.049 | 276.430 / 369.667 | 937.492 / 1051.104 | 7 / 7 | 30 / 30 | 0 / 30（0%） |
| Nemo | fresh | 839.048 / 928.266 | 839.048 / 928.266 | 1070.994 / 1170.322 | 5 / 5 | 30 / 30 | 0 / 30（0%） |
| Nautilus | fresh | 1234.572 / 1383.548 | 1234.572 / 1383.548 | 1476.167 / 1620.627 | 4 / 4 | 30 / 30 | 0 / 30（0%） |
| Nemo | reused | 822.233 / 904.351 | 822.233 / 904.351 | 1062.475 / 1138.033 | 5 / 5 | 30 / 30 | 0 / 30（0%） |
| Nautilus | reused | 1139.602 / 1332.435 | 1139.602 / 1332.435 | 1383.230 / 1571.348 | 4 / 4 | 30 / 30 | 0 / 30（0%） |

### 100,000 文件

| 应用 | 状态 | 首条可用 P50 / P95，ms | 双路径可辨 P50 / P95，ms | 验证打开 P50 / P95，ms | 任务操作 P50 / P95 | 有效 / 尝试 | 失败率 |
|---|---|---:|---:|---:|---:|---:|---:|
| JWM Files | fresh | 2367.154 / 2413.438 | 2370.549 / 2413.438 | 3035.014 / 3077.514 | 7 / 7 | 30 / 30 | 0 / 30（0%） |
| Nemo | fresh | 1590.747 / 1700.078 | 1590.747 / 1700.078 | 1821.731 / 1942.402 | 5 / 5 | 30 / 30 | 0 / 30（0%） |
| Nautilus | fresh | 1819.974 / 1879.228 | 1819.974 / 1879.228 | 2058.843 / 2118.191 | 4 / 4 | 30 / 30 | 0 / 30（0%） |
| Nemo | reused | 1573.852 / 1663.717 | 1573.852 / 1663.717 | 1814.125 / 1907.965 | 5 / 5 | 30 / 30 | 0 / 30（0%） |
| Nautilus | reused | 1702.023 / 1765.054 | 1702.023 / 1765.054 | 1941.233 / 2003.644 | 4 / 4 | 30 / 30 | 0 / 30（0%） |

## 观察成本

| 应用 / 语料 / 状态 | AT-SPI 累计 P50 / P95，ms | 累计观察时间占打开区间的逐次比例 P50 / P95 | 停表后完整结果核验 P50 / P95，ms |
|---|---:|---:|---:|
| JWM Files / 10K / fresh | 395.484 / 482.658 | 42.14% / 45.68% | 不适用 |
| Nemo / 10K / fresh | 707.853 / 805.139 | 66.99% / 68.80% | 374.003 / 392.406 |
| Nautilus / 10K / fresh | 1128.833 / 1253.315 | 76.35% / 77.44% | 430.618 / 463.135 |
| Nemo / 10K / reused | 697.748 / 782.260 | 66.28% / 69.36% | 362.598 / 394.022 |
| Nautilus / 10K / reused | 1036.664 / 1202.470 | 74.99% / 76.52% | 437.664 / 463.100 |
| Nautilus / 100K / fresh | 1639.067 / 1696.965 | 79.64% / 80.18% | 435.635 / 449.630 |
| JWM Files / 100K / fresh | 1815.803 / 1845.476 | 59.72% / 60.18% | 不适用 |
| Nemo / 100K / fresh | 1331.020 / 1444.199 | 73.06% / 74.90% | 371.100 / 393.827 |
| Nemo / 100K / reused | 1325.211 / 1411.196 | 72.95% / 74.16% | 360.259 / 396.718 |
| Nautilus / 100K / reused | 1521.448 / 1584.791 | 78.30% / 79.11% | 438.226 / 457.480 |



JWM 10K / reused 与 100K / reused 各记录一条 `unsupported`，无查询尝试，P50/P95、操作数、错误率均为 `null`。其原生 reveal 流程关闭搜索面板；重新打开会创建新的搜索表面。在原进程中新建表面是另一个状态，不能算同一搜索表面 reused，也没有在本批作为新进程 fresh 来采样。原始状态矩阵保留这两个未支持项，因此“10 个支持状态合格”不表示 12 个状态全都执行了查询。

Nemo / Nautilus 四个 reused 状态各有独立 warmup；120 次正式复用查询均在 t0 前读回不同的无结果查询并观察已完成的空结果状态，随后再输入本次查询。没有复用旧结果填补正式计时。六个支持的 fresh cohort 各有 30 个独立应用 PID；四个 reused cohort 保持同一原生窗口。见 [NATIVE-FLOW-AUDIT.md](NATIVE-FLOW-AUDIT.md) 与 [native-full-flow-audit.json](native-full-flow-audit.json)。

上表的 AT-SPI 成本是实际记录的观察时间，未从总时延中扣除来推算所谓纯引擎速度。完整查询的其他成本也不可与该列混淆：Nemo / Nautilus 打开端点之后，递归工作可能仍在进行；其原生完成、全选/复制全集与验证截图使用另一个时钟，另有每次 3 个核验操作。这些操作不进入任务操作数或验证打开时延。应用性能结论因此只针对这里定义的用户任务端点和固定查询。

## 结构、几何与实际打开的独立证据

[独立统计审核](AUDIT-SUMMARY.md) 和 [formal-statistics-audit.json](formal-statistics-audit.json) 不导入驱动或 validator，重算了全部 302 条正式记录的计数、分位数与动作/时钟；300 条成功具有原始查看器日志和正确实际内容 SHA，另两条为 unsupported。12 份正常 completion marker 绑定 run、应用、surface、退出码及 SHA，未发现中断或未知尝试数。与 root 派生统计比较的 236 个计数/分位字段完全一致。

新版 auditor 对全部 **312 条 native 记录**独立重跑，覆盖 **871 个 capture 引用、134 张唯一原 PNG**，结构错误为 **0**。其成功集合有 300 正式、6 pilot；4 warmup 排除；2 unsupported 不进入尝试分母。所有原始 `read_started ≤ after-paint ≤ event-recorded ≤ opened-capture` 顺序、first/both/open 重算、任务动作计数与停表后文件写入边界均一致。

[独立几何审核](independent-geometry-review.json) 从原 UI 字符串、节点父子关系、矩形与 XTEST 参数重建全部 300 正式和 6 pilot 记录，不把 driver 的 ready / hit-tested 声明当成证明。保存的结果标签在各自已分配的行中，两目标行不重叠；实际选择点唯一命中指定路径。first 时点只要求至少一个正确且已分配的目标；both 时点要求两个，实际点击另外绑定完整 `result-selection-basis.observed_tree`。

本轮有 **7 条 JWM 真实触发几何等待**：10K 的 005、019；100K 的 001、002、011、016、017。四条先看到双 4×4 占位行及 0×0 标签，三条只有 beta 已分配。驱动实际等到有效矩形才记 both 和点击，最终全都正确打开。独立审核也检查了这些保留树与输入，而不是只确认存在一个等待事件。完整时序、原坏矩形与后续有效矩形见 [native-full-flow-audit.json](native-full-flow-audit.json)。

## 全量图像覆盖与 OCR 复核

离线英文 OCR 检查 **115 张唯一端点 PNG**。300 个正式和 6 个 pilot 的打开帧都完整识别正确 payload，并与实际读取字节及 manifest SHA 相互绑定。原整页 OCR 的漏词是 **120 个正式、2 个 pilot 的 Nautilus first-and-both**，都没有恢复浅蓝选中行 alpha；原 CI status 保留待人工复核，未修改为自动通过。

补充检查从原树定位完整路径区域，对原像素裁区作 3 倍最近邻重复后离线 OCR，122 个引用都恢复两个目标词。全部成功 Nemo / Nautilus 的结果与 complete-results 帧共 **488 个引用、19 种唯一原像素区域**；366 个引用 OCR 支持两目标，余下 122 个 Nemo complete-results 引用对应 6 种蓝色选中行区域。查看六种区域对应的完整原图，白字路径均完整可读。这里使用原区域尺寸与 RGB 字节 SHA 确认相等，不以相似图代替。

JWM 的 **63 个正式 first/both 引用**加 2 个 pilot 引用，涉及 38 张唯一整图；结果区实际只有 **2 种完全相同的像素内容**。已直接查看两种代表的完整原图，均显示两个完整路径且无省略号；全部 65 个引用按原像素 SHA 绑定。背景目录进度或其他区域差异不被当成不同的结果文字。

[manual-pixel-review.json](manual-pixel-review.json) 保存每个直接查看的正式原图、原 SHA、完整像素区域映射和所有 OCR 复核结果；独立补充包保留 OCR 原文与派生图。直接检查 15 张正式完整原图代表，以及先前逐张检查的 15 张 pilot 原图；其余覆盖来自逐帧哈希/结构、整页 OCR 和精确原像素区域等同性。**没有声称人工逐张看过所有 134 张整图。** 剩余未解决视觉项为 0，正式证据拒绝为 0。

OCR 和人工看图只用于事后证据审核，不测量物理显示器呈现时间；识别失败只触发复核，从未伪造应用失败或改写原 receipt。最终 [final-qualification.json](final-qualification.json) 在原 CI audit、独立结构/几何/图像、native-flow 和统计证据之上，单独记录 **300 / 300、10 状态合格** 的决定。

## 可直接浏览的真实原图

每个应用都选 **10K / fresh 第一条成功 trial 001**，不选最快样本；复制的是原 PNG 字节，没有重绘、裁剪或改像素。来源和 SHA 见 [examples/manifest.json](examples/manifest.json)。

| 应用 | 两路径可辨 | 实际内容打开 |
|---|---|---|
| JWM Files | [first-and-both 原图](examples/jwm-files-first-and-both.png) | [opened 原图](examples/jwm-files-opened.png) |
| Nemo | [first-and-both 原图](examples/nemo-first-and-both.png) | [opened 原图](examples/nemo-opened.png) |
| Nautilus | [first-and-both 原图](examples/nautilus-first-and-both.png) | [opened 原图](examples/nautilus-opened.png) |

## Pilot 与独立组件成本

早期 [pilot artifact 15566371435](https://github.com/beamiter/jwm/actions/runs/46799208311/artifacts/15566371435) 为 3429563 字节，SHA256 `976c0af0f469035d98fc28ff8af4b6990eb16943b261fd447cacf37e79d0aca0`。6 条 10K/fresh 试跑全部通过结构与原图审核，但正式贡献是 0。[pilot-supplement-binding.json](pilot-supplement-binding.json) 证明其 86 个非再生成文件与完整 artifact 中 `pilot/` 原字节一致；先前审核在补充包 `pilot-supplemental/` 中保留，不重复计数。

JWM index-worker attachment 另有每规模 30 个独立子进程，全部成功。它使用现有 Rust `index_worker::tests::search_build_breakdown` 内部 `Instant`，测量 attach / ready，排除 GUI 输入、绘制、选择和打开：


| 语料 | 有效 / 尝试 | attach / ready P50 / P95，ms | user CPU P50 / P95，ms | system CPU P50 / P95，ms | peak RSS P50 / P95，KiB |
|---|---:|---:|---:|---:|---:|
| 10K | 30 / 30 | 189.207 / 190.755 | 171.115 / 179.851 | 28.076 / 33.090 | 34940 / 34940 |
| 100K | 30 / 30 | 1993.464 / 2009.808 | 1773.012 / 1804.867 | 237.506 / 268.994 | 56756 / 57052 |


10K attachment 的未舍入 P50 为 **189.2065 ms**；其他原始值与分位规则完整保存在 [10K summary](index-10000-summary.json)、[100K summary](index-100000-summary.json)。P95 为 nearest rank。CPU 来自每个子进程 `os.wait4` 的 user/system 值，覆盖进程启动、测试及退出；RSS 为 Linux `ru_maxrss` 的全进程峰值 KiB，不是相对基线的索引增长。

[index-attachment-audit.json](index-attachment-audit.json) 核对 60 份 Rust 日志与 60 份资源 JSON 的 SHA、60 个独立 PID、实际语料 manifest/counts、原始时间/CPU/RSS 换算和全部统计，均一致。组件二进制 SHA256 `c46f238908d21eb85e95d046f15efc255750065b0b87f470b4329519c89da151`；它只说明这次 Intel/AWS runner 的 JWM 组件成本，不替代 Nemo/Nautilus 数据，也不与此前 AMD run 混合。

GUI `index_prep_ms` 保留 `null` 和原因。持久化索引大小与写入字节没有独立测量，同样保持 `null`；内存 SQLite 的源码属性不等于实测磁盘 0。软件可执行文件本体没有包含在本归档，源提交、原构建记录和运行时二进制 SHA 已保存，独立审核核的是这些记录的绑定与一致性。

## 重算与审核入口

`audit-search-benchmark.py` 接受解包后的完整证据目录；逐状态汇总器 `summarize-search-trials.py` 接受该规模的 manifest 与该状态的 JSONL，并以状态目录核 receipt 路径。示例中的绝对路径请替换为实际解包位置：

```sh
python3 crates/jwm_files/tests/audit-search-benchmark.py /absolute/path/to/evidence --output /absolute/path/to/new-audit --ocr
python3 crates/jwm_files/tests/summarize-search-trials.py /absolute/path/to/evidence/corpora/10000/manifest.json /absolute/path/to/evidence/00-jwm-files-10000-fresh/trials.jsonl --evidence-root /absolute/path/to/evidence/00-jwm-files-10000-fresh --require-comparative
```

`--ocr` 是可选离线 OCR；原有 OCR 漏词会保留人工复核提示，最终人工补充见本目录，不能通过修改原始记录消除提示。补充包还提供独立几何/区域 OCR 脚本与 [audit-native-flow.py](audit-native-flow.py)，并注明输出位置和原数据不变的边界。统计可读说明见 [AUDIT-SUMMARY.md](AUDIT-SUMMARY.md)。

补充包内的独立几何/区域 OCR 脚本使用 `<base>/evidence` 作为原始输入。按上面的目录布局，可以重新运行并写入新的输出：

```sh
python3 supplemental/reproduction/audit_all_native_geometry.py /absolute/path/to/unpacked --audit supplemental/independent-audit/audit.json --output geometry-recheck.json
python3 supplemental/reproduction/audit_result_region_ocr.py /absolute/path/to/unpacked --audit supplemental/independent-audit/audit.json --output roi-recheck
```
