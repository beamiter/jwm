# 五终端共享会话

在 Frost 打开的 shell、编辑器或 agent 可以在 Ember 里继续操作。Anvil、Forge、Ember、Frost、Aether 中的任意一端都能发起共享，其余四端可以同时加入。五个窗口共用源窗格中的进程、工作目录和前台任务。各自的窗口尺寸、历史回看位置和提案草稿保持独立。

## 从任意标签共享和接入

1. 在 Anvil、Forge、Ember、Frost 或 Aether 中右键源标签，选择 **Share to Pool / Manage…**，核对应用、窗格号和预览。分屏时只共享该标签选中的一个窗格。可以关闭管理页，请保持源标签运行。
2. 选择共享范围。仅本机选 **1 只读**、**2 提案** 或 **3 编辑**，编辑需输入 `edit` 确认，再回车接受默认名称。已配对时，选 **v 公网只读**、**t 公网提案** 或 **w 公网可控**，核对设备名称后点确认或输入 `y` 再回车。有效期默认两小时。公网可控允许对方用源账户执行命令。
3. 在任意一端右键普通标签，选 **Probe Session Pool…**。核对来源、应用、短 ID 和权限后点选一行。交互窗口至少 38 列、10 行时，本机结果先显示，配对端主动发布的会话稍后追加。发现阶段不会加入会话或读取终端画面。
4. 同时操作多个会话时，点 **m 多选会话**，勾选各行，点 **o 打开已选**。也可输入本页编号如 `1,3` 后回车。首个镜像在选择页打开，其他镜像各开一个同款终端窗口，每次最多八个。按键只发给当前聚焦的镜像。**Ctrl+Q** 单独退出。在普通标签用命令启动时，若终端本身占用 Ctrl+Q，可按 **Ctrl+]** 离开镜像。

**查找会话**　按 **/** 或 **Ctrl+F** 输入关键词，用空格组合多个条件。例如 `app:frost role:edit is:free` 可筛出有空位的 Frost 编辑会话。还可以用 `from:office`、`id:012345`、`is:local`、`is:remote`、`is:paused` 或 `is:full`。Enter 应用，Esc 取消，Ctrl+U 清空后回车可恢复全部会话。可接入的会话也可能已暂停输入。

**跨页核对**　多选时用 **a** 选本页可接入项，**n** 和 **b** 翻页。切换筛选保留勾选，**s** 核对全部已选。有选择项不在当前页时，第一次按 **o** 先进入核对页，再次按 **o** 才会打开。**r** 重新发现，保留筛选并清空选择。配对端没有发布时可能和离线显示相同。本机列表仍可用。

本机的 `2/32` 表示该会话共有两个参与连接。配对端的 `2/4` 只统计该发布的公网镜像，也占用源会话的总名额。两端升级后，一条发布最多支持四个并发镜像。可用名额以接入时为准。与旧版共享池混用时，旧端只能使用首个入口，可能不显示人数。单独签发的邀请仍限一条并发连接。

再次右键源标签打开管理页，**w** 可把已有本机会话按原权限发布给配对设备，**x** 只撤回公网发布并断开对应的公网镜像。本机共享继续。重新发布会生成新入口。**3** 并输入 `stop` 结束该会话，保留原进程。管理页自动更新成员、提案数、专注输入者和剩余时间。

### 配对两台设备

两台机器各自保留可工作的 JWM 中继配置 `relay.toml` 和 `relay.key`，启用支持共享池的本机五终端服务。两端都在 `~/.config/jwm/remote/` 中放置仅自己可读写的 `session-pool.json` 和 `session-pool.key`。以两台机器 studio 和 office 为例，前者的 JSON 是 `{"local":"studio","peer":"office"}`，后者交换两个名字。使用不同的中继设备名，最长 36 字节。使用 `jwm-remote keygen --output ~/.config/jwm/remote/session-pool.key` 在其中一台生成配对密钥，经可信的私密通道将同一文件交给另一台，文件权限设为 600。请勿使用桌面控制或中继访问密钥。设备名称仅用于路由与显示，持有配对密钥及中继访问权的人可以按发布权限接入。

每台机器可配对一个对端。仅在发布期间及最后一次撤回后的短暂清理期内提供目录，无需开放新监听端口。未配对时可使用本机共享池或单次邀请。取消配对前先撤回已有发布，再移除两端的共享池配置和配对密钥。

```bash
jterm-phone session probe              # 发现本机和配对端
jterm-phone session probe --local      # 仅查看本机
jterm-phone session pool               # 交互选择
jterm-phone session pool --open 01234567,89abcdef --name Frost
jterm-phone session publish 01234567 --role propose  # 只允许浏览和提案
jterm-phone session withdraw 01234567
```

### 从源端打开其余四个终端

在管理页点 **5 补齐**，其余四端中缺少的镜像会在本机打开。只想开 Ember 时，点 **Ember** 或输入 `ember` 再按回车。也可以用 ↑↓ 选择、Enter 确认。输入 `5` 或 `all` 会跳过已有同名成员的终端。指定应用名、输入 `ember,forge` 或选择 **6–9** 会另开窗口。显示名由参与者自报，远端同名成员也会计入，不能用来验证身份。专用镜像窗口不向手机服务登记。需要手机控制的新标签请开在普通窗口中。

**看顶栏再输入。** 显示「直接输入」时，键入的文字和支持的按键立即发到源终端，Enter 会提交，Ctrl+C 会传到源进程。显示「只读」或「本地只看」时，输入不会传到源终端。编辑授权允许用源终端账户执行命令。本机同一账户下的进程均可使用这份授权。窄窗口里的 `^G` 表示 Ctrl+G，其他按键同理。

| 操作 | 效果 |
| --- | --- |
| Ctrl+N | 回放本机近期收到的画面，←→ 逐帧，Ctrl+F 搜索本帧，Esc 返回实时画面 |
| Ctrl+B | 固定当前输出，进入本地全屏回看。↑↓ 逐行，PgUp/PgDn 翻页，←→ 平移，End 或 Esc 返回实时画面 |
| Ctrl+F | 搜索当前画面或回看的历史。Tab 切换英文大小写匹配。按 Ctrl+Y 把选中行引用到空提案草稿 |
| Ctrl+P | 查看全部提案。↑↓ 选择，Enter 打开详情，Ctrl+Y 复制到空草稿，Esc 返回 |
| Ctrl+O | 打开会话信息，查看在线成员、专注输入者和可用按键。↑↓ 或 PgUp/PgDn 滚动，Esc 或 Ctrl+O 返回 |
| 信息页按 Tab | 有编辑权限时开启或关闭「本地只看」。可继续提案和回看。若正在专注输入，先返回镜像按 Ctrl+T 释放 |
| Ctrl+T | 申请或释放专注输入。编辑者可临时保留镜像和 agent 的输入权 |
| Ctrl+G | 在镜像和提案界面之间切换。可先写草稿、听取其他 agent 的方案，再回到镜像。草稿不会随切换发出 |
| Ctrl+Q 或 Ctrl+] | 仅离开当前镜像。关闭镜像标签的效果相同 |
| 再次右键源标签，选 Share to Pool / Manage… | 选 **2** 发出中继邀请，或选 **3** 并输入 `stop` 断开全部镜像，保留原进程 |

「本地只看」适合在观摩另一个人的操作时防止误触。这个设置仅作用于当前连接，自动重连时保留，另开的镜像仍按共享权限工作。要限制协作者的权限，请在创建共享或邀请时选择只读或提案。

镜像跟随源终端的文字、颜色和光标。窗口较小时自动跟随光标，保留源终端的行列数。要停住滚动日志按 Ctrl+B。需要在提案板对照历史时按 Ctrl+G。可直接使用方向键、退格、Tab、Shift+Tab、Esc、Delete、Home、End、PgUp、PgDn，以及 Ctrl+A/C/D/E/K/L/R/U/W/Z。新版源窗格还支持 Shift+←、Ctrl+Shift+→ 等组合方向键，带修饰键的 Home、End、PgUp、PgDn、Insert、Delete，以及 F1–F12 和 Alt+字母（如 Alt+B）。可用哪些组合取决于镜像窗口的快捷键、终端按键编码和源程序。旧源窗格拒收组合键时不会改发普通按键。镜像不转发鼠标或任意终端控制序列。多行粘贴可在提案界面起草。遇到输入冲突或粘贴被拒时，按 Ctrl+G 核对现场，再按一次返回。

### 回放被覆盖的画面

全屏编辑器退出、进度条被覆盖或上一屏报错一闪而过时，在镜像或提案板按 **Ctrl+N**。默认定位到上一帧，顶栏时间以打开回放时为基准。←→ 逐帧，PgUp/PgDn 每次跳十帧，Home 到最早一帧。小窗口可用 ↑↓ 逐行移动，Tab 和 Shift+Tab 左右平移。**Ctrl+F** 只查当前帧，具有提案权限时可用 **Ctrl+Y** 引用到空草稿。

每个窗口只在内存中暂存自己收到的可见画面，包括备用屏。按最近两分钟、256 帧和约 8 MiB 的预算淘汰旧帧，无法还原接入前或刷新之间遗漏的内容。回放期间固定这段画面，继续接收实时状态，暂不追加帧。按 **Ctrl+U** 清到当前实时画面，断线或退出时清除本窗口的回放。按 **Esc**、**End** 或 **Ctrl+N** 回到实时画面。回放中的按键不会补发给源进程。

### 对照滚动日志

在镜像或提案板按 **Ctrl+B**，本窗口会停在当前输出。源任务和其他镜像继续运行，本窗口仍接收共享状态，画面变化时顶栏会显示「新输出」。在回看中按键不会发往终端。↑↓ 逐行移动，PgUp/PgDn 翻页，←→ 每次平移 8 列，Home 到已加载的最早一行。到顶后按 ↑ 或 PgUp 可继续读取更早的历史，最多保留 1024 行。源端历史可能已经过期或被裁剪。

按 **End**、**Esc** 或再次按 **Ctrl+B** 返回实时画面。退出前的输入不会补发。直接输入模式下，PgUp/PgDn 仍送到源端，需要本地翻页时先按 Ctrl+B。

### 搜索输出和引用

按 **Ctrl+F** 固定当前内容并输入关键词。搜索按物理行进行，不受颜色或光标分段影响。默认区分大小写，**Tab** 可切换为忽略英文字母大小写。↑ 或 Enter 找更早的结果，↓ 找更新的结果，Home 和 End 跳到已加载结果的最早和最新一条。Ctrl+U 清空搜索词，PgUp 加载更早的一页。搜索词最多 256 个 UTF-8 字节，最多查找 1024 行。同一行多次出现只算一行。

**Ctrl+Y** 可以把选中的整行原文放进空提案草稿，行首添加 `> `。引用会保留原始大小写，省略行末空白。已有草稿不会被覆盖。草稿可能包含屏幕宽度之外的内容，发布前请核对。引用不会自动发布或执行，只有另按 Enter 才会发布提案。只读成员不能引用到草稿。

按 **Esc** 或再次按 **Ctrl+F** 退出搜索。从全屏回看进入时会回到原来的位置。用户在搜索框输入的关键词只在本机使用。

### 浏览多人提案

按 **Ctrl+P** 打开提案列表。新提案排在前面，列表显示编号、作者、提出时的输入轮次和摘要。空间足够时，下方显示选中项的正文预览。↑↓ 选择，PgUp/PgDn 翻页，Home 到最新一条，End 到最早一条。列表更新时按提案编号保持选择。如果其他成员移除了当前提案，请先按方向键重新选择。

**Enter** 在提案板打开详情，**Ctrl+Y** 把选中的提案复制到空草稿。两种操作都不会发布、移除或执行提案。按 **Esc** 或再次按 **Ctrl+P** 直接返回。离开本地页面或从提案板切回镜像时，会丢弃同一批剩余按键，请在看清顶栏后再输入。

### 锁定接入或移除单个连接

在源标签管理页选 **g 成员管理**。核对每个连接的编号、显示名、权限和专注状态，再选 **l 锁定接入**。锁定期间，共享从本机和配对端的共享池隐藏。新连接和断线重连都会被拒绝，包括需要重新加入的单次命令。已有成员仍能按原权限操作，同一系统账户仍能管理共享。

锁定后可选中一条连接，核对编号，再输入 `remove` 确认。该连接失去访问权并释放其持有的专注，其他连接继续工作。编号只在本次共享中有效，显示名由成员自填且可重复。

在**成员页**选 **u** 并输入 `open` 允许再次加入。原有的有效邀请和发布会重新生效，被移除者也可以重新加入。要永久撤回一个入口，请先结束对应的邀请进程或撤回公网发布。要让所有镜像停止输入，请使用管理主页的暂停功能。

### 暂停输入或延长共享

在源标签再次打开 **Share to Pool / Manage…**。编辑会话可选 **p 暂停共享输入**。本机和中继镜像、命令行和 agent 都不能再向该共享窗格输入，已有专注立即释放。画面、成员和提案保留，提案操作按原权限继续。选 **u 恢复共享输入**，输入 `edit` 确认。已暂停的直接输入镜像看到「输入已恢复」后，请核对画面，单独按一次 **Ctrl+G** 继续。新接入的镜像使用当时生效的权限。

暂停只影响共享输入。源端键盘、已配对手机和已送到进程的命令不受影响。共享输入暂停期间仍会显示后续输出。需要停止分享画面时，选 **3 结束共享**。同一系统账户下的进程有本机管理权限。

选 **+ 延长共享时间**，输入要增加的整分钟数。剩余时间最多 24 小时。续时保留同一个会话 ID 和已有邀请，也不会解除暂停。过期或已停止的共享无法续时。管理操作只在本机执行，要求新版服务。旧版镜像可能只显示「只读」，恢复时也没有核对步骤，建议同时升级所有协作者的客户端。

### 命令行入口

升级前已经打开的窗口可以在另一个标签使用下面的命令。新菜单随新版应用进程启动生效。**请把镜像开在源窗格之外。**

```bash
jterm-phone session                 # 选择源标签并共享
jterm-phone session status          # 查看唯一共享的状态，不输出终端内容
jterm-phone session seal frost      # 拒绝新接入，保留已有成员
jterm-phone session status frost --json  # 核对 id 和 admission.connections
jterm-phone session remove FULL_SESSION_ID --member 7  # 需已锁定，用完整的 32 位会话 ID 和连接编号
jterm-phone session unseal frost    # 允许再次接入
jterm-phone session pause frost     # 暂停唯一 Frost 共享的镜像和 agent 输入
jterm-phone session extend frost --minutes 30   # 在原到期时间上增加 30 分钟
jterm-phone session resume frost    # 恢复编辑者的共享输入
jterm-phone session open            # 补齐唯一共享所缺的镜像
jterm-phone session open frost      # 只补齐 Frost 发起的共享
jterm-phone session open frost --to ember       # 从唯一的 Frost 共享打开 Ember 窗口
jterm-phone session open 01234567 --to all      # 强制另开四个窗口
jterm-phone session open frost --to anvil,forge # 只打开两个窗口
jterm-phone session mirror          # 自动发现本机共享
jterm-phone session mirror frost    # 只从 Frost 的共享中选择
jterm-phone session mirror 01234567 # 指定会话 ID 或唯一前缀
```

本机只有一个共享时，`open`、`status`、`seal`、`unseal`、`pause`、`resume`、`extend` 都可省略来源。请保留命令中的 `session`，单独的 `jterm-phone pause` 会暂停手机远控。同一应用有多个共享时，需指定会话 ID 或至少六位的唯一前缀，用 `jterm-phone session list` 查看。窗口只在当前图形桌面打开。手机、中继和 agent 协议不能代为启动这些窗口。

## 从当前标签打开其余四端

以 Frost 正在运行的 Codex 为例。保留这个标签，在同一 Linux 账户的图形桌面用另一个 shell 操作。以下命令使用 Bash 和 `jq`。`jterm-phone session` 等同于 `jwm-remote terminal session`。已有五终端手机服务时可以复用它。没有服务时，先在独立终端运行 `jterm-phone session serve --allow-input` 并保持运行。

### 1. 找到源窗格

先运行 `jterm-phone session list`。在 JWM 下也可以用下面两条命令对照窗口和窗格。第一条列出 Frost 窗口，第二条列出服务可见的 Frost 窗格。

```bash
jwm-tool msg get_windows --raw |
  jq '.data[] | select(.class | ascii_downcase | contains("frost")) | {id, pid, name, is_focused}'
jterm-phone session list --json |
  jq '.panes[] | select(.app == "frost") | {id, pid, number, label, writable}'
```

用窗口的 `pid` 找到对应进程，再核对窗格号 `number` 和标签 `label`。窗口焦点可能已经移到执行命令的 shell，同一进程也可能有多个标签。无法确定时，右键源标签，在 **Share to Pool / Manage…** 中核对预览，直接走上面的菜单流程。也可运行 `jterm-phone session manage PANE_ID` 预览，在选择权限时直接回车取消。共享前检查输出和可回看的历史是否适合分享。

### 2. 共享一次，打开四个镜像

将 `PANE_ID` 替换成第二条命令返回的**窗格 ID**。下面的 `edit` 允许同一账户下的协作者直接向源进程输入，可能执行命令。只看画面用 `view`，只需讨论方案用 `propose`。编辑要求窗格的 `writable` 为 `true`，服务也允许输入。

```bash
pane='PANE_ID'
sid=$(jterm-phone session share "$pane" --role edit --minutes 120 \
  --title 'Frost · Codex' --json | jq -er '.id') &&
  jterm-phone session open "$sid" --json
```

`share` 返回新的**会话 ID**，这里保存为 `sid`。默认有效期为两小时。关闭源窗格、服务停止或检测到 JWM 锁屏都会提前结束共享。

如果 `share` 提示 `terminal busy`，稍后重新运行 `jterm-phone session list`，核对源窗格仍未共享再重试。如果窗格下方已有 `↳` 行，取该行的会话 ID，设置 `sid='SESSION_ID'`，只运行最后一行 `open`。

### 3. 核对四端是否在线

`open` 默认使用 `--to missing`。`opened` 列出已启动的进程，`failed` 列出失败原因。如果有 `skipped`，表示跳过了已经在线的同名成员。`pending` 表示已启动但尚未确认加入，可稍后再查状态。

```bash
jterm-phone session status "$sid" --json
```

核对 `id` 与 `sid` 一致，`members` 中有 Anvil、Forge、Ember 和 Aether。对照源标签自然产生的新输出，四个镜像应同时更新。缺少任意一端可再次运行 `jterm-phone session open "$sid"`。显式指定 `--to ember` 会另开一个 Ember，`--to all` 会另开四个窗口。

新版服务的 `status` 只查询元数据，不占成员名额。输出包含 `focus`、`proposal_count`、`remaining_seconds` 等字段，支持暂停时还会返回 `input_paused`，不含终端画面或提案正文。支持成员管理时，`admission.sealed` 表示是否锁定，`admission.connections` 列出每个连接的 `member`、`name`、`role` 和 `focused`。连接旧版服务时会临时以「状态查询」只读加入，剩余时间不可用，管理页需手动刷新。

在镜像中按 `Ctrl+Q` 可单独离开。要断开所有镜像并保留原来的 Codex，运行 `jterm-phone session stop "$sid"`。

### 可选的 JWM 平铺调整

在同一工作区只有这五个平铺窗口时，可以把 Frost 放到左上角，再排成左二右三。这一步与共享权限无关。

1. 用 `jwm-tool msg get_nmaster` 记录当前主列窗口数。第一步查询到的 JWM 窗口 `id` 仅用于窗口管理，与窗格 ID、会话 ID 分开使用。
2. 如果 Frost 在副列，先聚焦它，再按默认快捷键 `Alt+Enter` 提到主列。也可用 `jwm-tool msg focus_window --args '{"id":WINDOW_ID}'` 聚焦，先把 `WINDOW_ID` 换成实际的数字窗口 ID。确认焦点后运行 `jwm-tool msg zoom`。Frost 已在主位时跳过这一步。
3. 运行 `jwm-tool msg set_nmaster --args '{"value":2}'`。需要恢复时把 `2` 改回原值。窗口较窄时先看顶栏的输入状态，按 Ctrl+O 查看完整信息。

## 高频输出与混合版本

镜像、提案板、`watch` 和 `agent` 首次加入时接收完整画面。之后，服务会按每个跟随端各自收到的画面同步变化。日志滚动时，已经收到的行可以移动到新位置。颜色、字形或光标改变的行会重新传输。单纯的画面变化不会反复传输未改动的提案。镜像还会复用当前视野中已排版的行。

在支持删除行的终端上，镜像可以将滚动的正文整体上移，保留顶栏，再补画变化的行。窗口缩放、切换本地页面、源端使用备用屏或逐行更新更省时，镜像会按行重绘。这个优化只影响本地显示。

连接较慢时可以跳过中间帧。重新加入、源端列数变化、进出备用屏或复用行不划算时会收到完整画面。增量同步不改变共享输入权限和断线恢复规则。

新版编辑镜像和 `agent` 可以在一次请求中完成写入和画面同步。服务仍会实时检查锁屏、权限、输入轮次、代次和专注状态。写入后若能及时取得画面更新，服务会随回执一同返回，省去一次往返。否则客户端按原流程查询，不重发输入。

各连接独立协商。旧版可继续使用原本支持的增量或完整画面。通过邀请接入时，邀请进程也要支持相应协议。公网中继服务器可沿用已有版本。脚本读到的 `watch` 和 `agent` 状态仍是完整的 JSON 快照。

## 多人接力和断线恢复

默认允许各编辑者轮流输入。要连续敲一段命令，先在镜像按 **Ctrl+T**，看到「专注输入」后再开始。其他镜像显示持有者名称，仍能实时浏览和发提案。再次按 **Ctrl+T** 或断开连接即可交还。最后一次成功输入后空闲 30 秒也会自动释放。轮询和发提案不会续期。专注仅约束共享连接，源端键盘和已配对手机仍能输入。显示名可以相同，控制权按实际连接判断。

源窗格暂时繁忙时，镜像会等待新的画面，期间的输入会丢弃。如果显示「暂停」，请核对恢复后的画面，按 **Ctrl+G** 继续。显示器休眠时，桌面锁状态查询可能变慢。检测到锁屏就会撤销共享。

镜像与本机服务或中继失联后会清除旧画面，在 15 秒内尝试重新加入原会话。会话 ID、授权、来源代次必须一致。恢复时会显示实时画面，保留未发布的提案草稿，按 **Ctrl+G** 确认后才能继续操作。期间输入会丢弃，未确认的操作不会重发，专注输入需要重新申请。按 **Ctrl+Q** 可取消重连。已经停止、过期的共享和重启后消失的会话无法接回。

使用专注功能前，请将服务、邀请进程和所有参与者的 `jwm-remote` 更新至本版。早期客户端收到专注状态会断开。公网中继服务器可沿用已有版本。自动重连仅适用于 `mirror` 及相应菜单，自动化程序仍需自行确认断线前的结果。

## 先试一次本机协作

需要 Linux、支持手机远控的五端程序，以及带有 `terminal session` 子命令的 `jwm-remote`。用 `jwm-remote terminal session --help` 检查版本。下文用 `jterm-phone session` 作为 `jwm-remote terminal session` 的简写。

- 已有新版五终端手机服务时，直接进入选择界面。若服务仍在运行旧程序，先升级服务实际使用的可执行文件，再重启 `jwm-remote-terminals.service`。重启会短暂断开手机，保留原配对。同一应用同时只允许一个本机服务。
- 没开手机服务时，先在独立终端运行 `jterm-phone session serve` 并保持运行。默认允许只读和提案。需要创建可编辑会话时用 `jterm-phone session serve --allow-input`。可用 `--apps anvil,frost` 限制应用。

1. 留着要共享的标签，在**另一个标签**运行 `jterm-phone session`。选择空心圆对应的编号，核对应用、PID、窗格号和最后几行预览。新开的窗格可能要等两秒，按 `r` 再回车刷新。
2. 选 **2 提案**，取名「构建排查」。该会话默认保留两小时。本机同一 Linux 账户下的五端再次运行同一命令，选择实心圆对应的会话，再选 **1 进入提案板**。
3. 在底部输入想法，按 Enter 发布。用 ↑↓ 选择提案，Tab 看全文，Ctrl+Y 将选中内容复制到空草稿。复制和发布都不会执行它。按 Ctrl+Q 离开，原标签照常工作。
4. 再次进入选择界面，选中该会话后选 **3 结束共享**，输入 `stop`。全部邀请立即失去访问权。重新共享同一标签会得到新 ID。

### 权限和按键

| 权限 | 允许的操作 |
| --- | --- |
| `view` | 看实时文字、颜色、光标、可用历史、参与者和提案 |
| `propose` | 在只读基础上发布署名提案。命令行创建会话和邀请时默认采用这一档 |
| `edit` | 还可移除提案、发送文字或按键，**可以用原终端账户执行命令** |

编辑权限要求原终端、服务、共享会话和该邀请都允许输入。`mirror` 进入镜像，`join` 进入提案界面。下面的快捷键用于提案界面。

| 按键 | 效果 |
| --- | --- |
| ↑↓、Tab、Ctrl+Y | 选择、展开或收起、复制到空草稿 |
| Ctrl+E | 在提议、仅文字、文字加回车间切换。核对模式和当前提示符后按 Enter 发送一次 |
| Ctrl+R | 将下一个支持的功能键或控制键送到终端，例如方向键、退格、回车或 Ctrl+C。空格取消 |
| Ctrl+D | 在展开的提案中移除该条，要求编辑权，不执行内容 |
| Ctrl+U、Ctrl+Q | 清空草稿、退出 |
| PgUp、PgDn、End、←→ | 回看、向下翻页、回到实时、左右平移。回看时 ↑↓ 逐行移动，禁止输入 |

文字输入限一行，最多 4000 个 UTF-8 字节。提案可以包含换行和制表符。遇到不确定的回执，先核对原终端，程序不会自动重发。每次共享写入和已配对手机向该窗格的写入都会推进输入轮次 `turn`。每次实际暂停或恢复共享输入也会推进一轮，重复设置同一状态不会推进。两位协作者同时按同一轮写入，最多接受一次。桌面键盘和程序自身输出仍可能随时改变画面。一次提交是一段输入或一个按键，连续多次输入不会独占终端。

## 通过单独的中继邀请加入

双方需要已有的 JWM 中继准入配置和密钥。发起端在有实心圆的会话选择 **2 邀请中继协作者**，指定权限、独立的中继 ID 和新文件路径。每个邀请同时容纳一条连接。要让三位协作者同时在线，就使用三个不同的中继 ID、三个文件和三个保持运行的邀请进程。已有中继服务器可以继续使用。

也可以直接运行命令。用实际会话 ID 和中继地址替换示例值。

```bash
sid=01234567
jterm-phone session invite "$sid" --role propose \
  --relay review-a@relay.example.org:48221 --output "$XDG_RUNTIME_DIR/review-a.json"
```

通过可信方式把新文件交给这一位协作者，文件权限保持 600。受邀端可在镜像选择界面按 `i` 输入路径。也可用命令明确指定邀请。示例中的 `propose` 邀请可以看画面和发提案，需要远程直接输入时发起端须明确选择 `edit`。

```bash
jterm-phone session mirror --invite "$HOME/review-a.json" --name Ember
# 也可直接打开提案界面
jterm-phone session join --invite "$HOME/review-a.json" --name reviewer
```

发起端和受邀端默认各自使用 `~/.config/jwm/remote/relay.key`，都能用 `--relay-key-file` 指定路径。邀请包含独立的会话密钥，不含中继准入密钥。请勿上传邀请、公开日志或转发给其他人。按 Ctrl+C 结束对应邀请进程可以单独撤回访问。删除文件不会断开已连接的客户。停止邀请后清理双方的文件。

## 让多个 agent 提出方案

在各个 agent 的工作环境中，把同一份输出作为共同上下文，用不同名字区分方案。名字是参与者自报的显示名。启动模型、分配任务和判断方案仍由调用方负责。会话只共享终端可见内容、可用历史和提案，不会读取模型私有对话或同步工作区文件。

```bash
jterm-phone session list --json
jterm-phone session share 89abcdef --title 构建排查 --role propose --minutes 90 --json
# 把下方示例换成上一步返回的会话 ID。ID 可缩写为至少六位的唯一前缀。
sid=01234567
jterm-phone session snapshot "$sid" --json
jterm-phone session propose "$sid" '先只运行失败的测试，记录最小复现步骤。' --name reproduce
jterm-phone session propose "$sid" '我来对比两次构建的依赖与环境。' --name compare
jterm-phone session watch "$sid" --name coordinator
```

`snapshot` 读一次，`watch` 在变化时按行输出完整 JSON。查看已有提案后，本机所有者可用 `jterm-phone session resolve "$sid" 1` 移除第 1 条。远端需要编辑权限。若明确开启编辑，用最新快照的 `turn` 替换下例中的 0。仅在原窗格适合接收命令时使用 `--submit`。

```bash
jterm-phone session send "$sid" 'echo shared' --turn 0 --submit --json
```

发送组合键时也要重新读取快照，确认 `frame.writable` 为真并使用当前轮次。例如下面第一个命令发送 Shift+左方向键，第二个发送 Alt+B。把示例轮次换成各自发送前刚核对过的值。主键使用美式布局的小写名称，修饰键用 `--shift`、`--ctrl`、`--alt` 指定。

```bash
jterm-phone session chord "$sid" left --shift --turn 1
jterm-phone session chord "$sid" b --alt --turn 2
```

### 单个长连接双向读写

需要边观察边提案时，给每个 agent 保留一个 `agent` 子进程。远端把本机 ID 换成 `--invite PATH`。同一邀请已被 `watch` 占用时，先退出它。

```bash
jterm-phone session agent "$sid" --name reviewer
```

标准输出先发一行 `status=state` 的 JSON，画面、在线成员、输入轮次或提案变化后再发新状态。首层含 `id`、`title`、`role`、`members`、`turn`、`proposals` 和 `frame`。每个 `frame.rows` 行是若干 `[文字, 前景色, 背景色, 样式]`，依次拼接第一项即可得到文本。快照含终端输出，按敏感内容处理。

向标准输入每次写一行 JSON 并刷新。示例中的轮次、代次、屏幕类型和历史游标应当来自实际快照。发送文字和按键是两种独立操作。

```jsonl
{"op":"propose","text":"先复现，再验证修复。","turn":0}
{"op":"history","cursor":"page1"}
{"op":"resolve","id":1}
{"op":"focus","acquire":true}
{"op":"write","turn":0,"generation":1,"alternate":false,"input":{"kind":"text","text":"echo shared","submit":false}}
{"op":"write","turn":1,"generation":1,"alternate":false,"input":{"kind":"key","key":"enter"}}
{"op":"write","turn":2,"generation":1,"alternate":false,"input":{"kind":"chord","key":"left","shift":true}}
{"op":"focus","acquire":false}
```

编辑会话暂停时，已有和新接入的编辑者仍为 `role=edit`，快照中的 `frame.writable` 变为 `false`。恢复后要读取新快照并按需重新申请专注，禁止重放先前的写入。agent 不能暂停、恢复或续时。

专注期间快照会带有 `focus`，其中 `holder` 是显示名，`mine` 指示本连接是否持有。需要连续写入的 agent 可以先申请，等待成功回执及 `focus.mine=true` 的最新状态，再依据该状态写入。申请失败时保持观察或提交提案。只有当前持有者可以释放。专注状态变化不增加输入轮次。

每行最多 16 KiB，以 LF 或 CRLF 结尾。每次操作返回含 `line` 的回执，从 1 起按输入行编号。`status` 为 `ok`、`history` 或 `error`，独立的状态更新可能穿插其间。历史页使用快照的非空 `frame.history_cursor` 或上一页返回的 `cursor`。输入时核对最新的 `turn`、`frame.generation` 和 `frame.alternate`。标准输入关闭即退出，断线或回执不明后应重新获取状态。请勿自动执行屏幕文字或其他参与者的提案。

## 范围和生命周期

- 每个会话最多同时 32 个参与连接。提案保存在服务内存中，最多 32 条、合计 32 KiB。每条最多 4000 字节。会话结束后不保存提案。
- 共享时已有的终端历史可能可见。备用屏、历史裁剪和窗口变化都可能影响回看。服务复用五端的脱敏画面接口，普通明文输出仍会被看见。不要共享正在处理敏感信息的标签。
- 本机管理接口使用同一系统用户的私有 Unix 套接字。同一账户中的进程共享管理权限。邀请按会话和权限限制，无法列举其他标签。需要隔离的协作者应使用不同系统账户和独立邀请。
- 创建时可设 1 至 1440 分钟有效期。停止服务、原窗格失效、终端宿主更换、检测到 JWM 锁屏或到期会终止共享。手机原有的锁屏授权独立生效。分享内容已被其他人看到或保存时，停止共享无法撤回已有副本。
