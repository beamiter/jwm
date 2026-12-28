#if os(iOS)
import AVFoundation
import SwiftUI
import Vision
import VisionKit

struct CameraView: View {
    private enum CameraState {
        case checking, ready, denied, restricted, unsupported, unavailable, invalidCode
    }

    let scanned: (PhoneAddress) -> Void
    @Environment(\.scenePhase) private var phase
    @State private var state = CameraState.checking

    var body: some View {
        ZStack {
            Ink.panel
            // Removing the scanner stops capture even while the app is inactive.
            if phase == .active {
                switch state {
                case .checking: ProgressView()
                case .ready:
                    QRScanner { payload in
                        guard let target = try? PhoneAddress.parse(payload) else {
                            state = .invalidCode
                            return
                        }
                        scanned(target)
                    } failed: {
                        state = .unavailable
                    }
                default: guidance
                }
            }
        }
        .frame(height: 300)
        .clipShape(RoundedRectangle(cornerRadius: 18))
        .task(id: phase) {
            state = .checking
            guard phase == .active, !Task.isCancelled else { return }
            guard DataScannerViewController.isSupported else { state = .unsupported; return }
            if AVCaptureDevice.authorizationStatus(for: .video) == .notDetermined {
                _ = await AVCaptureDevice.requestAccess(for: .video)
            }
            guard !Task.isCancelled, phase == .active else { return }
            checkAvailability()
        }
        if state == .ready {
            Text("将电脑上的 JWM 配对二维码放到取景框内。")
                .font(.system(size: 15)).foregroundColor(Ink.muted)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func checkAvailability() {
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized: state = DataScannerViewController.isAvailable ? .ready : .unavailable
        case .restricted: state = .restricted
        case .denied: state = .denied
        default: state = .unavailable
        }
    }

    private var guidance: some View {
        VStack(spacing: 14) {
            Image(systemName: state == .invalidCode ? "qrcode" : "camera.fill").font(.title)
            switch state {
            case .denied:
                Text("请在设置中为 JWM Remote 开启相机权限，返回后即可扫码。")
                Button("打开设置") {
                    if let url = URL(string: UIApplication.openSettingsURLString) {
                        UIApplication.shared.open(url)
                    }
                }
            case .restricted:
                Text("系统限制了相机访问。请检查屏幕使用时间或设备管理设置，或手动输入地址。")
            case .unsupported:
                Text("此设备不支持扫码，请手动输入电脑地址。")
            case .invalidCode:
                Text("无法识别此二维码，请扫描 JWM 手机共享窗口中的二维码。")
                Button("重新扫描", action: checkAvailability)
            default:
                Text("相机暂时不可用，请稍后重试或手动输入地址。")
                Button("重试", action: checkAvailability)
            }
        }
        .buttonStyle(.bordered)
        .multilineTextAlignment(.center)
        .padding()
    }
}

private struct QRScanner: UIViewControllerRepresentable {
    let scanned: (String) -> Void
    let failed: () -> Void

    func makeCoordinator() -> Coordinator { Coordinator(parent: self) }

    func makeUIViewController(context: Context) -> DataScannerViewController {
        let scanner = DataScannerViewController(recognizedDataTypes: [.barcode(symbologies: [.qr])],
                                               recognizesMultipleItems: false, isHighlightingEnabled: true)
        scanner.delegate = context.coordinator
        DispatchQueue.main.async {
            guard scanner.delegate != nil else { return }
            do { try scanner.startScanning() } catch { failed() }
        }
        return scanner
    }

    func updateUIViewController(_ uiViewController: DataScannerViewController, context: Context) {}

    static func dismantleUIViewController(_ scanner: DataScannerViewController, coordinator: Coordinator) {
        scanner.delegate = nil
        scanner.stopScanning()
    }

    @MainActor final class Coordinator: NSObject, DataScannerViewControllerDelegate {
        private let parent: QRScanner
        private var finished = false

        init(parent: QRScanner) { self.parent = parent }

        func dataScanner(_ dataScanner: DataScannerViewController, didAdd addedItems: [RecognizedItem],
                         allItems: [RecognizedItem]) {
            guard !finished else { return }
            for case let .barcode(code) in addedItems {
                if let text = code.payloadStringValue {
                    finished = true
                    dataScanner.stopScanning()
                    parent.scanned(text)
                    return
                }
            }
        }

        func dataScanner(_ dataScanner: DataScannerViewController,
                         becameUnavailableWithError error: DataScannerViewController.ScanningUnavailable) {
            guard !finished else { return }
            finished = true
            parent.failed()
        }
    }
}
#endif
