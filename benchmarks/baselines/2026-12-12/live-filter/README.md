# JWM Files 当前目录实时筛选

基线取自 `f1b5f5ee98d88eef7d382fc7429a6010a575251b`，候选为同一提交上本次筛选与标签升级的工作树。两端都加入了同一份 [GTK 测试](../../../../crates/jwm_files/src/find_selection_acceptance/live_filter_bench.rs)。[原始样本](samples.csv) 逐次记录微秒数和文件名校验结果。

| 条件 | 版本 | 回调返回 P50 | 结果就绪 P50 | 结果就绪 P95 |
| --- | --- | ---: | ---: | ---: |
| 代码，4,000 项 | 基线 | 84.59 ms | 84.60 ms | 92.78 ms |
| 代码，4,000 项 | 候选 | 0.40 ms | 58.03 ms | 73.71 ms |
| 文档，6,000 项 | 基线 | 104.89 ms | 104.90 ms | 113.59 ms |
| 文档，6,000 项 | 候选 | 0.41 ms | 60.45 ms | 72.98 ms |
| 两种条件合计 | 基线 | 96.25 ms | 96.26 ms | 111.21 ms |
| 两种条件合计 | 候选 | 0.41 ms | 59.40 ms | 72.98 ms |

每次新进程在私有临时目录中创建 10,000 个空文件，等待完整目录加载，打开 Ctrl+F，交替激活代码和文档按钮。每种条件预热一次、实测八次。八个进程依次运行基线、候选、候选、基线、候选、基线、基线、候选。每个版本共 64 个样本。P50 取中位数，P95 取升序第 ⌈0.95 × N⌉ 项。

两项计时都从设置按钮活动状态开始。`blocked_us` 截止到按钮回调返回，`usable_us` 截止到列表行数与筛选计数均正确、相应的 GTK 回调已返回。每次计时后另行核对选区模型行数和全部匹配文件名，128 次均通过。后台任务完成后 GTK 仍需更新视图，回调返回耗时不能代表整段操作的主线程占用。测量范围限于已载入目录的模型更新，不包含物理输入、首帧绘制或冷盘读取。

## 复测环境

Linux Mint 22.3，Linux 6.17.0-35-generic，Intel Core Ultra 7 270K Plus，约 31 GiB RAM，ext4 临时目录。Rust 1.96.0，Cargo 默认 test 配置，未优化，保留调试信息。GTK 4.14.5，GDK X11，Cairo 软件渲染，Xvfb 单屏 1280×800×24，无物理刷新率。进程限制在逻辑 CPU 0–3。每轮都使用私有 XDG 目录和独立会话总线，关闭桌面服务自动启动。共享主机有其他负载，测量仅供同机比较。

在 `crates/jwm_files` 中可用以下命令复测单轮。运行基线时将同一测试模块和对应的模块声明加入基线测试代码。

```sh
profile=$(mktemp -d)
XDG_CONFIG_HOME="$profile/config" XDG_STATE_HOME="$profile/state" \
XDG_CACHE_HOME="$profile/cache" XDG_DATA_HOME="$profile/data" \
GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix \
taskset -c 0-3 dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
cargo test --locked --bin jwm-files find_selection_acceptance::live_filter_bench::native_live_filter_timing \
  -- --ignored --exact --nocapture
```

| 测试二进制 | SHA-256 |
| --- | --- |
| 基线 | `5ed9825ebf81060656900378d0ab6d71b927d287984ef97142983a64fe7f1fd2` |
| 候选 | `f9a641497911dcfab3c6f65aabb64224ab55f5606dd99e0ec056dbd6c4f1b849` |
