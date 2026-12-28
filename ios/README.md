# JWM Remote for iPhone and iPad

原生 SwiftUI 客户端，支持 iOS 17 和 iPadOS 17 及以上版本。它直接使用 JWM 的手机共享 HTTPS 接口，无需改动电脑端服务或安装额外的中继。仅适用于桌面共享。终端标签共享使用另一套协议。

## 安装

1. 在 Mac 上用 Xcode 16 或更高版本打开 `JWMRemote.xcodeproj`，选择 **JWMRemote** 方案。项目只使用 Apple 系统框架。
2. 在 **JWMRemote → Signing & Capabilities** 中保留自动签名，选择自己的开发团队。如果默认 Bundle Identifier 已被使用，请改为自己的唯一标识。
3. 连接 iPhone 或 iPad，按系统提示打开开发者模式。选择该设备并按 **⌘R**。首次扫码允许相机权限，首次局域网连接允许本地网络访问。模拟器可手动输入地址。

## 第一次连接

1. 在 JWM 电脑端按 **Alt+R**，打开 **Remote Control**，按 **Ctrl+P** 选择 **Share with phone**。同一个可信网络选 **Trusted Wi-Fi**，跨网络选 **Internet relay**。选择屏幕和权限，默认仅查看。Wayland 需要按桌面提示在本机确认控制权限。
2. 在 App 内点「扫描二维码」。临时会话按提示填写 8 位配对码，包括开头的零。也可以手动输入完整 HTTPS 地址和配对码。不要转发邀请二维码、配对码或含有 `#pair=` 的链接。
3. 如果 App 提示核对证书，逐位比对电脑上显示的 64 位 SHA-256 指纹。只有完全一致时才继续。地址、证书或设备有疑问时取消连接。中继密钥始终留在电脑端。
4. 公网持久配对成功后，电脑会出现在首页。下次在电脑端重新共享或启用自动连接后，点电脑名即可重连。若 Safari 已经配对，请在电脑端通过 **Add browser** 给 App 生成新二维码或 8 位 Browser code。使用 Browser code 时手动填写以 `/connect` 结尾的地址。

详见 [JWM 手机共享指南](../docs/remote-phone.zh-CN.md)。也可在已登录的 JWM 桌面终端运行以下命令进行局域网试用。默认只读，需要控制时加上 `--allow-input`。

```sh
jwm-remote phone --gui --allow-lan
```

## 使用与权限

- 点电脑名查看会话信息、设备 ID 和省流量开关。双指捏合可放大至 5 倍。放大后双指平移，点倍率还原。缩放时优先请求高清 JPEG，省流量模式除外。
- 允许控制时，轻点单击，长按右击，单指拖动，原始倍率下双指上下滚动。点「直触」切换成触控板，滑动移动准星，轻点点击。
- 点「键盘」编辑并发送一行文字，支持手机输入法。发送文字不会附带回车。特殊键可单独发送。键盘操作作用于电脑当前聚焦的窗口，可能在其他显示器上。
- 「快捷键」包含常用组合键、电脑公布的 JWM 操作和授权后可用的文字剪贴板。只有主动操作才传输剪贴板文字，每次最多 32 KiB。
- 切换至后台会清空画面并暂停刷新，返回后等新画面解码完成才允许操作。超时后请重新连接。断网时不会重发未确认的输入，请先核对电脑画面。
- 右上角电源按钮断开本次会话。首页移除电脑只删除本机的配对密钥和地址。要撤销授权，请在电脑端 **Remote Control → Ctrl+D** 中根据设备 ID 移除对应配对。
- 当前版本使用 JPEG 画面刷新，显示电脑端选定的共享区域。多屏单独切换、视频串流、声音、文件传输、远程唤醒与锁屏解锁请使用网页端。

## 数据存放

只连接用户指定的 HTTPS 地址，要求 TLS 1.3，拒绝重定向。持久配对按连接地址和机器标识隔离签名身份，使用本机钥匙串，有 Secure Enclave 时由其签名。已核对的持久配对证书指纹也存于钥匙串。电脑名和去除邀请信息的固定地址保存在本机偏好设置中。App 不持久保存配对码、邀请、会话令牌、输入内容或桌面图像。

## 开发与验证

- `JWMRemote/Network` 对应 `tools/phone/http.rs`、`device.rs` 和 `session.rs`。触控坐标按桌面图像归一化，由 `Display/DesktopSurface.swift` 统一处理。图标由 `tools/phone/icon.svg` 导出。
- 在 Xcode 选择可用的 iPhone 模拟器并按 **⌘U**。命令行可用下列方式，设备名按本机实际情况选择。仓库中的 `.github/workflows/ios-remote.yml` 也可运行这些测试。
- 原生测试使用模拟会话和测试专用标识。发布前还需在真机上检查相机、本地网络授权、自签名指纹、局域网临时会话及中继重连。分别验证只读和可控权限、横竖屏切换、断网恢复、后台暂停及电脑端撤销。

```sh
xcrun simctl list devices available
xcodebuild test -project JWMRemote.xcodeproj -scheme JWMRemote \
  -destination 'platform=iOS Simulator,name=iPhone 16'
```
