# CI 46792810063：v3 图形试跑，完成回执与过早完成判定故障

本轮在隔离 Ubuntu CI runner 上实际执行 **6 次 10K / fresh 图形试跑**，原始结果为 **4 次 timeout、2 次 failed、0 次有效成功**。试跑门禁未通过，正式矩阵的 **12 个状态全部 `not_run`**。另外完成的 JWM index-worker attachment 测量，在 10K、100K 上各有 30 次有效组件观测，单独报告。

JWM 与 Nautilus 的失败截图已经显示正确的合成文件内容；但共用查看器的绘制回调报错，三个 `viewer-events.jsonl` 都为空，缺少内容哈希与绘制完成的原始回执。Nemo 的驱动则在空的过渡结果集上过早接受完成状态。**这些记录没有被修写成成功，不产生三个应用的端到端 P50/P95、成功操作数比较或性能排名。**

## 原始来源与归档

- [GitHub Actions run 46792810063](https://github.com/beamiter/jwm/actions/runs/46792810063)，源码 [`c44aeb086573a57fbd50ec3af1ae03e84256f9c2`](https://github.com/beamiter/jwm/commit/c44aeb086573a57fbd50ec3af1ae03e84256f9c2)。
- [原始 artifact 15563240705](https://github.com/beamiter/jwm/actions/runs/46792810063/artifacts/15563240705)：ZIP `32773690` 字节，SHA256 `eea8f7c9cdef73d82f9f31f6081e925374a0d968d5764e0316c0c2cc1750ecdc`；原始 artifact 到期时间 `2027-01-01T02:14:27Z`。
- [diagnostic-evidence.tar.gz](diagnostic-evidence.tar.gz) 保存 **286 个原始证据文件**，原始文件合计 `2828102` 字节；压缩 `455651` 字节，SHA256 `95b8a59e4d0b40825c6f5320ed8235f4bc267b7d8cc218302465fad04d6831bc`。
- 所有入选文件与已校验 ZIP 逐一进行原始字节比较；检查 ZIP 路径、重复项及符号链接。确定性归档两次编码一致，解包逐项重算 SHA 全部一致。[files.sha256.json](files.sha256.json) 与 [archive.json](archive.json) 保存完整清单和归档元数据。
- 仅排除 `120003` 个可再生成语料文件与 `62` 个临时私有 profile 文件。全部 manifest、worker 配置、trials、trace、PNG、无障碍树、应用日志、构建记录、组件日志及逐进程资源 JSON 保留。原 CI 的审计文件保存在压缩包 `independent-audit/audit.json`，下载后独立复核另存为本目录 [independent-audit.json](independent-audit.json)。

下文的 `pilot/...`、`index-profile-.../...` 路径相对于压缩包根目录；本目录中另有原始摘要的便捷副本。

## 环境与方法

| 项目 | 原始记录 |
|---|---|
| 系统 | Ubuntu 24.04.5 LTS；Linux `7.0.0-1018-aws`；x86_64 |
| CPU / 内存 | Intel Xeon 6975P-C；4 个逻辑 CPU；`16078396 KiB` 内存 |
| 文件系统 | 探测值 `ext2/ext3` |
| 图形环境 | 私有 Xvfb X11，`1600×1000×24`；`GDK_BACKEND=x11`、`GSK_RENDERER=cairo` |
| JWM Files | release，提交 `c44aeb08...`；二进制 SHA256 `3b855b7d00fedd2e666f29f640740e8f51168b49ba4405bf32bd2779f1fa8cff` |
| Nemo | Ubuntu 包 `6.0.2-1ubuntu2` |
| Nautilus | Ubuntu 包 `1:46.4-0ubuntu0.2` |
| 系统页缓存 | `unknown`，未执行全局清缓存 |

完整数据见 [hardware.json](hardware.json)、[applications.json](applications.json) 与 [preflight.json](preflight.json)。本轮硬件与上一轮不同，组件成本也不跨机器混合。

本轮 timing method 为 `xtest-to-atspi-visible-and-x11-capture-v3`：Nemo / Nautilus 的打开步骤应在两个路径可辨后开始，完整结果集验证安排在内容打开停表之后，使用独立时钟。实际试跑的查询超时与 `post_validation_timeout_ms` 均为 `20000 ms`；未运行的正式矩阵两者配置均为 `60000 ms`。JWM 使用原生“在所在目录中显示”再打开的流程。本轮没有成功打开回执，因此也没有完成停表后的完整集合验证。

## 阶段与原始结果

试跑 run ID 为 `search-20261202T021133Z-edcfcd0e`，每个应用各尝试两个目标。全部是诊断试跑，不计入正式状态的 30 次要求。

| 试跑状态 | 尝试 | 有效成功 | timeout | failed | 原始原因 |
|---|---:|---:|---:|---:|---|
| JWM Files，10K，fresh | 2 | 0 | 2 | 0 | 查看器未确认读取并绘制目标文件 |
| Nemo，10K，fresh | 2 | 0 | 0 | 2 | 驱动返回的结果集被判为缺失、多余或越界 |
| Nautilus，10K，fresh | 2 | 0 | 2 | 0 | 查看器未确认读取并绘制目标文件 |

试跑原始结果见 [pilot-index.json](pilot-index.json)、[pilot-REPORT.md](pilot-REPORT.md) 和 [pilot-gate.json](pilot-gate.json)。端到端试跑未完成为 6 / 6；由于已识别基准驱动与查看器故障，这个比例不能归为应用的搜索错误率。

正式 run ID 为 `search-20261202T021306Z-6f3fe0b0`，`preflight_only=true`。三个应用 × 10K / 100K × fresh / reused 共 12 状态，每个仅记录一条 `not_run`，原因为 `preflight-only requested; no graphical trial attempted`。正式尝试数 0，错误率、端到端 P50/P95 和操作数统计均保持 `null`。见 [index.json](index.json)、[REPORT.md](REPORT.md)、[schedule.json](schedule.json)。

[workflow-jobs.json](workflow-jobs.json) 记录依赖安装、release 构建、独立组件测量、证据保留和上传成功；失败发生在真实图形试跑及其门禁，不是整轮未执行。

## 截图、日志与故障边界

独立审计覆盖 **18 条 native 记录、10 个截图引用、9 张唯一 PNG**，未发现 receipt、trace、截图或树的结构不一致；仍返回 **exit 3 / `no_successful_observations`**。成功证据总判定保持 `null`，零成功没有被当成审计通过。

由于没有成功样本，自动成功帧 OCR 尝试为 0。另行逐张检查全部 9 张唯一原图，结合原始 RGB 解码与 Tesseract 5.5.0 英文离线 OCR。[pixel-review.json](pixel-review.json) 保存每张图的原始 SHA、完整 OCR 原文、人工观察及日志绑定。离线 OCR 是事后证据检查，不测量物理显示器呈现；误识别只产生复核需求，不改变原始应用结果。

### JWM 与 Nautilus：实际显示正确内容，但没有完成回执

两个应用的 `first-and-both` 原图都显示可辨的 alpha / beta 结果。JWM trace 还记录原生搜索窗口关闭、观察到正确父目录以及目标行选中。两应用的 001、002 失败帧分别显示正确的 beta、alpha 绝对路径，且完整内容分别为 `beta-proof-7193`、`alpha-proof-4701`。

这四份应用日志都记录：

```text
TypeError: Couldn't find foreign struct converter for 'cairo.Context'
```

对应文件为：

- `pilot/00-jwm-files-10000-fresh/application-209418965073.log`
- `pilot/00-jwm-files-10000-fresh/application-230539310707.log`
- `pilot/02-nautilus-10000-fresh/application-254670177419.log`
- `pilot/02-nautilus-10000-fresh/application-275814019111.log`

原图证明文本已经出现，不能写成“文件内容未显示”或“文件管理器崩溃”。实际故障是 Python 绘制信号回调的 Cairo 外部类型转换失败，使查看器没有写出完成事件；全部 `viewer-events.jsonl` 为 0 字节。晚于超时判定保存的 failure 帧不能补造更早的绘制时间、文件内容哈希或 `verified_open_ms`，所以四条 timeout 保持原样。

### Nemo：过渡帧被驱动过早当成完整结果

两次失败 PNG 字节相同：搜索词已经输入，结果表为空，状态栏为 0 items。trace 却已发出 `visible-results-ready-for-open`、`native_completion_already_observed=true`，紧接着记录 `result_paths=[]`；没有 first / both 结果帧，也没有打开目标。

[本次提交中的驱动源码](https://github.com/beamiter/jwm/blob/c44aeb086573a57fbd50ec3af1ae03e84256f9c2/crates/jwm_files/tests/search_benchmark_native.py) 为此提供了具体解释：`observe_rows` 中的提前完成分支可在 `both_ns` 尚未产生时设置 ready；`search_complete` 对 Nemo 采用 Reload 可用且 Stop 不存在的条件。这个分支可以误接收查询切换前仍残留的目录刷新状态，返回过渡的空结果。源码与两条空集合 trace 共同指向驱动过早返回，不能用这两帧断言 Nemo 完成搜索后遗漏文件。

后续驱动和查看器修复必须通过新一轮实际执行验证；本目录不更改原始结果，也不将新代码的预期行为追写为本轮测量。

## 独立的 index-worker attachment 组件成本

10K、100K 各 30 个独立进程，均 **30 成功、0 失败**。计时为现有 Rust `index_worker::tests::search_build_breakdown` 内部 `Instant` 的 attach / ready 时间，排除 GUI 输入、绘制、目标选择与内容打开。

| 语料 | attachment P50 / P95，ms | 全进程 user CPU P50 / P95，ms | 全进程 system CPU P50 / P95，ms | 全进程 peak RSS P50 / P95，KiB |
|---|---:|---:|---:|---:|
| 10K | 188.4195 / 231.497 | 172.0445 / 207.018 | 28.001 / 38.985 | 34924 / 34924 |
| 100K | 1991.5375 / 2013.782 | 1770.565 / 1784.967 | 236.1365 / 265.777 | 56672 / 56908 |

P50 为中位数，P95 使用 nearest rank。CPU 和 RSS 来自每个子进程的 `os.wait4` 原始数据：CPU 包含进程启动、测试及退出；RSS 是 Linux `ru_maxrss` 的峰值 KiB，不是扣除基线后的索引内存增长。

[index-attachment-audit.json](index-attachment-audit.json) 独立复核 60 份 Rust 日志、60 份资源 JSON 的 SHA、60 个独立 PID、原始 CPU/RSS 换算、语料 manifest 与计数以及全部统计，均一致。原始摘要见 [10K](index-10000-summary.json)、[100K](index-100000-summary.json)。测试二进制 SHA256 为 `c46f238908d21eb85e95d046f15efc255750065b0b87f470b4329519c89da151`。

持久化索引文件大小及写入量未独立测量，保持 `null`。内存 SQLite 是源码属性，不能当成实测磁盘成本为 0。这 60 次组件观测与 GUI 试跑分开，不填补正式 native 状态的有效样本数。
