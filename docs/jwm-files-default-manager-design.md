# JWM Files 可选默认文件管理器设计

用户可以主动把当前账号、当前桌面下经 MIME 分派的本地目录交给 JWM Files。恢复时，应当按**当前**配置计算默认处理器。例如启用前使用发行版提供的 Dolphin，期间发行版改为另一个处理器，且用户未设置覆盖项，恢复时应删除 JWM 写入的覆盖项，让新的发行版选择生效。设置界面和命令行共享同一组事务与持久策略记录。显式启用还为本账号配置 FileManager1 按需激活，供外部应用请求打开目录、显示项目或属性。

## 证据和版本

| 对象 | 已核实的内容 | 证据适用范围 |
| --- | --- | --- |
| [PR #427](https://github.com/beamiter/jwm/pull/427) | head `f6b5f087e69a1d7dcef333be7f1cf551c026a0cf`，最终合入 `c5096cac435d8f9b0b345855d9b9adb917033197`。试验在测试用 desktop 副本中增加目录 MIME 声明。 | 覆盖外部请求、精确路径与恢复。产品继续使用中立的 desktop entry。 |
| [File Workspace run 46310678634 的 GTK4 job 141496123698](https://github.com/beamiter/jwm/actions/runs/46310678634/job/141496123698) | 成功。日志中 checkout 的 PR 测试合并点为 `a5d4ed9d5bdd13eab18a9816bc83788293de95c1`。两条 X11 folder default 回执记录 GIO 启动精确目录的原生窗口、恢复原处理器及保留无关首选项。独立的 portal 步骤记录普通文件和隐藏文件均通过 FD 精确选中。 | 临时 XDG 配置、Xvfb、原生 GTK4。portal 在私有会话总线下单独运行。同一 job 的 headless Wayland 导航和绘制步骤测的是其他功能。 |
| [事务 helper 2b53c0d3](https://github.com/beamiter/jwm/commit/2b53c0d377bc831ff77d346fecb07719beb13e96) | [独立的推送 CI 46323599595](https://github.com/beamiter/jwm/actions/runs/46323599595/job/141537184232) 的日志显示，生产 helper 的 36 项隔离测试全部通过，随后出现原生 X11 目录分派、回滚和两条 portal 精确选择回执。 | 这是已合入的生产命令证据，新增 GTK 菜单需在其自身提交上验收。 |
| [历史开发基线 532de0cf](https://github.com/beamiter/jwm/tree/532de0cf9f5a799d29dd57334761c4f57bdcaf1d) | 已有独立的 Python 命令、v1 事务、隔离回归、接入生产命令的 X11 smoke 和独立 FileManager1 服务。见 [helper](../crates/jwm_files/scripts/jwm-files-default)、[事务测试](../crates/jwm_files/tests/test-default-handler.py)、[X11 测试](../crates/jwm_files/tests/x11-smoke.sh)。 | 这些属于后续 master 的源码证据。#427 的成功记录不能替后续事务实现或新增 GTK 设置入口提供测试结论。 |

当前工作区在 `e24f316d` 基线上接入源码安装、发行包和 Shell Files 入口，并把用户级 FileManager1 激活文件纳入 v1 事务。源码安装回归、发行升级/回滚/卸载与可重复打包、29 项发行失败注入，以及新增激活文件的 helper 隔离回归已本地通过。这些本地结果覆盖工作区变更，引用的历史 CI 仍仅对应其提交。当前实现位置见[安装脚本](../scripts/install-jwm.sh)、[发行清单](../packaging/release-manifest.tsv)、[helper](../crates/jwm_files/scripts/jwm-files-default)及[事务测试](../crates/jwm_files/tests/test-default-handler.py)。

真实 GNOME、Plasma、Xfce 和已登录 JWM 桌面的待测步骤见末表。本文引用的 CI 回执都来自隔离环境。

## 四种请求的实际去向

| 用户操作 | 机制 | JWM 的契约 |
| --- | --- | --- |
| 在支持 XDG MIME 的应用中打开一个本地目录 | 用 `inode/directory` 查已安装且关联的 desktop ID，再按各级默认候选顺序选择 | [产品 entry](../crates/jwm_files/data/org.jwm.Files.desktop) 使用 `Exec=jwm-files -- %f`，接受一个本地路径。`--` 终止选项解析。启用只涉及此 MIME。 |
| 查询默认或从 GIO 打开目录 | 当前 helper 用新进程 `gio mime inode/directory` 查询实际解析结果。`gio open` 涉及真正的应用启动 | 前者用于启用后核查与状态展示。后者用于验收，应观察窗口进程和目标目录。 |
| 一个应用请求“打开文件夹”“在文件夹中显示”或“属性” | 会话总线的 `org.freedesktop.FileManager1`，对象 `/org/freedesktop/FileManager1` | [服务](../crates/jwm_files/src/file_manager_bus.rs) 由 JWM 会话自动启动，并与同一显示上的普通 Files 窗口共享进程。会话模式排队等待 FileManager1 名称，已有 owner 保持所有权；JWM 进程结束后释放名称，已有 Files 窗口继续使用。显式启用后的 `--file-manager-service --dbus-activated` 按需模式和手动 `--file-manager-service` 模式仍使用 `DO_NOT_QUEUE`。`ShowFolders` 展示目录内容，可复用当前活动标签已在目标目录的空闲窗口，受每进程 8 个浏览窗上限约束。`ShowItems` 接受最多 128 个非根的本地项，按最多 8 个父目录分组选择，整次请求最多等待 6 秒。`ShowItemProperties` 读取最多 8 个本地 URI，去重后在同一属性窗口逐项展示。最多可打开 4 个属性窗口。 |
| 沙盒应用的“显示所在位置” | `org.freedesktop.portal.OpenURI.OpenDirectory`（v3）接收本地文件或目录的 Unix FD，返回异步请求句柄 | 目标是 FD 所指对象的**父目录**，该对象可被选中。参考实现优先调用 `ShowItems`，服务不存在时可退回打开父目录。沙盒应用若需要打开目录本身，以目录 FD 调用 `OpenFile`（v2）。客户端先订阅 `Request::Response`，再调用方法。 |

`MimeType` 声明桌面入口能处理本地目录，默认项指定优先顺序。JWM 会话启动后运行 `enable-jwm-session`，先检查持久关闭记录、用户已有目录偏好和其他事务。符合首次自动关联条件时，才把 Files 写入 `jwm-mimeapps.list` 的目录默认项首位，用 GIO 验证结果并记录独立的恢复事务。WM 另启动与 JWM 进程存续期绑定的 FileManager1 服务。显式启用仍可配置用户级按需激活文件，两者的事务和生命周期分别管理。名称仍由 Nautilus 等其他程序持有时，它继续处理浏览器的“在文件夹中显示”，JWM 会话服务等待名称释放后接手。portal 的 bus name、后端选择及 FileChooser 由桌面管理。服务校验 StartupId 长度和控制字符，并将其传给对应的新建或复用窗口；后台标签页只在验证提交后才展示。前台激活、焦点与 Wayland token 传播仍应在桌面会话实测。[MIME Apps 1.0.1](https://specifications.freedesktop.org/mime-apps/latest-single/) · [GIO AppInfo](https://docs.gtk.org/gio/iface.AppInfo.html) · [FileManager1](https://wiki.freedesktop.org/Specifications/file-manager-interface/) · [OpenDirectory 与 OpenFile](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.OpenURI.html) · [portal 异步请求](https://flatpak.github.io/xdg-desktop-portal/docs/requests.html)

`ShowItems` 先校验整次请求的本地 URI、分组、设备释放状态和所需窗口容量，再派发各组。选择保留原生文件名字节，支持普通文件、文件夹、符号链接及隐藏项。所有父目录先匹配活动标签，再为其余组分配带有目录身份或首次打开凭据的后台标签；每个已有窗口最多处理一组，其余组按原有方式新建窗口。正在导航、编辑对话框、文件操作或有待处理 reveal 的窗口不参与复用。`ShowFolders` 保持仅复用活动标签的语义。

后台标签请求在工作线程核对记录中的目录及全部请求项，提交前再次检查原标签页、选区和目录凭据。验证失败时保持当前标签页、选区和隐藏项设置；组内缺失或变化的项目不会产生部分选择。不同父目录的组可分别完成，不提供跨窗口回滚；只有全部组确认精确选择且各组首个请求项已滚动可见，整次调用才返回成功。

## 会话自动关联与持久关闭

首次持久关闭实现以 `75430d5bc56a249d45a526199aea8c7f70ea6eaa` 为基线，两套 Python 回归共 **105/105** 项通过，另记录 **48** 个通过的子场景，无跳过、无加载错误，运行期间源文件摘要未变化。历史结果、工具版本、用例明细和源文件 SHA-256 见[首次验收 JSON](validation/jwm-files-session-defaults-2026-11-30.json)。使用临时 HOME/XDG 和独立 helper 进程模拟重启、重新登录与升级，并执行真实 GIO、xdg-mime 和媒体默认更新脚本；不将这些模拟等同于物理重启或完整桌面登录验证。复现命令：

```sh
python3 crates/jwm_files/tests/default-handler-regression.py \
  --json-report /tmp/jwm-files-session-defaults.json
```

2026-11-30 在最新 master `4169644dd9313304b1d0c2517afc686ec430d7a5` 上复核时，原 105 项全部通过，但组合场景复现了下述三处释放缺口。修复后完整冻结源码回归为 **111/111** 项通过，另记录 **76** 个通过的子场景，耗时约 **54.6 秒**；无跳过、无加载错误、无测试期间源码变化。新增 6 个测试方法覆盖 30 个场景，包含真实 GIO/xdg-mime、显式事务共存及各持久化边界的恢复。工具为 Python 3.12.14、GIO 2.84.4、xdg-mime 1.2.1、desktop-file-utils 0.28。逐项结果和精确源码摘要见[释放与恢复补充验收 JSON](validation/jwm-files-session-release-2026-11-30.json)。本轮改动只涉及 helper、Python 回归和文档，未将历史 GTK/D-Bus 验收冒充本轮重新运行的结果。

自动关联与显式启用保留各自的 v1 日志：`jwm-session-default-v1/state.json` 只记录 JWM 桌面的目录默认项，`default-handler-v1/state.json` 另外记录通用关联和 FileManager1 激活文件。两者都位于 `$XDG_STATE_HOME/jwm-files/`，共用已有的 `default-handler-v1/lock`。`session-policy-v1.json` 保存持久关闭选择，并在联合释放期间保存待完成动作。策略绑定原 XDG config/data 根；升级保留这些文件。

| 入口或观测 | 行为 |
| --- | --- |
| 首次 `enable-jwm-session` | 已有适用的用户目录默认或排除项时保留用户选择；没有这类覆盖、未关闭策略且依赖可用时才尝试自动关联。系统继承默认不等于用户明确覆盖。 |
| 已有同作用域显式事务 | 自动入口让步，不建立另一个覆盖它的周期。其他桌面作用域的显式事务可以与 JWM 会话事务共存。 |
| 重启或重新登录，自动关联仍完整 | 保留原始日志，不换基线，也不重复写配置。注释、格式和无关 MIME 修改不构成重新接管的理由。 |
| 用户另选管理器或删除目录覆盖 | 停止自动关联并保存关闭选择。也检查通用 MIME 文件中的后续选择，即使当前 JWM 专用项暂时遮住了它；只释放仍由自动事务拥有的目录项，让新的选择生效。 |
| GIO 暂时无法查询 | 保留日志及策略，不重写默认值，不把查询失败冒充已确认的用户选择。 |
| `disable` 或设置窗口“撤销并关闭自动关联” | 先保存持久关闭和联合释放动作，再释放两套事务。没有活动日志也可主动关闭。重启、登录和升级不清除此选择。 |
| `recover` | 用原日志撤回中断的启用或继续未完成的联合释放；不发起新的启用。即使中断发生在两个日志的处理之间，关闭意图仍保留。 |
| 用户主动 `enable` | 按当前默认值预检后显式启用。成功后才清除关闭策略；已有修改过的事务先撤销，保留原先的幂等与备份规则。 |
| `uninstall` | 清理本账号范围内 JWM 关联和激活记录，保留持久关闭，防止后续安装重新接管。 |

[75430d5b](https://github.com/beamiter/jwm/commit/75430d5bc56a249d45a526199aea8c7f70ea6eaa) 曾把外部修改当作新一轮自动启用的备份，并在每次启动重新把 JWM 放到首位；其 `disable` 也没有留下关闭记录。新策略不再把外部改动视为重新启用授权。旧 v1 日志继续作为恢复依据，不能删除日志来“修复”关闭状态。旧版关闭操作未留下记录、或状态文件被用户删除时，helper 无法推断已经丢失的历史意图；首次运行仍按当前可见的用户偏好决定是否符合自动关联条件。

自动让步仅处理自动事务拥有的 JWM 目录项。只有显式事务时，用户主动设置的桌面专用覆盖保持其作用域，后写入的通用 MIME 默认仍可能被它遮住；应先通过设置窗口的撤销入口或 `disable` 释放显式设置，再依赖较低优先级的选择。会话启动探测不会据此暗中撤销显式事务及其 FileManager1 服务。

### 候选列表变化与恢复期间的外部选择

自动目录项仍以 JWM 为首选时，即使用户修改了备用候选，后来通过 `gio mime` 或 `xdg-mime` 写入的通用选择也应能生效。例如当前作用域列表为 `JWM;A;`，随后通用默认改为 `B;`，自动让步应移除这一个作用域目录键。只删除 JWM 而留下 `A;`，或因为候选列表不再等于原快照而完全保留该键，都会继续遮住 B。其他 MIME 项、注释、文件模式和显式事务的 FileManager1 服务仍按原归属保留。

自动让步的 `target=session` 与 `drop_session_override` 意图已存入持久策略，首次执行与中断恢复均使用同一判断。恢复期间若作用域首选已明确变为其他管理器，例如 `C;JWM;`，自动让步保留整条用户选择及格式；显式 `disable` / `uninstall` 仍按既定三方合并规则清理本事务贡献。最后一个作用域文件写入后、删除恢复日志前再检查一次：若刚恢复的旧候选遮住了期间到达的新通用选择，就先持久化修正计划、释放该键，再完成事务。该检查有界，仍不对未参与同一锁协议的外部编辑器承诺线性一致性。

## 启用与恢复的交互

源码安装和发行包均提供 `jwm-files`、`org.jwm.Files.desktop` 和独立的 `jwm-files-default`。Shell 的 Files 按钮优先启动已安装的 Files，较旧安装仍可使用系统目录处理器。Files 窗口菜单中的“默认文件管理器…”先执行 `status --json`，展示 GIO 选择的 desktop ID、作用域和两套事务的合并状态。自动事务单独存在时也提供撤销入口。

| helper 的结果 | 设置窗口的决策 |
| --- | --- |
| `disabled` | GIO 结果已知时可主动启用。已保存关闭策略时提供重新启用；没有关闭策略且 JWM 是外部设置时，显示由桌面管理，保留原有归属。 |
| `enabled` | 提供“撤销并关闭自动关联”，自动、显式或两套事务共存时使用同一入口。重复启用使用原记录。 |
| `user-modified` | 展示观测到的选择，允许释放 JWM 的变更并持久关闭自动关联。用户要重新选择 JWM 时，先释放，再发起新的启用。 |
| `interrupted` | 提示待处理操作，通过 `recover` 撤销未提交的启用或完成中断的释放。 |
| `unverified` | 托管的键仍匹配，但 GIO 无法确认有效处理器。允许释放，保留查询错误详情。 |
| `error`、`query_error` 或缺少 helper | 明示查询失败或缺失的依赖，保留恢复线索。缺少 GIO 时仍可通过独立 helper 清理。查询失败和没有默认程序应有不同提示。 |

[Rust 设置窗口](../crates/jwm_files/src/default_handler_ui.rs) 从固定操作集合构造进程参数，以 `--json` 为机器接口。启用时传入 `--expect-default` 及用户刚看到的 ID（空串表示没有默认）。helper 在锁内、写事务记录前重查。已变化时提示刷新并重新确认。撤销和恢复传入 `--expect-transaction`，其摘要同时覆盖显式日志、自动日志和持久策略。任一日志或策略改变后，旧摘要都会失效。若其他进程释放并重新启用，即使前后配置相同，新周期的随机标识也使摘要改变。旧版 v1 日志仍可读取、撤销和恢复，但旧窗口的单日志摘要不能授权新的联合释放。`managed_by` 区分 `session`、`explicit`、`both` 或无事务；`session_policy` 单独表示 `automatic` 或 `disabled`，不能用当前 GIO 处理器代替关闭状态。GTK 主循环异步等待，进程退出后依据返回状态更新界面。用户关闭窗口后应允许已开始的事务完成。文件系统锁覆盖从其他窗口或 CLI 发起的并发操作。命令行使用与安装步骤见[操作指南](file-workspace.md#opt-in-default-file-manager)。

## 文件范围与事务

目录 MIME 默认具有桌面作用域，FileManager1 激活文件具有本账号作用域。启用会在 `$XDG_DATA_HOME/dbus-1/services/org.freedesktop.FileManager1.service` 写入包含绝对可执行路径的启动记录。会话总线有新的 FileManager1 请求且名称空闲时，可按需启动 Files。用户此前存在的同名激活文件以字节和模式保存于同一事务，已有运行中 owner 保持原有名称。helper 写入和释放服务文件后，会在当前总线可用时请求重新加载激活配置。`status` 核查托管文件和 GIO 默认解析，总线 owner 与窗口焦点需要另行观测。

以 `XDG_CURRENT_DESKTOP=JWM:GNOME` 为例，显式默认写入 `$XDG_CONFIG_HOME/jwm-mimeapps.list`。取第一个非空桌面名，按 ASCII 转为小写。桌面名为空时使用通用文件。`$XDG_CONFIG_HOME/mimeapps.list` 的 `[Added Associations]` 负责为目录添加 JWM，必要时只移除同一 MIME 在 `[Removed Associations]` 中的 JWM ID。桌面专用文件只写 `[Default Applications]`。旧候选保留相对顺序。其他桌面可能通过通用关联推断出 JWM，尤其是没有显式目录默认值时。系统配置、发行版默认和其他账号的配置均在本事务范围之外。[XDG 文件优先级与关联](https://specifications.freedesktop.org/mime-apps/latest-single/)

1. **预检。** 解析绝对 XDG 根目录及可用 launcher，确认 GIO 与 `jwm-files` 可用，读取 MIME 文件及用户激活文件。歧义重复键、损坏记录和不安全的文件类型应报告错误。只读状态查询不会建立目录或写日志。
2. **准备。** 在 `$XDG_STATE_HOME/jwm-files/default-handler-v1/` 取得进程间互斥锁，先持久化 `state.json` 的 `enable` 阶段。baseline 和 pending 记录路径、原文件是否存在、前后字节、校验和、模式和管理的键。激活文件使用独立的类型记录，并保存绝对可执行路径。私有目录权限限制备份可见性。
3. **应用并核实。** 对每个文件比较最新快照。写同目录临时文件、同步内容、原子替换并同步父目录。启动新的 GIO 查询确认首选 ID，成功才提交 `enabled`。GIO 选择失败走释放流程。断电后可能已有一部分文件生效，日志保留撤销依据。
4. **恢复或释放。** 关闭时先保存持久策略和待完成的联合动作，再重读当前文件，将“启用前”“JWM 写入后”“现在”三者对照生成释放计划，先持久化，再逐文件处理两套日志。未发生后续修改的文件精确恢复原字节或原来的缺失状态。原本没有用户默认时删除此次覆盖，让当前继承链生效。原处理器已卸载时，GIO 重新解析仍可用的候选。激活文件当前仍精确匹配 JWM 写入的字节和模式时，恢复其原始快照或原来的缺失状态。后改的其他服务配置保留。两个日志的释放均完成后才能清除待办动作，持久关闭选择仍保留。
5. **处理并发。** 另一个 JWM 进程未取得锁时提示稍后再试。桌面设置工具可能不参与同一锁协议，写前再次比较可发现许多冲突。比较与 rename 之间仍有窗口。v1 提供单文件原子替换、应用侧互斥和跨文件崩溃恢复，无法保证所有外部写入器间的线性一致性。冲突时保留状态供检查或恢复。

例如原候选为 `A;B;`，启用后为 `JWM;A;B;`。用户在桌面设置中改成 `C;JWM;B;`，恢复结果应为 `C;B;`。用户删除了覆盖文件时应尊重删除。启用前已有的 JWM 候选按其原始归属处理。相同的值无法区分写入者，自动合并只能依据可观察的值做决定。重新安装其他程序或切换会话后，GIO 返回值可能改变，应同时记录当前桌面与日志所管理的 scope。整类调用 `reset_type_associations` 会连用户对同一类型做的其他修改一起撤销。[GLib 对 reset 的定义](https://docs.gtk.org/gio/type_func.AppInfo.reset_type_associations.html)

JWM 自动会话服务不依赖上述用户激活文件；它使用当前会话总线排队，并在对应 JWM 进程结束后释放服务驻留。显式配置的释放通知与此生命周期分别处理，均不要求关闭已有浏览窗口。

释放配置后，helper 在当前会话通过私有名称 `org.jwm.Files.DefaultService` 调用 `org.jwm.Files.Service.Release`。被激活的 Files 进程据此释放 FileManager1 名称与服务驻留，已有浏览窗继续使用。该通知在 `gdbus` 和会话总线可用时执行。原先只有 MIME 记录的 v1 journal 仍可撤销和恢复，重新启用新周期时才增加激活记录。

## 卸载与分发

用户级卸载先以该账号运行 `jwm-files-default uninstall`，成功后再移除自己安装的 entry、二进制和 helper。普通 `disable` 尊重启用前已有的 JWM 关联。`uninstall` 针对即将消失的 desktop ID，再扫描用户配置目录和数据目录的 `applications` 下的通用及桌面专用 MIME 文件，清理目录条目中的该 ID，保留其他候选、其他 MIME 类型、系统配置和其他账号。恢复中还会检查新增文件及重新插入的引用。`uninstall` 同时清理精确匹配 JWM 生成格式的孤立激活文件。

源码安装和发行包负责三个系统文件的交付与版本切换。源码安装的媒体默认设置不包含 `inode/directory`，发行安装器不执行用户目录关联；后续会话启动仍须遵守持久策略。系统卸载前，由启用过 Files 的账号逐一运行自己的清理入口。系统安装器的文件事务与各账号的偏好事务分别由其拥有者处理。保留独立 helper 的副本，可让主程序已删除的账号完成恢复。若日志也已删除，只能清理残留 ID，原先的显式首选和列表顺序可能无法还原。升级保留两套 v1 journal 和关闭策略；卸载清理也保留关闭选择。损坏或权限不合适的状态先报告并保留，避免把猜测写成原配置。[现有卸载与恢复用法](file-workspace.md#interrupted-changes-and-uninstall)

## Rust 接入与后续迁移

本次采用 **GTK/Rust 前端和现有唯一事务写入器**。命令行和 GUI 使用同一组状态文件、同一锁、同一回滚算法，`--file-manager-service` 提供服务入口，用户激活记录另加 `--dbus-activated` 选择按需驻留模式。以下为后续将 helper 内部迁至 Rust 的落地顺序。

| 阶段 | 建议实现 | 合入条件 |
| --- | --- | --- |
| 1. 消除对 GIO 文本输出的依赖 | Rust CLI 在独立查询子进程中使用 `gio::AppInfo::default_for_type("inode/directory", false)` 和返回的 desktop ID。区分没有处理器、查询失败、子进程超时。保留现有操作及 `--json` 的外部契约，也保留用户激活文件的生成和释放语义。 | 同一私有配置中旧 CLI 与新 probe 的有效 ID 一致，覆盖本地路径、不含 URI 参数的合法 entry、缺失 entry 和不同桌面组合。 |
| 2. 移植规划及三方合并 | 在 GTK 以外实现 `plan_enable` 和 `plan_release`。保留字节级配置解析、注释、缺失键、换行、候选顺序和文件模式。为 v1 JSON 加载器限定文件根、大小及路径，兼容 MIME 记录与 FileManager1 激活记录，重算摘要，核实 baseline 与启用计划及 pending 的关系。在内存运行两套规划器并对比。 | 同一组 fixtures 经旧、新实现生成语义相同的计划。两端能读取彼此 v1 快照并撤销，包含外部重排候选和只改无关字段。 |
| 3. 切换事务执行器 | 复用相同的锁路径与锁协议、阶段、模式、落盘和恢复顺序。扩大数据格式前保留 v1 读取与恢复。安装目录下同一时刻只有一个可写实现。 | 每个持久化边界注入退出，再由另一个版本的 helper 恢复。覆盖部分写入、已提交、校验不符、切换桌面、非合作写入和空间不足。原生 X11 和 Wayland 各跑一次生产入口的真实 GIO 请求。 |

新 probe 与配置写入隔离，避免 GIO 在长期运行的 UI 进程中持有旧缓存。查询与实际分派分别采集证据。保留 Python 写入器直到替代实现通过兼容性门槛，升级中的用户无需重复启用。[GIO 查询接口](https://docs.gtk.org/gio/type_func.AppInfo.get_default_for_type.html)

## 验收矩阵

| 环境及证据等级 | 操作、记录和通过条件 |
| --- | --- |
| 本次会话策略改动，本地 2026-11-30 | release 构建中的 3 项 Rust 设置决策测试通过；增强的原生 GTK 对话框测试单独运行，1 项通过。后者使用私有 HOME/XDG、带认证的 TCP Xvfb 和刻意不可用的私有总线地址，验证自动事务单独存在时的 GUI 关闭、新 helper 进程不重启用、重新打开窗口、旧默认预条件拒绝、显式重新启用及再次关闭。最终 GIO 为原处理器、策略为关闭、通用文件字节恢复、JWM 覆盖文件不存在。该环境未验证真实 D-Bus 激活、物理重启或当前登录桌面的重新登录；正常 CI 可通过 `test-default-handler.py --gtk-dialog` 运行同一原生测试。helper 的逐项回归记录见[本次验证结果](validation/jwm-files-session-defaults-2026-11-30.json)。 |
| 会话策略回归，私有 XDG + GIO | 自动关联后关闭、无日志预先关闭、外部 `gio mime` / `xdg-mime` 改选、删除目录键或文件后，以新 helper 进程重入并更换登录运行时目录，均应保留选择；升级替换 helper 和安装媒体默认后仍保持关闭。自动与显式事务按两种顺序共存，覆盖同桌面、跨桌面、旧 v1 日志、联合释放各检查点中断、外部同时改选、策略损坏及旧审阅摘要拒绝。无关 MIME、格式、服务文件和原模式按各自归属检查。该行规定本次回归范围；通过结果须以对应提交的实际测试记录为准，不能沿用旧 CI 结论。 |
| 私有 XDG + GIO，仓库自动化 | 从原处理器打开含空格、百分号、中文和前导连字符的目录。启用、重复启用、恢复，核对接收进程和逐字节路径。对后改的默认、候选重排、已有 Removed、外部删除、无原始覆盖和重复键核对精确结果。在日志、各 MIME 文件及激活文件写入后的检查点中断再恢复，保留无关配置项和文件模式。另测已有激活文件恢复、后改服务保留、符号链接拒绝及无日志的 JWM 激活文件清理。 |
| 私有 X11 / D-Bus，已有 #427 日志 | `gio open` 后核对窗口标题、PID 和可执行文件，再核对恢复后的原处理器回执。独立 portal 用普通、隐藏文件的真实 FD。预订阅定向回复，要求状态码 0、目标父窗口、精确所选文件及未触发 fallback。[portal 脚本](../crates/jwm_files/tests/portal-smoke.sh) 还用复制粘贴确认实际选择。 |
| 本地私有 JWM/X11 会话，2026-11-30 通过 | 使用已安装的 JWM 0.2.0 xcb 后端、Xvfb、工作区 Files 二进制及全新 HOME/XDG/D-Bus，`XDG_CURRENT_DESKTOP=JWM:GNOME`。GIO 打开含空格、百分号和中文的精确目录，核对原生窗口标题、PID、可执行文件及 JWM 托管记录。`ShowItems` 按需启动另一 Files 进程，复制完整路径核对选中项。释放后核对名称已释放、既有窗口仍在、原通用 MIME 字节恢复、原处理器收到精确目录。该结果覆盖隔离会话中的指定入口，已登录桌面、物理显示、实际浏览器和沙盒流程继续按下列矩阵验收。 |
| 本地私有 GNOME Shell 42.9 / Mutter 原生 Wayland，2026-11-30 指定入口通过 | 使用 headless 虚拟输出、全新 HOME/XDG 及私有会话总线。启用 helper 后，GIO 打开含空格、百分号和中文的目录。FileManager1 按需启动工作区二进制，`ShowItems` 对指定隐藏文件完成可见行确认，核对 owner PID、可执行文件、目标窗口标题及 Wayland surface 记录。释放后名称空闲、激活文件清理、原 MIME 字节和原处理器分派恢复。全面 UI 脚本通过挂载及书签阶段，程序化复制缺少原生输入 serial 时剪贴板所有权被 compositor 清除，故全面 UI、原生键盘互通与物理桌面继续待测。 |
| GNOME + 支持的 Wayland/Xorg 会话，待测 | 记录 Nautilus 版本与 FileManager1 owner。分别测试 GIO 打开目录、桌面“打开位置”、浏览器下载项“在文件夹中显示”。打开设置后取消时比较配置。启用和恢复后再登录复查。分别记录 MIME 解析、用户激活文件和实际 FileManager1 owner。 |
| Plasma + 支持的 Wayland/X11 会话，待测 | 记录 Plasma、Dolphin 与 KIO 版本。对照系统设置 File Manager 组件、从 KDE 应用打开目录、`xdg-open`、`gio open` 和浏览器 reveal。在系统设置改为另一应用后从 JWM 恢复，后选项应保留。[KDE 默认组件](https://docs.kde.org/stable_kf6/en/plasma-workspace/kcontrol/componentchooser/index.html) |
| Xfce 会话及 JWM 独立会话，待测 | Xfce 分别记录 Utilities 中的 File Manager、MIME 编辑页、原生快捷键与 `gio open` 的行为。已登录 JWM 会话测有、无 portal / FileManager1 owner，另测组合式及空的 `XDG_CURRENT_DESKTOP`。观察不同入口实际选择的程序。[Xfce Preferred Applications](https://docs.xfce.org/xfce/xfce4-settings/preferred-apps) |
| 沙盒客户端与真实桌面组合，待测 | 通过实际 Flatpak 浏览器或测试客户端传递 FD。用文件、隐藏文件和子目录分别验证 OpenDirectory 打开父目录，另用 OpenFile 打开目录本身。记下 portal 与后端版本、owner、响应、选择和焦点。无 owner 时记录是否回退及实际接收应用。 |
| 升级、卸载，待测真实分发 | 两个账号与两个桌面共享系统安装，只有一个账号启用。分别演练先清理、先删二进制、缺失或损坏 journal、卸载中断后恢复。核验本账号可恢复的条目及另一账号的原配置。 |

每份桌面记录附 commit、发行版、桌面与显示协议、XDG 环境、GIO/portal 及后端版本，启用前后和恢复后实际的 desktop ID、FileManager1 owner、收到请求的进程、可见目录及选中项。观测齐备时将相应的“桌面 × 入口”标为已验证。只得到程序退出码时记录为调用已返回。
