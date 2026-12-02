# JWM Files / Nemo / Nautilus：真实端到端搜索比较（2026-12-02）

**后续独立复测（新源码、不同主机）**：[Actions run 46915381526：批量索引与键盘基准修正后的原生同主机对比](ci-46915381526/README.md)。两批证据独立保存，不跨主机拼样本或计算因果加速比。

基于 [PR #468](https://github.com/beamiter/jwm/pull/468) 的 JSONL receipt validator 和[统一任务协议](../../../file-workspace-search-benchmark.md)，本次新增隔离执行器、三个原生 GUI 适配器、真实内容查看器、逐进程索引成本采样和独立证据审计。10K / 100K 语料生成器继续复用，没有用合成时间或内部查询计时替代 GUI 任务。

**本次完整批次已经过独立回执、原生流程、几何、内容与像素审核：10 个支持状态各 30 次有效查询，共 300 / 300；每个状态 alpha、beta 各 15 次，记录失败为 0。** [最终资格记录](ci-46799208311/final-qualification.json) 绑定各份原始与补充审计的 SHA256。两个 JWM 同一搜索面板复用状态明确为 unsupported，不产生延迟或零错误率。6 次 pilot 和 4 次 warmup 不计入正式样本。

## 实际运行与环境

正式数据只取 [Actions run 46799208311](https://github.com/beamiter/jwm/actions/runs/46799208311)，run ID 为 search-20261202T031221Z-55e6e975，测试源码为 [cb251428cd2c97a6883687f5845ec524307cc91c](https://github.com/beamiter/jwm/commit/cb251428cd2c97a6883687f5845ec524307cc91c)。这批数据没有与先前的 AMD / Azure 主机、旧方法或不同源码拼接。报告与证据的后续提交不改变已经完成的测量源码绑定。

| 项目 | 本次实际记录 |
|---|---|
| 系统 | Ubuntu 24.04.5 LTS；Linux 7.0.0-1018-aws；x86_64 |
| CPU / 内存 | Intel Xeon 6975P-C；4 个逻辑 CPU；16078388 KiB 内存 |
| 文件系统 | stat -f 返回 ext2/ext3；未据此推断物理磁盘型号 |
| 显示 | 私有 Xvfb X11，1600×1000×24；主文件管理器窗口 1600×1000 |
| 原生对话框 | 保留应用自身尺寸；本批 JWM 搜索对话框为 690×390，实际几何在 trace 中 |
| 渲染配置 | GDK_BACKEND=x11、GSK_RENDERER=cairo；这是配置记录 |
| JWM Files | release；源码 cb251428…；二进制 SHA256 3b855b7d00fedd2e666f29f640740e8f51168b49ba4405bf32bd2779f1fa8cff |
| Nemo | Ubuntu 包 6.0.2-1ubuntu2 |
| Nautilus | Ubuntu 包 1:46.4-0ubuntu0.2 |
| 时限 | 搜索 / 打开 60000 ms；停表后完整结果核验另计 60000 ms |
| 页缓存 / 后台索引 | OS cache 为 unknown，未全局清缓存；私有总线不提供 Tracker / miner 激活 |
| 调度 | 按语料和 surface 轮换应用顺序；各状态顺序执行，未宣称逐次随机交错 |

每个状态使用独立 HOME、XDG 目录、D-Bus 会话和 Xvfb，没有连接当前桌面。[逐提交变更范围核对](implementation-scope.json) 确认，此任务的修改范围是 benchmark 脚本、测试、工作流、协议和证据；没有改动或启动 Image Viewer、Music、Notes、Video。公共 text/plain 验证器是基准专用的私有查看器。

[本批详细证据说明](ci-46799208311/README.md)、[环境](ci-46799208311/hardware.json)、[应用版本](ci-46799208311/applications.json)、[逐状态统计](ci-46799208311/derived-statistics.json) 保留完整值。

## 统一任务与统计口径

搜索只在生成的 search-root 内递归匹配文件名子串“机房交接”，不启用内容搜索。两条同名结果分别位于 projects/alpha/records/机房交接.txt 和 projects/beta/records/机房交接.txt；内容分别为 alpha-proof-4701 和 beta-proof-7193，含末尾换行。语料同时包含范围内仅内容命中的诱饵和范围外同名诱饵，任何多余、缺失或越界结果都不能通过。

两个规模复用相同目标内容；下面是 manifest 的期望 SHA256，成功观测中的实际打开字节均由查看器独立读取后与其比对：

| 指令目标 | 内容 SHA256（包含末尾换行） |
|---|---|
| projects/alpha/records/机房交接.txt | 10f766b967366ca648f0d68ff6a769b23caad71d242c1d01cff5df8680d2d760 |
| projects/beta/records/机房交接.txt | 801488909be327e8ff8aeb8a3dfb83a98fe5faada21c1b9fdf62052b41d112dc |

起点为实际发送 scoped-search 输入前的单调时钟。首条可用、两条路径可辨的终点来自真实 AT-SPI 观察及 X11 像素采集。实际行、路径文字、行间非重叠关系和点击点均须有效。打开终点要求应用通过原生流程把实际选择交给统一查看器；查看器独立读取文件、计算 SHA256、显示内容，并在 GdkFrameClock.after-paint 后提供事件，再取得 opened 截图。期望 manifest 不被当作观测值。

应用启动、打开起始目录、初始焦点和语料生成不在这个搜索任务的时钟内。Nemo 的列宽在 setup 中通过真实拖动设置，使完整 Location 路径可读；其准备动作保留在 trace。JWM 使用“在所在目录中显示”后在主窗口原生打开；Nemo / Nautilus 直接原生打开选中结果。Nautilus 随文本变化启动搜索，因此没有额外的提交 Return。

Nemo / Nautilus 在两条路径可辨时立即选择和打开，完整结果集合与搜索完成状态在停表后单独核验。后验不通过时整次不合格，但仍保留实际打开时间。JWM 的搜索完成页序号在关闭面板前检查。查询开始后的错误、超时、错误内容或无法验证均留在尝试分母；开始前的环境故障为 not_run。未知是否开始的驱动中断使尝试总数与错误率为 null，并禁止正式资格。

fresh 表示每次新应用进程；reused 表示同一原生搜索表面，经一次单独 warmup 后复用，并在每次计时前完成不同的无结果重置查询。fresh 不等于系统冷缓存。P50 为中位数，P95 为 nearest rank；每组 n=30 时取排序后的第 29 个值。以下数值四舍五入到 0.001 ms，全部原值另存。操作数按一次实际用户输入动作计数，组合键或一次粘贴作为一个动作。

## 正式端到端结果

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

## 不支持状态

| 应用 / 语料 | 状态 | 实际尝试 | 时延 / 操作 / 错误率 | 原因 |
|---|---|---:|---|---|
| JWM Files / 10K | reused | 0 | N/A | 原生“在所在目录中显示”关闭搜索面板，无法在原来的表面继续查询 |
| JWM Files / 100K | reused | 0 | N/A | 同上 |

重新打开 JWM 搜索面板属于新表面，不能替代这里的 reused 状态。两个 unsupported receipt 及正常 native completion marker 均保留。本次 300 次正式查询的观察错误率为 0 / 300；每组为 0 / 30。这不意味着未知总体错误率必然为零。

在这台主机和这套自动化任务下，10K / fresh 的验证打开中位数为 JWM 937.492 ms、Nemo 1070.994 ms、Nautilus 1476.167 ms；100K / fresh 为 Nemo 1821.731 ms、Nautilus 2058.843 ms、JWM 3035.014 ms。它们描述当前原生任务流程。JWM 的任务动作数为 7，Nemo 为 5，Nautilus 为 4；没有据此建立跨机器、真实桌面或纯搜索引擎的总体排名。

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

上表的 AT-SPI 时间为任务区间内各次快照的累计耗时。各状态该累计时间与打开区间之比的中位数为 42.14%–79.64%，说明观察成本不可忽略。应用仍可能同时搜索或绘制，因此这些值不能从端到端时间中相减，也不能当成完全串行的额外延迟。X11 像素采集同样在时钟内；PNG 编码、截图 / 无障碍树文件的哈希与落盘放在停表后。实际打开内容的 SHA256 在任务时钟内由查看器计算。未测量人类反应时间或物理显示器呈现延迟。

Nemo / Nautilus 每次另有 3 个停表后核验动作：聚焦结果列表、全选、复制实际结果 URI；上表列出对应后验时长。它们独立报告，不隐藏进任务动作数，也不把后验失败抹掉。JWM 在关闭面板前验证完成结果，无这一后验阶段。

## 索引组件成本

| 语料 | 有效 / 尝试 | attach / ready P50 / P95，ms | user CPU P50 / P95，ms | system CPU P50 / P95，ms | peak RSS P50 / P95，KiB |
|---|---:|---:|---:|---:|---:|
| 10K | 30 / 30 | 189.207 / 190.755 | 171.115 / 179.851 | 28.076 / 33.090 | 34940 / 34940 |
| 100K | 30 / 30 | 1993.464 / 2009.808 | 1773.012 / 1804.867 | 237.506 / 268.994 | 56756 / 57052 |

这两组各来自本次同一主机上的 30 个新子进程，使用现有 index_worker::tests::search_build_breakdown 的 attach / ready 边界；60 次均成功。它们排除 GUI 输入、显示、选择和打开。CPU 来自逐个子进程 os.wait4，包含启动、测试断言和退出；RSS 为 Linux 全进程峰值 KiB，不是扣除基线后的索引内存增量。原始 Rust 日志、逐进程资源 JSON、120 份附件哈希和独立分位数复核均保存。

JWM GUI 回执中的独立 index_prep_ms 仍为 null；组件数值不回填 GUI 回执，也不从打开延迟中扣除。Nemo / Nautilus 未独立测得索引准备边界，成本为未测量。取得两条可辨结果并完成打开所经历的按需工作包含在任务区间；搜索完成与完整结果集合在停表后确认，未独立测得全部搜索 CPU 或索引准备成本。三者均未独立测量持久化索引大小或写入量；保持 null，不把“内存 SQLite”源码属性写成磁盘成本实测 0。

## 证据资格与真实修复

原 validator 的样本计数和文件完整性不足以单独证明可见选择。最终复核分别覆盖原 JSONL、trace、截图 / 无障碍树 SHA、首条 / 双路径 / 打开时钟、实际 XTEST 输入、原生结果与所选路径、查看器实际字节及帧事件、正常退出证明和截图像素。[独立 native 全量重建](ci-46799208311/NATIVE-FLOW-AUDIT.md) 已确认 300 / 300 选择点唯一命中指令目标，120 / 120 reused 查询在计时前完成了重置，12 / 12 正式 driver 均留下正常清理后 completion marker。

本批 7 条 JWM trace 实际遇到了未完成的布局：4 条两行均为占位矩形，3 条只有 beta 已完成布局。驱动等待后才选择；后 3 条分别记录 first 和 later both，因而 JWM 10K 有 28 / 30、100K 有 29 / 30 的 first/both 共用帧，其余 3 次保留各自真实时点。这与只按可访问名称或 showing 标志判断可用有实质区别。

本版的 24 项 validator、15 项 runner、8 项原生几何回归均在该 CI 的 protocol job 通过。独立审核覆盖 312 条 native 记录（300 正式、6 pilot、4 warmup、2 unsupported）、871 个截图引用和 134 张唯一原 PNG，结构错误为 0。115 张唯一端点图做离线英文 OCR；300 个正式与 6 个 pilot 的 opened payload 均获支持。Nautilus 的 120 个正式及 2 个 pilot 结果帧在整页 OCR 中漏读 alpha，原像素区域复核全部恢复；Nemo complete-results 蓝色选中行的 6 种原像素区域、122 个引用另经原图人工确认。JWM 63 个正式 first/both 帧的两个唯一结果像素区域已查看，实际几何逐条重建。没有未解决的视觉或几何疑点。原 CI 审计保持原字节，事后 OCR、人工与区域等同性复核另存；[完整说明](ci-46799208311/README.md) 给出引用映射、限制和最终资格依据。

工作流整体为 failure：完整矩阵的严格退出规则保留了两个 unsupported；原离线英文 OCR 留下 120 条 Nautilus 结果需复核。工作流红色不是 300 次查询错误率，也不被改成绿色来替代证据结论。正式资格以逐状态样本、完整性、内容、几何和像素审核共同决定。

## 无法执行与历史失败

当前本地工作环境实际创建 Unix domain socket 返回 EPERM，私有 Xvfb / D-Bus 无法启动；GTK 3 introspection 也未满足。计划的 12 个 GUI 状态全部标记 not_run，查询尝试为 0，延迟和错误率为 N/A。没有连接当前桌面来绕过隔离限制。可运行的本地索引组件观测单独保存，不混进上面的 GUI 或同主机组件表。

| 记录 | 实际结果及处理 |
|---|---|
| [本地环境](local/README.md) | 12 个 GUI not_run；单独组件数据只作诊断 |
| [46785072290](ci-46785072290/README.md) | v1 原始 18 次 timeout、6 个 unsupported；0 个有效 GUI 观测 |
| [46786130615](ci-46786130615/README.md) | v1 原始 18 次 timeout、6 个 unsupported；0 个有效 GUI 观测 |
| [46790958797](ci-46790958797/README.md) | v2 pilot 5 timeout、1 failed；正式 12 状态 not_run |
| [46792810063](ci-46792810063/README.md) | 早期 v3 pilot 4 timeout、2 failed；正式 12 状态 not_run |
| [46794398902](ci-46794398902/README.md) | 首轮完整 v3 原记 304 次尝试、301 observed、3 failed；11 条 JWM 原成功缺几何证据，整轮三方比较不合格 |
| [46799208311](ci-46799208311/README.md) | 修复后的本次完整批次；300 次正式查询、两个明确 unsupported，分别保存 pilot / warmup |

首轮完整 v3 的 3 次失败源于自动化在 4×4 占位行上构造选择点，原生父目录检查阻止了错误内容打开；不是已证明的应用搜索或内容错误。其 11 条原成功缺少可靠的时间 / 选择几何依据，JWM 10K 只剩 23 条、100K 27 条，不能跨批补样本。旧图像实际已显示完整路径，缺陷不能描述成“结果没有绘出”。这些失败、旧原始声明和后续拒绝说明全部保留；本次合格批次没有覆盖或删除它们。

## 工具与复现

[统一协议](../../../file-workspace-search-benchmark.md) 包含依赖、CLI、状态语义、退出码和严格验证要求。[workflow](../../../../.github/workflows/file-search-benchmark.yml) 可重放构建、双目标 pilot、完整矩阵、组件采样及审计。主要实现位于 [crates/jwm_files/tests](../../../../crates/jwm_files/tests/)：

| 文件 | 作用 |
|---|---|
| make-search-benchmark-corpus.py | 原有 10K / 100K 语料、重复目标、诱饵和 manifest |
| run-search-benchmark.py | 隔离 profile / display / D-Bus、调度、预检、完成标记与汇总 |
| search_benchmark_native.py | 三个原生 XTEST / AT-SPI 适配、可见几何、原生打开及后验 |
| search_benchmark_viewer.py | 真实文件读取、SHA256、内容显示和 after-paint receipt |
| summarize-search-trials.py | 延续原 JSONL validator，严格证据绑定、分位数和资格门槛 |
| audit-search-benchmark.py | 独立重建时钟、几何、动作、内容和离线图像检查 |
| profile-search-index.py | 逐新进程 attach 采样、CPU / RSS、原日志及资源 SHA |

在具备协议依赖的隔离 Linux 机器上，新建输出目录执行：
```sh
cargo build --locked --release --manifest-path crates/jwm_files/Cargo.toml
/usr/bin/python3 crates/jwm_files/tests/run-search-benchmark.py \
  --output /tmp/jwm-search-comparison-NEW \
  --jwm-binary "$PWD/crates/jwm_files/target/release/jwm-files" \
  --build-label release \
  --apps jwm-files nemo nautilus \
  --files 10000 100000 --surfaces fresh reused \
  --samples 30 --max-attempts 60 \
  --timeout-ms 60000 --post-validation-timeout-ms 60000
python3 crates/jwm_files/tests/audit-search-benchmark.py \
  /tmp/jwm-search-comparison-NEW \
  --output /tmp/jwm-search-audit-NEW --ocr
```

## 原始证据入口

[本次证据目录](ci-46799208311/) 提供完整 JSONL、trace、PNG、无障碍树、实际打开记录、应用日志、完成标记、构建来源、组件日志、资源明细和校验清单。原始 artifact 为 [15567551943](https://github.com/beamiter/jwm/actions/runs/46799208311/artifacts/15567551943)，ZIP 71660115 字节，SHA256 为 326bbf5323db12ee49bafeb29215eb551132f5fc4865a4d4816c72fe2b983c02。仓库内的 [evidence.tar.xz](ci-46799208311/evidence.tar.xz) 保留 2908 个原始证据文件，压缩包 4420476 字节，SHA256 为 6616fcdcce73cbae216b9e8e0df5f6fc938314159a8232207056e309e00fe073；保留原始文件字节，使回执审核不依赖 Actions artifact 的保留期限。所有后续复核均与原 CI 文件分开。

[真实截图示例与逐图 SHA](ci-46799208311/examples/manifest.json) 取各应用 10K / fresh 的首条成功，供查看原生结果与实际打开内容；没有挑最快样本、重绘界面或用示意图替代实测。
