#if os(iOS)
import SwiftUI
import UniformTypeIdentifiers
import UIKit

@MainActor
struct FileTransferView: View {
    @ObservedObject var session: DesktopSession
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var phase
    @State private var importing = false
    @State private var selection: URL?
    @State private var export: TransferFile?
    @State private var listing: [OutboxFile]?
    @State private var operation: Task<Void, Never>?
    @State private var title = ""
    @State private var progress: Double?
    @State private var message = ""
    @State private var failed = false

    private var permitted: Bool { session.canSend && session.grant.files }
    private var enabled: Bool { permitted && phase == .active && operation == nil }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Button { importing = true } label: {
                        Label(selection == nil ? "选择文件" : "重新选择文件", systemImage: "folder")
                    }
                    if let selection {
                        Text(selection.lastPathComponent).font(.callout).lineLimit(2).truncationMode(.middle)
                        Button { upload(selection) } label: {
                            Label("发送到电脑", systemImage: "arrow.up.doc")
                        }
                    }
                } header: {
                    Text("发送到电脑")
                } footer: {
                    Text("文件将存入电脑下载目录中的 JWM Remote/Inbox。单个文件最多 64 MiB，同名文件不会被覆盖。")
                }

                Section {
                    Button { refresh() } label: {
                        Label(listing == nil ? "查看电脑发件箱" : "刷新发件箱", systemImage: "arrow.clockwise")
                    }
                    if let listing {
                        if listing.isEmpty {
                            Text("发件箱为空").foregroundStyle(.secondary)
                        }
                        ForEach(listing) { item in
                            Button { download(item) } label: {
                                HStack {
                                    VStack(alignment: .leading, spacing: 4) {
                                        Text(item.name).lineLimit(2).truncationMode(.middle)
                                        Text(ByteCountFormatter.string(fromByteCount: Int64(item.size), countStyle: .binary))
                                            .font(.caption).foregroundStyle(.secondary)
                                    }
                                    Spacer()
                                    Image(systemName: "arrow.down.to.line")
                                }
                            }.accessibilityHint("下载并选择保存位置")
                        }
                    }
                } header: {
                    Text("从电脑接收")
                } footer: {
                    Text("请先把文件放入电脑下载目录中的 JWM Remote/Outbox。点击文件名下载到本机。")
                }
            }
            .disabled(!enabled)
            .safeAreaInset(edge: .bottom) { feedback }
            .navigationTitle("文件传输")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("完成") {
                        operation?.cancel()
                        dismiss()
                    }
                }
            }
        }
        .tint(Ink.accent)
        .fileImporter(isPresented: $importing, allowedContentTypes: [.data]) { result in
            switch result {
            case .success(let url):
                selection = url
                message = ""
            case .failure:
                report("无法打开文件，请重新选择。", error: true)
            }
        }
        .sheet(item: $export) { file in
            ExportPicker(file: file) { saved in
                export = nil
                report(saved ? "文件已保存。" : "已取消保存。")
            }
        }
        .onChange(of: permitted) { _, allowed in
            if !allowed {
                operation?.cancel()
                if !session.control || session.ended != nil { close() }
            }
        }
        .onChange(of: phase) { _, value in
            // The system picker can briefly make the scene inactive.
            // No transfer may continue while the desktop is paused.
            if value != .active { operation?.cancel() }
            if value == .background { close() }
        }
        .onDisappear { operation?.cancel() }
    }

    @ViewBuilder private var feedback: some View {
        if operation != nil {
            HStack(spacing: 16) {
                VStack(alignment: .leading, spacing: 8) {
                    Text(title).lineLimit(1).truncationMode(.middle)
                    if let progress {
                        ProgressView(value: progress)
                            .accessibilityLabel("文件传输进度")
                        Text(progress, format: .percent.precision(.fractionLength(0)))
                            .font(.caption).monospacedDigit()
                    } else {
                        ProgressView()
                    }
                }.frame(maxWidth: .infinity, alignment: .leading)
                Button("取消", role: .cancel) { operation?.cancel() }
                    .frame(minHeight: 44)
            }
            .padding().background(.regularMaterial)
        } else if !message.isEmpty {
            Text(message)
                .font(.callout).foregroundColor(failed ? Ink.warning : Ink.accent)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding().background(.regularMaterial)
        }
    }

    private func close() {
        operation?.cancel()
        importing = false
        export = nil
        selection = nil
        listing = nil
        dismiss()
    }

    private func report(_ text: String, error: Bool = false) {
        message = text
        failed = error
    }

    private func update(_ transferred: Int, _ size: Int) {
        progress = size == 0 ? 1 : Double(transferred) / Double(size)
    }

    private func refresh() {
        run("正在读取发件箱…") { files in
            listing = nil
            listing = try await files.list()
        }
    }

    private func upload(_ source: URL) {
        run("发送 · " + source.lastPathComponent) { files in
            try await files.upload(source, progress: update)
            try Task.checkCancellation()
            selection = nil
            report("已发送到电脑的 JWM Remote/Inbox。")
        }
    }

    private func download(_ item: OutboxFile) {
        run("接收 · " + item.name) { files in
            export = try await files.download(item, progress: update)
        }
    }

    private func run(_ label: String, action: @escaping @MainActor (PhoneFiles) async throws -> Void) {
        guard enabled else { return }
        title = label
        message = ""
        let files = PhoneFiles(authorized: { session.canSend && session.grant.files }, request: session.client.files)
        operation = Task { @MainActor in
            defer { operation = nil; progress = nil }
            do {
                try await action(files)
            } catch {
                guard !Task.isCancelled, permitted else {
                    report("已取消传输。如已发送文件，请核对电脑收件箱。")
                    return
                }
                switch error {
                case JWMError.http(401):
                    session.expire()
                    close()
                case JWMError.http(403):
                    session.notify("电脑未授予文件传输权限。")
                    close()
                case JWMError.http(404): report("找不到文件，请刷新发件箱。", error: true)
                case JWMError.http(409): report("文件已变化或电脑上已有同名文件。请刷新或改名后再试。", error: true)
                case JWMError.http(413): report("文件超过 64 MiB 或已达到本次连接的传输上限。", error: true)
                case JWMError.http(422): report("请选择普通文件。文件名不能以点开头或包含路径。", error: true)
                case JWMError.http(423), JWMError.http(429): report("电脑正在处理其他操作，请稍后重试。", error: true)
                default: report("传输中断。请检查文件、网络和电脑上的收件箱，再重试。", error: true)
                }
            }
        }
    }
}

/// Export the checked temporary file directly. The system copies the URL's
/// contents to the chosen destination without materializing a 64 MiB Data.
private struct ExportPicker: UIViewControllerRepresentable {
    let file: TransferFile
    let completion: (Bool) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(completion: completion) }

    func makeUIViewController(context: Context) -> UIDocumentPickerViewController {
        let picker = UIDocumentPickerViewController(forExporting: [file.url], asCopy: true)
        picker.delegate = context.coordinator
        return picker
    }

    func updateUIViewController(_ picker: UIDocumentPickerViewController, context: Context) {}

    @MainActor final class Coordinator: NSObject, UIDocumentPickerDelegate {
        let completion: (Bool) -> Void
        init(completion: @escaping (Bool) -> Void) { self.completion = completion }

        func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
            completion(!urls.isEmpty)
        }

        func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) { completion(false) }
    }
}
#endif
