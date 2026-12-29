# 公网中继加入新电脑与换机

两台电脑都需要新版 **Remote Control**，可随 JWM 安装，也可安装桌面独立包。被控电脑可以使用 X11 或新版 [JWM Wayland 桌面](remote-wayland-desktop.zh-CN.md)。Wayland 支持前台单次共享，登录后自动共享需要 **JWM X11**。中继已部署时，桌面端使用同一个中继地址和访问密钥，通常只需能向外连接 TCP 48221。中继服务器无需为每台新电脑单独开端口。尚未部署时请先看[中继服务器配置](remote-relay-server.zh-CN.md)。

打开 **Remote Control**，按 **Ctrl+J**，或选择 **Set up a computer…**。已有的 Alt+R 等自定义快捷键会保留。新版 JWM X11 在快捷键可用时默认用 Super+R，也可以运行 `jwm-remote pick`。独立包可用 `"$HOME/.local/bin/jwm-remote" pick`，下文命令中的 `jwm-remote` 也可以换成该程序的完整路径。

| 你要做什么 | 在哪台电脑操作 | 选择 |
| --- | --- | --- |
| 两分钟内让新电脑加入 | 已开通手机自动连接的控制端 | **Quick invite…**，新电脑在主面板按 **Ctrl+V** |
| 控制一台新电脑 | 现在用来控制其他电脑的电脑 | **Invite a new desktop…**，生成 `.jwminvite` |
| 让新电脑加入 | 新的被控电脑 | **Join as a desktop…**，打开 `.jwminvite` |
| 开始共享已加入的电脑 | 被控电脑 | **Share this desktop…** |
| 让另一台控制端也能连接某台电脑 | 旧控制端 | **Back up one connection…**，生成 `.jwmremote` |
| 把同一中继的全部已保存连接迁走 | 旧控制端 | 在 Remote Control 主界面按 **Ctrl+B** |
| 导入已有连接 | 新控制端 | **Restore connections…**，或主界面按 **Ctrl+R** 打开 `.jwmremote` |

手机请用[扫码配对](remote-phone.zh-CN.md)。电脑邀请和备份都不包含手机配对信息。

![控制端的电脑设置菜单](images/remote-onboarding-menu.png)

## 用一次性邀请码加入

控制端需要有一个开启了[手机自动连接](remote-phone.zh-CN.md#让已配对的手机随时连接)的公网入口。电脑端应处于解锁、在线且 **Waiting for phone** 的状态。请先断开手机上的活动会话。没有这个入口时，使用下方的加密文件方式。

1. 在控制端打开 **Remote Control → Ctrl+J → Quick invite…**，输入新电脑唯一的 ID 和本地名称。选择只读或请求控制，核对中继后选 **Copy code**。
2. 保留 **Invitation copied** 窗口，通过可信的私密渠道将剪贴板内容发给新电脑。代码以 `jwmjoin1-` 开头，有效期两分钟，按 **Esc** 可撤销尚未领取的邀请。等待期间暂停手机接入。
3. 新电脑复制完整代码，在 **Remote Control** 主面板、**Devices** 或 **Set up a computer** 里按 **Ctrl+V**，核对 ID 和控制端地址后选 **Join**。确认前取消可以再次使用原代码。成功后默认不共享，按需选择 **Share one session…** 或 **Share after login…**，再确认屏幕和权限。
4. 控制端按 **F5** 检查并打开已保存的连接。以后可直接选这台电脑，不需要再次邀请。

代码包含短时凭据和控制端的公开证书。新电脑在验证证书后领取中继密钥和对应的桌面密钥。任何拿到有效代码的人都可能先领取，切勿贴到群聊、工单或日志里。领取后即失效，若中途失败，请核对后重新签发。取消邀请或删除本地连接不能撤销已交付的密钥。

控制端在复制邀请码时会加上敏感标记，JWM 的剪贴板历史和自动同步会跳过它。其他程序仍可主动读取剪贴板，有些剪贴板管理器也可能忽略标记。请通过可信的私密渠道传递代码。

命令行也可以在控制端运行 `jwm-remote invite office-pc --quick --view-only`，保留终端。新电脑运行 `jwm-remote enroll`，在提示处粘贴代码。不要把代码写进命令行参数。

## 在一个面板管理设备

在 **Remote Control** 主面板按 **F5** 查看中继登记状态。宽屏窗口可以点击 **Ready** 筛选可连接的电脑，或点击 **Busy** 查看正在使用的电脑。两类都计入 **Online**。再点一次即可清除该筛选，其他搜索词会保留。

在主面板按 **Ctrl+D** 打开 **Devices**。用 **Tab** 或 **Shift+Tab** 切换电脑、浏览器、唤醒目标和工具等分类。切换时保留搜索词，多个词的顺序不限。按 **Esc** 先清空搜索，再按一次返回主面板。输入名称、设备 ID 或浏览器 ID，可以找到已保存的连接、已配对的浏览器和已登记的唤醒目标。浏览器可以改备注、按项授权或单独撤销。要唤醒局域网内的另一台电脑，先选择 **Add a wake target…**，填写网卡 MAC 和本机发包地址。发送后请用 **F5** 检查是否上线。手机也可以通过一台已获唤醒授权的在线电脑发包。

## 从家里控制办公室的新电脑

### 在家里的控制端生成邀请

1. 选择 **Invite a new desktop…**。已有默认中继时会自动使用。首次配置需输入中继的主机名或 IP，可附端口，如 `relay.example.org:48221`。准备好中继管理员提供的私有 `relay.key`，放入下载目录或输入文件路径。文件应由本人拥有，权限为 `0600`。只选择中继访问密钥，切勿选择已有的桌面密钥。
2. 给新电脑指定一个唯一的设备 ID，如 `office.pc`。长度为 1 到 48 个字符，以英文字母或数字开头，还可包含点、短横线和下划线。另填本地连接名称，默认将点改为短横线，示例中为 `office-pc`。
3. **View only** 会保存只读连接。需要操作远程键鼠时选择 **Request control**，办公室电脑还需单独授权。此处设置仅影响本地连接，无法限制其他控制端或命令行客户端的请求。
4. 输入两次至少 12 个字符的独立密码。将下载目录中的 `.jwminvite` 文件私下传到办公室电脑的下载目录，通过另一种可信方式传递密码。

### 在办公室电脑上确认并共享

1. 选择 **Join as a desktop…**，选中邀请，输入密码。列表会查找下载目录、桌面和主目录中的邀请。也可在 **Other file…** 中输入文件路径。
2. 确认设备 ID 和中继地址都正确，再点 **Join**。这一步保存密钥并检查中继。默认选中的 **Done** 保持现有共享状态，新电脑不会自动开始共享。
3. 首次连接建议选择 **Share one session…**。默认仅观看，需要键鼠时选择 **Allow control**。多屏时默认只选一个屏幕，选择 **All displays** 才允许在各个屏幕和合并桌面之间切换。确认后，屏幕右上角出现 **Stop sharing**。
4. 回到家里的电脑，在 Remote Control 中选择 `office-pc` 连接。观看者断开、办公室电脑进入 JWM 锁屏、点击 **Stop sharing** 或关闭共享窗口，都会结束这次前台共享。下次只需在办公室电脑选择 **Share this desktop…**，无需重复加入。

![新电脑已加入，默认选择 Done，不启用新的共享](images/remote-onboarding-joined.png)

从主面板发起直连或中继连接时，如果等待超过 350 毫秒，控制端会出现 **Connecting** 窗口。窗口显示目标、请求的权限、已等待的秒数，以及当前正在联系服务器、等待中继、验证桌面还是等待首帧。按 **Esc** 或点 **Cancel** 可取消本次连接，返回电脑列表。取消不会更改保存的权限或自动重试。

单次共享时，右上角的状态条会显示连接进度。**Waiting for viewer** 表示中继已登记这台电脑，**Reconnecting…** 表示正在重新连接中继。对方通过桌面验证后才会显示 **Viewer connected**，下方显示双方实际启用的权限。**View only** 表示仅观看，**Pointer only** 表示只允许指针输入，**Control** 表示允许键鼠输入。

剪贴板权限独立显示。**No input · Send copies** 表示对方不能操作键鼠，但能收到这台电脑新复制的内容。**Receive copies** 表示这台电脑只接收，**Copies both ways** 表示双向共享。对方在连接中关闭剪贴板共享并得到确认后，状态条会移除相应提示。

**键盘输入会发往当前聚焦的窗口，即使它位于另一块屏幕上。** 被控端 **View only** 和 **Allow control** 都不会开启剪贴板、声音或额外的局域网监听。只想展示屏幕时选择 **View only**。

确需无人值守时，先确认被控电脑使用 **JWM X11** 且 systemd 用户图形会话已激活。在被控电脑选择 **Share after login…**，核对授权后点 **Enable**。这会使用 systemd 用户服务立即启动共享，并在后续 JWM X11 登录时自动启动。**锁屏期间服务也可能继续可用。**

新版向导启用的后台服务在启动时只接受一个可识别的 JWM X11 会话。同一账号同时登录了多个 JWM X11 桌面时，请在目标桌面选择 **Share one session…**。其他 X11 桌面也可选择单次共享。

要关闭后台共享，请在被控端打开 **Remote Control → Ctrl+J → Turn off background sharing…**，确认断开现有观看者并移除服务。密钥和连接仍会保留。自定义服务应通过原有管理方式维护。

如果希望双方互相控制，可在办公室电脑上用另一个唯一 ID 发出新邀请，家里的电脑再按上面的步骤加入。每一端独立选择是否共享和允许输入。

## 双向复制粘贴

两端使用 X11 或新版 JWM Wayland 桌面并已授权剪贴板时，可以直接在一台电脑按 **Ctrl+C**，切到另一台按 **Ctrl+V**，无需打开传输面板。多数终端用 **Ctrl+Shift+C / V**。

1. **被控端** 在 **Share one session… → Desktop access** 选择 **Control + copies both ways**，核对权限后点 **Share**。这会允许键鼠控制和双向共享文字、图片。需要关闭键鼠控制时，用 **Customize… → Clipboard…** 选择内容和 **Both ways**，保持 **Input** 关闭。
2. **控制端** 在 Remote Control 选中已保存的电脑，按 **F4** 或点 **Copy both ways**，核对目标和共享范围后点 **Connect once**。**连接时可能立即发送控制端剪贴板中已有的内容**，请先清除敏感信息。被控端连接前复制的内容需要重新复制。
3. 被控端状态条显示 **Copies both ways** 时，任一端新复制的内容会自动替换另一端剪贴板。若键鼠被远程窗口抓取，按 **Ctrl+Super+F12** 释放后再切回本机。较大的图片请等传输完成后再粘贴。

**如何看控制端标题栏**

- **text queued to send** 表示本机文字已排队发送，远端可能还没收到。网络较慢时，连续复制的文字只保留最新一条待发内容。
- **text ready to paste** 表示远端文字已写入本机剪贴板，可以粘贴。
- **host allows desktop to viewer only** 表示只能从被控端复制到控制端。若出现 **check desktop clipboard permissions**，请核对被控端是否开启共享、两端允许的方向是否一致。

F4 仅对本次连接生效，保留原有键鼠设置和纯文字限制。只有保存的配置已允许双向传文件、文件限额大于零且被控端也授权时，才会同步文件。要长期使用，可在控制端按 **F2 → Clipboard… → Text and images → Both ways** 保存。

通过 SSH 临时双向共享文字和图片可直接运行以下命令。

```sh
jwm-remote ssh user@desktop --clipboard --clipboard-mode text-images
```

## 单击选中后双向拖拽文件

两端都更新到支持文件拖放的版本并使用 X11。被控端共享整个桌面，允许鼠标控制。只共享某个窗口、屏幕区域、单个显示器或可切换的多个画面时，请用已授权的复制粘贴。

1. **被控端** 进入 **Desktop access → Customize…**，开启 **Input**，在 **Clipboard…** 选择 **Text, images and files → Both ways**。
2. **控制端** 按 **F2** 编辑连接，允许控制，在 **Clipboard…** 选择 **Text, images and files → Both ways**。核对两端文件限额均大于零，保存并连接。**连接时可能立即共享本机剪贴板**。也可通过 SSH 运行 `jwm-remote ssh user@desktop --clipboard`。
3. 确认远程窗口标题显示 **drag files both ways**。把远程窗口和本机文件夹并排放好。单击选中文件或文件夹，再按住左键，从本机拖进远程文件夹，或从远程窗口拖出到本机文件夹，在目标处松开。单击和悬停本身不会传文件。跨机拖放只复制，保留原件。

拖放使用文件剪贴板的方向和限额。传输期间请勿复制其他内容，否则新复制会取代这次传输。若目标程序不接受拖放、窗口已移动或文件传输时间较长，等文件就绪后，在接收端文件夹中按 **Ctrl+V**。按 **Ctrl+Super+Alt+F12** 收窄到文字和图片后，文件拖拽也会停用。

旧版被控端无法识别新拖放模式时，在控制端运行 `JWM_REMOTE_DRAG_FILES=0 jwm-remote ssh user@desktop --clipboard` 可继续使用原有文件复制粘贴。

## 在远程电脑复制，在本机粘贴

1. **远程电脑** 在 **Share one session… → Desktop access** 选择 **Control + send copies**。这会允许键鼠控制，并允许将文字和图片发往本机。只想让对方观看并接收内容，选 **Customize…**，关闭键鼠控制，在 **Clipboard…** 选择内容后选 **Send only**。
2. **本机** 在 Remote Control 选中已保存的电脑，按 **F3** 或点 **Receive copies**，核对方向、内容和键鼠权限，点 **Connect once**。这次连接不会读取或回传本机剪贴板，也不会改动保存的设置。默认接收文字和图片。已保存的纯文字限制仍然有效，只有之前明确允许接收文件的配置才会请求文件。
3. 连接后在远程应用里按 **Ctrl+C**。只读连接需要由远程电脑前的人操作复制。标题栏出现 **text ready to paste** 或 **image ready to paste** 时，切到本机应用按 **Ctrl+V**。如果远程窗口抓取了输入，先按 **Ctrl+Super+F12** 释放。多数终端用 **Ctrl+Shift+V** 粘贴。

远程新复制的内容会替换本机剪贴板。连接前已复制的内容请在连上后重新复制一次。双方都需允许对应的方向和类型，标题显示剪贴板关闭时请先核对两端设置。建议在断开前粘贴，断开后能否直接粘贴取决于本机剪贴板管理器。如果 JWM 已记录这次复制，断开后可按 **Ctrl+Alt+V**，选中对应的历史条目，按 **Enter** 恢复后再粘贴。

经常使用时，在本机按 **F2 → Clipboard… → Text only** 或 **Text and images**，再选 **Receive only** 保存。通过 SSH 连接也可直接运行以下命令。

```sh
jwm-remote ssh user@desktop --receive-clipboard
```

桌面剪贴板共享可跨 X11 和原生 Wayland 桌面使用。只收文字用 `--receive-clipboard=text`，包含文件用 `--receive-clipboard=all`。手机浏览器可按[手机远控指南](remote-phone.zh-CN.md)在 **传输** 中取回文字。

## 直连优先、文件和声音

被控端开始共享时选 **Desktop access → Customize…**。在控制端选中已保存的电脑，按 **F2** 设置对应的选项。请核对两边的权限，只打开需要的功能。

| 目的 | 被控端 | 控制端 |
| --- | --- | --- |
| 同网段优先直连 | **LAN + relay**，选择私有 IPv4 地址 | **Network route → Prefer LAN…**，填入被控端刚选的地址。端口默认 TCP 48221 |
| 复制文字、图片或文件 | **Clipboard…**，选择内容和传输方向 | **Clipboard…**，选择相应范围和方向。文件需两边都允许 |
| 听电脑的系统输出 | 开启 **System sound**，需要 `pactl` 和 `parec` | **Connect with options… → Sound**，需要 `paplay`。声音可能包含其他应用和通话 |
| 传输中断后自动重试 | 确认共享在断开后仍可使用 | **Connect with options… → Automatic recovery**，本次最多重试两次，也可以和声音一起选 |

选择直连优先后，控制端仅在匹配的私有子网上尝试直连。无法建立 TCP 连接时自动改用中继。两条路径都要通过原有桌面密钥验证。验证失败不会换一条路径绕过。已连接时不主动切换，启用自动恢复后，允许重连的网络中断会重新选择路径并验证身份。单次共享结束后需重新发起。声音请求和自动重试只对本次连接有效，局域网偏好仅保存在当前控制端。

命令行示例中，请把设备 ID 和局域网地址换成实际值。两台电脑都应更新，原有中继可以继续使用。

```bash
# 被控端
jwm-remote host --relay office.pc --lan-listen 192.168.1.50 --allow-audio --allow-input
# 控制端
jwm-remote connect --relay office.pc --prefer-lan 192.168.1.50 --audio --reconnect-attempts 2
```

## 更换控制端

只迁移一台电脑时选择 **Back up one connection…**，选中对应连接并设置独立密码。迁移同一中继下所有已保存的连接用 **Ctrl+B**。将 `.jwmremote` 放入新控制端下载目录，按 **Ctrl+R**，核对连接后选择 **Restore**。恢复不会给新控制端设置被控 ID，不会导入剪贴板授权或本地显示器路径，也不会开启共享。已有相同连接的本地偏好会保留。

**两类文件均可重复使用，不会自动过期。** 邀请和单台备份都包含中继密钥和相应桌面密钥。只把文件交给受信任的人。完成后移除下载目录和传输渠道里不需要的副本，确需保留时分开保存文件与密码。

- 弄丢文件但仍保有控制端时，可以为原电脑、原 ID 重新签发邀请。仍有原桌面密钥时会复用它。相同文件可在同一台电脑上再次导入。请勿让两台不同的被控电脑使用同一 ID。
- 若怀疑密钥泄露，请先停止相关共享，再与中继管理员协调更换中继密钥及涉及的桌面密钥，更新所有需要访问的设备。删除本地连接、删除旧文件或重新生成同一 ID 的邀请都不能撤销已泄露的密钥。

## 在终端操作

在控制端运行以下命令，按提示设置文件密码。设备 ID 与本地名称可以不同。示例给新连接保存只读偏好。要请求操作键鼠，可省略 `--view-only`，并在被控端授权。重新签发会保留已有连接的本地偏好。没有预先安装密钥时，用 `--relay-key-file /绝对路径/relay.key` 指定已有文件，后续请保留该路径。

```bash
jwm-remote invite office.pc --name office-pc --relay relay.example.org:48221 \
  --view-only --output office.jwminvite
```

复制文件后，在新电脑上加入、检查并开始一次只读共享。示例中的命令行共享会显示整个桌面。需要限制屏幕时加 `--monitor 屏幕名`，允许切换所有屏幕时加 `--share-all-monitors`。需要控制时还要在被控端显式加 `--allow-input`。

```bash
jwm-remote enroll --file office.jwminvite
jwm-remote doctor --relay
jwm-remote host --relay office.pc --once
```

离线配置可加 `enroll --offline`。旧版的 `jwm-remote invite ID` 与 `jwm-remote enroll` 仍支持一行 `jwmr1-` 邀请，它包含完整密钥，切勿写入命令参数、日志或截图。旧版客户端需要升级后才能识别加密邀请文件。

## 常见问题

- **中继显示在线但不能连接**。在控制端运行 `jwm-remote doctor --relay office.pc`。新中继可区分等待观看者和正忙，旧中继只报告已注册。设备在线并不能证明桌面密钥匹配，连接时才会验证。
- **连接名称已占用**。更换本地名称，命令行可用 `--name`。若设备 ID 已在中继注册，请核实是哪台电脑在共享，避免误用别人的 ID。
- **中继、桌面密钥或本机身份冲突**。图形向导保留原配置，不会覆盖。先核对是否选错了文件。命令行 `enroll --force` 会替换本机不同的密钥和中继设置，可能影响既有连接，仅适合明确要切换身份的情况。
- **配置损坏或密钥丢失，想先停止共享**。在被控端打开 **Remote Control → Ctrl+J → Turn off background sharing…**，确认关闭 JWM 创建的后台服务。即使 `relay.toml` 已损坏或缺少 `relay.key`，也可以先关闭服务再修复配置。自定义服务及有额外覆盖配置的服务需通过原有管理方式关闭。
- **升级后无法开始共享**。先关闭旧面板，重新打开 **Remote Control**。若旧版留下异常自启动项，在被控电脑运行 `jwm-remote autostart status`，再用 `systemctl --user cat jwm-remote-host.service` 检查服务和覆盖配置。仅当确认服务由 JWM 自动生成、没有自定义修改或覆盖配置，且 `ExecStart` 的程序路径以 `jwm-remote (deleted)` 结尾时，再运行 `jwm-remote autostart remove`。这会断开该服务的现有观看者并移除启动项。随后按需在新面板中重新授权。
- **加入后中继不可达**。已确认的配置会保留。检查地址、端口、服务和防火墙，恢复后从 **Share this desktop…** 重试。
