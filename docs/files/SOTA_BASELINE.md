# JWM Files Phase 0 验证记录

2026-12-01 从 `31b8b6a7` 快进到远端 master
`1b3907f23603714289df6b2164b20871f97243ab`。审计涵盖四个 Files
独立 Rust 工作区、正常 GTK 入口、现有故障用例和相关 PR。工作区所在
NVMe 使用 ext4，CPU 为 Intel Core i9-14900K，内核 6.8.0-149-generic，
GTK 4.6.9。

## 性能基线

| 测量范围 | 样本数 | P50 | P95 | P99 |
| --- | ---: | ---: | ---: | ---: |
| 10K 文件首次正确行在 GTK 客户端绘制 | 5 | 202.476 ms | 348.753 ms | 348.753 ms |
| 10K 文件完整列表提交后在 GTK 客户端绘制 | 5 | 203.112 ms | 352.694 ms | 352.694 ms |
| 100K 文件本地 provider 分阶段扫描完成 | 5 | 113.213 ms | 125.262 ms | 125.262 ms |
| 10K 文件完整列表提交绘制，隔离 D-Bus 复验 | 5 | 260.005 ms | 728.014 ms | 728.014 ms |

首批 release 构建使用 Rust 1.97.1，隔离 D-Bus 复验使用 1.92.0。
复验期间还有并发开发任务，且更换了工具链和 D-Bus 配置，两批数据
不能直接作为性能回归比较。目录夹具为人工生成的空文件，
文件系统缓存为热缓存，GTK 端运行在私有 Xvfb/Cairo。5 个样本时
P95、P99 都取样本最大值。核心报告还记录了 100、1K、10K、100K
的普通和分阶段扫描，以及仓库自带方向 JPEG 的解码样本。
测量参数、JSON 和原始输出见[性能基线目录](../../benchmarks/baselines/2026-12-01/README.md)。

## 隔离测试基线

| 执行范围 | 结果 |
| --- | --- |
| Core all-targets | 286 通过，17 忽略。子进程使用与 CI 一致的 umask 0022。 |
| File Index all-targets | 19 通过。 |
| 默认文件管理器生命周期 | 116 用例和 81 子检查通过。使用私有 HOME/XDG。 |
| 权限内核验收 | UID 1000、无有效 capabilities，10 通过。 |
| Preview 脚本回归 | 初次显式加载 23 项，3 项出错。Python 3.10 缺少 `hashlib.file_digest`，两项 mock trace 缺少当前关闭代次回执。 |
| 原生 Properties，主分支基线 | 私有 X11 真实 GTK 控件测试失败于 `missing widget jwm-files-perm-u-r`，与 master CI 失败点一致。 |

修复后，Rust 1.92.0 下 Core 289 项通过、17 项忽略，Index 19 项通过，
普通用户权限 10 项通过。Preview 驱动兼容 Python 3.10 后 23 项通过。
私有 X11 Properties 用例也通过，覆盖执行权限开关、文件和目录的
`0000` 恢复、过期身份、符号链接及关闭后的异步完成。测试通过
仅用本地服务的 D-Bus 配置复验，避免测试自己启动桌面门户。
实际输出见 [私有 X11 日志](../../tests/acceptance/baselines/2026-12-01/permissions-x11.log)。
相关补丁见 [权限测试 PR #464](https://github.com/beamiter/jwm/pull/464)
和 [Preview 测试 PR #459](https://github.com/beamiter/jwm/pull/459)。

测试命令、源码哈希、原始日志和修复前的 Preview 失败见
[机器可读基线](../../tests/acceptance/baselines/2026-12-01/summary.json)。
运行方式见[统一验收入口](../../tests/acceptance/README.md)。

## 证据范围

本轮保留的基线用于复现和比较。真实 GNOME、Plasma、XFCE 和 JWM
会话矩阵、物理显示滚动和输入延迟、冷缓存和网络存储，以及断电、
掉盘和规模化故障循环须继续执行，状态见[验收矩阵](SOTA_ACCEPTANCE_MATRIX.json)。
工作区的默认文件管理器和桌面配置未被更改。
