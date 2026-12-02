# CI 46785072290：实际执行的 v1 诊断轮

该轮来自 [GitHub Actions 46785072290](https://github.com/beamiter/jwm/actions/runs/46785072290)，源码为 `9c628712d310fb4d8bb44fcc531d749207e74612`。依赖安装最终成功，构建、真实文件管理器任务、独立索引探针和 artifact 上传均已执行完成。**这轮不能标成“未执行”；实际结果是没有有效的原生端到端成功观测。** 完成后的步骤状态保存在 [workflow-jobs.json](workflow-jobs.json)。

## 原始 GUI 结果与证据解释

| 应用 | fresh 正式记录，10K + 100K | 原始失败原因 | 原始截图与无障碍树所显示的状态 |
|---|---:|---|---|
| JWM Files | 6 timeout，0 成功 | 读取 `text/uri-list` 等待 5 秒超时 | 两条完整目标路径可见，但没有结果被选中，复制路径与显示所在目录按钮不可用；GTK4 SCREEN 坐标均为零，旧适配器据此点击了错误位置 |
| Nemo | 6 timeout，0 成功 | 未取得完整、可区分的结果集 | 两个匹配文件名已显示；Location 列在 alpha/beta 之前省略。GTK3 表格的复合单元格还未被旧适配器正确递归读取 |
| Nautilus | 6 timeout，0 成功 | 未识别到聚焦搜索字段 | 搜索框实际有光标，但父 Entry 的 `focused` 标记为 false，旧适配器没有继续输入任务查询 |

此外有 6 条 reused 状态的前置失败记录，以及单独保存的 6 条 warmup。v1 将 warmup 失败标为 `unsupported`，本归档完整保留这些原始记录；该标签不能单独证明应用缺少相应能力。

这 18 次正式尝试都未完成整个任务。它们反映当轮驱动任务的失败，不能用于估计三款应用的搜索错误率，也没有可用于排名的 GUI P50/P95。原始自动汇总 [REPORT.md](REPORT.md) 和 [index.json](index.json) 保持原字节，本说明补充适配器诊断的解释。v1 还包含 JWM 复制路径后打开的旧流程，以及任务时钟内的 PNG 写盘；该方法与后续 native-open 方法分开保留。

## 原始证据与独立审计

- [diagnostic-evidence.tar.gz](diagnostic-evidence.tar.gz) 保留 **332 个原始文件**，包括 JSONL、trace、32 个 capture 引用对应的 PNG/无障碍树、应用及驱动日志、构建来源，以及两组索引探针原始记录。每个文件的字节与下载 artifact 一致。
- [files.sha256.json](files.sha256.json) 逐文件列出路径、大小和 SHA256。[archive.json](archive.json) 记录完整 ZIP 与紧凑归档的大小、哈希、来源和排除范围。归档按路径排序、固定 tar 元数据和 gzip 时间戳，两次编码字节完全一致，并已解包逐文件复核。
- 完整 ZIP 为 **30,914,291 字节**，SHA256 为 `15444e9343b97fce7c51d9fcf386ca0c4e3fae2d440cf70189acb7478b886b3d`。安全提取前检查了全部路径、重复项和文件类型。
- 紧凑归档排除 110,002 个可再生语料文件和 148 个临时私有配置文件，保留精确语料 manifest。语料可用上述源码提交中的生成器重建。
- [independent-audit.json](independent-audit.json) 核验了 30 条 native 记录及原 receipt、manifest、全部 PNG/tree 字节链，未发现结构不一致；正式成功数为 **0**，返回 `no_successful_observations`，退出码为 **3**。空成功集合不构成审计通过。
- [pixel-review.json](pixel-review.json) 覆盖 **12 张唯一 PNG、32 个 capture 引用**，保留原图哈希、人工解释、解码像素检查及补充离线 OCR 原文。OCR 只辅助检查诊断证据，不把失败任务改为成功。会话中的整图预览有时显示不完整黑区，因此使用原 PNG 解码与区域字节核对，没有据此推断应用渲染故障。

## 独立 index-worker attachment 组件观测

该轮的两组探针均取得 30 条有效观测。它们测量 Rust worker 内部 attach-to-ready，排除 GUI 输入、绘制、结果选择和内容打开，独立保留。

| 语料 | attempted / passed | P50 | P95，nearest rank |
|---|---:|---:|---:|
| 10K | 30 / 30 | 187.7845 ms | 192.243 ms |
| 100K | 30 / 30 | 1984.714 ms | 1993.681 ms |

已独立核对全部 60 个原始探针 receipt 的 SHA256、Rust 输出中的 mode/files/dirs/time、成功返回码和测试通过状态，并重算上述分位数，与当轮 summary 一致；逐条复核记录见 [index-attachment-audit.json](index-attachment-audit.json)。它们不补足缺失的 GUI 样本，也不与另一台 CI 机器的组件数据合并。原始记录位于归档内的 `index-profile-10000/` 与 `index-profile-100000/`。

## 当轮环境

环境为 Ubuntu 24.04.5 LTS、Intel Xeon 6975P-C、4 个逻辑 CPU、16,078,380 KiB RAM，使用私有 1600×1000×24 Xvfb X11。Nemo 为 `6.0.2-1ubuntu2`，Nautilus 为 `1:46.4-0ubuntu0.2`。JWM 为上述提交的 release 构建；精确软件版本、二进制哈希、内核与文件系统探针见 [hardware.json](hardware.json) 和 [applications.json](applications.json)。
