# JWM Files / Nemo / Nautilus：2026-12-02 执行记录

本页记录基于 [PR #468](https://github.com/beamiter/jwm/pull/468) 和
[统一任务协议](../../../file-workspace-search-benchmark.md) 的实际执行与证据审核。
**截至本版，达到原 validator 样本计数的首轮 v3 运行尚未通过完整选择几何审计，不能作为最终三方性能比较。**

## 已核对的执行事实

- 本地工作环境的 Unix domain socket 创建实际返回 `EPERM`，私有 Xvfb / D-Bus 无法启动。12 个计划 GUI 状态均为 `not_run`，不产生端到端延迟或零错误率。
- 实际 GUI 测试转到 GitHub Actions 的私有 Xvfb、D-Bus、HOME 和 XDG profile。没有连接当前桌面，也没有改动 Image Viewer、Music、Notes 或 Video。
- [运行 46794398902](https://github.com/beamiter/jwm/actions/runs/46794398902) 使用固定源码 `62f548afa77dd8d4500de736a4b78b128a737965`，原始记录为 304 次查询、301 条 validator 自报成功、3 条失败，以及两个 JWM 同面板复用不支持状态。6 条 pilot、4 条 warmup 及索引组件均未计入正式查询分母。
- 独立审核发现 11 条 JWM 原自报成功的 first/both 或选择几何证据不足。JWM 10K 仅有 23 条、100K 仅有 27 条保留完整几何支持，且各目标均未达到 15 条。这一批不用于最终三方排名，不与其他主机或批次补齐样本。
- 3 条原失败均在未分配的 4×4 行 / 0×0 路径标签出现后错误选择了另一同名结果，随后被父目录检查阻止打开。它们是基准适配故障证据，不能据此宣称 JWM 搜索返回了错误文件或错误内容。

## 修复与再次执行的资格要求

驱动现在等待实际行和路径文字完成布局，检查两条结果不重叠，并保存实际选择依据及 XTEST 命中位置。独立审计器分别检查计时帧和选择树，不因最终 payload 正确就接受缺失的早期可见性证据。

本版的 24 项 receipt validator、15 项 runner 和 8 项 native geometry 回归全部通过。对旧实测树的回放精确拒绝已知 JWM 几何异常，并保持 Nemo / Nautilus 已记录的正常布局兼容；回放不冒充新 GUI 观测。

正式比较仍要求同一测试主机上每个支持状态至少 30 条独立审核有效的观测、每个同名目标至少 15 条，保留所有失败，分别报告 P50 / nearest-rank P95、操作数、错误率、索引成本及观察开销。修复后的完整运行将提供最终数据；旧日志、截图和原始统计保持不变。
