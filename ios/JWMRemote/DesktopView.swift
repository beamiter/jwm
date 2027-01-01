#if os(iOS)
import SwiftUI
import UIKit

struct DesktopView: View {
    private enum Mode { case controls, fullscreen, reading }

    @ObservedObject var session: DesktopSession
    let close: (String) -> Void
    @Environment(\.scenePhase) private var phase
    @State private var typing = false
    @State private var line = false
    @State private var surfaceSize = CGSize.zero
    @StateObject private var pointer = TrackpadController()
    @State private var pad = false
    @State private var panMode = false
    @State private var mode = Mode.controls
    @State private var readingTools: UUID?
    @State private var readingIntro = false
    @State private var readingPan = false
    @State private var fillView = false
    private var immersive: Bool { mode != .controls }
    @State private var confirming = false
    @State private var details = false
    @State private var showingFiles = false

    var body: some View {
        GeometryReader { proxy in
            let size = proxy.size
            let rails = !immersive && !typing && size.width >= 540 && size.height >= 316 &&
                size.width >= size.height * 1.6
            VStack(spacing: 0) {
                if !immersive && !typing && !rails { sessionBar(rail: false) }
                HStack(spacing: 0) {
                    if rails { sessionBar(rail: true).frame(width: 52) }
                    VStack(spacing: 0) {
                        desktop
                        if rails && pad && session.canSend { padBar }
                    }
                    if rails && session.control { tools(rail: true).frame(width: 64) }
                }
                if !immersive && !rails {
                    if typing && session.canSend {
                        DesktopKeyboardBar(session: session, line: $line) { typing = false }
                    } else {
                        viewTools
                        if pad && session.canSend { padBar }
                        if session.control { tools(rail: false) }
                    }
                }
            }
        }
        .background(Ink.background)
        .statusBarHidden(immersive)
        .persistentSystemOverlays(immersive ? .hidden : .automatic)
        .task(id: readingTools) {
            guard readingTools != nil, !UIAccessibility.isVoiceOverRunning else { return }
            do { try await Task.sleep(for: .milliseconds(2600)) } catch { return }
            if !Task.isCancelled { handleReading(.hideTools) }
        }
        .onAppear { if phase == .active { session.resume() } }
        .onChange(of: phase) { _, next in
            if next != .active && mode == .reading { exitReading() }
        }
        .onChange(of: session.ready) { _, ready in
            if !ready {
                if mode == .reading { exitReading() }
                fillView = false
            }
        }
        .onChange(of: session.ended) { _, reason in
            if let reason { close(reason) }
        }
        .onChange(of: session.canSend) { _, allowed in
            if !allowed { typing = false }
            if !session.control { pad = false; panMode = false; readingPan = false }
        }
        .onChange(of: session.zoom > 1) { _, zoomed in
            if !zoomed { panMode = false; readingPan = false }
        }
        .confirmationDialog("结束本次连接？", isPresented: $confirming, titleVisibility: .visible) {
            Button("断开连接", role: .destructive) { close("") }
            Button("取消", role: .cancel) {}
        } message: {
            let consequence = session.grant.remembered == nil ? "临时连接断开后，需要在电脑上重新发起共享。" : "将保留已保存的配对。"
            Text(session.draft.isEmpty ? consequence : "未发送的整行草稿将丢失。" + consequence)
        }
        .sheet(isPresented: $showingFiles) {
            FileTransferView(session: session)
        }
        .sheet(isPresented: $details) {
            SessionDetails(session: session).presentationDetents([.medium, .large])
        }
    }

    private var desktop: some View {
        ZStack {
            Color.black
            if let image = session.image {
                DesktopSurface(image: image, control: session.canSend,
                               zoom: Binding(get: { session.zoom }, set: { setZoom($0) }),
                               trackpad: pad, panMode: mode == .reading ? readingPan : panMode, pointer: pointer,
                               horizontalScroll: session.grant.horizontalScroll,
                               swipes: session.grant.swipes,
                               reading: mode == .reading ? handleReading : nil,
                               filling: fillView, thumbScrolling: !immersive && !typing,
                               send: session.send)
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
            if mode == .fullscreen {
                Button { mode = .controls } label: {
                    Image(systemName: "arrow.down.right.and.arrow.up.left")
                        .frame(width: 46, height: 46).background(.black.opacity(0.64), in: Circle())
                }.padding(8).accessibilityLabel("退出全屏")
            }
        }
        .overlay {
            GeometryReader { proxy in
                if mode == .reading, readingTools != nil {
                    readingBar
                        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .bottom)
                        .padding(.bottom, 10)
                }
                Color.clear.allowsHitTesting(false)
                    .onChange(of: proxy.size, initial: true) { _, size in
                        surfaceSize = size
                        if fillView {
                            session.zoom = DesktopViewport.coverZoom(size: size, image: session.image?.size ?? .zero)
                        }
                    }
            }
        }
        .overlay(alignment: .bottom) {
            if !session.notice.isEmpty {
                Text(session.notice).font(.subheadline)
                    .padding(12).background(.black.opacity(0.85), in: RoundedRectangle(cornerRadius: 14))
                    .padding(8).padding(.bottom, readingTools == nil ? 0 : 96)
                    .allowsHitTesting(false)
            }
        }
    }

    private var touchMode: String {
        if !session.control { return "仅查看" }
        if panMode { return "平移中" }
        if pointer.dragArmed { return "拖动待命" }
        return pad ? "触控板" : "直触"
    }

    private func sessionBar(rail: Bool) -> some View {
        let layout = rail ? AnyLayout(VStackLayout(spacing: 0)) : AnyLayout(HStackLayout(spacing: 4))
        return layout {
            Button { confirming = true } label: {
                Image(systemName: "power").font(.headline).foregroundColor(Ink.warning)
                    .frame(width: 44, height: 44).contentShape(Rectangle())
            }.accessibilityLabel("断开连接")
            if rail {
                Spacer(minLength: 0)
                if !session.control {
                    Text("仅查看").font(.caption).foregroundColor(Ink.accent)
                        .accessibilityHidden(true)
                }
            }
            Button { details = true } label: {
                HStack(spacing: 5) {
                    if !rail {
                        Circle().fill(session.ready ? Ink.accent : Ink.warning).frame(width: 8, height: 8)
                        Text(session.grant.remembered ?? session.host)
                            .font(.subheadline.weight(.semibold)).lineLimit(1).truncationMode(.middle)
                    }
                    Image(systemName: rail ? "info.circle" : "chevron.down")
                        .font(rail ? .body : .caption).foregroundColor(Ink.muted)
                }.frame(minWidth: 44, minHeight: 44).contentShape(Rectangle())
            }
            .accessibilityLabel("会话详情，\(session.grant.remembered ?? session.host)")
            .accessibilityValue(touchMode)
            if !rail {
                Spacer(minLength: 0)
                Text(touchMode).font(.caption.weight(.medium)).lineLimit(1)
                    .minimumScaleFactor(0.75)
                    .foregroundColor(session.control && !pad && !panMode && !pointer.dragArmed ? Ink.muted : Ink.accent)
                    .accessibilityHidden(true)
                if session.control && session.grant.audio {
                    Button { session.setAudio(!session.audioEnabled) } label: {
                        Image(systemName: session.audioEnabled ? "speaker.wave.2.fill" : "speaker.slash")
                            .foregroundColor(session.audioEnabled ? Ink.accent : Ink.muted)
                            .frame(width: 44, height: 44).contentShape(Rectangle())
                    }
                    .disabled(!session.canSend)
                    .accessibilityLabel(session.audioEnabled ? "关闭电脑声音" : "播放电脑声音")
                    .accessibilityValue(session.audioStatus)
                }
            }
            if !session.monitors.isEmpty { displayMenu }
            if rail {
                if session.control {
                    dragButton.disabled(panMode || !session.canSend)
                    if session.zoom > 1 && !pad { panButton.disabled(!session.canSend) }
                }
                zoomButton.disabled(!session.ready)
            }
            if session.control {
                Button { mode = .fullscreen } label: {
                    Image(systemName: "arrow.up.left.and.arrow.down.right")
                        .frame(width: 44, height: 44).contentShape(Rectangle())
                }.disabled(!session.ready).accessibilityLabel("全屏操作")
            } else if rail {
                readingButton.frame(height: 44)
            }
        }
        .font(.subheadline.weight(.semibold))
        .lineLimit(1).minimumScaleFactor(0.7)
        .padding(.horizontal, rail ? 2 : 6)
        .padding(.vertical, rail ? 4 : 2)
    }

    private var readingButton: some View {
        Button {
            mode = .reading
            session.reading = true
            readingIntro = true
            readingTools = UUID()
        } label: {
            tool("book", "阅读")
        }
        .disabled(!session.ready)
        .accessibilityLabel("全屏阅读")
        .accessibilityHint("滑动滚动内容，轻点画面显示或隐藏工具")
    }

    private func exitReading() {
        readingTools = nil
        session.reading = false
        readingPan = false
        fillView = false
        mode = .controls
    }

    private func handleReading(_ action: DesktopSurface.ReadingAction) {
        guard mode == .reading else { return }
        readingIntro = false
        readingTools = action == .toggleTools && readingTools == nil ? UUID() : nil
    }

    private func setZoom(_ zoom: CGFloat, fill: Bool = false) {
        fillView = fill
        session.zoom = zoom < 1.005 ? 1 : min(5, zoom)
    }

    private var coverScale: CGFloat {
        DesktopViewport.coverZoom(size: surfaceSize, image: session.image?.size ?? .zero)
    }

    private var zoomButton: some View {
        let percent = "\(Int((session.zoom * 100).rounded()))%"
        return Button { setZoom(session.zoom > 1 ? 1 : 2.5) } label: {
            Text(percent).monospacedDigit().lineLimit(1).minimumScaleFactor(0.7)
                .frame(minWidth: 44, minHeight: 44).contentShape(Rectangle())
        }
        .foregroundColor(Ink.accent)
        .accessibilityLabel(session.zoom > 1 ? "还原画面" : "放大至 250%")
        .accessibilityValue(percent)
    }

    private var zoomSteps: some View {
        HStack(spacing: 2) {
            Button { setZoom(session.zoom - 0.5) } label: {
                Image(systemName: "minus").frame(width: 44, height: 44).contentShape(Rectangle())
            }.disabled(session.zoom <= 1).accessibilityLabel("缩小一级")
            zoomButton
            Button { setZoom(session.zoom + 0.5) } label: {
                Image(systemName: "plus").frame(width: 44, height: 44).contentShape(Rectangle())
            }.disabled(session.zoom >= 5).accessibilityLabel("放大一级")
        }
    }

    private var panButton: some View {
        let active = mode == .reading ? readingPan : panMode
        return Button {
            if mode == .reading { readingPan.toggle() } else { panMode.toggle() }
        } label: {
            Text(active ? "平移中" : "平移").lineLimit(1).minimumScaleFactor(0.7)
                .frame(minWidth: 44, minHeight: 44)
                .foregroundColor(active ? Ink.background : .white)
                .background(active ? Ink.accent : .clear, in: RoundedRectangle(cornerRadius: 10))
                .contentShape(Rectangle())
        }
        .accessibilityLabel("平移视窗")
        .accessibilityValue(active ? "开启" : "关闭")
        .accessibilityHint("只移动视窗，再点一次恢复滚动")
    }

    @ViewBuilder private var fitOrPan: some View {
        if session.zoom > 1 && session.control && (mode == .reading || !pad) {
            panButton
        } else {
            Button { setZoom(coverScale, fill: true) } label: {
                Text("铺满").frame(minWidth: 44, minHeight: 44).contentShape(Rectangle())
            }
            .disabled(abs(session.zoom - coverScale) < 0.005)
            .accessibilityLabel("放大至铺满视窗")
        }
    }

    private var viewTools: some View {
        HStack(spacing: 4) {
            zoomSteps
                .background(Ink.panel, in: RoundedRectangle(cornerRadius: 14))
            fitOrPan
            if session.control {
                dragButton.disabled(panMode || !session.canSend)
            } else {
                readingButton
            }
        }
        .font(.subheadline.weight(.semibold))
        .buttonStyle(PadButtonStyle())
        .lineLimit(1).minimumScaleFactor(0.75)
        .frame(maxWidth: 520, minHeight: 44, maxHeight: 48)
        .padding(.horizontal, 8).padding(.vertical, 4)
        .disabled(!session.ready)
    }

    private var readingBar: some View {
        VStack(spacing: 2) {
            if readingIntro {
                Text(session.control ? "全屏阅读 · 轻点画面收放工具" : "仅查看 · 轻点画面收放工具")
                    .font(.caption).padding(.vertical, 5)
            }
            HStack(spacing: 2) {
                zoomSteps
                fitOrPan.frame(width: 58)
                Button { exitReading() } label: {
                    Text("退出").frame(width: 58, height: 44)
                        .background(Color.white.opacity(0.13), in: RoundedRectangle(cornerRadius: 12))
                }.accessibilityLabel("退出全屏阅读")
            }
            .font(.subheadline.weight(.semibold)).lineLimit(1).minimumScaleFactor(0.7)
            .simultaneousGesture(TapGesture().onEnded {
                if mode == .reading { readingTools = UUID() }
            })
        }
        .buttonStyle(.plain)
        .foregroundStyle(.white)
        .padding(5).background(Ink.panel.opacity(0.96), in: RoundedRectangle(cornerRadius: 20))
        .overlay(RoundedRectangle(cornerRadius: 20).stroke(.white.opacity(0.25)))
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
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 4) {
                    Image(systemName: "display.2")
                    if let monitor = session.monitor {
                        Text("\(monitor.id + 1)/\(session.monitors.count)").monospacedDigit()
                    } else {
                        Text("切屏")
                    }
                }
                Image(systemName: "display.2")
            }.font(.subheadline).foregroundColor(Ink.accent).frame(minWidth: 44, minHeight: 44)
        }.disabled(!session.ready)
        .accessibilityLabel("切换显示器，当前" + (session.monitor?.name ?? "全部屏幕"))
    }

    private var dragButton: some View {
        Button {
            pointer.perform(.drag)
        } label: {
            Text(pointer.dragArmed ? "取消" : "拖动")
                .foregroundColor(pointer.dragArmed ? Ink.background : Ink.accent)
                .frame(minWidth: 44, minHeight: 44)
                .background(pointer.dragArmed ? Ink.accent : Color.clear, in: RoundedRectangle(cornerRadius: 10))
                .contentShape(Rectangle())
        }.accessibilityHint("按下后单指滑动拖动，抬手松开")
    }

    private var padBar: some View {
        HStack(spacing: 4) {
            Button("左键") { pointer.perform(.left) }
            Button("双击") { pointer.perform(.double) }
            Button("右键") { pointer.perform(.right) }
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

    private func tools(rail: Bool) -> some View {
        let layout = rail ? AnyLayout(VStackLayout(spacing: 2)) : AnyLayout(HStackLayout(spacing: 2))
        return layout {
            Button {
                line = false
                typing = true
            } label: { tool("keyboard", "键盘") }
            .accessibilityHint("打开实时输入，手机选词后发送")
            Button {
                line = true
                typing = true
            } label: {
                tool("square.and.pencil", session.draft.isEmpty ? "整行" : "草稿", selected: !session.draft.isEmpty)
            }
            .accessibilityHint("先编辑再发送，不附加回车")
            Button {
                panMode = false
                pad.toggle()
            } label: { tool("hand.draw", "触控板", selected: pad) }
            .accessibilityLabel(pad ? "切换到直触" : "切换到触控板")
            readingButton
            shortcutMenu
            if session.grant.files {
                Button { showingFiles = true } label: { tool("folder", "文件") }
                    .accessibilityLabel("文件传输")
            }
        }
        .frame(maxWidth: rail ? 64 : 520, maxHeight: rail ? .infinity : 56)
        .padding(4)
        .disabled(!session.canSend)
    }

    private var shortcutMenu: some View {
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
    }

    private func tool(_ icon: String, _ title: String, selected: Bool = false) -> some View {
        VStack(spacing: 3) {
            Image(systemName: icon).font(.system(size: 18)).frame(height: 21).accessibilityHidden(true)
            Text(title).font(.caption.weight(.medium)).lineLimit(1).minimumScaleFactor(0.75)
        }
        .frame(minWidth: 44, maxWidth: .infinity, minHeight: 44, maxHeight: .infinity)
        .foregroundColor(selected ? Ink.accent : .white)
        .background(selected ? Ink.panel : .clear, in: RoundedRectangle(cornerRadius: 12))
        .contentShape(Rectangle())
    }

    private func key(_ label: String, _ code: String) -> some View {
        Button("\(label)  ·  \(code)") { session.send(.key(code)) }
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
                        Text("轻点单击，长按右击。点「拖动」后单指拖选一次，抬手松开。")
                        Text("竖屏下方的滚屏区只滚动对应列。轻点或长按这里不会点击电脑。")
                        Text(session.grant.horizontalScroll
                             ? "单指或双指下滑回看终端历史，上滑看新内容。左右滑动可横向滚动。"
                             : "单指或双指下滑回看终端历史，上滑看新内容。")
                        Text("放大后仍可滚动内容。点「平移」后滑动只移动视窗，再点「平移中」恢复直触。")
                        Text("触控板模式下，单指移动准星，双指滚动准星处的内容。")
                        Text("键盘输入发送到电脑当前聚焦的窗口。实时模式下英文直接输入，中文用手机键盘选词后发送，回车会在电脑上生效。整行模式只发送文字。")
                    }
                    Text(session.control ? "双指捏合缩放，点倍率还原。" : "双指捏合缩放，单指平移，点倍率还原。")
                }
                if session.control, let swipes = session.grant.swipes {
                    Section("JWM 手势") {
                        ForEach(3...5, id: \.self) { n in
                            let actions = swipes.choices.filter { $0.fingers == n }
                            if !actions.isEmpty {
                                let arrows = ["left": "←", "right": "→", "up": "↑", "down": "↓"]
                                let help = actions.map { (arrows[$0.direction] ?? "") + " " + $0.label }.joined(separator: "　")
                                Text("\(n) 指　\(help)")
                            }
                        }
                        Text("一起滑动，看到提示后松手执行，滑回起点取消。")
                            .font(.footnote).foregroundStyle(.secondary)
                    }
                }
            }
            .navigationTitle("会话详情").navigationBarTitleDisplayMode(.inline)
            .toolbar { Button("完成") { dismiss() } }
        }
    }
}
#endif
