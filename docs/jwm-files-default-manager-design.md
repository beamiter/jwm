# JWM Files 可选默认文件管理器设计

用户可以主动把当前账号、当前桌面下经 MIME 分派的本地目录交给 JWM Files。恢复时，应当按**当前**配置计算默认处理器。例如启用前使用发行版提供的 Dolphin，期间发行版改为另一个处理器，且用户未设置覆盖项，恢复时应删除 JWM 写入的覆盖项，让新的发行版选择生效。设置界面和命令行共享一份事务记录。显式启用还为本账号配置 FileManager1 按需激活，供外部应用请求打开目录、显示项目或属性。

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
| 一个应用请求“打开文件夹”“在文件夹中显示”或“属性” | 会话总线的 `org.freedesktop.FileManager1`，对象 `/org/freedesktop/FileManager1` | [服务](../crates/jwm_files/src/file_manager_bus.rs) 在用户启用默认后，由用户级 D-Bus 激活文件按需以 `--file-manager-service --dbus-activated` 启动。该模式等到请求提供目标才打开窗口。手动 `--file-manager-service` 入口也可用于测试。两种模式均以 `DO_NOT_QUEUE` 请求名称，已有 owner 保持所有权。`ShowFolders` 展示目录内容，受每进程 8 个浏览窗上限约束。`ShowItems` 在父目录选中一个非根的本地项，可为普通文件、隐藏文件或文件夹，最多等 6 秒。`ShowItemProperties` 对一个本地项展示属性，最多 4 个属性窗。 |
| 沙盒应用的“显示所在位置” | `org.freedesktop.portal.OpenURI.OpenDirectory`（v3）接收本地文件或目录的 Unix FD，返回异步请求句柄 | 目标是 FD 所指对象的**父目录**，该对象可被选中。参考实现优先调用 `ShowItems`，服务不存在时可退回打开父目录。沙盒应用若需要打开目录本身，以目录 FD 调用 `OpenFile`（v2）。客户端先订阅 `Request::Response`，再调用方法。 |

`MimeType` 声明桌面入口能处理本地目录，默认项指定优先顺序。JWM 会话启动后自动把 Files 写入 `jwm-mimeapps.list` 的目录默认项首位，用 GIO 验证结果并记录独立的恢复事务。显式启用仍可配置用户级 FileManager1 按需激活。两种机制可并行生效，例如 `gio open ~/Downloads` 打开 JWM，而持有总线名称的 Nautilus 处理浏览器的“在文件夹中显示”。portal 的 bus name、后端选择及 FileChooser 由桌面管理。JWM 服务校验 StartupId 长度和控制字符，再对请求新建的窗口调用 `set_startup_id` 并展示。前台激活、焦点与 Wayland token 传播仍应在桌面会话实测。[MIME Apps 1.0.1](https://specifications.freedesktop.org/mime-apps/latest-single/) · [GIO AppInfo](https://docs.gtk.org/gio/iface.AppInfo.html) · [FileManager1](https://wiki.freedesktop.org/Specifications/file-manager-interface/) · [OpenDirectory 与 OpenFile](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.OpenURI.html) · [portal 异步请求](https://flatpak.github.io/xdg-desktop-portal/docs/requests.html)

## 启用与恢复的交互

源码安装和发行包均提供 `jwm-files`、`org.jwm.Files.desktop` 和独立的 `jwm-files-default`。Shell 的 Files 按钮优先启动已安装的 Files，较旧安装仍可使用系统目录处理器。Files 窗口菜单中的“默认文件管理器…”先执行 `status --json`，展示 GIO 选择的 desktop ID、作用域和显式事务状态。用户可在此启用或恢复显式设置。

| helper 的结果 | 设置窗口的决策 |
| --- | --- |
| `disabled` | 只在 GIO 结果已知且当前选择尚非 JWM 时提供启用按钮。若为外部设置的 JWM 选择，显示由桌面管理，保留原有归属。 |
| `enabled` | 提供恢复。重复启用使用原记录。 |
| `user-modified` | 展示观测到的选择，允许释放 JWM 的变更。用户要重新选择 JWM 时，先释放，再发起新的启用。 |
| `interrupted` | 提示待处理操作，通过 `recover` 撤销未提交的启用或完成中断的释放。 |
| `unverified` | 托管的键仍匹配，但 GIO 无法确认有效处理器。允许释放，保留查询错误详情。 |
| `error`、`query_error` 或缺少 helper | 明示查询失败或缺失的依赖，保留恢复线索。缺少 GIO 时仍可通过独立 helper 清理。查询失败和没有默认程序应有不同提示。 |

[Rust 设置窗口](../crates/jwm_files/src/default_handler_ui.rs) 从固定操作集合构造进程参数，以 `--json` 为机器接口。启用时传入 `--expect-default` 及用户刚看到的 ID（空串表示没有默认）。helper 在锁内、写事务记录前重查。已变化时提示刷新并重新确认。撤销和恢复传入状态报告中的事务摘要 `--expect-transaction`。若在设置窗口停留期间其他进程已释放并重新启用，新周期的随机标识使前后配置完全相同时摘要也会变化，旧窗口无法撤回新的事务。旧版产生的 v1 日志仍可读取、撤销和恢复。GTK 主循环异步等待，进程退出后依据返回状态更新界面。用户关闭窗口后应允许已开始的事务完成。文件系统锁覆盖从其他窗口或 CLI 发起的并发操作。命令行使用与安装步骤见[操作指南](file-workspace.md#opt-in-default-file-manager)。

## 文件范围与事务

目录 MIME 默认具有桌面作用域，FileManager1 激活文件具有本账号作用域。启用会在 `$XDG_DATA_HOME/dbus-1/services/org.freedesktop.FileManager1.service` 写入包含绝对可执行路径的启动记录。会话总线有新的 FileManager1 请求且名称空闲时，可按需启动 Files。用户此前存在的同名激活文件以字节和模式保存于同一事务，已有运行中 owner 保持原有名称。helper 写入和释放服务文件后，会在当前总线可用时请求重新加载激活配置。`status` 核查托管文件和 GIO 默认解析，总线 owner 与窗口焦点需要另行观测。

以 `XDG_CURRENT_DESKTOP=JWM:GNOME` 为例，显式默认写入 `$XDG_CONFIG_HOME/jwm-mimeapps.list`。取第一个非空桌面名，按 ASCII 转为小写。桌面名为空时使用通用文件。`$XDG_CONFIG_HOME/mimeapps.list` 的 `[Added Associations]` 负责为目录添加 JWM，必要时只移除同一 MIME 在 `[Removed Associations]` 中的 JWM ID。桌面专用文件只写 `[Default Applications]`。旧候选保留相对顺序。其他桌面可能通过通用关联推断出 JWM，尤其是没有显式目录默认值时。系统配置、发行版默认和其他账号的配置均在本事务范围之外。[XDG 文件优先级与关联](https://specifications.freedesktop.org/mime-apps/latest-single/)

1. **预检。** 解析绝对 XDG 根目录及可用 launcher，确认 GIO 与 `jwm-files` 可用，读取 MIME 文件及用户激活文件。歧义重复键、损坏记录和不安全的文件类型应报告错误。只读状态查询不会建立目录或写日志。
2. **准备。** 在 `$XDG_STATE_HOME/jwm-files/default-handler-v1/` 取得进程间互斥锁，先持久化 `state.json` 的 `enable` 阶段。baseline 和 pending 记录路径、原文件是否存在、前后字节、校验和、模式和管理的键。激活文件使用独立的类型记录，并保存绝对可执行路径。私有目录权限限制备份可见性。
3. **应用并核实。** 对每个文件比较最新快照。写同目录临时文件、同步内容、原子替换并同步父目录。启动新的 GIO 查询确认首选 ID，成功才提交 `enabled`。GIO 选择失败走释放流程。断电后可能已有一部分文件生效，日志保留撤销依据。
4. **恢复或释放。** 重读当前文件，将“启用前”“JWM 写入后”“现在”三者对照生成释放计划，先持久化，再逐文件处理。未发生后续修改的文件精确恢复原字节或原来的缺失状态。原本没有用户默认时删除此次覆盖，让当前继承链生效。原处理器已卸载时，GIO 重新解析仍可用的候选。激活文件当前仍精确匹配 JWM 写入的字节和模式时，恢复其原始快照或原来的缺失状态。后改的其他服务配置保留。
5. **处理并发。** 另一个 JWM 进程未取得锁时提示稍后再试。桌面设置工具可能不参与同一锁协议，写前再次比较可发现许多冲突。比较与 rename 之间仍有窗口。v1 提供单文件原子替换、应用侧互斥和跨文件崩溃恢复，无法保证所有外部写入器间的线性一致性。冲突时保留状态供检查或恢复。

例如原候选为 `A;B;`，启用后为 `JWM;A;B;`。用户在桌面设置中改成 `C;JWM;B;`，恢复结果应为 `C;B;`。用户删除了覆盖文件时应尊重删除。启用前已有的 JWM 候选按其原始归属处理。相同的值无法区分写入者，自动合并只能依据可观察的值做决定。重新安装其他程序或切换会话后，GIO 返回值可能改变，应同时记录当前桌面与日志所管理的 scope。整类调用 `reset_type_associations` 会连用户对同一类型做的其他修改一起撤销。[GLib 对 reset 的定义](https://docs.gtk.org/gio/type_func.AppInfo.reset_type_associations.html)

释放配置后，helper 在当前会话通过私有名称 `org.jwm.Files.DefaultService` 调用 `org.jwm.Files.Service.Release`。被激活的 Files 进程据此释放 FileManager1 名称与服务驻留，已有浏览窗继续使用。该通知在 `gdbus` 和会话总线可用时执行。原先只有 MIME 记录的 v1 journal 仍可撤销和恢复，重新启用新周期时才增加激活记录。

## 卸载与分发

用户级卸载先以该账号运行 `jwm-files-default uninstall`，成功后再移除自己安装的 entry、二进制和 helper。普通 `disable` 尊重启用前已有的 JWM 关联。`uninstall` 针对即将消失的 desktop ID，再扫描用户配置目录和数据目录的 `applications` 下的通用及桌面专用 MIME 文件，清理目录条目中的该 ID，保留其他候选、其他 MIME 类型、系统配置和其他账号。恢复中还会检查新增文件及重新插入的引用。`uninstall` 同时清理精确匹配 JWM 生成格式的孤立激活文件。

源码安装和发行包负责三个系统文件的交付与版本切换。系统卸载前，由启用过 Files 的账号逐一运行自己的清理入口。系统安装器的文件事务与各账号的偏好事务分别由其拥有者处理。保留独立 helper 的副本，可让主程序已删除的账号完成恢复。若日志也已删除，只能清理残留 ID，原先的显式首选和列表顺序可能无法还原。升级保留 v1 journal。损坏或权限不合适的状态先报告并保留，避免把猜测写成原配置。[现有卸载与恢复用法](file-workspace.md#interrupted-changes-and-uninstall)

## Rust 接入与后续迁移

本次采用 **GTK/Rust 前端和现有唯一事务写入器**。命令行和 GUI 使用同一状态文件、同一锁、同一回滚算法，`--file-manager-service` 提供服务入口，用户激活记录另加 `--dbus-activated` 选择按需驻留模式。以下为后续将 helper 内部迁至 Rust 的落地顺序。

| 阶段 | 建议实现 | 合入条件 |
| --- | --- | --- |
| 1. 消除对 GIO 文本输出的依赖 | Rust CLI 在独立查询子进程中使用 `gio::AppInfo::default_for_type("inode/directory", false)` 和返回的 desktop ID。区分没有处理器、查询失败、子进程超时。保留五个操作及 `--json` 的外部契约，也保留用户激活文件的生成和释放语义。 | 同一私有配置中旧 CLI 与新 probe 的有效 ID 一致，覆盖本地路径、不含 URI 参数的合法 entry、缺失 entry 和不同桌面组合。 |
| 2. 移植规划及三方合并 | 在 GTK 以外实现 `plan_enable` 和 `plan_release`。保留字节级配置解析、注释、缺失键、换行、候选顺序和文件模式。为 v1 JSON 加载器限定文件根、大小及路径，兼容 MIME 记录与 FileManager1 激活记录，重算摘要，核实 baseline 与启用计划及 pending 的关系。在内存运行两套规划器并对比。 | 同一组 fixtures 经旧、新实现生成语义相同的计划。两端能读取彼此 v1 快照并撤销，包含外部重排候选和只改无关字段。 |
| 3. 切换事务执行器 | 复用相同的锁路径与锁协议、阶段、模式、落盘和恢复顺序。扩大数据格式前保留 v1 读取与恢复。安装目录下同一时刻只有一个可写实现。 | 每个持久化边界注入退出，再由另一个版本的 helper 恢复。覆盖部分写入、已提交、校验不符、切换桌面、非合作写入和空间不足。原生 X11 和 Wayland 各跑一次生产入口的真实 GIO 请求。 |

新 probe 与配置写入隔离，避免 GIO 在长期运行的 UI 进程中持有旧缓存。查询与实际分派分别采集证据。保留 Python 写入器直到替代实现通过兼容性门槛，升级中的用户无需重复启用。[GIO 查询接口](https://docs.gtk.org/gio/type_func.AppInfo.get_default_for_type.html)

## 验收矩阵

| 环境及证据等级 | 操作、记录和通过条件 |
| --- | --- |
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
