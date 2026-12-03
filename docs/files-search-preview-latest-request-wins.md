# Files 搜索结果文本预览：有界 latest-request-wins

更新日期：2026-12-03。问题核对和首轮验证基线为 master
[`8d19665f`](https://github.com/beamiter/jwm/commit/8d19665f53587811dc3520f620b57edebe686e61)，
已包含 [#493](https://github.com/beamiter/jwm/commit/c7f6114907a9c50c60f82688b610808eff1e6961)
的异步完成暂停及 AT-SPI 焦点验收。
实施期间 master 前进到
[`7d9adb0a`](https://github.com/beamiter/jwm/commit/7d9adb0adada14e5b74d746a203ad050653b6429)
（#502）；补丁已重新基于该提交整合，保留其 Ctrl+F 返回查询框的行为及回归测试。

## 问题与选择

原实现用 `preview_pending: Option<Cancellation>` 同时表示当前预览和仍未退出的读取。
切换结果后，`clear_preview()` 发送取消信号，但保留该 `Option`；`controls()` 因而禁止打开
下一个预览，直到旧回调执行 `take()`。取消是协作式的，无法立即中断已经阻塞的文件系统调用。
即使用户已选择 B，也必须等 A 退出。

本补丁将“谁可以显示”与“还有多少读取未退出”分开：全进程最多保留 **2 个读取槽位**，
每个搜索面板最多保留 **1 个可替换的最新排队请求**。一个旧请求尚未退出时，新请求可以使用
另一个槽位；两个槽位均占用时，只记住最新请求。

| 项目 | 原串行等待 | 本次有界调度 |
| --- | --- | --- |
| A 已取消但回调仍暂停 | B 的预览按钮不可用 | B 可使用空闲槽位 |
| 两个旧调用都未退出 | 不适用：单读取门控 | 最新请求排队；继续切换会替换排队项 |
| 请求与回调归属 | 单个 pending 状态 | `Rc<PreviewRequest>` 指针身份逐请求核对 |
| 迟到的成功或错误 | 依赖旧请求先退出 | 只释放自己的槽位，不能改写新预览 |
| 关闭后重开窗口 | pending 依附原面板 | 槽位保留到原回调退出，重开不能突破上限 |

这解决的是取消后的串行等待，不代表文件读取、解码或显示帧率获得了某个固定倍数的提升。

## 状态与完成规则

实现在 [`index_search_ui.rs`](../crates/jwm_files/src/index_search_ui.rs)。

1. 接受新请求时，取消当前请求，清除旧正文，并保存选中项、原始路径字节、根目录身份、
   索引 scope、query epoch、worker generation 及独立取消令牌。
2. 请求同时成为当前请求和唯一排队项。若全局槽位可用，取走排队项并启动读取；否则保留它。
   排队项不打开文件、不创建 worker。
3. 每次实际启动前，重新核对请求归属、选中路径与 item、scope、epoch、generation、
   root、面板关闭状态及设备卸载状态。失效请求不会启动。
4. 读取完成后只释放自己的槽位。只有仍拥有当前请求的回调才可发布结果或清除其失效预览。
   旧回调不改正文、路径、无障碍名称、按钮状态或焦点。
5. 释放槽位后检查仍打开面板的最新排队项。Esc、关闭预览、改变查询、失效或关闭面板
   都会取消当前请求并丢弃排队项。

请求归属用 `Rc::ptr_eq` 判断。即使用户执行 A → B → A，第一次 A 的回调也不能冒充
最后一次 A；仅比较路径不足以保证这一点。

## 文件安全与设备释放

文件读取仍沿用 [`jwm_file_core`](../crates/jwm_file_core/src/preview.rs) 的现有链路：
`open_indexed_preview → read_text → validate_indexed_regular`。没有放宽文件身份校验、
符号链接拒绝或挂载边界，也没有添加缓存捷径。

- 打开前核对 root、parent、item 身份并固定普通文件描述符；读取后再次核对路径身份。
- 文本正文上限仍为 128 KiB；最多读取 128 KiB + 1 字节用于判断截断。
  每个 8 KiB 读取块之间检查取消，并检查描述符版本。
- 只有当前有效的选中项、索引 scope 和目录仍匹配时才能发布。
- `PREVIEW_READS` 以弱引用登记槽位路径；异步回调持有强引用直到退出。
  `device_paths()` 和 `device_preflight()` 同时覆盖这些槽位，包括已关闭面板的旧读取。
- 最新预览完成后，只要旧读取仍未退出，设备预检仍拒绝卸载。排队项在面板被关闭时直接取消。

两条旧调用若都阻塞在操作系统内，最新请求仍需等待一个槽位。该上限刻意避免连续切换产生
无限读取任务和文件描述符。跨窗口按面板登记顺序尝试启动；当前保证每个面板只保留最新请求，
不承诺跨窗口公平性。

## 回归与验收

复用 [原生搜索验收](../crates/jwm_files/src/index_native_name_acceptance.rs) 和 #493 的暂停机制，
增加按相对路径暂停完成回调的测试钩子。所有暂停钩子仅在 `cfg(test)` 构建中存在。

| 场景 | 必须成立的断言 |
| --- | --- |
| A 成功或错误回调暂停，随后请求 B | A 释放前 B 已显示正确正文 |
| B 正文获得焦点，再释放 A | B 正文、路径和焦点保持不变 |
| 占满两个槽位，再连续切换 33 次 | 总计 35 个请求只启动 3 次读取；排队期间不增加 worker |
| A → B → A，旧 A 尚未退出 | 只有最后一次 A 的请求有发布资格 |
| 排队期间关闭预览或改变查询 | 排队请求不会在槽位释放后启动 |
| 关闭面板，再重开并请求预览 | 旧槽位仍受计数；只在释放后启动新面板请求 |
| 新正文已显示，旧回调仍暂停 | 设备预检继续拒绝卸载 |
| Space / Tab / Escape | 打开预览、进入正文、返回原选中行的键盘语义保持 |
| 外部 AT-SPI | 验证加载期空正文、完成后文本以及晚到回调前后的真实焦点 |
| 串行负对照 | 重新施加旧等待门控时，“旧回调暂停期间可打开 B”断言应失败 |

`files-search-preview-latest-v1`、`files-search-preview-bound-v1`、
`files-search-preview-cancel-v1` 和 `files-search-preview-atspi-latest-v1` 回执记录对应断言。
其中 `request_to_text_us` 是测试驱动请求到 GTK 文本缓冲区更新的间隔，包含事件循环轮询；
它不是显示器呈现延迟，也不构成 release 性能基准。

### 本次验证状态

首轮本地验证基于 `8d19665f`。整合 `7d9adb0a` 后，Rustfmt、Clippy 与默认 Files 测试再次通过；文件核心未发生修改。

| 验证 | 当前结果 |
| --- | --- |
| `cargo check --tests` | 本地通过 |
| Rustfmt（1.92.0、stable 1.100.1） | 两版均通过 |
| Clippy `--all-targets -- -D warnings`（1.92.0、stable 1.100.1） | 两版均通过 |
| `jwm_files` 默认测试 | 本地与 CI 均为 219 通过、0 失败、116 ignored |
| `jwm_file_core` 的 `preview` 过滤测试 | 本地 17 通过 |
| `jwm_file_core` 的 `index_walk` 过滤测试 | 本地 9 通过 |
| X11 串行负对照 | 已观察到预期的旧门控断言失败，负对照通过 |
| 原生 X11 回归和外部 AT-SPI | CI 通过；1 个原生验收测试通过 |
| 原生 Wayland 回归和外部 AT-SPI | CI 通过；私有 Weston 原生客户端及外部 AT-SPI 通过 |

最终原生验收候选为 `799e7190c125ca20601dcf9172168e5193123e93`，已包含最新整合基线
`7d9adb0a`。[运行 47100951217](https://github.com/beamiter/jwm/actions/runs/47100951217)
的 X11（job `144234248416`）与 Wayland（job `144234247892`）均成功。
三个实现/测试文件的 Git blob 与验收候选逐一核对一致。
[机器可读验证记录](validation/files-search-preview-latest-2026-12-03.json) 保存代码哈希、回执、
AT-SPI 观察结果、本地测试计数及 CI 链接。

旧版负对照在 A 完成回调仍暂停时，精确触发
`a cancelled callback cannot gate the next preview` 断言；CI 只接受这一预期失败。
新实现则在同一暂停机制下先显示 B，再释放 A，并验证 B 没有被旧回调改写。
两个后端都记录 `requests=35 started=3 held_slots=2`，并验证关闭、查询变化和关闭重开后的排队处理。

| 后端 | 旧成功回调暂停时，新正文可用 | 旧错误回调暂停时，新正文可用 |
| --- | ---: | ---: |
| X11 | 9.655 ms | 8.832 ms |
| Wayland | 8.742 ms | 8.429 ms |

每格仅为一次受控 debug 观测；计时终点是 GTK 文本缓冲区更新，包含主循环轮询。
这些数值用于记录“新正文先于旧回调释放”的现场，不是 P50/P95、呈现耗时或普遍加速倍数。
116 项 ignored 测试不计为通过；本次另行执行并通过上述指定原生验收。
设备相关断言覆盖预检与读取生命周期，没有卸载真实设备。
临时候选上的专用 CI 工作流及负对照脚本仅用于本次验证，不合入 master。

## 复现命令

从仓库根目录执行编译及非图形测试：

```sh
cargo check --locked --manifest-path crates/jwm_files/Cargo.toml --tests
cargo fmt --manifest-path crates/jwm_files/Cargo.toml --check
cargo clippy --locked --manifest-path crates/jwm_files/Cargo.toml --all-targets -- -D warnings
cargo test --locked --manifest-path crates/jwm_files/Cargo.toml
cargo test --locked --manifest-path crates/jwm_file_core/Cargo.toml preview
cargo test --locked --manifest-path crates/jwm_file_core/Cargo.toml index_walk
```

原生测试需要 GTK4、Xvfb、D-Bus、AT-SPI、xdotool、Python GI 和 Weston。
从 `crates/jwm_files` 执行已有入口：

```sh
bash tests/search-preview-atspi.sh
bash tests/wayland-smoke.sh --atspi
```

入口创建私有显示服务、D-Bus 会话及 XDG 配置/数据/状态目录。Wayland 验收的 GTK 客户端
连接私有 Weston；Xvfb 为该 Weston 提供可注入键盘输入的私有 seat。测试不连接当前桌面，
不更改当前桌面配置，也不卸载真实设备。
