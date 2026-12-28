#if os(iOS)
import ImageIO
import SwiftUI
import UIKit

@MainActor
protocol DesktopChannel: AnyObject {
    func frame(revision: UInt32, detail: Bool, dataSaver: Bool) async throws -> JWMFrame?
    func input(_ action: RemoteInput) async throws
    func readClipboard() async throws -> String
    func writeClipboard(_ text: String) async throws
    func disconnect() async
}

extension JWMClient: DesktopChannel {}

/// Match the host's largest phone detail frame. Keep decompression off the
/// main actor, and never acknowledge a damaged or partially decoded frame.
private func decodeJPEG(_ data: Data) async throws -> UIImage {
    guard let source = CGImageSourceCreateWithData(data as CFData, nil),
          CGImageSourceGetType(source) as String? == "public.jpeg",
          CGImageSourceGetStatus(source) == .statusComplete,
          let info = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
          let width = info[kCGImagePropertyPixelWidth] as? Int, (1...2560).contains(width),
          let height = info[kCGImagePropertyPixelHeight] as? Int, (1...1920).contains(height),
          let image = CGImageSourceCreateImageAtIndex(source, 0,
              [kCGImageSourceShouldCacheImmediately: true] as CFDictionary),
          CGImageSourceGetStatusAtIndex(source, 0) == .statusComplete
    else { throw JWMError.invalidResponse }
    return UIImage(cgImage: image)
}

@MainActor
final class DesktopSession: ObservableObject {
    let grant: JWMGrant
    let host: String
    let client: DesktopChannel

    @Published private(set) var image: UIImage?
    @Published private(set) var control: Bool
    @Published private(set) var status = "正在获取桌面…"
    @Published private(set) var ended: String?
    @Published private(set) var notice = ""
    @Published private(set) var transferring = false
    @Published var zoom: CGFloat = 1
    @Published var dataSaver = false
    var ready: Bool { image != nil && active && !stopped }
    var canSend: Bool { ready && control }

    private var pollTask: Task<Void, Never>?
    private var inputTask: Task<Void, Never>?
    private var noticeTask: Task<Void, Never>?
    private var queue: [RemoteInput] = []
    private var active = false
    private var stopped = false
    private var held = false
    private var generation = 0
    private var revision: UInt32 = 0
    private var lastInput = Date.distantPast

    init(client: DesktopChannel, grant: JWMGrant, host: String) {
        self.client = client
        self.grant = grant
        self.host = host
        control = grant.allowInput
    }

    func resume() {
        guard !active, !stopped, ended == nil else { return }
        active = true
        status = "正在获取桌面…"
        pollTask = Task { await poll() }
    }

    func pause() {
        guard active else { return }
        active = false
        pollTask?.cancel()
        pollTask = nil
        clearFrame()
    }

    func stop() {
        guard !stopped else { return }
        pause()
        stopped = true
        noticeTask?.cancel()
        Task { await client.disconnect() }
    }

    private func finish(_ reason: String) {
        ended = reason
        stop()
    }

    func notify(_ message: String) {
        noticeTask?.cancel()
        notice = message
        noticeTask = Task {
            do { try await Task.sleep(for: .seconds(3)) } catch { return }
            notice = ""
        }
    }

    // Invalidate every response already on the wire, including a JPEG
    // finishing decode. Never replay buffered input across a frame gap.
    private func clearFrame() {
        generation += 1
        image = nil
        revision = 0
        queue.removeAll()
        if held {
            queue.append(.release)
            drain()
        }
    }

    private func poll() async {
        var failures = 0
        var unchanged = 0
        var retryDetail = Date.distantPast
        var previousDetail = false
        var previousSaver = false
        while active && !Task.isCancelled {
            let epoch = generation
            let saving = dataSaver
            let detail = !saving && grant.zoomDetail && zoom > 1 && Date() >= retryDetail
            if detail != previousDetail || saving != previousSaver { revision = 0 }
            previousDetail = detail
            previousSaver = saving
            var delay = 70
            do {
                let next = try await client.frame(revision: revision, detail: detail, dataSaver: saving)
                guard !Task.isCancelled, epoch == generation else { continue }
                if let next {
                    let picture = try await decodeJPEG(next.data)
                    guard !Task.isCancelled, epoch == generation else { continue }
                    image = picture
                    revision = next.revision
                    unchanged = 0
                    failures = 0
                } else if image != nil {
                    unchanged += 1
                    failures = 0
                } else {
                    // The desktop may rate-limit even a full refresh.
                    guard failures < 10 else { return finish("电脑未返回画面，请重新连接。") }
                    failures += 1
                    delay = 250
                }
                if saving { delay = 500 }
                else if lastInput.timeIntervalSinceNow > -1 { delay = 25 }
                else if unchanged >= 10 { delay = 320 }
            } catch {
                guard !Task.isCancelled, epoch == generation else { continue }
                clearFrame()
                switch error {
                case JWMError.http(401), JWMError.http(403):
                    return finish("远程会话已结束，请重新连接。")
                case JWMError.certificate:
                    return finish("电脑证书已更换，请重新连接并核对指纹。")
                case JWMError.http(423):
                    status = "电脑正在添加设备，等待恢复…"
                    delay = 900
                default:
                    if detail { retryDetail = Date().addingTimeInterval(30) }
                    failures += 1
                    guard failures < 10 else { return finish("无法获取桌面，请检查网络和共享状态。") }
                    status = "画面中断，正在重新连接…"
                    delay = min(3000, 400 * failures)
                }
            }
            try? await Task.sleep(for: .milliseconds(delay))
        }
    }

    func send(_ action: RemoteInput) {
        guard canSend else { return }
        if case .move = action, case .move? = queue.last { queue.removeLast() }
        if action == .release {
            queue.removeAll()
            guard held else { return }
        }
        guard queue.count < 48 else {
            status = "正在刷新画面…"
            clearFrame()
            notify("输入过快，已取消待发送的操作。")
            return
        }
        queue.append(action)
        drain()
    }

    private func drain() {
        guard inputTask == nil else { return }
        inputTask = Task {
            defer { inputTask = nil }
            while !queue.isEmpty && !stopped {
                let action = queue.removeFirst()
                guard canSend || action == .release else { continue }
                let epoch = generation
                if case .down = action { held = true }
                if action == .release { held = false }
                do {
                    try await client.input(action)
                    if case .up = action { held = false }
                    lastInput = Date()
                } catch {
                    guard epoch == generation, !stopped else { continue }
                    if case JWMError.http(401) = error { return finish("远程会话已过期，请重新连接。") }
                    if action == .release { continue }
                    if case JWMError.http(403) = error { control = false }
                    status = "正在刷新画面…"
                    clearFrame()
                    notify(error is JWMError ? error.localizedDescription : "未确认上次操作，请核对画面。")
                }
            }
        }
    }

    // Clipboard transfer happens only on a user action. Do not watch the
    // system pasteboard, paste automatically or modify it after a pause.
    func clipboard(fromDesktop: Bool) {
        guard canSend, grant.clipboard, !transferring else { return }
        transferring = true
        let epoch = generation
        Task {
            defer { transferring = false }
            do {
                if fromDesktop {
                    let text = try await client.readClipboard()
                    guard epoch == generation, canSend else { return }
                    guard !text.isEmpty else { return notify("电脑剪贴板中没有文字。") }
                    UIPasteboard.general.setItems([["public.utf8-plain-text": text]], options: [.localOnly: true])
                    notify("已复制到本机剪贴板。")
                } else {
                    guard let text = UIPasteboard.general.string, !text.isEmpty else {
                        return notify("本机剪贴板中没有文字。")
                    }
                    guard epoch == generation, canSend else { return }
                    try await client.writeClipboard(text)
                    if epoch == generation { notify("已复制到电脑剪贴板。") }
                }
            } catch {
                guard epoch == generation else { return }
                if case JWMError.http(401) = error { return finish("远程会话已过期，请重新连接。") }
                notify(error is JWMError ? error.localizedDescription : "传输未确认，请核对剪贴板。")
            }
        }
    }
}
#endif
