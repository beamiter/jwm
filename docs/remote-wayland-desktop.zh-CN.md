# 在 JWM Wayland 桌面上远控

共享 Wayland 桌面时，被控端需要运行支持桌面共享的新版 JWM `wayland-udev`。
使用原生 Wayland 功能的电脑需要安装包含 `remote-wayland` 的 `jwm-remote`，
默认构建已启用。使用 X11 的另一端也可以连接。更新 JWM 后请重新登录，
让合成器加载新协议。单独替换命令行工具无法更新已经运行的 JWM。

## 从桌面开始

按 **Super+R** 打开 **Remote Control**。如果你已把这个快捷键设为其他操作，
JWM 会保留原有绑定，可以运行 `jwm-remote pick`。设备列表、搜索、设置向导、
手机邀请和停止共享按钮都直接显示在 JWM Wayland 桌面，不需要设置 `DISPLAY`。
输入文字筛选设备，按一次 **Esc** 清空搜索，再按一次关闭面板并回到原来的应用。

设备列表、共享设置和停止按钮会按所在屏幕的缩放比例绘制文字。125% 等
分数缩放下也可以直接点击。合成器缺少分数缩放或视口协议时，界面使用 1 倍缓冲区。

1. 在被控电脑打开 **Remote Control**，按 **Ctrl+J**。按
   [中继加入指南](remote-onboarding.zh-CN.md) 完成配对，选择 **Share one session**。
2. 选择需要共享的屏幕和权限。需要键鼠、剪贴板或声音时，在**被控电脑的实体键盘**
   上于 30 秒内按 **Ctrl+Shift+F12** 确认。按 **Esc** 拒绝。
   提示会留在收到请求时本机指针所在的屏幕上。共享范围以提示中的屏幕名称或数量为准。
3. 在控制电脑选择已配对的设备。使用新版 JWM Wayland 且没有指定 X11 显示或
   窗口坐标时，选择器使用原生桌面窗口。直连或中继连接较慢时，**Connecting** 窗口会
   显示当前进度。等待第一帧时仍可按 **Esc** 或点击 **Cancel** 取消连接。
   画面显示后，按窗口标题的提示接管。
4. 抓取键鼠后，在控制端按 **Ctrl+Super+F12** 可释放键鼠并继续观看。
   使用 **Input while focused** 时，切换到本机其他应用即可停止转发键盘输入。
   被控端按 **Ctrl+Shift+F12** 可以停止整场共享，等待连接时也有效。

手机端沿用[扫码连接流程](remote-phone.zh-CN.md)。按 **Ctrl+P** 打开手机选项。
命令行也可以给 `jwm-remote phone` 加 `--gui`，让二维码和 PIN 只显示在本机窗口。
配对后窗口收起为停止共享条，键盘焦点回到之前的应用。开启输入前也需要在被控端确认。
中文提交需要本机输入法和当前支持 Wayland 文本输入的焦点窗口。

## 从命令行连接

下面以一对已经配置相同桌面密钥的设备为例。默认监听回环地址，适合在同一台
电脑测试或接入已有的本地转发。密钥文件只保存在这两台设备上。

在被控电脑的 Wayland 图形会话中启动一次共享。按需删除 `--allow-input` 或
`--allow-clipboard`。省略这两项且不启用声音时，仅共享画面。

```sh
jwm-remote host --wayland-desktop --once --listen 127.0.0.1:48221 \
  --key-file "$HOME/.config/jwm/remote.key" --allow-input --allow-clipboard
```

控制端运行下列命令。仅观看时改用 `--view-only`，去掉抓取和剪贴板参数。
新版 JWM Wayland 会话中，`connect`、`session`、`profile run`、`ssh` 和设备列表会自动
选择原生窗口。运行 `jwm-remote doctor` 可查看选择结果。显式指定后端优先，
指定 X11 显示或窗口坐标时保留 X11 窗口。

```sh
jwm-remote connect 127.0.0.1:48221 \
  --key-file "$HOME/.config/jwm/remote.key" --grab-input --seamless-input=click --clipboard
```

可用 `--viewer-backend x11` 或 `--viewer-backend wayland-desktop` 显式选择。
在支持窗口交接的 JWM Wayland udev 桌面上，即使关闭本机图像复制，
也能自动使用原生查看器。观看远端桌面不会开启本机屏幕共享。
检查桌面查看器时用 `jwm-remote doctor --viewer-backend wayland-desktop`。
单窗口授权使用 `--viewer-backend wayland`。两种原生查看器都可用
`--viewer-wayland-display 名称` 指定本机套接字。
用 `profile save` 保存连接时，可在连接命令中加上 `--viewer-backend x11`
或 `--viewer-backend wayland-desktop`，固定本机使用的窗口后端。
省略时，每次打开都按当前桌面选择。中继备份不携带本机后端偏好。
单窗口授权、Wayland 套接字和自动重连请求不能存入配置。
在 JWM Wayland udev 桌面上，单窗口指针控制、弹窗点击和键鼠联合控制的
原生查看器会跳过窗口打开时的淡入、缩放和涟漪效果。仍需等画面实际显示、
被控端确认就绪后才能点击。
原生控制端也能连接 JWM 的 x11rb 和 xcb 桌面。重复打开目标、屏幕和设置
相同的 SSH 连接时，已有窗口会请求桌面提醒或切入前台。

被控端使用 125%、200% 等缩放比例时，查看器按共享画面发送坐标。JWM 会根据
指针所在屏幕的缩放比例换算点击和文件拖放位置。多屏使用不同缩放比例时，
每块屏幕分别换算。屏幕旋转 90° 或 270° 时，窗口布局、共享画面和指针都按
旋转后的宽高计算。例如，1024×768 的屏幕转为竖屏后可共享完整的 768×1024
桌面，控制端也能在竖屏上显示横屏画面，上下留黑边。

从本地桌面共享协议 v8 起，在被控端同时更新 JWM 和 `jwm-remote` 后，
共享整个多屏桌面时，画面、光标、点击和文件拖放统一使用桌面像素坐标。
例如，125% 的 1024×768 左屏紧邻 100% 的 1280×768 右屏时，两屏拼成
2304×768，左屏仍占完整的 1024 列。用 `--share-all-monitors` 切屏时也沿用
这套坐标。实际布局中留出的空隙会保留。

本地协议 v9 还会保留单屏和单独选择的 `--monitor` 的原始分辨率。比如，
1024×768 屏幕设置 200% 缩放后，源画面仍为 1024×768。选择单屏只授权该屏幕。
窗口大小、编码器和 `--max-width` 仍可限制实际传输尺寸。
只要本次共享包含 `--region` 裁剪，所有来源都沿用逻辑坐标，裁剪范围保持不变。
旧版本不支持的像素布局或超出画面尺寸上限的布局会沿用原来的逻辑坐标。

要应用这些修复，请更新对应桌面的 JWM 并重新登录。共享期间调整屏幕比例
或方向会结束当前共享，重新发起并批准后才会使用新的布局。通过输出管理协议
旋转屏幕时，如果桌面总宽高发生变化，仍需显式开启
`behavior.wlr_output_mgmt_allow_modeset = true`，该选项默认关闭。

使用自动画质且未指定 `--window-size` 时，原生桌面查看器按合成器已经分配的
窗口大小请求首帧。合成器未指定大小时默认使用 800×600。连接时加
`--stats-json`，查看首份统计中 `first_frame` 和 `last_frame` 的
`encoded_dimensions`，可以判断启动时画面分辨率是否有变化。

当收到的画面小于窗口时，原生桌面查看器默认通过 `wp_viewporter` 让合成器
放大画面。比如将 512×384 的画面放大到 1024×768 时，查看器只需上传原来
四分之一的像素。黑边仍在控制区域之外，指针和独立光标随画面一起缩放。
`--scaling auto` 和 `--scaling gpu` 都可以使用这条路径，无需 H.264。
合成器缺少该协议，或使用它可能丢失高分屏细节时，查看器会在本机按窗口大小
准备画面。需要固定使用 CPU 时加 `--scaling cpu`。缩放选项不会切换查看器后端。
查看器加 `--stats-json` 后，`last_presentation_path` 为 `wayland-shm-viewport`
表示这一帧通过合成器放大并已显示。旧版合成器若连续丢弃放大帧，查看器会
自动重绘完整画面，收到新画面的显示确认后才恢复输入。

只读查看代码或文档时，可在被控端使用
`host --wayland-desktop --once --allow-static-lossless`，控制端使用
`connect 地址 --view-only --static-lossless`。画面稳定后，主机会用 PNG 分批
修复压缩造成的细节损失。修复针对传输分辨率，不能补回缩小前的空间细节。
这种桌面模式不能同时启用键鼠、剪贴板或远端窗口尺寸调整。

直连受信任的局域网时，假设被控端地址为 `192.168.1.50`，把上例中的监听参数
改为 `--listen 192.168.1.50:48221 --allow-lan`，控制端改连 `192.168.1.50:48221`。
请替换为实际地址。使用[私有中继](remote-control.md#internet-relay)时，
两端均加 `--relay ID@HOST --relay-key-file 路径`，去掉被控端的 `--listen`、
`--allow-lan` 和控制端的直连地址。桌面密钥和中继访问密钥必须分开。

## 听到被控电脑的声音

共享声音会传出默认输出设备上其他应用的声音，包括通话。即使只共享一块屏幕
或一个区域，声音也来自整个默认输出。JWM 不会切换到麦克风录音。

- 被控端在 **Customize…** 中开启 **System sound**，再用实体键盘确认。
- 控制端选中直连或中继设备，按 **F2**，选 **Connect with options… → Sound**。
  这次选择只在本次连接有效。
- 用命令行时，在前面的桌面共享命令中给 `host` 加 `--allow-audio`，
  给 `connect` 加 `--audio`。双方都开启后，首帧显示并确认才开始传送声音。

两端需要 PulseAudio 或 PipeWire 的 PulseAudio 兼容服务。被控端使用
`pactl` 和 `parec`，桌面控制端使用 `paplay`。请在开始共享声音前选好默认输出。
桌面和手机都使用启动收听时的输出。更换设备后，请重新开始声音会话。

看到 `desktop did not allow system sound` 时，检查被控端本次共享是否允许声音。
如果已允许但没有声音，在被控端检查 `pactl get-default-sink` 和
`pactl --format=json list sinks`。默认输出应有对应的 `monitor_source`。
无法确认时，声音保持关闭，画面可继续使用。重新共享需要再次授权。

网络拥塞或查看器短时卡顿时，如果发送通道正忙，被控端会跳过尚未开始发送的
20 毫秒音频块。声音可能短暂中断，恢复后继续发送新声音。已经开始发送的
音频块仍有 600 毫秒写入时限。写入失败会结束连接。

## 通过 SSH 请求对方的 Wayland 桌面

在添加连接时选 **SSH · Wayland**，或者使用以下命令。两端都要安装兼容的
`jwm-remote`，被控端要运行更新后的 JWM Wayland 会话。用桌面用户登录 SSH。

```bash
jwm-remote ssh user@desktop --wayland-desktop --grab-input
jwm-remote ssh user@desktop --wayland-desktop --view-only
jwm-remote ssh user@desktop --wayland-desktop --share-all-monitors --clipboard
jwm-remote profile save desk -- ssh user@desktop --wayland-desktop --grab-input
```

**每次通过 SSH 发起共享，包括只观看，都需要对方确认。** 对方在实体键盘上
按 **Ctrl+Shift+F12** 同意，按 **Esc** 拒绝，30 秒内不操作则取消。确认之前
不会启动桌面监听。共享中再按一次 **Ctrl+Shift+F12** 即可停止。关闭控制端窗口
会结束本次临时共享。剪贴板默认关闭。

`--wayland-desktop` 选择被控端，省略时保留默认的 X11 行为。
`--viewer-backend` 只选择本机窗口。若远端 SSH 环境没有设置 `WAYLAND_DISPLAY`，
默认尝试其 `XDG_RUNTIME_DIR` 下的 `wayland-0`。其他会话可显式传
`--wayland-display wayland-1` 或被控端的绝对套接字路径。连接失败时不会
自动换到 X11。配置可保存远端后端和单个显示器名称，套接字及额外显示器授权
仅限本次命令。

## 使用多屏、键鼠和剪贴板

共享多块屏幕时，将指针移到远控窗口顶部中央，点击 **Displays**，直接选择要看的
屏幕。在 JWM Wayland 上，菜单大小和点击范围会跟随控制端所在屏幕的缩放比例，
与远端画面的分辨率无关。也可以按 **↑**、**↓** 选中一行，按 **Home** 或 **End** 跳到首尾，
按 **Enter** 确认或按 **Esc** 取消。按住上下方向键时，原生 Wayland 查看器
会按本机键盘的重复设置连续选行。松开按键、窗口失去键盘焦点或菜单关闭后
就会停止。菜单操作只在控制端生效。切屏时会先释放键鼠。原生桌面窗口的
标题会显示 **Switching to** 和目标名称，直到新画面
实际显示。此时可按标题提示点击接管。

连接支持独立光标的被控端时，原生查看器会自动将光标与视频分开显示。
只读连接也可看到对方移动鼠标和切换光标形状。即使视频限制为每秒一帧，
光标也能单独移动。光标移出共享区域后会隐藏，切屏时要等新画面显示后
才会重新出现。打开 **Displays** 菜单后，仍能看到菜单外的远端光标。
远端光标碰到菜单时会暂时隐藏，移开或关闭菜单后恢复。菜单始终由本机指针操作。
查看器缺少 ARGB8888 共享内存或 xdg-shell v3 时，仍可使用带光标的视频。

在 JWM Wayland 被控端，独立光标需要本地桌面共享协议 v6 或更高版本。
系统指针和应用自定义的指针都支持这种模式。应用隐藏指针时，查看器也会
移除远端指针。旧版合成器和已经把光标合成进输出纹理的色彩路径继续使用
带光标的视频。若已启用独立光标，共享中改用此类色彩路径需要重新共享。

本地桌面共享协议 v7 起，画面没有变化时会跳过重复的整屏读取，每两秒
主动刷新一次。切屏、调整画面尺寸或应用重绘时会重新读取。启动被控端时
加 `--stats-json` 可查看 `mode`、实际读取数 `captured` 和跳过次数
`damage_skipped`。旧版合成器按原有帧率采集。

同时共享多块屏幕时，如果只有一块屏幕在更新，新版被控端会复用其他屏幕
已采集的画面。窗口跨屏时会更新涉及的屏幕。切换显示范围、调整分辨率、
遇到无法确定变化范围的特效或到达两秒刷新间隔时，重新采集整个选定范围。
缩小视频画面时，互不重叠的屏幕还可以跳过重复的像素转换。
`--stats-json` 中的 `wayland_capture.readback_bytes` 是从共享内存读取的字节数，
网络流量请看 `bytes`。

| 操作 | 选项或快捷键 |
| --- | --- |
| 只分享一块屏幕 | 被控端加 `--monitor DP-1`，名称以本机输出为准 |
| 分享矩形区域 | 被控端加 `--region=1280x720+100+80`，使用桌面逻辑坐标 |
| 逐屏切换及查看整个桌面 | 被控端加 `--share-all-monitors`。控制端按 **Ctrl+Super+Shift+F12** |
| 移入接管、移出释放 | 控制端用 `--grab-input --seamless-input=hover`，需要双方键盘映射兼容 |
| 点击后限制指针在窗口内 | 控制端只用 `--grab-input`，用释放快捷键退出 |
| 开关同一连接 | 控制端使用 `connect --toggle`。再次执行关闭，加 `--next-source` 切屏。抓取中也可按 **Super+R** 关闭、**Super+Shift+R** 切屏 |
| 单向接收文本 | 被控端允许剪贴板，控制端用 `--receive-clipboard=text` |
| 逐步缩小剪贴板权限 | 控制端按 **Ctrl+Super+Alt+F12**，依次停用文件、图片、文本。重新扩大权限需要新会话 |

单独使用 `--grab-input` 或搭配 `--seamless-input=click` 时，先点击远程画面接管。
按 **Ctrl+Super+F12** 释放后，需要再次点击才能恢复控制。在 X11 和原生 Wayland
查看器中，横向或纵向滚动都不会触发点击接管。

在普通的焦点输入模式下，原生 Wayland 桌面查看器仍有键盘焦点时，
打字过程中把鼠标移出窗口不会松开远端按键。例如，按住 **Ctrl**，
把鼠标移出窗口再按 **C**，远端仍会收到 **Ctrl+C**。切换键盘焦点后，
请先松开按住的修饰键，再重新按组合键。

原生 Wayland 桌面查看器分别累计横向和纵向的高精度滚动。反向滚动或停顿达到
250 毫秒时，该方向之前不足一格的滚动量会清零。鼠标和触控板之间也不会累加。

使用 `--seamless-input=click` 时，指针滑进窗口内的黑边后，半秒内滑回画面可
保持控制。移出画面达到 24 个逻辑像素会立即释放。
从画面内按下鼠标拖进黑边时，远端指针会停在画面边缘。查看器先把最后一次
松键送到被控端，再判断是否释放。直接在黑边上点击或滚动不会操作远端。

使用 `--seamless-input=hover` 时，窗口要有键盘焦点，进入时还按着的本地按键或
鼠标按钮必须先松开。移入后即使指针停住，接管成功时远端也会跟到该位置。
手动释放或关闭 **Displays** 菜单后，要移出画面再移回才能重新接管，经过黑边
也可以。离开窗口或失去焦点会立即释放控制。详见[边缘操作](remote-seamless-input.md)。

`--escape-key` 可以替换控制端组合键中的 F12。被控端的实体键盘停止键保持不变。
按住 AltGr 时，**Super+R** 和 **Super+Shift+R** 不会误关窗口或切屏。
仍可使用释放控制、切屏和收紧剪贴板权限的 **Ctrl+Super** 组合键。
窗口标题显示实际允许传送的内容和方向。比如双方都请求了剪贴板，但被控端
只允许传出文字时，控制端会显示 `Clipboard text, from host`。
即使远端画面静止，原生查看器也会更新标题中的剪贴板提示和权限。
多项变化同时到达时，标题显示最新状态。
收到 `Clipboard off` 和 `check desktop clipboard permissions` 时，请检查
被控端是否授权，以及双方允许的方向是否有交集。

如果应用只提供文字，首选格式的内容又不是有效的 UTF-8，原生 Wayland
剪贴板会尝试同一次复制中提供的其他文字格式，包括 Latin-1 编码的 `STRING`。
各次读取共用 15 秒时限和 256 KiB 额度。读到空内容或超限时停止。

启用文件共享后，浏览器可能把同一个链接同时放进网址列表和纯文本。原生
Wayland 剪贴板会把两种格式中一致的单条 HTTP 或 HTTPS 链接作为文字传送。
只有网址列表、两种内容不一致或列表中混有文件时，不会按链接传送。
若浏览器同时提供单条网页链接和图片，且没有提供纯文本，在文件和图片共享
均开启时，JWM 会读取同一选区中的图片，不会联网下载。已有纯文本即使为空
或与链接不一致，也不会改传图片。

文件可在两端的文件管理器里复制、粘贴。一次最多选择 4,096 个顶层文件或文件夹。
路径列表占用的内存最多为 256 KiB。URI 列表、GNOME 文件列表和纯文本三种
剪贴板格式合计也不能超过 256 KiB。接收端的暂存路径较长时，列表可能在
该端超限。此时可在同一连接里分批复制。文件内容另受文件额度和接收端暂存策略约束。
文件或图片还在传输时发起粘贴，JWM 最多等待 25 秒。若粘贴超时，请等传输完成后再手动粘贴。
在原生 Wayland 桌面上，若应用取消粘贴并关闭读取管道，JWM 可将名额让给新请求。
应用读取较慢时，JWM 会等管道可写再继续发送，同时仍可处理权限变更和断开连接。
收紧剪贴板权限并停用文件共享时，未完成的文件传输会取消。

桌面控制的按键会发往当前焦点，切换或裁剪画面不会隔离键盘和剪贴板。
需要只授权一个窗口时，使用[单窗口授权](remote-wayland-source.md)。

### 在两个桌面之间拖放文件

已加入中继的电脑可以直接从菜单开始一次共享。

1. 被控端按 **Super+R → Ctrl+J**，选择 **Share this desktop → Share one session… → Customize…**。
   打开 **Input**，在 **Clipboard…** 中选 **Text, images and files** 和允许的方向。
2. 选择 **Continue… → Whole desktop**。多屏时所有屏幕会合在一个固定画面中。
   默认仍只选一块屏幕。选 **Only …** 或可切屏的 **All displays** 时，
   可以按授权方向复制粘贴文件，不能拖放。设置了 `JWM_REMOTE_DRAG_FILES=0` 也会停用拖放。
3. 核对共享范围和方向，选择 **Share**。Wayland 被控端还要在本机按
   **Ctrl+Shift+F12** 确认，按 **Esc** 可拒绝。
4. 控制端选中连接，按 **F2 → Clipboard…**，设置文件传输和对应方向后再连接。
   这项设置会保存，双方都允许的方向才会生效。

被控端共享固定的完整桌面，双方允许指针控制和向被控端发送文件时，原生查看器标题会显示
**Drag files to host**。把文件或文件夹拖到远端文件管理器里松手即可复制。
停在画面上、松手时落在黑边、来源标记为私密或仅允许移动时，查看器不会读取文件列表。
按 **Ctrl+Super+Alt+F12** 停用文件共享时，原生查看器会停止读取文件列表，
取消尚未发出的拖放。已经送达的文件会保留。

被控端可以运行 x11rb、xcb 或新版 JWM Wayland。Wayland 被控端需要在本机确认
**Receive files by drag**，并使用支持复制的原生 Wayland 应用。接收期间切换或移动
目标窗口、本机键鼠介入或撤销共享都会取消投递。单屏裁剪、区域和可切屏共享不接收拖放。

从 x11rb、xcb 或新版 Wayland 被控端拖回本机时，需要让指针能移出查看器。
原生 Wayland 查看器可使用 **Input while focused**（省略 `--grab-input`），
也可使用无缝点击或悬停模式。看到标题中的 **Drag files out** 后，在远端
文件管理器中按住鼠标主键，拖出整个查看器，在本机原生文件管理器里松手。
可以按住 **Ctrl** 拖出。黑边仍在查看器内。
本机合成器用这次实体松手确定接收窗口，远端无法指定本机窗口或坐标。

Wayland 被控端需确认 **Send files by drag**，也可确认 **Send and receive files by drag**
双向拖放。只允许向控制端发送时，被控端加 `--clipboard-direction from-host`，
控制端使用 `--receive-clipboard=all`。只有在查看器中发起的拖动才能发回文件。
被控电脑上其他人用本机鼠标拖动的内容不会传出。

目标应用不接收拖放时，等传输完成后在目标文件夹粘贴。XWayland 应用、旧版合成器
和锁定指针的会话也可使用复制、粘贴。连接旧版被控端前可设置 `JWM_REMOTE_DRAG_FILES=0`。

## 使用硬件视频和单屏 DMA-BUF 采集

默认构建支持 JPEG。两端用 `--features remote-h264` 构建后，桌面连接可以
协商硬件视频。只想启用 H.264 时，被控端加 `--allow-h264`。需要固定使用
JPEG 时，控制端加 `--jpeg`。

在被控端先检查本机能否把采集缓冲区转成硬件编码器需要的格式。

```sh
jwm-remote doctor --viewer-backend wayland-desktop --probe-gpu-capture /dev/dri/renderD128
```

这一步用自建的测试图验证缩放、颜色转换和 H.264 编码，再用同一设备的
VA-API 解码器核对四种颜色。它只检查 Wayland 套接字的元数据，不连接合成器
或申请桌面共享。实际共享还需要合成器在该设备上支持相应的缓冲区。

连接前可以在控制端检查本机的硬件解码、缩放和合成器导入能力。

```sh
jwm-remote doctor --viewer-backend wayland-desktop --probe-gpu-present /dev/dri/renderD128
```

自检使用合成测试图，放大两倍后对比四处像素的颜色，并等待合成器确认接收
DMA-BUF。它不会创建窗口或读取桌面。需要指定套接字时加
`--viewer-wayland-display 名称`。单窗口查看器可用 `--viewer-backend wayland`。
实际显示结果仍以连接后的呈现统计为准。

如果固定共享一块完整屏幕，可以让被控端直接把 GPU 缓冲区交给 VA-API 编码。
整数和小数缩放都可以使用。例如，一块 2560×1440 的屏幕设置 125% 缩放时，
本地协议 v9 按 2560×1440 采集和定位指针。旧版按 2048×1152 的逻辑桌面定位。
从 DMA-BUF 回退到共享内存时，源画面尺寸和坐标系保持不变。
实际传输分辨率还受控制端窗口和双方设置的上限约束。

以下示例沿用前文的回环连接。把 `DP-1` 和两边的渲染节点分别换成
各自机器上 JWM 实际使用的设备。

```sh
# 被控端
JWM_REMOTE_GPU_CAPTURE=/dev/dri/renderD128 jwm-remote host --wayland-desktop --once \
    --monitor DP-1 --allow-h264 --allow-input --stats-json

# 控制端
JWM_REMOTE_GPU_PRESENT=/dev/dri/renderD128 jwm-remote connect 127.0.0.1 \
    --viewer-backend wayland-desktop --grab-input --stats-json
```

被控端仍需在实体键盘上确认输入。两边的 GPU 选项可单独使用。被控端的
`mode` 包含 `vaapi-resize/wayland-dmabuf` 时，VA-API 视频处理器负责将
XRGB 转成 NV12。如果驱动无法创建视频处理配置或上下文，JWM 会尝试用
GLES 完成转换。成功后显示 `gles-resize/wayland-dmabuf`。两种方式都用
VA-API 编码。控制端通过 GPU 显示时，`last_presentation_path` 为
`wayland-vaapi-dmabuf`。

区域、跨屏拼接、可切屏共享和显式 CPU 缩放继续使用普通采集路径。渲染节点
不匹配或不支持线性 XRGB8888 缓冲区时，启动时会回退。传输过程中若 GPU
采集失败，会从同一块获准的屏幕重新采集并切换到 JPEG。锁屏、撤销授权或
显示器布局变化仍会结束共享。

若两种转换都不可用，可以取消 `JWM_REMOTE_GPU_CAPTURE` 继续使用普通采集，
保留控制端已启用的硬件呈现。

## 让已授权的 X11 窗口跟随控制端大小

被控端在 x11rb 或 xcb 上用 `host --window XID --once --allow-window-resize`
单独授权一个窗口。Wayland 控制端可用 `connect 地址 --view-only --follow-source-size`
让这个窗口跟随本地窗口的逻辑尺寸，或改用 `--resize-source 800x600` 只调整一次。
此操作会改变被控电脑上实际的应用窗口大小，退出后不自动还原。常规桌面共享
不提供这个权限。详见[窗口尺寸跟随](remote-follow-source-size.md)。

## 切换工作区或临时遮住查看器

两端都更新后，原生桌面查看器在显示过首帧后可以留在其他工作区，也可以
被本地全屏应用遮住。失去焦点时会释放抓取，本地按键留给当前应用。返回时
等待新画面显示，再按原来的方式接管输入。等待期间不会把未显示的帧算作已显示。

查看器会在后台异步检查本地合成器是否仍能响应。检查期间会继续发送心跳，
被控端也能随时停止共享。检查必须在原有的 5 秒画面显示期限内收到回复。
切回查看器后，先前的检查回复会被忽略。

这项功能用于普通桌面连接。首次连接、切换画面、单窗口授权和源窗口尺寸调整
仍有各自的超时限制。对端版本较旧时，长时间遮挡仍可能导致连接结束。

## 网络中断后重连

默认不重试。直连或中继时，可以在控制端为本次连接指定重试次数，最多 5 次。
例如，以下命令使用点击接管，允许意外断线后重试 2 次。

```sh
jwm-remote connect HOST --grab-input --seamless-input=click --reconnect-attempts 2
```

连接意外中断且旧会话已清理完毕时，查看器重新认证并打开新窗口。等新画面显示后，
再次点击接管。若断线时正在抓取、等待抓取生效或仍按着远端按键或鼠标按钮，
不会自动重试。本次会话中主动释放抓取、收紧剪贴板权限或关闭窗口也会停止重试。

单窗口授权、调整源窗口大小、主动结束或撤销授权都不支持自动重连。
Wayland 被控端的一次性共享结束后，需要在被控端重新发起共享并确认所需权限。
如果重试时主机尚未就绪，请手动重新连接。

### 网络中断时保留只读窗口

只读且关闭剪贴板时，可以在等待重试期间保留窗口和最后一帧。

```sh
JWM_REMOTE_KEEP_WINDOW=1 jwm-remote connect HOST --view-only --reconnect-attempts 3
```

托管连接用 `jwm-remote session HOST --reconnect-attempts 3`，保持标准输入打开。
网络意外中断、旧连接清理完毕后，窗口保留原位置和最后一帧，标题显示
`Disconnected`。新连接需要重新认证，从主机的默认画面开始。等待时关窗可取消重试。

## 停止条件与排查

- 在被控端锁屏、切换虚拟终端、撤销授权、移除获准的显示器或改变它的布局，
  共享会结束。批准的键盘映射发生变化时也需要重新连接。
- 若标题显示 `Pointer only · Keyboard disabled`，检查两端的 XKB 布局和
  被控端日志中列出的键码，详见[键盘映射检查](remote-control.md#keyboard-layouts)。
  键盘不兼容时可用点击模式控制鼠标，悬停接管需要键盘和鼠标都可用。
- 窗口显示等待画面时，首帧仍在等待合成器的显示反馈，点击不会交给旧画面。
- 原生窗口需要 `wp_presentation`，抓取依赖快捷键抑制协议，限制指针还需要
  指针约束协议。面板使用 `zwlr_layer_shell_v1`，原生剪贴板使用 `ext-data-control-v1`。
- 单窗口模式显式使用 `--allow-wayland-popup-pointer` 时，如果在选窗前看到
  `native interactive popup v2 unavailable`，请检查被控端 JWM 版本和合成器加载的
  `libwayland-server` 是否支持[动态全局对象过滤](remote-popup-interaction.md)。
  更新后重新登录 JWM。整桌面共享不依赖这项弹窗控制能力。
- 使用 `--viewer-backend wayland` 时，[单窗口查看器](remote-wayland-viewer.md)
  会先准备本地窗口，再连接被控端。只读、键盘、指针、联合控制、文本和弹窗点击
  都遵循这个顺序。若本地窗口初始化失败，这次尝试不会占用对方的一次性共享。
  可在对方仍等待连接时更正 `--viewer-wayland-display` 后再试。
- 单窗口弹窗控制还需查看端显式指定 `--viewer-backend wayland --wayland-popup-pointer`。
  等标题显示 `Popup pointer: Ready (one click)` 后，在同一帧上轻点左键，按住时间需短于
  250 毫秒。即使画面和鼠标都静止，按住超时也会出现松键提示。
  若显示 `Release left button`，请先松开左键。显示 `Waiting for click result` 时，点击仍在
  等待主机确认。显示 `Last click not delivered` 时，上次点击未送达，等再次就绪后看准目标
  再点一次。刷新打断的点击不会自动重放。
- 在弹窗点击模式下，应用收到主窗口点击后，主机会留出至少 100 毫秒让菜单绘制，
  再采集下一帧。请等菜单出现且再次显示就绪后再点击。选中菜单项时，主机最多等待
  125 毫秒接收关闭通知，收到后立即处理。画面有效期和 30 秒授权期限保持不变。
- 若菜单关闭时提示 `popup click delivered to native recipient`，
  点击已送达应用，授权已结束。即使查看端退出码为 1，也应先检查应用中的实际结果，
  以免重复操作。首帧显示过慢也可能导致会话结束，需要重新发起并授权。
- `--wayland-select` 和 `--viewer-backend wayland` 继续使用各自的单窗口协议。
  原生桌面共享仅用于当前前台会话。SSH 也不能跳过本地确认。
  原生后端不提供登录后自动共享、锁屏控制或 XEmbed 嵌入。
