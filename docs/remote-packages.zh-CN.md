# 安装 JWM Remote 独立包

电脑端用 `jwm-desktop.zip`，服务器端用 `jwm-relay.zip`。两份包都不含密钥、个人配置和手机配对。请选择匹配目标机器架构及运行库的构建。请通过可信渠道接收文件并核对打包方提供的 SHA-256。校验文件中的文件名相对于**执行命令的当前目录**。

两端都需要 Python 3 来解包。Ubuntu 上若提示缺少 `libxkbcommon.so.0` 或 `libstdc++.so.6`，请分别安装 `libxkbcommon0` 或 `libstdc++6`。若提示 `GLIBC_… not found` 或 `Exec format error`，请改用与目标机兼容的构建。安装器会先试运行新程序，此时原程序仍可使用。

## 控制端或被控电脑

将 `jwm-desktop.zip` 和 `jwm-desktop.zip.sha256` 放入同一目录，用日常桌面用户运行。无需 sudo。在文件管理器里打开两份文件所在的目录，右键选择“在终端打开”。如果只复制了这两个文件到下载目录，也可以先运行 `cd "$HOME/Downloads"`。若收到完整的 `JWM-Remote-…` 文件夹，请进入该文件夹再执行。

```bash
sha256sum -c jwm-desktop.zip.sha256 &&
work=$(mktemp -d) &&
python3 -I -m zipfile -e jwm-desktop.zip "$work" &&
python3 -I "$work/desktop/install-remote-desktop.py"
```

程序安装在 `~/.local/bin/jwm-remote`，旧版会备份到终端显示的位置。程序菜单中已有的个人启动项会保留。安装不启动共享，不改动密钥或系统服务。运行中的旧会话可正常结束。升级后请关闭旧的 Remote Control 面板再重开。若已有后台服务使用其他绝对路径，请先确认它指向的程序再安排升级。

支持终端配对的新版还提供 **五终端手机远控** 和命令行向导 `~/.local/bin/jterm-phone`。安装器保留已有的同名启动项和脚本。已启用手机桌面自动连接时，可用相同的 HTTPS 入口单独配对终端。详见[手机操作五终端](terminal-remote.zh-CN.md)。桌面包只包含连接工具，五款终端应用需要另行安装带有手机支持的版本。

在 JWM X11 中按 **Alt+R**，搜索 **Remote Control** 并打开应用。若出现两条结果，优先选择应用。旧版桌面的设置项、Super+R 或 Shell Hub 可能仍指向随系统安装的旧程序。登录后自动共享需要单个可识别的 JWM X11 会话及 systemd 用户服务。其他 X11 桌面可从应用菜单启动，也可直接运行以下命令。

```bash
"$HOME/.local/bin/jwm-remote" pick
```

- 新增一台被控电脑，控制端有空闲的手机自动连接入口时可以按 **Ctrl+J → Quick invite…**。新电脑复制邀请码，在主面板按 **Ctrl+V**。也可以在控制端按 **Ctrl+J → Invite a new desktop…**，在新电脑按 **Ctrl+J → Join as a desktop…**，先试 **Share one session…**。加密邀请和密码请分开传递。
- 按 **Ctrl+D** 统一管理连接、手机浏览器权限和唤醒目标。使用电脑声音时，被控端需要 `pactl` 和 `parec`，桌面控制端需要 `paplay`。在 Ubuntu 上可从 `pulseaudio-utils` 安装。
- 要换控制端，在旧机按 **Ctrl+B**，在新机按 **Ctrl+R**。只转移一台连接可选 **Ctrl+J → Back up one connection…**。
- 手机控制电脑，在电脑按 **Ctrl+P → Test phone relay…**。检查通过后选择 **Internet relay**，核对权限，扫码后收藏手机浏览器的连接页面。已有配对用原方式启动一次后，可用 **Reopen**。
- 按 **F5** 检查电脑状态，**F2** 诊断一台电脑，**Ctrl+Enter** 临时只读，**F1** 查看快捷键。

## 已有中继升级

升级服务程序会断开当前中继上的会话。请选择空闲时段。只新增普通被控电脑或换控制端，无需重启中继。已使用新版服务且只需添加手机端口时，请直接编辑手机入口文件并重新载入。

用云平台网页终端时，将 `jwm-relay.zip` 和 `jwm-relay.zip.sha256` 上传到登录账号的主目录。使用 SSH 时也可上传这两个文件。不要上传桌面密钥、邀请、备份、手机配对或桌面端的 TLS 私钥。

```bash
cd "$HOME" &&
sha256sum -c jwm-relay.zip.sha256 &&
work=$(mktemp -d) &&
python3 -I -m zipfile -e jwm-relay.zip "$work" &&
sudo bash "$work/relay/install-remote-relay.sh"
```

检查服务已经启动，并确认自定义端口和启动参数保持原样。

```bash
systemctl is-active jwm-remote-relay
systemctl show jwm-remote-relay -p ExecStart -p ExecReload --no-pager
```

安装脚本适用于标准的 `jwm-relay` 系统账号和 `/etc/jwm-relay/relay.key`，已有密钥会保留。首次安装请先按部署指南生成中继密钥，安全地放入解包后的 `relay` 目录再执行安装脚本。若实际启动命令仍只有 `--phone-id`、`--phone-listen`，原端口可继续使用。需要热加载时请按部署指南迁移。脚本不会修改安全组或防火墙。

若升级后服务无法启动，安装脚本会尝试恢复原程序、服务文件和此前运行中的服务。若旧服务也无法恢复，终端会打印保留的备份目录。先查看 `sudo journalctl -u jwm-remote-relay -n 40 --no-pager`，保留备份，处理报错后再升级。

## 操作指南

- [加入新电脑和换机](remote-onboarding.zh-CN.md)
- [公网中继部署与热加载](remote-relay-server.zh-CN.md)
- [手机配对和操作](remote-phone.zh-CN.md)

两个压缩包内的 `docs` 目录都包含本版本的离线指南。编译依赖和仓库内的工程参考链接需联网查看。

## 从源码打包

在 JWM 仓库根目录执行下列命令。生成的包使用本次构建的架构和运行库，若服务端需要不同的程序，可在第二条命令后添加 `--server-binary 路径`。

```bash
cargo build --locked --release --no-default-features --features remote-direct --bin jwm-remote
python3 scripts/package-remote.py target/release/jwm-remote --output-dir "$HOME/Downloads"
```

`remote-direct` 包含 `remote-x11` 和手机局域网 WebRTC 支持。手机视频使用随构建编译的 OpenH264。x86 主机建议先装 NASM 以启用汇编优化。没有启用局域网加速时，手机仍可使用原 HTTPS 中继。
