# 用一台 Ubuntu 服务器连接两台异地电脑

两台电脑分别主动连接同一台中继。只有中继需要公网地址，家里和办公室的路由器都不用做端口转发。屏幕和输入数据在两台电脑之间端到端加密，流量经过中继，选服务器时要考虑两端延迟、带宽和流量费用。

下面用 **Ubuntu Server 24.04 x86_64**，公网 IPv4 示例为 `203.0.113.10`，登录账号为 `ubuntu`。请替换成自己的地址和账号。中继直接使用 TCP，不需要域名、Nginx 或图形界面。

使用手机控制电脑时，可在同一个中继服务上[启用手机入口](#手机公网中继)。只部署手机共享时，按下方第 1、2 步安装中继，跳过 `desktop.key` 的生成和分发，再启用手机入口。

## 控制端换机

已有一台电脑能通过中继连接其他桌面时，只需要备份一次。旧控制端和新控制端都要安装带备份功能的 JWM。中继服务器和被控端不用升级或重启。

1. **旧电脑**打开 Remote Control（也可运行 `jwm-remote pick`），点 **Back up** 或按 **Ctrl+B**。检查连接列表，输入两次至少 12 个字符的独立密码。备份默认保存在下载目录。
2. 将 **`.jwmremote` 文件**复制到新电脑的下载目录。密码请分开保管。拿到文件和密码的人可以用里面的密钥连接桌面。
3. **新电脑**打开 Remote Control，点 **Restore** 或按 **Ctrl+R**，选择文件并输入密码。核对中继地址、设备名和控制权限，点击 **Restore** 确认。随后直接选电脑连接即可。

同一份备份可重复使用。更换密钥、修改中继地址或新增电脑后，请重新备份。每份备份包含同一个中继下已保存的全部桌面连接，不包含 SSH、局域网连接和仅在历史记录里出现的设备。新连接默认关闭剪贴板共享。恢复不会开启本机的被控服务，也不会覆盖已有的其他中继、密钥或同名不同目标的配置。

也可以在终端完成换机。密码按提示输入，命令里不用写密码。

```bash
# 旧电脑
jwm-remote backup desktops.jwmremote

# 将文件复制到新电脑后执行
jwm-remote restore desktops.jwmremote
jwm-remote pick
```

有多个中继时，在备份命令中加 `--relay 主机:端口`。离线恢复可加 `--offline`。恢复后显示的在线状态表示设备已在中继注册，实际连接时才会验证桌面密钥。忘记备份密码时，可回到仍能连接的电脑重新导出。

## 日常连接

在新版 JWM X11 按 **Super+R** 打开 Remote Control。已有快捷键和组合键前缀会保留。也可以从应用启动器打开，或运行 `jwm-remote pick`。

- 默认先显示已保存的电脑。按 **Tab** 切换到最近记录或工具，直接输入可搜索所有列表。按 **Esc** 清空搜索，再按一次关闭。
- **Relay reachable** 只说明中继端口可达。按 **F5** 会用中继密钥检查已保存的设备。**Online** 表示设备 ID 已注册，也可能正在使用中。**Offline** 表示这个 ID 当前空闲。**Unverified** 表示检查未完成。连接时才会验证桌面密钥。
- 选中电脑后按 **Enter** 或双击连接。只想看一眼时按 **Ctrl+Enter**，本次会话禁用键鼠控制和剪贴板，原有设置保留。
- 按 **F2** 查看详情、重命名或移除已保存的连接。移除要再次确认，保留密钥和历史记录，不影响被控端。
- 按 **Ctrl+N** 添加连接。已有默认中继、对应桌面密钥的电脑会列出尚未保存的设备 ID，选择后确认名称即可。也可以选 **Internet relay** 直接填设备 ID。新机器缺少密钥时，先用 **Ctrl+R** 恢复备份。

## 多显示器和切屏

**在被控端设置一次**。如果已经用 `jwm-remote autostart install` 安装了中继共享服务，打开 Remote Control（`jwm-remote pick`），搜索并选择 **Shared displays**，按需选择共享范围。

- **Only 屏幕名** 只共享指定屏幕。拔掉这块屏幕后不会自动改成共享整个桌面。
- **All displays** 自动识别所有屏幕，默认从主屏开始。多屏时还可以查看合并桌面。
- **Whole desktop** 将整个桌面合成一幅画面。

点击 **Apply** 前请核对共享范围和程序路径。正在运行的共享服务会重启，当前连接会断开。中继、密钥、键鼠和剪贴板设置会保留。已停止的服务不会自动启动。增减显示器后，请重启被控端的共享服务，让它重新识别屏幕。

**在控制端切屏**。连接后把鼠标移到远程窗口顶部中央，点击 **Displays**，然后选择屏幕或合并桌面。也可以在窗口内按 **Super+Shift+R** 轮换，或用 **Ctrl+Super+Shift+F12**。切换后点击画面继续控制。普通中继连接会按设备记住上次成功显示的选择。重新连接时，如果只有一个已授权选项与记录完全匹配，就会从默认屏切过去。

两端使用支持此功能的 X11 版本，中继服务器无需改动。若被控端是自己编写的启动命令或服务，在原 `jwm-remote host` 命令中加上 `--share-all-monitors` 并重启。保留 `--monitor 名称` 可指定首屏，去掉则自动选主屏。此选项会共享所有屏幕，不能与区域或其他额外授权同时使用。只想共享部分屏幕时，继续使用 `--monitor` 和 `--share-monitor`。

新安装且已完成 `enroll` 的被控端可以直接执行

```bash
jwm-remote autostart install --allow-input --share-all-monitors
```

## 1. 在一台可信电脑上准备文件

从 JWM 仓库根目录执行。已有支持 `relay` 的对应架构构建时，可以跳过编译。下面的命令要求本机已满足 [JWM 编译依赖](../README.md#build-and-verify) 且与服务器的架构和运行库兼容。不同架构或较旧的服务器请在匹配的环境中构建服务端。

```bash
cargo build --locked --release --bin jwm-remote
install -Dm755 target/release/jwm-remote target/remote-relay/jwm-remote
cargo build --locked --release --no-default-features --features remote-x11 \
  --bin jwm-remote --target-dir target/remote-relay/build
install -Dm755 target/remote-relay/build/release/jwm-remote target/remote-relay/server/jwm-remote
```

**只在一台电脑上生成一次**。已有对应密钥时沿用原文件。`keygen` 不会覆盖现有文件。

```bash
R=./target/remote-relay/jwm-remote
D="$HOME/.config/jwm/remote"
install -d -m 700 "$D"
"$R" keygen --output "$D/relay.key"
"$R" keygen --output "$D/desktop.key"
```

| 文件 | 公网中继 | 被控电脑 | 控制电脑 |
| --- | --- | --- | --- |
| `relay.key` 用于接入中继 | 需要 | 需要 | 需要 |
| `desktop.key` 用于桌面认证 | **禁止上传** | 需要 | 需要 |

通过可信渠道把两份密钥复制到另一台电脑的同一用户目录下。两端都应由运行 `jwm-remote` 的用户持有文件，权限为 `600`。每台被控电脑使用独立的 `desktop.key`。

## 2. 上传中继并启用开机自启

在刚才的电脑上执行。核对 SSH 主机指纹，上传时只选择 `relay.key`。

```bash
VPS=ubuntu@203.0.113.10
ssh "$VPS" 'install -d -m 700 "$HOME/jwm-relay"'
scp target/remote-relay/server/jwm-remote packaging/jwm-remote-relay.service \
  packaging/install-remote-relay.sh "$D/relay.key" "$VPS:jwm-relay/"
ssh "$VPS"
```

登录服务器后执行以下命令。安装脚本创建独立的 `jwm-relay` 系统账号，把密钥装到 `/etc/jwm-relay/relay.key`，以该账号启动 [systemd 服务](../packaging/jwm-remote-relay.service)。

```bash
cd "$HOME/jwm-relay"
sudo apt-get update && sudo apt-get install -y libxkbcommon0
sudo bash ./install-remote-relay.sh && rm -- ./relay.key
systemctl is-enabled jwm-remote-relay
systemctl is-active jwm-remote-relay
ss -lnt | grep ':48221'
```

预期依次看到 `enabled`、`active`、`0.0.0.0:48221`。上传目录里的临时密钥副本在安装成功后删除。

在云厂商安全组为中继放行入站 **TCP 48221**，保留原来的 SSH 管理规则。两端出口 IP 固定时，建议把来源限制为这两个 IP。执行 `sudo ufw status`，若 UFW 已启用，也需放行此端口，例如 `sudo ufw allow 48221/tcp`，或按来源 IP 添加规则。参见 [Ubuntu 防火墙说明](https://ubuntu.com/server/docs/how-to/security/firewalls/)。

## 手机公网中继

升级服务器和被控电脑的 `jwm-remote`，在服务器上用 `/usr/local/libexec/jwm-remote-relay relay --help` 确认已有 `--phone-listen`。手机入口默认关闭。如需启用，运行 `sudo systemctl edit jwm-remote-relay`，为上面的标准服务添加以下配置。已有自定义监听地址或密钥路径时保留原值。

```ini
[Service]
ExecStart=
ExecStart=/usr/local/libexec/jwm-remote-relay relay --listen 0.0.0.0:48221 --relay-key-file /etc/jwm-relay/relay.key --phone-listen 0.0.0.0:8443 --phone-id home
```

重启会断开现有连接。选择合适的时间运行 `sudo systemctl restart jwm-remote-relay`。在云安全组和主机防火墙中为手机放行入站 TCP 8443，电脑仍使用 TCP 48221。每个手机入口绑定一台机器和一个固定 HTTPS 端口，与桌面连接标识分开管理。请勿在 8443 端口上配置 HTTP 代理或终止 TLS。

**多机配置**。同一台服务器可以同时接入多台电脑。用下面这行替换上面的第二条 `ExecStart`，并额外为手机放行 TCP 8444。按出现的顺序一一匹配 ID 和监听地址。每台电脑打开对应机器的共享后，手机扫描各自的二维码。已有单入口服务可以继续使用原配置。

```ini
ExecStart=/usr/local/libexec/jwm-remote-relay relay --listen 0.0.0.0:48221 --relay-key-file /etc/jwm-relay/relay.key --phone-listen 0.0.0.0:8443 --phone-id home --phone-listen 0.0.0.0:8444 --phone-id gz-office
```

在被控电脑的 X11 会话中打开 **Remote Control → Share with phone… → Internet relay**，选择机器 ID 和权限。也可以运行以下命令。第二台电脑把 `home` 换为 `gz-office`。


```bash
jwm-remote phone --relay home@203.0.113.10:48221 \
  --relay-key-file "$HOME/.config/jwm/remote/relay.key" --remember --allow-input
```

只读时省略 `--allow-input`。保持电脑共享运行，按[手机配对指南](remote-phone.zh-CN.md#开始配对)扫码、核验证书并收藏连接后的页面。下次用同一浏览器打开书签即可。去掉 `--remember` 可继续使用一次性 PIN。证书和私钥留在电脑上。手机无需密钥文件。若要关闭手机入口，移除上述覆盖配置，重启服务并收回所有手机端口的入站规则。

## 3. 在两台电脑上连接

把桌面版 `target/remote-relay/jwm-remote` 也复制到另一台兼容电脑。以下命令在各自的**图形会话**里执行，假设当前目录里有新版 `jwm-remote`。在本地仓库里可先执行 `cd target/remote-relay`。以下示例适用于 X11。

**先在被控电脑上运行**，等到显示 `registered at relay`，保持进程运行。

```bash
D="$HOME/.config/jwm/remote"
./jwm-remote host --relay home@203.0.113.10 \
  --relay-key-file "$D/relay.key" --key-file "$D/desktop.key" --allow-input
```

**再在控制电脑上运行**，点击窗口抓取键鼠，按 **Ctrl+Super+F12** 释放。

```bash
D="$HOME/.config/jwm/remote"
./jwm-remote connect --relay home@203.0.113.10 \
  --relay-key-file "$D/relay.key" --key-file "$D/desktop.key" --grab-input
```

`home` 是双方约定的设备标识，区分大小写。只查看时，被控端去掉 `--allow-input`，控制端把 `--grab-input` 换为 `--view-only`。也可在控制端运行 `./jwm-remote pick`，选择 **Add connection… → Internet relay**，填写相同的路由和两个密钥路径。更多选项见 [Internet relay](remote-control.md#internet-relay)。

## 4. 验证公网链路

在装有 `xvfb`、`xdotool`、`python3-xlib` 和 `python3-psutil` 的一台 Linux 电脑上，从仓库根目录运行。把 `relay.example.org:48221` 换成自己的中继地址，无需填写设备标识。

```bash
python3 -B scripts/test-remote-relay.py target/remote-relay/jwm-remote \
  --external-relay relay.example.org:48221 \
  --relay-key-file "$HOME/.config/jwm/remote/relay.key" --require-public
```

脚本在本机启动两个独立的虚拟桌面，生成临时设备标识和桌面密钥，依次测试只读和键鼠控制。两端必须连到同一公网 IP 和端口。脚本读取查看器中的实际像素，检查只读时被控端收不到输入、控制时能收到鼠标移动和按键按下及释放，并确认断开后被控端能重新注册。它不会访问日常桌面、打开剪贴板或重启中继。

两轮都应显示 `public=True` 并通过。此测试覆盖从当前网络到中继的往返，异地电脑所在网络的可达性需在当地验证。省略 `--require-public` 可测试内网中继。

## 维护与排查

- **连不上服务器**。在两台电脑上分别用 `nc -vz -w 5 203.0.113.10 48221` 检查 TCP 是否可达。超时先查公网地址、安全组、主机防火墙和客户端网络出口。
- **服务启动失败**。在服务器执行 `sudo journalctl -u jwm-remote-relay -n 50 --no-pager`。检查文件属主、权限和 `ldd /usr/local/libexec/jwm-remote-relay` 是否缺少运行库。
- **端口可达但无法配对**。确认被控端已注册、两端路由完全相同、三处的中继密钥一致、两处的桌面密钥一致且与中继密钥不同。每个设备标识同时只接待一个控制端。
- **高延迟下配对后连不上桌面**。配对后桌面认证和能力协商需要多次往返。请把两端的 `jwm-remote` 都更新到支持中继桌面协商 8 秒时限的版本。直连仍为 5 秒。若画面或输入持续延迟，优先选择到两端往返延迟都较低的中继。
- **鼠标可用，键盘不可用**。如果看到 `X11 keymaps differ`，请等远程画面出现后关闭窗口，再连接一次。新版被控端能识别 XKB 2.35 和 2.41 默认 PC 映射中虚拟键 203、204 的差异。连接旧版被控端时，控制端会按目标记住选择，在下次手动连接时尝试另一种映射。断线自动重连沿用本次选择。若仍然只能使用鼠标，请查看被控端日志中列出的键码，核对实际按键和修饰键的映射。详见[键盘映射检查](remote-control.md#keyboard-layouts)。
- **输入过程中键盘映射发生变化**。新版被控端只转发连接时两端都已绑定且含义一致的按键。输入工具临时占用空闲键码不会中断连接。若原有共用按键被删除或改绑，请确认两端布局一致后重新连接。
- **升级服务端**。只重新上传程序、服务文件和安装脚本，执行 `sudo bash ./install-remote-relay.sh`。安装脚本会保留已安装的密钥，重启服务会中断现有会话。
- **停用中继**。执行 `sudo systemctl disable --now jwm-remote-relay`，并撤销安全组和防火墙中为中继添加的规则。
