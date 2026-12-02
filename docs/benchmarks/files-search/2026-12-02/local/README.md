# 本地隔离环境：GUI 未执行，索引组件实测

本地环境提供 Debian 13 的 Nemo、Nautilus、GTK、Xvfb、D-Bus 及辅助程序，但执行沙箱禁止创建 Unix domain socket。实际 `socket(AF_UNIX)` 返回 `EPERM`；私有 D-Bus 与 Xvfb 启动分别失败。因此全部 12 个计划 GUI 状态均为 **`not_run`，有效 GUI 观测为 0**，端到端延迟与错误率均为 N/A。

当时的临时依赖树还缺少 GTK 3 introspection namespace，完整 runner 的 `system-python-gi-atspi` 检查也失败；较早的 GTK 4/GI 导入成功不能代替这个检查。即使补齐该依赖，已实测的 Unix socket 限制仍会阻止本机私有图形会话，故图形执行转到隔离 CI。

程序、工具链与库位于任务专用目录。没有连接现有显示器或会话总线，没有改变当前桌面，也没有修改 Image Viewer、Music、Notes 或 Video。

## 实测组件数据

inotify、epoll 和 eventfd 在该环境可用，因此另行运行了现有 Rust `search_build_breakdown` 的 attach 模式。每次使用全新进程，检查完整语料文件/目录数和重复文件名结果。OS 缓存没有清除，状态为 unknown。

| 批次 | 文件数 | 成功 / 尝试 | Attach P50 / P95（ms） | 进程 user CPU P50 / P95（ms） | 进程 system CPU P50 / P95（ms） | 进程峰值 RSS P50 / P95（KiB） |
|---|---:|---:|---:|---:|---:|---:|
| 初始探针 | 10,000 | 30 / 30 | 216.258 / 319.367 | 未测量 | 未测量 | 未测量 |
| 初始探针 | 100,000 | 30 / 30 | 2296.010 / 2493.171 | 未测量 | 未测量 | 未测量 |
| 增加资源回执后 | 10,000 | 30 / 30 | 215.690 / 232.413 | 187.894 / 208.660 | 40.067 / 68.372 | 39,772 / 39,772 |
| 增加资源回执后 | 100,000 | 30 / 30 | 2291.984 / 2424.985 | 2008.673 / 2156.498 | 287.376 / 357.138 | 57,234 / 57,428 |

P50 为中位数，P95 为 nearest rank。资源回执使用每个子进程的 `wait4` 数据，覆盖启动、断言及退出；RSS 是完整进程峰值，不是索引增量内存。这些指标与 attach 内部计时的范围不同，不能相减或相加来构造另一个计时指标。

它们不包括真实界面输入、绘制、选择或打开，不能作为 JWM/Nemo/Nautilus 的端到端比较，也不与 CI 主机数据合并。Nemo/Nautilus 独立索引成本及持久化磁盘字节未在这里测得，保持未知。JWM 使用内存 SQLite 是源码属性，不能据此将磁盘测量记作零。

## 来源与完整性

运行时源码为 `edd2bd22b06edad26eb9e7de4a41c1356c818507`，Rust 1.92.0 release 构建，测试二进制 SHA256 为 `79f5039704c1729a058017d30f6d922bf177250e8e9807b9256f5115444d042f`。

- `provenance.json`、`hardware.json`：来源及 AMD EPYC 9V74、9 逻辑 CPU 等环境信息。
- `platform-preflight.json`、`platform-inotify-preflight.json` 与各状态 `preflight.json`：真实能力检查及失败原因。
- `index-profile-*/`：初始两组 30 次的原始探针输出、JSONL 与汇总。
- `resource-index-profile-*/`：另两组 30 次的原始探针输出、逐进程资源回执、JSONL 与汇总。
- `FILES.sha256.json`：保存时生成的原始证据文件哈希清单；本说明文件不在原始清单内。

原始 GUI receipt 使用当时的 v1 格式。不要为了获得新版严格资格而补写其 metadata；它们表达的是环境阻塞，没有观测可被升级成正式样本。
