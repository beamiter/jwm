import SwiftUI

struct ConnectionView: View {
    enum Page { case home, manual, camera, guide, certificate }
    @State private var page = Page.home
    @State private var address = ""
    @State private var pin = ""
    @State private var message = ""
    @State private var busy = false
    #if os(iOS)
    private enum Field: Hashable { case address, pin }
    @FocusState private var focused: Field?
    @Environment(\.scenePhase) private var phase
    @State private var pending: PhoneAddress?
    @State private var addressRevision = 0
    @State private var needsCode = false
    @State private var fingerprint = ""
    @State private var dialing: JWMClient?
    @State private var connectionTask: Task<Void, Never>?
    @State private var desktop: DesktopSession?
    @State private var computers = Bookmark.load()
    @State private var removing: Bookmark?
    #endif

    var body: some View {
        ZStack {
            Ink.background.ignoresSafeArea()
            #if os(iOS)
            if let desktop {
                DesktopView(session: desktop) { reason in
                    desktop.stop()
                    self.desktop = nil
                    home()
                    message = reason
                }
            } else {
                pages
            }
            if phase != .active {
                Ink.background.ignoresSafeArea()
                JWMMark()
            }
            #else
            pages
            #endif
        }
        .foregroundColor(.white)
        .buttonStyle(.plain)
        .preferredColorScheme(.dark)
        #if os(iOS)
        .tint(Ink.accent)
        .onChange(of: phase) { _, value in
            if value == .active {
                desktop?.resume()
            } else {
                desktop?.pause()
                // Returning from Camera settings should resume the scanner.
                // All pages with pairing credentials still reset on background.
                if value == .background && desktop == nil && page != .camera { home() }
            }
        }
        .alert("移除这台电脑？", isPresented: Binding(
            get: { removing != nil }, set: { if !$0 { removing = nil } }
        ), presenting: removing) { item in
            Button("移除", role: .destructive) {
                do {
                    let target = try PhoneAddress.parse(item.url)
                    let client = JWMClient(address: target)
                    defer { client.invalidate() }
                    try client.forget()
                    computers.removeAll { $0.url == item.url }
                    Bookmark.save(computers)
                } catch { message = error.localizedDescription }
            }
            Button("取消", role: .cancel) {}
        } message: { item in
            Text("本机会删除与「\(item.name)」的配对密钥。要撤销电脑上的授权，请在 JWM 中移除此设备。")
        }
        #endif
    }

    private var pages: some View {
        GeometryReader { size in
            ScrollView {
                VStack(spacing: 0) {
                    header
                    if page == .home {
                        Spacer(minLength: 12)
                        #if os(iOS)
                        if computers.isEmpty { welcome(size.size) } else { recent }
                        #else
                        welcome(size.size)
                        #endif
                        VStack(spacing: 14) {
                            action("扫描二维码", symbol: "qrcode.viewfinder", primary: true) {
                                message = ""
                                page = .camera
                            }
                            action("手动输入地址", symbol: "keyboard", primary: false) {
                                message = ""
                                page = .manual
                            }
                        }.padding(.top, size.size.height < 540 ? 20 : 40)
                        feedback
                        Spacer(minLength: size.size.height < 540 ? 18 : 40)
                        HStack(spacing: 6) {
                            Image(systemName: "lock")
                            Text("连接采用 TLS 1.3 加密")
                        }.font(.system(size: 13)).foregroundColor(Ink.secondary)
                    } else {
                        VStack(alignment: .leading, spacing: 20) {
                            if page == .guide {
                                guide
                            } else if page == .camera {
                                camera
                            } else if page == .manual {
                                manual
                            } else {
                                #if os(iOS)
                                certificate
                                #endif
                            }
                            feedback
                        }
                        .padding(.top, 34).frame(maxWidth: .infinity, alignment: .leading)
                        Spacer(minLength: 20)
                    }
                }
                .padding(.horizontal, 24)
                .padding(.vertical, 16)
                .frame(maxWidth: 460, minHeight: size.size.height)
                .frame(maxWidth: .infinity)
            }
            #if os(iOS)
            .scrollDismissesKeyboard(.interactively)
            #endif
        }
    }

    @ViewBuilder private func welcome(_ size: CGSize) -> some View {
        if size.height >= 540 {
            PairingArtwork().scaleEffect(size.width < 350 ? 0.86 : 1.0)
        }
        VStack(spacing: 12) {
            Text("连接到电脑").font(.system(size: 30, weight: .bold))
            Text("扫描 JWM 远程控制窗口中的二维码")
                .font(.system(size: 15)).foregroundColor(Ink.muted)
                .multilineTextAlignment(.center)
        }.padding(.top, size.height < 540 ? 0 : 20)
    }

    private var header: some View {
        HStack(spacing: 10) {
            if page == .home {
                JWMMark()
                Text("JWM Remote").font(.system(size: 20, weight: .bold))
                Spacer()
                Button {
                    message = ""
                    page = .guide
                } label: {
                    Text("?").font(.system(size: 18, weight: .semibold))
                        .frame(width: 36, height: 36)
                        .background(Circle().fill(Ink.panel))
                        .overlay(Circle().stroke(Ink.edge, lineWidth: 1))
                        .frame(width: 44, height: 44)
                }.accessibilityLabel("连接指南")
            } else {
                Button { home() } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "chevron.left")
                        Text("返回")
                    }.frame(minHeight: 44).foregroundColor(Ink.accent)
                }
                Spacer()
                JWMMark()
            }
        }
    }

    @ViewBuilder private var feedback: some View {
        if !message.isEmpty {
            Text(message).font(.system(size: 15)).foregroundColor(Ink.warning)
                .fixedSize(horizontal: false, vertical: true).padding(.top, 8)
        }
    }

    private func action(_ title: String, symbol: String, primary: Bool,
                        perform: @escaping () -> Void) -> some View {
        Button(action: perform) {
            HStack(spacing: 10) {
                if symbol == "qrcode.viewfinder" { ScanMark() }
                else { Image(systemName: symbol).font(.system(size: 21, weight: .medium)) }
                Text(title).font(.system(size: 17, weight: .semibold))
            }
            .foregroundColor(primary ? Ink.background : Color.white)
            .frame(maxWidth: .infinity, minHeight: 56)
            .background(RoundedRectangle(cornerRadius: 16).fill(primary ? Ink.accent : Ink.panel))
            .overlay(RoundedRectangle(cornerRadius: 16).stroke(primary ? Ink.accent : Ink.edge, lineWidth: 1))
        }.disabled(busy)
    }

    private var manual: some View {
        VStack(alignment: .leading, spacing: 20) {
            Text("手动连接").font(.system(size: 29, weight: .bold))
            #if os(iOS)
            hint("输入或粘贴电脑共享窗口中的 HTTPS 地址。已配对的中继地址可直接连接。")
            #else
            hint("这是界面预览，无法连接电脑。请勿填写真实地址或配对码。")
            #endif
            VStack(alignment: .leading, spacing: 10) {
                Text("电脑地址").font(.headline)
                #if os(iOS)
                TextField("https://192.168.1.10:8443", text: Binding(get: { address }, set: editAddress))
                    .keyboardType(.URL).textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .accessibilityLabel("电脑地址")
                    .focused($focused, equals: .address)
                    .submitLabel(advanceToPIN ? .next : .go).onSubmit(submitAddress)
                    .id(addressRevision)
                    .padding(16).background(RoundedRectangle(cornerRadius: 14).fill(Ink.panel))
                #else
                TextField("https://192.168.1.10:8443", text: $address)
                    .padding(16).background(RoundedRectangle(cornerRadius: 14).fill(Ink.panel))
                #endif
            }
            #if os(iOS)
            pairingCode
            #else
            VStack(alignment: .leading, spacing: 10) {
                Text("配对码").font(.headline)
                SecureField("8 位数字", text: $pin)
                    .padding(16).background(RoundedRectangle(cornerRadius: 14).fill(Ink.panel))
            }
            #endif
            action(busy ? "正在连接…" : "连接", symbol: "arrow.right", primary: true) {
                #if os(iOS)
                connect()
                #else
                message = "此预览无法访问本地网络，请在 iPhone 上使用 JWM Remote 连接。"
                #endif
            }
        }.disabled(busy)
        #if os(iOS)
        .onAppear {
            if !busy && pending?.reconnect == false { focused = .pin }
        }
        .toolbar {
            ToolbarItemGroup(placement: .keyboard) {
                Button("收起") { focused = nil }
                Spacer()
                Button(focused == .address && advanceToPIN ? "下一步" : "连接") {
                    if focused == .address { submitAddress() } else { connect() }
                }
                .fontWeight(.semibold)
            }
        }
        #endif
    }

    private var camera: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text("扫描二维码").font(.system(size: 29, weight: .bold))
            #if os(iOS)
            CameraView { target in
                guard page == .camera, phase == .active else { return }
                pending = target
                address = target.link
                page = .manual
                if target.reconnect { connect() }
            }
            #else
            hint("浏览器预览无法使用相机。请在 iPhone 上授予相机权限，或手动输入地址。")
            #endif
            action("手动输入地址", symbol: "keyboard", primary: false) { page = .manual }
        }
    }

    private func hint(_ text: String) -> some View {
        Text(text).font(.system(size: 15)).foregroundColor(Ink.muted)
            .fixedSize(horizontal: false, vertical: true)
    }

    private var guide: some View {
        VStack(alignment: .leading, spacing: 26) {
            Text("连接指南").font(.system(size: 29, weight: .bold))
            step("1", "在电脑上开启共享", "按 Alt + R 打开 Remote Control，再按 Ctrl + P 选择 Share with phone。")
            step("2", "选择连接方式和权限", "同一局域网选 Trusted Wi-Fi，跨网络选 Internet relay。选好屏幕后，选择仅查看或允许控制。")
            step("3", "配对并核对证书", "扫描电脑上的二维码，按提示输入 8 位配对码。遇到自签名证书时，请逐位核对 SHA-256 指纹。")
            step("4", "操作远程桌面", "轻点单击，长按右击。单指或双指滑动滚动内容，捏合缩放。放大后点「平移」移动视窗，再点一次退出。点「拖动」可拖选一次。")
            action("扫描二维码", symbol: "qrcode.viewfinder", primary: true) { page = .camera }
        }
    }

    private func step(_ number: String, _ title: String, _ detail: String) -> some View {
        HStack(alignment: .top, spacing: 14) {
            Text(number).font(.headline).foregroundColor(Ink.accent)
                .frame(width: 32, height: 32).background(Circle().fill(Ink.panel))
            VStack(alignment: .leading, spacing: 8) {
                Text(title).font(.headline)
                hint(detail)
            }
        }
    }

    private func home() {
        #if os(iOS)
        focused = nil
        connectionTask?.cancel()
        connectionTask = nil
        dialing?.invalidate()
        dialing = nil
        pending = nil
        needsCode = false
        fingerprint = ""
        #endif
        busy = false
        address = ""
        pin = ""
        message = ""
        page = .home
    }
}

#if os(iOS)
private struct Bookmark: Codable {
    let name: String
    let url: String

    static func load() -> [Bookmark] {
        guard let data = UserDefaults.standard.data(forKey: "computers"),
              let entries = try? JSONDecoder().decode([Bookmark].self, from: data) else { return [] }
        return entries.filter { entry in
            guard let address = try? PhoneAddress.parse(entry.url) else { return false }
            return address.reconnect && address.link == entry.url
        }
    }

    static func save(_ entries: [Bookmark]) {
        UserDefaults.standard.set(try? JSONEncoder().encode(entries), forKey: "computers")
    }
}

private extension ConnectionView {
    // Never put an invitation fragment in the displayed address. Recreate
    // the backing text field to discard its original paste and undo buffer.
    func editAddress(_ value: String) {
        guard !busy, value != address else { return }
        pending = nil
        fingerprint = ""
        pin = ""
        needsCode = false
        message = ""
        guard value.contains("#") else {
            address = value
            return
        }
        focused = nil
        addressRevision += 1
        do {
            let target = try PhoneAddress.parse(value)
            pending = target
            address = target.link
        } catch {
            address = ""
            message = "配对链接无效，请重新粘贴完整链接或扫描电脑上的二维码。"
        }
    }

    var advanceToPIN: Bool {
        pin.isEmpty && (needsCode || (try? PhoneAddress.parse(address))?.reconnect == false)
    }

    func submitAddress() {
        if advanceToPIN { focused = .pin } else { connect() }
    }

    @ViewBuilder var pairingCode: some View {
        if pending?.invitation != nil {
            VStack(alignment: .leading, spacing: 6) {
                Label("已读取配对邀请，无需输入配对码。", systemImage: "lock.fill")
                    .font(.subheadline).foregroundColor(Ink.accent)
                Button("改用配对码") {
                    pending = try? PhoneAddress.parse(address)
                    needsCode = true
                    message = ""
                    focused = .pin
                }.frame(minHeight: 44)
            }
        } else {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text("配对码").font(.headline)
                    Spacer()
                    if !pin.isEmpty {
                        Text("\(pin.count) / 8").monospacedDigit().foregroundColor(Ink.muted)
                    }
                }
                SecureField("8 位数字", text: Binding(get: { pin }, set: editPIN))
                    .keyboardType(.numberPad).textContentType(.oneTimeCode)
                    .accessibilityLabel("配对码")
                    .focused($focused, equals: .pin)
                    .submitLabel(.go).onSubmit(connect)
                    .padding(16).background(RoundedRectangle(cornerRadius: 14).fill(Ink.panel))
                if pin.utf8.count > 8 || !pin.utf8.allSatisfy({ (48...57).contains($0) }) {
                    Text("请输入 8 位半角数字，保留开头的零。")
                        .font(.subheadline).foregroundColor(Ink.warning)
                } else if needsCode {
                    hint("输入电脑显示的 8 位配对码。添加设备时，在电脑上选择 Add browser → Show code。")
                } else if (try? PhoneAddress.parse(address))?.reconnect == true {
                    hint("已配对时留空。添加设备时输入 8 位浏览器配对码。")
                } else {
                    hint("保留开头的零，配对码在 2 分钟内有效。")
                }
            }
        }
    }

    func editPIN(_ value: String) {
        guard !busy else { return }
        message = ""
        let code = value.trimmingCharacters(in: .whitespacesAndNewlines)
        // JWM displays the eight digits in two groups of four.
        if code.count == 9, code.dropFirst(4).first?.isWhitespace == true {
            pin = String(code.prefix(4)) + String(code.suffix(4))
        } else {
            pin = code
        }
    }

    var recent: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("已配对的电脑").font(.subheadline.bold()).foregroundColor(Ink.muted)
            ForEach(computers, id: \.url) { item in
                HStack {
                    Button {
                        address = item.url
                        page = .manual
                        connect()
                    } label: {
                        HStack(spacing: 14) {
                            Image(systemName: "desktopcomputer").foregroundColor(Ink.accent)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(item.name).font(.headline)
                                Text(item.url).font(.caption).foregroundColor(Ink.muted).lineLimit(1)
                            }
                            Spacer()
                        }.frame(minHeight: 44).contentShape(Rectangle())
                    }
                    .accessibilityHint("连接到已配对的电脑")
                    Button { removing = item } label: {
                        Image(systemName: "minus.circle").foregroundColor(Ink.muted)
                            .frame(width: 44, height: 44)
                    }.accessibilityLabel("移除" + item.name)
                }.padding(10).background(Ink.panel, in: RoundedRectangle(cornerRadius: 14))
            }
        }
    }

    var certificate: some View {
        VStack(alignment: .leading, spacing: 18) {
            Label("核对证书", systemImage: "lock.shield").font(.title.bold())
            Text(address).font(.callout).foregroundColor(Ink.accent)
            hint("系统无法确认此证书，或证书已更换。请与电脑共享窗口中显示的 SHA-256 指纹逐位比对。如果不一致或无法核对，请取消连接。")
            VStack(alignment: .leading, spacing: 8) {
                ForEach(0..<4, id: \.self) { row in
                    Text(String(fingerprint.dropFirst(row * 16).prefix(16)))
                        .font(.system(.title3, design: .monospaced))
                        .minimumScaleFactor(0.65).lineLimit(1)
                }
            }.padding(18).frame(maxWidth: .infinity)
                .background(Ink.panel, in: RoundedRectangle(cornerRadius: 16))
            action("指纹一致，继续连接", symbol: "checkmark.shield", primary: true) {
                page = .manual
                connect()
            }
            action("取消连接", symbol: "xmark", primary: false) { home() }
        }
    }

    func connect() {
        guard !busy else { return }
        focused = nil
        let target: PhoneAddress
        do {
            if let pending, address == pending.link {
                target = pending
            } else {
                target = try PhoneAddress.parse(address)
                pending = target
                fingerprint = ""
                address = target.link
            }
        } catch {
            message = error.localizedDescription
            return
        }
        let code = pin
        guard PhoneAddress.validPIN(code) || (target.reconnect && code.isEmpty && !needsCode) else {
            message = "请输入电脑上的 8 位配对码，保留开头的零。"
            return
        }
        message = ""
        busy = true
        let client = JWMClient(address: target, trustedFingerprint: fingerprint.isEmpty ? nil : fingerprint)
        dialing = client
        connectionTask = Task { @MainActor in
            defer {
                if dialing === client {
                    connectionTask = nil
                    dialing = nil
                    busy = false
                }
            }
            do {
                let grant = try await client.pair(pin: code)
                guard dialing === client else { await client.disconnect(); return }
                if let name = grant.remembered, target.reconnect {
                    computers.removeAll { $0.url == target.link }
                    computers.insert(Bookmark(name: name, url: target.link), at: 0)
                    Bookmark.save(computers)
                }
                dialing = nil
                connectionTask = nil
                home()
                desktop = DesktopSession(client: client, grant: grant, host: target.origin.host ?? "")
            } catch {
                guard dialing === client else { return }
                if case JWMError.certificate(let hash) = error {
                    fingerprint = hash
                    page = .certificate
                    return
                }
                pin = ""
                if case JWMError.needsPIN = error, target.reconnect {
                    // Drop only the invitation. A confirmed certificate is
                    // still bound to this exact address until the user edits it.
                    pending = try? PhoneAddress.parse(target.link)
                    needsCode = true
                    focused = .pin
                } else if case JWMError.http(401) = error, target.invitation != nil {
                    pending = try? PhoneAddress.parse(target.link)
                    message = "配对邀请无效或已过期，请重新扫描电脑上的二维码。"
                } else if error is URLError {
                    message = "连接失败，请检查网络、局域网权限及电脑端的共享状态。"
                } else {
                    message = error.localizedDescription
                }
            }
        }
    }
}
#endif
