#if os(iOS)
import SwiftUI

struct DesktopView: View {
    @ObservedObject var session: DesktopSession
    let close: (String) -> Void
    @Environment(\.scenePhase) private var phase
    @FocusState private var editing: Bool
    @State private var typing = false
    @StateObject private var pointer = TrackpadController()
    @State private var pad = false
    @State private var immersive = false
    @State private var confirming = false
    @State private var details = false
    @State private var showingFiles = false

    var body: some View {
        VStack(spacing: 0) {
            if !immersive && !typing { header }
            ZStack {
                Color.black
                if let image = session.image {
                    DesktopSurface(image: image, control: session.canSend, zoom: $session.zoom,
                                   trackpad: pad, pointer: pointer, send: session.send)
                        .id(session.monitor?.id)
                } else {
                    VStack(spacing: 16) {
                        ProgressView()
                        Text(session.status).font(.subheadline).foregroundColor(Ink.muted)
                    }
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .overlay(alignment: .topTrailing) {
                if immersive {
                    Button { immersive = false } label: {
                        Image(systemName: "arrow.down.right.and.arrow.up.left")
                            .frame(width: 46, height: 46).background(.black.opacity(0.64), in: Circle())
                    }.padding(8).accessibilityLabel("退出全屏")
                }
            }
            .overlay(alignment: .bottom) {
                if !session.notice.isEmpty {
                    Text(session.notice).font(.subheadline)
                        .padding(12).background(.black.opacity(0.85), in: RoundedRectangle(cornerRadius: 14))
                        .padding(8).allowsHitTesting(false)
                }
            }
            if !immersive {
                if typing && session.canSend {
                    composer
                } else {
                    if pad && session.canSend { padBar }
                    toolbar
                }
            }
        }
        .background(Ink.background)
        .statusBarHidden(immersive)
        .onAppear { if phase == .active { session.resume() } }
        .onChange(of: session.ended) { _, reason in
            if let reason { close(reason) }
        }
        .onChange(of: session.canSend) { _, allowed in
            if !allowed { editing = false; typing = false }
            if !session.control { pad = false }
        }
        .confirmationDialog("结束本次连接？", isPresented: $confirming, titleVisibility: .visible) {
            Button("断开连接", role: .destructive) { close("") }
            Button("取消", role: .cancel) {}
        } message: {
            Text(session.grant.remembered == nil ? "临时连接断开后，需要在电脑上重新发起共享。" : "将保留已保存的配对。")
        }
        .sheet(isPresented: $showingFiles) {
            FileTransferView(session: session)
        }
        .sheet(isPresented: $details) {
            SessionDetails(session: session).presentationDetents([.medium, .large])
        }
    }

    private var header: some View {
        HStack(spacing: 6) {
            Button { details = true } label: {
                HStack(spacing: 8) {
                    Circle().fill(session.ready ? Ink.accent : Ink.warning).frame(width: 8, height: 8)
                    Text(session.grant.remembered ?? session.host)
                        .font(.headline).lineLimit(1).truncationMode(.middle)
                    Image(systemName: "info.circle").foregroundColor(Ink.muted)
                }.frame(minHeight: 44)
            }
            Spacer(minLength: 0)
            if session.control && session.grant.audio {
                Button { session.setAudio(!session.audioEnabled) } label: {
                    Image(systemName: session.audioEnabled ? "speaker.wave.2.fill" : "speaker.slash")
                        .foregroundColor(session.audioEnabled ? Ink.accent : Ink.muted)
                        .frame(width: 44, height: 44)
                }
                .disabled(!session.canSend)
                .accessibilityLabel(session.audioEnabled ? "关闭电脑声音" : "播放电脑声音")
                .accessibilityValue(session.audioStatus)
            }
            if !session.monitors.isEmpty { displayMenu }
            Text(session.control ? "可控制" : "仅查看")
                .font(.caption.bold()).foregroundColor(Ink.accent)
                .padding(.horizontal, 9).padding(.vertical, 5).background(Ink.panel, in: Capsule())
            Button { confirming = true } label: {
                Image(systemName: "power").font(.headline).foregroundColor(Ink.warning)
                    .frame(width: 44, height: 44)
            }.accessibilityLabel("断开连接")
        }.padding(.leading, 16).padding(.trailing, 6).padding(.vertical, 4)
    }

    private var displayMenu: some View {
        Menu {
            Button {
                session.selectMonitor(nil)
            } label: {
                Label("全部屏幕", systemImage: session.monitor == nil ? "checkmark" : "display.2")
            }
            ForEach(session.monitors) { item in
                Button {
                    session.selectMonitor(item)
                } label: {
                    let name = "\(item.id + 1) · \(item.name)  \(item.width) × \(item.height)"
                    Label(name + (item.primary ? " · 主屏" : ""),
                          systemImage: item == session.monitor ? "checkmark" : "display")
                }
            }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: "display.2")
                if let monitor = session.monitor {
                    Text("\(monitor.id + 1)/\(session.monitors.count)").monospacedDigit()
                } else {
                    Text("切屏")
                }
            }.font(.subheadline).foregroundColor(Ink.accent).frame(minWidth: 44, minHeight: 44)
        }.disabled(!session.ready)
        .accessibilityLabel("切换显示器，当前" + (session.monitor?.name ?? "全部屏幕"))
    }

    private var padBar: some View {
        HStack(spacing: 4) {
            Button("左键") { pointer.perform(.left) }
            Button("双击") { pointer.perform(.double) }
            Button("右键") { pointer.perform(.right) }
            Button {
                pointer.perform(.drag)
            } label: {
                Text(pointer.dragArmed ? "取消" : "拖动")
                    .foregroundColor(pointer.dragArmed ? Ink.background : Ink.accent)
                    .frame(minWidth: 44, minHeight: 44)
                    .background(pointer.dragArmed ? Ink.accent : Color.clear, in: RoundedRectangle(cornerRadius: 10))
            }.accessibilityHint("按下后单指滑动拖动，抬手松开")
            Button { pointer.perform(.scrollUp) } label: {
                Image(systemName: "chevron.up")
            }.accessibilityLabel("向上滚动")
            Button { pointer.perform(.scrollDown) } label: {
                Image(systemName: "chevron.down")
            }.accessibilityLabel("向下滚动")
        }
        .font(.subheadline.weight(.semibold))
        .buttonStyle(PadButtonStyle())
        .padding(6)
        .background(Ink.panel)
    }

    private var toolbar: some View {
        HStack(spacing: 0) {
            Button { session.zoom = session.zoom > 1 ? 1 : 2.5 } label: {
                tool(session.zoom > 1 ? "minus.magnifyingglass" : "plus.magnifyingglass",
                     "\(Int(session.zoom * 100))%")
            }.accessibilityLabel(session.zoom > 1 ? "还原视图" : "放大画面")
            if session.control {
                Group {
                    Button { pad.toggle() } label: {
                        tool("hand.draw", pad ? "触控板" : "直触", selected: pad)
                    }.accessibilityLabel(pad ? "切换到直触" : "切换到触控板")
                    Button { typing = true } label: {
                        tool("keyboard", session.draft.isEmpty ? "键盘" : "草稿", selected: !session.draft.isEmpty)
                    }
                    Menu {
                        Section("常用") {
                            key("退出", "Escape")
                            key("切换焦点", "Tab")
                            key("回车", "Enter")
                            key("退格", "Backspace")
                        }
                        Menu("编辑") {
                            key("全选", "Ctrl+A")
                            key("复制", "Ctrl+C")
                            key("粘贴", "Ctrl+V")
                            key("撤销", "Ctrl+Z")
                            key("查找", "Ctrl+F")
                            key("保存", "Ctrl+S")
                            key("删除", "Delete")
                        }
                        Menu("移动") {
                            key("行首", "Home")
                            key("行尾", "End")
                            key("上一页", "PageUp")
                            key("下一页", "PageDown")
                            key("上一词", "Ctrl+ArrowLeft")
                            key("下一词", "Ctrl+ArrowRight")
                        }
                        Menu("终端") {
                            key("复制", "Ctrl+Shift+C")
                            key("粘贴", "Ctrl+Shift+V")
                            key("中断", "Ctrl+C")
                            key("历史记录", "Ctrl+R")
                            key("清屏", "Ctrl+L")
                        }
                        if !session.grant.shortcuts.isEmpty {
                            Menu("JWM") {
                                ForEach(session.grant.shortcuts, id: \.title) { group in
                                    Menu(group.title) {
                                        ForEach(group.items) { item in
                                            Button(item.label) { session.send(.jwm(item.id)) }
                                        }
                                    }
                                }
                            }
                        }
                        if session.grant.clipboard {
                            Section("剪贴板文字") {
                                Button("从电脑复制到本机") { session.clipboard(fromDesktop: true) }
                                Button("从本机复制到电脑") { session.clipboard(fromDesktop: false) }
                            }.disabled(session.transferring)
                        }
                    } label: { tool("command", "快捷键") }
                    if session.grant.files {
                        Button { showingFiles = true } label: {
                            tool("folder", "文件")
                        }.accessibilityLabel("文件传输")
                    }
                }.disabled(!session.canSend)
            }
            Button { immersive = true } label: {
                tool("arrow.up.left.and.arrow.down.right", "全屏")
            }
        }.padding(.vertical, 5)
    }

    private func tool(_ icon: String, _ title: String, selected: Bool = false) -> some View {
        VStack(spacing: 5) {
            Image(systemName: icon).font(.system(size: 19)).frame(height: 22)
            Text(title).font(.caption).lineLimit(1)
        }
        .frame(maxWidth: .infinity, minHeight: 54)
        .contentShape(Rectangle())
        .foregroundColor(selected ? Ink.accent : Color.white)
    }

    private func key(_ label: String, _ code: String) -> some View {
        Button("\(label)  ·  \(code)") { session.send(.key(code)) }
    }

    private var composer: some View {
        VStack(spacing: 6) {
            if session.unconfirmedText && !session.draft.isEmpty {
                Text("上次发送未确认，请先核对电脑画面。")
                    .font(.caption).foregroundColor(Ink.warning)
            }
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(["Esc", "Tab", "←", "↑", "↓", "→", "⌫", "回车", "空格", "Shift"], id: \.self) { title in
                        Button {
                            let commands = ["Esc": "Escape", "←": "ArrowLeft", "↑": "ArrowUp",
                                            "↓": "ArrowDown", "→": "ArrowRight", "⌫": "Backspace",
                                            "回车": "Enter", "空格": "Space"]
                            session.send(.key(commands[title] ?? title))
                        } label: {
                            Text(title).font(.callout).padding(.horizontal, 4)
                                .frame(minWidth: 44, minHeight: 44).background(Ink.panel, in: RoundedRectangle(cornerRadius: 9))
                        }
                    }
                }
            }
            HStack(spacing: 8) {
                Button { typing = false } label: {
                    Image(systemName: "keyboard.chevron.compact.down").frame(width: 44, height: 44)
                }.accessibilityLabel("收起键盘")
                TextField("输入一行文字", text: $session.draft)
                    .textInputAutocapitalization(.never).autocorrectionDisabled()
                    .focused($editing).onAppear { editing = true }
                    .submitLabel(.send).onSubmit { sendDraft() }
                    .padding(12).background(Ink.panel, in: RoundedRectangle(cornerRadius: 12))
                Button(session.textPending ? "发送中" : "发送") { sendDraft() }
                    .font(.body.bold()).foregroundColor(Ink.accent)
                    .frame(minWidth: 44, minHeight: 44).disabled(session.draft.isEmpty || session.textPending)
            }
        }.padding(8)
    }

    private func sendDraft() {
        let draft = session.draft
        guard !draft.isEmpty, !session.textPending, session.canSend else { return }
        let limit = session.grant.textLimit
        guard draft.unicodeScalars.count <= limit else { return session.notify("一次最多发送 \(limit) 个字符。") }
        guard draft.unicodeScalars.allSatisfy({ scalar in
            switch scalar.value {
            case 0...31, 127...159, 0x061c, 0x200b...0x200f, 0x2028...0x202e, 0x2060...0x206f, 0xfeff, 0xfffd:
                return false
            default: return session.grant.unicodeInput || scalar.isASCII
            }
        }) else { return session.notify("文字中包含电脑不支持的字符。") }
        session.send(.text(draft))
        editing = true
    }
}

private struct PadButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .frame(minWidth: 44, maxWidth: .infinity, minHeight: 44)
            .background(configuration.isPressed ? Ink.edge : Color.clear, in: RoundedRectangle(cornerRadius: 10))
            .contentShape(Rectangle())
    }
}

private struct SessionDetails: View {
    @ObservedObject var session: DesktopSession
    @Environment(\.dismiss) private var dismiss

    private var format: String {
        guard session.ready else { return "等待画面" }
        guard let hardware = session.videoHardware else { return "JPEG" }
        return hardware ? "H.264 · 硬件解码" : "H.264"
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("本次连接") {
                    LabeledContent("电脑", value: session.host)
                    LabeledContent("连接方式", value: session.grant.relayed ? "公网中继" : "局域网")
                    LabeledContent("权限", value: session.control ? "允许控制" : "仅查看")
                    if let id = session.grant.browserID {
                        LabeledContent("设备 ID", value: id)
                    }
                    if !session.monitors.isEmpty {
                        LabeledContent("当前显示器", value: session.monitor?.name ?? "全部屏幕")
                        Text("切屏只调整本机视图。电脑仍共享整个桌面。")
                            .font(.footnote).foregroundStyle(.secondary)
                    }
                    if let image = session.image {
                        LabeledContent("画面", value: "\(Int(image.size.width)) × \(Int(image.size.height))")
                    }
                }
                Section("画面与声音") {
                    if session.grant.video {
                        LabeledContent("当前格式", value: format)
                        Toggle("优先使用 H.264", isOn: $session.prefersVideo).tint(Ink.accent)
                        Text("放大、单独查看显示器或开启省流量时使用 JPEG。视频中断后，可在这里重新开启。")
                            .font(.footnote).foregroundStyle(.secondary)
                    }
                    Toggle("省流量", isOn: $session.dataSaver).tint(Ink.accent)
                    if session.control && session.grant.audio {
                        Toggle("播放电脑声音", isOn: Binding(get: { session.audioEnabled }, set: session.setAudio))
                            .disabled(!session.canSend).tint(Ink.accent)
                        Text(session.audioStatus).font(.footnote).foregroundStyle(.secondary)
                    }
                }
                Section("操作提示") {
                    if session.control {
                        Text("轻点单击，长按右击，单指拖动。选择触控板后，滑动移动准星，轻点点击。点「拖动」后滑动，抬手松开。")
                        Text("键盘文字发送到电脑当前聚焦的窗口。发送文字不会自动按回车。")
                    }
                    Text("双指捏合缩放，放大后用双指平移。原始比例下，允许控制时双指滑动可滚动内容。")
                }
            }
            .navigationTitle("会话详情").navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("完成") { dismiss() } }
        }
    }
}
#endif
