# Run 46799208311 独立统计与资源审计

**结果：本次检查全部通过。** 本轮 10 个支持状态各有 30 次成功查询，alpha、beta 各 15 次；正式查询总数 300，失败、超时、未分类驱动中断均为 0。另有 2 个 JWM reused 状态依据原生 reveal 关闭搜索表面的合同明确为 unsupported，各 0 次查询，时延、操作和错误率均为 null，不进入分母。

源码 `cb251428cd2c97a6883687f5845ec524307cc91c`；正式 run ID `search-20261202T031221Z-55e6e975`。只复核本轮 Intel/AWS 数据，不拼接任何历史 AMD run、pilot、warmup 或组件样本。

## 核验范围与结果

- 从原始 JSONL 独立重算中位数及 nearest-rank P95（排序后第 ceil(0.95×n) 个值），未导入或调用 benchmark validator、native driver 或主报告提取脚本。原 summary 全部一致；完成独立计算后再与 derived-statistics.json 比对，全部一致。
- 核对 302 个 receipt SHA256，843 组 capture 的 1,686 个原 PNG/无障碍树 SHA256；由原单调时钟重算每条 first、both、verified-open，重新统计任务内 XTEST 输入及停表后验证输入。
- 全部 300 次打开均与原 viewer-events.jsonl 对应：实际路径、原内容字节、SHA256、字节数和 read → after-paint → event → opened-capture 时序一致。截图编码/证据持久化均在任务终点之后。
- 元数据、worker config、原 receipt 和 summary 的 source/app/version/build、corpus/manifest、run、hardware、surface/open-flow、query/post-validation timeout 绑定一致。
- 12 个 native-completion.json 原文件的 SHA、run/app/surface/returncode/outside-task-clock 与 process.json 一致。10 个支持状态正常返回 0；两个 unsupported 状态正常返回 1。所有进程 started=true、watchdog_timeout=false，没有 driver_interrupted；尝试总数与错误率分母完整。
- 60 条 JWM 正式成功单独重建 first/both 路径标签、父结果行、包含与无重叠关系，再使用原 trace 内实际 selection-basis 树核对 XTEST 点唯一命中指定目标，全部通过。未采用驱动自报的 ready 或 hit-test 布尔值代替重建。
- 原始 observation snapshot 次数、累计/最大耗时、节点总数可由原 snapshot 列表复算，且被计入的 snapshot 均在任务时钟内。
- 6 条 pilot、4 条 reused warmup 和 60 条组件测量全部排除在 300 条正式 GUI 查询之外。原 evidence 未改写。

本审计不执行像素 OCR 或替代独立视觉检查；这里的几何通过也不单独等价于文字已绘制可读。完整视觉与原生流程语义审计另行保留。

## 本轮环境

- CPU：Intel(R) Xeon(R) 6975P-C；4 个逻辑 CPU；RAM 16078388 KiB。
- 系统：Ubuntu 24.04.5 LTS；Linux 7.0.0-1018-aws；文件系统探测 ext2/ext3；machine setup-836be1e619188bb38731。
- 图形：私有 Xvfb X11，1600×1000×24；GDK_BACKEND=x11，GSK_RENDERER=cairo。系统页缓存 unknown；fresh 是应用/搜索表面状态，并非操作系统冷缓存。
- Nemo 6.0.2-1ubuntu2；Nautilus 1:46.4-0ubuntu0.2；JWM release。二进制本身不在附件中，声明的 binary hash 只核对绑定一致，未假称重新散列实际可执行文件。

## 正式 GUI 统计

每行均为 30 次成功，目标 alpha/beta=15/15，观测错误率 0/30；这不保证未来任务的错误概率为零。表中单位为 ms，均为 P50 / P95，操作数为任务内真实输入。

| 应用 | 语料/状态 | first | both | verified open | 操作 P50/P95 |
|---|---|---:|---:|---:|---:|
| JWM Files | 10K / fresh | 273.779 / 288.049 | 276.430 / 369.667 | 937.492 / 1051.104 | 7 / 7 |
| Nemo | 10K / fresh | 839.048 / 928.266 | 839.048 / 928.266 | 1070.994 / 1170.322 | 5 / 5 |
| Nautilus | 10K / fresh | 1234.572 / 1383.548 | 1234.572 / 1383.548 | 1476.167 / 1620.627 | 4 / 4 |
| Nemo | 10K / reused | 822.233 / 904.351 | 822.233 / 904.351 | 1062.475 / 1138.033 | 5 / 5 |
| Nautilus | 10K / reused | 1139.602 / 1332.435 | 1139.602 / 1332.435 | 1383.230 / 1571.348 | 4 / 4 |
| Nautilus | 100K / fresh | 1819.974 / 1879.228 | 1819.974 / 1879.228 | 2058.843 / 2118.191 | 4 / 4 |
| JWM Files | 100K / fresh | 2367.154 / 2413.438 | 2370.549 / 2413.438 | 3035.014 / 3077.514 | 7 / 7 |
| Nemo | 100K / fresh | 1590.747 / 1700.078 | 1590.747 / 1700.078 | 1821.731 / 1942.402 | 5 / 5 |
| Nemo | 100K / reused | 1573.852 / 1663.717 | 1573.852 / 1663.717 | 1814.125 / 1907.965 | 5 / 5 |
| Nautilus | 100K / reused | 1702.023 / 1765.054 | 1702.023 / 1765.054 | 1941.233 / 2003.644 | 4 / 4 |

Nemo/Nautilus 每次停表后另有 3 次验证输入；它们不混入上表的任务操作。计时含 AT-SPI 观察及 X11 capture 成本，未测物理屏幕呈现，也不代表纯搜索引擎用时。JWM 使用 native-reveal-then-open；Nemo/Nautilus 使用 native-result-open，具体动作差别已计数。

## JWM index-worker 独立组件成本

10K 与 100K 各 30 个新进程，60 个 PID 互异；60 份原 Rust 日志和 60 份逐子进程资源 JSON 的 SHA256 均匹配。原 Rust attach 时间、文件/目录数、测试成功行、wait status/returncode、trial/resource 值均一致。user/system CPU 由原 ru_utime/ru_stime 秒乘 1000；峰值 RSS 直接核对原 Linux ru_maxrss。全部 summary 分位数重算一致。

| 语料 | attach ms P50/P95 | user CPU ms P50/P95 | system CPU ms P50/P95 | peak RSS KiB P50/P95 |
|---|---:|---:|---:|---:|
| 10K | 189.2065 / 190.755 | 171.115 / 179.851 | 28.076 / 33.090 | 34940 / 34940 |
| 100K | 1993.4640 / 2009.808 | 1773.012 / 1804.867 | 237.506 / 268.994 | 56756 / 57052 |

CPU 与 RSS 包含整个 probe 进程的启动、断言和退出，RSS 不是扣除基线后的索引增长。组件时间排除 GUI 输入、绘制、结果选择与内容打开，不能填入 GUI latency，也不代表 Nemo/Nautilus 的索引成本。

持久化索引文件大小和写入字节没有独立测量，persistent_disk_cost 保持 null；ru_inblock/ru_oublock 只为内核操作计数，不解释成磁盘字节。in-memory SQLite 是源码性质，不是实测磁盘 0。所有 GUI index_prep_ms 同样为 null 并记录原因。

## 可复核输出

- [formal-statistics-audit.json](formal-statistics-audit.json)，SHA256 `b25e60c6741545b9d0347e11523ff99727721f85c97c83ebfcb23cd5632b0e67`。
- [index-attachment-audit.json](index-attachment-audit.json)，SHA256 `90b448786008cdd19ae31f8870ecce923762584fd357a6a41b03ec92a02e19fa`。

这些审计文件新增在原 evidence 的上一级，不修改原始 receipt、outcome、summary、PNG、树或资源附件。
