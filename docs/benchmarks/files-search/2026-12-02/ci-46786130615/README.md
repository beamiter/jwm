# 隔离 GUI 第一轮：适配诊断，不用于性能排名

该轮来自 [GitHub Actions 46786130615](https://github.com/beamiter/jwm/actions/runs/46786130615)，源码提交为 `01472baf5e9ef468c494a97d853f101aff8e63a7`。它实际运行了文件管理器，但 **没有有效的原生端到端成功观测**。

## 原始结果与诊断

| 应用 | fresh 正式记录（10K + 100K） | 原始失败原因 | 原始图像/树的独立解释 |
|---|---:|---|---|
| JWM Files | 6 timeout，0 成功 | 读取 `text/uri-list` 超时 | GTK 4.14 的 SCREEN 坐标原点均为零，驱动点到错误位置，结果未选中，复制按钮仍不可用 |
| Nemo | 6 timeout，0 成功 | 未获得完整且可区分的结果集 | GTK3 表格首列是匿名复合单元格，旧适配器没有递归取文件名；像素中的 Location 列还省略了 alpha/beta |
| Nautilus | 6 timeout，0 成功 | 未识别聚焦搜索框 | 实际搜索框有光标，但 GTK4 的父 Entry 没有 focused 标记，旧适配器没有输入查询 |

另外保存了 6 条 reused 状态的前置失败记录，以及 6 条独立 warmup。v1 把 warmup 失败标成了 `unsupported`；这些原始记录保持不变。这种标签不足以说明应用不支持该状态，新版将准备失败标成 `not_run`。只有 JWM 原生 reveal 成功后关闭同一搜索面板的能力限制具有独立源码依据。

旧汇总的 18/18 超时率描述的是该轮驱动任务失败，不能解释成三款应用的搜索故障率，也不能产生 P50/P95 排名。v1 还使用了不同的 JWM 路径复制打开流程，并在计时内写 PNG，因此不与修正后的 v2 合并。

## 证据

- `diagnostic-evidence.tar.gz` 保留 332 个原始文件：JSONL、每次 trace、全部 32 个截图引用对应的 PNG、无障碍树、应用/驱动日志、构建来源及两组索引探针原始记录。文件字节未重写。
- `files.sha256.json` 是归档中每个文件的 SHA256 清单；`archive.json` 同时记录完整 GitHub artifact 与本归档的大小、哈希和来源。
- 完整 artifact 还包含可重建的 10K/100K 语料及临时配置目录。提交中的紧凑归档省去这两类目录，保留原 manifest；语料可用固定源码版本的生成器重建。
- `independent-audit.json` 独立检查 receipt、manifest、PNG/tree 字节链。没有有效成功观测，审计不会返回通过。
- `pixel-review.json` 记录了 10 张唯一 PNG 的人工核对。曾在本会话整图显示中出现的“黑帧”初判，经原 PNG 像素解码和无损区域核对后撤销；它不是应用渲染故障。

## 独立索引探针

这台 CI 机器上的 JWM fresh-process attachment 探针两组均 30/30 通过。10K 的 P50/P95 为 **175.449 / 202.638 ms**，100K 为 **1871.260 / 2001.067 ms**。这些是 worker attach-to-ready 的组件测量，排除输入、绘制、选择和打开；不能代替本轮缺失的 GUI 数据，也不能与其他主机的数值合并。

当轮环境为 Ubuntu 24.04.5、Intel Xeon 6973P-C、4 逻辑 CPU、约 15.61 GiB RAM、私有 Xvfb X11。Nemo 为 `6.0.2-1ubuntu2`，Nautilus 为 `1:46.4-0ubuntu0.2`。精确内核、文件系统探针、软件与二进制哈希见本目录 JSON。
