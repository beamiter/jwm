#if os(iOS)
import AVFoundation
import SwiftUI
import Vision
import VisionKit

struct CameraView: View {
    let scanned: (String) -> Void
    @State private var ready = false
    @State private var unavailable = false

    var body: some View {
        ZStack {
            Ink.panel
            if unavailable {
                VStack(spacing: 16) {
                    Image(systemName: "camera.fill").font(.title)
                    Text("无法打开相机，请检查相机权限或手动输入地址。")
                        .multilineTextAlignment(.center)
                    Button("打开设置") {
                        if let url = URL(string: UIApplication.openSettingsURLString) {
                            UIApplication.shared.open(url)
                        }
                    }.foregroundColor(Ink.accent)
                }.padding()
            } else if ready {
                QRScanner(scanned: scanned) { unavailable = true }
            } else {
                ProgressView()
            }
        }
        .task {
            guard DataScannerViewController.isSupported else { unavailable = true; return }
            let allowed = await AVCaptureDevice.requestAccess(for: .video)
            ready = allowed && DataScannerViewController.isAvailable
            unavailable = !ready
        }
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

    final class Coordinator: NSObject, DataScannerViewControllerDelegate {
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
            parent.failed()
        }
    }
}
#endif
