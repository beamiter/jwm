#if os(iOS)
import ImageIO
import SwiftUI
import UIKit

@MainActor
protocol DesktopChannel: AnyObject {
    func frame(revision: UInt32, detail: Bool, dataSaver: Bool, checkLayout: Bool,
               reading: Bool) async throws -> JWMFrame?
    func input(_ action: RemoteInput, monitor: JWMMonitor?) async throws
    func openStream(_ kind: StreamKind, checkLayout: Bool) throws -> MediaStream
    func feedback(_ receipt: VideoReceipt) async throws
    func files(_ body: [String: Any]) async throws -> Data
    func readClipboard() async throws -> String
    func writeClipboard(_ text: String) async throws
    func disconnect() async
}

extension JWMClient: DesktopChannel {}

/// Match the host's largest phone detail frame. Keep decompression off the
/// main actor, and never acknowledge a damaged or partially decoded frame.
private func decodeJPEG(_ data: Data, monitor: JWMMonitor?) async throws -> UIImage {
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
    if let monitor {
        let crop = monitor.pixelRect(in: CGSize(width: width, height: height))
        guard !crop.isEmpty, let selected = image.cropping(to: crop) else { throw JWMError.invalidResponse }
        return UIImage(cgImage: selected)
    }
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
    @Published private(set) var monitors: [JWMMonitor]
    @Published private(set) var monitor: JWMMonitor?
    @Published private(set) var textPending = false
    @Published private(set) var unconfirmedText = false
    @Published private(set) var audioEnabled = false
    @Published private(set) var audioStatus = "只播放电脑的系统声音"
    @Published private(set) var videoHardware: Bool?
    @Published var prefersVideo: Bool {
        didSet { updateQuality() }
    }
    @Published var draft = ""
    // Marked text lives only in UIKit. Treat it as an edit for the purpose
    // of acknowledging a previously submitted line.
    var composingDraft = false
    @Published var zoom: CGFloat = 1 {
        didSet {
            if (zoom > 1) != (oldValue > 1) { updateQuality() }
        }
    }
    @Published var dataSaver = false {
        didSet { updateQuality() }
    }
    var reading = false {
        didSet { if grant.cursorlessReading && reading != oldValue { updateQuality() } }
    }
    private var readingFrame = false
    var ready: Bool { image != nil && active && !stopped }
    var canSend: Bool { ready && control }

    private var videoPlayer: VideoPlayback?
    private var audioTask: Task<Void, Never>?
    private var audioPlayer: DesktopAudio?
    private var pollTask: Task<Void, Never>?
    private var idleWait: Task<Void, Never>?
    private var inputTask: Task<Void, Never>?
    private var noticeTask: Task<Void, Never>?
    // A live commit and an explicit draft can have identical wire payloads.
    // Only the latter owns textPending and can clear the user's draft.
    private var queue: [(action: RemoteInput, isDraft: Bool)] = []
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
        monitors = grant.monitors
        prefersVideo = grant.video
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
        idleWait?.cancel()
        idleWait = nil
        pollTask?.cancel()
        pollTask = nil
        clearFrame()
    }

    func stop() {
        guard !stopped else { return }
        pause()
        stopped = true
        noticeTask?.cancel()
        draft = ""
        Task { await client.disconnect() }
    }

    func expire() {
        finish("远程会话已过期，请重新连接。")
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

    func selectMonitor(_ next: JWMMonitor?) {
        guard ready, next != monitor else { return }
        if let next, !monitors.contains(next) { return }
        changeDisplay(to: next)
    }

    private func changeDisplay(to next: JWMMonitor?) {
        clearFrame()
        monitor = next
        zoom = 1
        status = "正在切换屏幕…"
    }

    private func layoutChanged() {
        monitors = []
        changeDisplay(to: nil)
        notify("显示器布局已变，已返回全部屏幕。重新连接可更新列表。")
    }

    private func dropPendingInput() {
        if textPending {
            textPending = false
            unconfirmedText = true
        }
        queue.removeAll()
    }

    // Invalidate every response already on the wire, including a JPEG
    // finishing decode. Never replay buffered input across a frame gap.
    private func clearFrame() {
        generation += 1
        videoPlayer?.stop()
        videoHardware = nil
        if audioEnabled { stopAudio("已停止播放，可重新开启") }
        image = nil
        composingDraft = false
        revision = 0
        idleWait?.cancel()
        dropPendingInput()
        if held {
            queue.append((.release, false))
            drain()
        }
    }

    private var wantsVideo: Bool {
        // A frame request updates cursor composition before resuming video.
        ready && prefersVideo && grant.video && !dataSaver && monitor == nil && zoom <= 1
            && readingFrame == (grant.cursorlessReading && reading)
    }

    private func updateQuality() {
        idleWait?.cancel()
        if !wantsVideo { videoPlayer?.stop() }
    }

    // /stream invalidates the server's JPEG subscription. Leave the last
    // good picture on screen for voluntary quality changes, but never ACK it
    // as a JPEG or enable gestures after losing a stream until a fresh image.
    private func playVideo(epoch: Int) async {
        let player = VideoPlayback()
        videoPlayer = player
        revision = 0
        defer {
            if videoPlayer === player {
                videoPlayer = nil
                videoHardware = nil
            }
        }
        do {
            try await player.play(client, checkLayout: !monitors.isEmpty) { picture, hardware in
                guard epoch == generation, wantsVideo else { return }
                image = picture
                if videoHardware != hardware { videoHardware = hardware }
            }
        } catch {
            guard !Task.isCancelled, epoch == generation else { return }
            if case JWMError.http(401) = error { return expire() }
            if case JWMError.http(409) = error, !monitors.isEmpty { return layoutChanged() }
            clearFrame()
            if case JWMError.http(423) = error {
                status = "电脑正在添加设备，等待恢复…"
            } else {
                prefersVideo = false
                status = "正在恢复桌面…"
                notify("视频暂不可用，已切换到 JPEG。可在会话详情重试。")
            }
        }
    }

    func setAudio(_ enabled: Bool) {
        guard enabled else { return stopAudio("已关闭电脑声音") }
        guard canSend, grant.audio, audioTask == nil else { return }
        let player = DesktopAudio()
        audioPlayer = player
        player.onInterruption = { [weak self, weak player] in
            guard let self, let player, audioPlayer === player else { return }
            stopAudio("播放已中断，请重新开启")
        }
        audioEnabled = true
        audioStatus = "正在连接电脑声音…"
        audioTask = Task {
            guard !Task.isCancelled, audioPlayer === player else { return }
            do {
                let audio = try client.openStream(.audio, checkLayout: false)
                defer { audio.cancel() }
                for try await packet in audio.packets {
                    guard !Task.isCancelled, audioPlayer === player, canSend else { return }
                    guard case .pcm(let bytes) = packet else { throw JWMError.invalidResponse }
                    try player.play(bytes)
                    if audioStatus != "正在播放系统声音" { audioStatus = "正在播放系统声音" }
                }
                throw URLError(.networkConnectionLost)
            } catch {
                guard !Task.isCancelled, audioPlayer === player else { return }
                if case JWMError.http(401) = error { return expire() }
                if case JWMError.http(429) = error {
                    stopAudio("声音正在被其他设备使用")
                } else {
                    stopAudio("播放中断，请检查电脑端音频输出后重试")
                }
                notify(audioStatus)
            }
        }
    }

    private func stopAudio(_ message: String) {
        audioTask?.cancel()
        audioTask = nil
        audioPlayer?.onInterruption = nil
        audioPlayer?.stop()
        audioPlayer = nil
        audioEnabled = false
        audioStatus = message
    }

    private func poll() async {
        var failures = 0
        var unchanged = 0
        var retryDetail = Date.distantPast
        var previousDetail = false
        var previousSaver = false
        while active && !Task.isCancelled {
            let epoch = generation
            // The host only accepts streaming after a successful initial JPEG.
            if wantsVideo {
                await playVideo(epoch: epoch)
                unchanged = 0
                continue
            }
            let saving = dataSaver
            let selected = monitor
            let hideCursor = grant.cursorlessReading && reading
            let detail = !saving && grant.zoomDetail && (zoom > 1 || selected != nil) && Date() >= retryDetail
            if detail != previousDetail || saving != previousSaver { revision = 0 }
            previousDetail = detail
            previousSaver = saving
            var delay = 70
            do {
                let next = try await client.frame(revision: revision, detail: detail, dataSaver: saving,
                                                  checkLayout: !monitors.isEmpty, reading: hideCursor)
                guard !Task.isCancelled, epoch == generation else { continue }
                readingFrame = hideCursor
                if let next {
                    let picture = try await decodeJPEG(next.data, monitor: selected)
                    guard !Task.isCancelled, epoch == generation else { continue }
                    image = picture
                    revision = next.revision
                    unchanged = 0
                    failures = 0
                    if wantsVideo { continue }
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
                if case JWMError.http(409) = error, !monitors.isEmpty {
                    layoutChanged()
                    continue
                }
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
            // A confirmed input should not have to wait for a static-screen
            // timer. Only interrupt the sleep, never a request in flight.
            if delay >= 70 && ready {
                let timer = Task<Void, Never> { [delay] in
                    try? await Task.sleep(for: .milliseconds(delay))
                }
                idleWait = timer
                await timer.value
                guard !Task.isCancelled else { return }
                idleWait = nil
            } else {
                try? await Task.sleep(for: .milliseconds(delay))
            }
        }
    }

    func send(_ action: RemoteInput) {
        enqueue(action, live: false)
    }

    func sendLiveText(_ text: String) {
        enqueue(.text(text), live: true)
    }

    private func enqueue(_ action: RemoteInput, live: Bool) {
        guard canSend else { return }
        if reading {
            switch action {
            case .scroll, .release: break
            default: return
            }
        }
        var isDraft = false
        if case .text(let text) = action {
            if let problem = grant.textProblem(text) { return notify(problem) }
            isDraft = !live
            guard !isDraft || (!textPending && !composingDraft) else { return }
        }
        if case .move = action, case .move? = queue.last?.action { queue.removeLast() }
        if let combined = queue.last?.action.mergingScroll(action) {
            queue[queue.count - 1].action = combined
            return
        }
        if action == .release {
            dropPendingInput()
            guard held else { return }
        }
        // Bound buffered typing even on a stalled network. Never coalesce
        // across a key, a pointer action, a draft, or the two Wayland paths
        // (ASCII key events vs. an input-method text commit).
        let cost = queue.reduce(action.inputCost) { $0 + $1.action.inputCost }
        if cost <= grant.textLimit + 48, live, case .text(let text) = action,
           let last = queue.last, !last.isDraft, case .text(let previous) = last.action,
           previous.unicodeScalars.count + text.unicodeScalars.count <= grant.textLimit,
           previous.utf8.allSatisfy({ $0 < 128 }) == text.utf8.allSatisfy({ $0 < 128 }) {
            queue[queue.count - 1].action = .text(previous + text)
            return
        }
        guard queue.count < 48, cost <= grant.textLimit + 48 else {
            status = "正在刷新画面…"
            clearFrame()
            notify("输入过快，已取消待发送的操作。")
            return
        }
        if isDraft {
            textPending = true
            unconfirmedText = false
        }
        queue.append((action, isDraft))
        drain()
    }

    private func drain() {
        guard inputTask == nil else { return }
        inputTask = Task {
            defer { inputTask = nil }
            while !queue.isEmpty && !stopped {
                let (action, isDraft) = queue.removeFirst()
                guard canSend || action == .release else { continue }
                let epoch = generation
                if case .down = action { held = true }
                if action == .release { held = false }
                do {
                    try await client.input(action, monitor: action == .release ? nil : monitor)
                    if case .up = action { held = false }
                    guard epoch == generation, !stopped else { continue }
                    if isDraft, case .text(let sent) = action {
                        textPending = false
                        if !composingDraft && draft == sent { draft = "" }
                    }
                    lastInput = Date()
                    if !dataSaver { idleWait?.cancel() }
                } catch {
                    guard epoch == generation, !stopped else { continue }
                    if case JWMError.http(401) = error { return finish("远程会话已过期，请重新连接。") }
                    if action == .release { continue }
                    if case JWMError.http(409) = error, !monitors.isEmpty {
                        layoutChanged()
                        continue
                    }
                    if case JWMError.http(403) = error { control = false }
                    status = "正在刷新画面…"
                    clearFrame()
                    if case .text = action, case JWMError.http(422) = error {
                        notify("电脑无法输入这段文字，请核对画面、焦点和电脑输入法。")
                        continue
                    }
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
