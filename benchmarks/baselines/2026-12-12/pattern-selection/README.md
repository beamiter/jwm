# JWM Files 通配符选择性能对照

在已载入 10,000 个文件的目录中按 Ctrl+M，交替使用代码和文档预设。每版 64 次测量。预览就绪时间中位数降低 58.4%，应用选区的回调耗时中位数降低 49.8%。128 次预览都保留了原有选区，应用后选中的每个原生文件名都与预期相符。

| 阶段 | 基线 P50 | 新版 P50 | 基线 P95 | 新版 P95 |
| --- | ---: | ---: | ---: | ---: |
| 编辑回调返回 | 61.28 ms | 0.23 ms | 73.87 ms | 3.59 ms |
| 预览计数就绪 | 61.29 ms | 25.49 ms | 73.88 ms | 37.24 ms |
| 应用选区并关闭对话框 | 101.41 ms | 50.92 ms | 127.45 ms | 92.96 ms |

[原始样本](samples.csv)以微秒记录。[GTK 测试](../../../../crates/jwm_files/src/select_pattern_ui/bench.rs)在私有临时目录中创建 10,000 个空文件，文件名后缀按 RS、py、pdf、txt、CSV 循环。代码预设应匹配 4,000 项，文档预设应匹配 6,000 项。每个新进程先各预热一次，再各测八次。运行顺序为基线、新版、新版、基线、新版、基线、基线、新版。

- `edit_us` 从设置输入框文本到同步回调返回。
- `preview_us` 从同一起点到预览计数正确且应用按钮可用。这一段已包含 `edit_us`。
- `apply_us` 从触发应用按钮到回调返回，包含设置选区和关闭对话框。文件名逐项比对在计时结束后执行。
- P50 取中位数，P95 取排序后的第 ⌈0.95 × N⌉ 项。目录加载、实际键盘输入和屏幕绘制均未计时。

## 复测

基线为 `f1b5f5ee98d88eef7d382fc7429a6010a575251b`，新版为该提交上的本次工作树。在基线中加入同一份 `src/select_pattern_ui/bench.rs` 和对应的 `#[cfg(test)] mod bench;` 声明。两个版本均由 Rust 1.96.0 使用 Cargo 默认 test 配置编译，未开启发布优化。

Linux Mint 22.3，Linux 6.17.0-35-generic，Intel Core Ultra 7 270K Plus，ext4 临时目录，GTK 4.14.5。使用 Xvfb 1280×800×24、Cairo 软件渲染、独立 XDG 目录和无桌面服务自动启动的 D-Bus，会话限制在逻辑 CPU 0–3。共享主机上同时存在其他负载，绝对时长仅供同机比较。

在 `crates/jwm_files` 中可复测单轮。基线也需复制本次新增的 `tests/fixtures/private-search-bus.conf`。

```sh
profile=$(mktemp -d)
XDG_RUNTIME_DIR="$profile" XDG_CONFIG_HOME="$profile/config" XDG_STATE_HOME="$profile/state" \
XDG_CACHE_HOME="$profile/cache" XDG_DATA_HOME="$profile/data" \
GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix \
taskset -c 0-3 dbus-run-session --config-file=tests/fixtures/private-search-bus.conf -- \
xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
cargo test --locked --bin jwm-files select_pattern_ui::bench::native_pattern_selection_timing \
  -- --ignored --exact --nocapture
```

| 测试二进制 | SHA-256 |
| --- | --- |
| 基线 | `436dae0259f2e8243b478409febfe0ac0985f4130404ecda659666d81e21b144` |
| 新版 | `c97d926ea07b68f775356b48b9ec040f7852b2622677c2fc7ca053ff9fbf54e2` |
