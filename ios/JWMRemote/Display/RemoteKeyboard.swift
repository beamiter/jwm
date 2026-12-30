#if os(iOS)
import SwiftUI
import UIKit

/// nil is direct input. A non-nil draft (even "") is edited locally.
struct RemoteKeyboard: UIViewRepresentable {
    let draft: String?
    let handle: (KeyboardField.Input) -> Void

    func makeUIView(context: Context) -> KeyboardField {
        KeyboardField(draft: draft, handle: handle)
    }

    func updateUIView(_ view: KeyboardField, context: Context) {
        view.handle = handle
        // The desktop redraws many times a second. Never assign text during
        // composition or disturb the insertion point on an unrelated redraw.
        if let draft { view.updateDraft(draft) }
    }

    static func dismantleUIView(_ view: KeyboardField, coordinator: Void) {
        view.detach()
    }
}

/// Use UITextInput's actual marked range. A SwiftUI String binding alone
/// cannot distinguish provisional Pinyin from a committed English word.
final class KeyboardField: UITextField, UITextFieldDelegate {
    enum Input: Equatable {
        case live(String), draft(String), key(String), submit, composing(Bool), invalidPaste
    }

    var handle: ((Input) -> Void)?
    private var draft: String?
    private var direct: Bool { draft == nil }
    private var changingMark = false
    private var resigning = false
    private var composing = false {
        didSet { if composing != oldValue { handle?(.composing(composing)) } }
    }

    init(draft: String?, handle: @escaping (Input) -> Void) {
        self.draft = draft
        self.handle = handle
        super.init(frame: .zero)
        delegate = self
        text = draft ?? ""
        placeholder = direct ? "英文直输，中文选词" : "输入一行文字"
        accessibilityLabel = direct ? "实时输入到电脑" : "整行草稿"
        keyboardType = .default
        returnKeyType = direct ? .default : .send
        autocorrectionType = .no
        autocapitalizationType = .none
        spellCheckingType = .no
        smartDashesType = .no
        smartQuotesType = .no
        smartInsertDeleteType = .no
        inlinePredictionType = .no
        font = .preferredFont(forTextStyle: .body)
        adjustsFontForContentSizeCategory = true
        setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        addTarget(self, action: #selector(edited), for: .editingChanged)
    }

    required init?(coder: NSCoder) { return nil }

    func updateDraft(_ value: String) {
        draft = value
        if !composing, markedTextRange == nil, text != value { text = value }
    }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        if window != nil, handle != nil { becomeFirstResponder() }
    }

    func detach() {
        handle = nil
        _ = resignFirstResponder()
        text = nil
    }

    override func resignFirstResponder() -> Bool {
        // UIKit may unmark unfinished Pinyin while dismissing the keyboard.
        // Restore just the last committed draft, even on system focus loss.
        resigning = true
        defer { resigning = false }
        let ended = super.resignFirstResponder()
        if ended && composing {
            text = draft ?? ""
            composing = false
        }
        return ended
    }

    override func setMarkedText(_ markedText: String?, selectedRange: NSRange) {
        changingMark = true
        super.setMarkedText(markedText, selectedRange: selectedRange)
        changingMark = false
        edited()
    }

    override func unmarkText() {
        // Confirming a candidate can change just its marked status, with no
        // editingChanged. Consume the resulting buffer exactly once.
        super.unmarkText()
        if composing { edited() }
    }

    @objc private func edited() {
        guard !changingMark, !resigning, let handle else { return }
        composing = markedTextRange != nil
        guard !composing else { return }
        let value = text ?? ""
        if direct {
            guard !value.isEmpty else { return }
            text = ""
            handle(.live(value))
        } else if value != draft {
            draft = value
            handle(.draft(value))
        }
    }

    override func deleteBackward() {
        if direct, !hasText, !composing, markedTextRange == nil {
            handle?(.key("Backspace"))
        } else {
            super.deleteBackward()
        }
    }

    func textFieldShouldReturn(_ textField: UITextField) -> Bool {
        if !composing, markedTextRange == nil {
            handle?(direct ? .key("Enter") : .submit)
        }
        return false
    }

    func textField(_ textField: UITextField, shouldChangeCharactersIn range: NSRange,
                   replacementString string: String) -> Bool {
        // Reject multiline paste before a single-line field can flatten it.
        if string.contains(where: { $0.isNewline || $0 == "\t" }) {
            handle?(.invalidPaste)
            return false
        }
        return true
    }
}

struct DesktopKeyboardBar: View {
    @ObservedObject var session: DesktopSession
    let close: () -> Void
    @Environment(\.verticalSizeClass) private var height
    @State private var line = false
    @State private var composing = false

    private let keys = [
        ("Esc", "Escape"), ("Tab", "Tab"), ("←", "ArrowLeft"), ("↑", "ArrowUp"),
        ("↓", "ArrowDown"), ("→", "ArrowRight"), ("⌫", "Backspace"), ("回车", "Enter"),
        ("空格", "Space"), ("Shift", "Shift"), ("电脑中/英", "Ctrl+Space")
    ]

    var body: some View {
        VStack(spacing: 4) {
            if line && session.unconfirmedText && !session.draft.isEmpty {
                Text("上次发送未确认，请先核对电脑画面。")
                    .font(.caption).foregroundColor(Ink.warning)
            }
            if height != .compact {
                HStack(spacing: 8) {
                    mode
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) { shortcuts }
                    }
                }
            }
            HStack(spacing: 8) {
                Button(action: close) {
                    Image(systemName: "keyboard.chevron.compact.down").frame(width: 44, height: 44)
                }.accessibilityLabel("收起键盘")
                if height == .compact {
                    mode
                    Menu("按键") { shortcuts }.frame(minWidth: 44, minHeight: 44)
                }
                RemoteKeyboard(draft: line ? session.draft : nil, handle: handle)
                    .id(line)
                    .padding(.horizontal, 10).frame(minHeight: 44)
                    .background(Ink.panel, in: RoundedRectangle(cornerRadius: 12))
                if line {
                    Button(session.textPending ? "发送中" : "发送") { handle(.submit) }
                        .font(.body.bold()).foregroundColor(Ink.accent)
                        .frame(minWidth: 44, minHeight: 44)
                        .disabled(composing || session.draft.isEmpty || session.textPending)
                }
            }
        }.padding(.horizontal, 8).padding(.vertical, 4)
        .onDisappear { session.composingDraft = false }
    }

    private var mode: some View {
        Picker("输入方式", selection: $line) {
            Text("实时").tag(false)
            Text(session.draft.isEmpty ? "整行" : "草稿").tag(true)
        }.pickerStyle(.segmented).frame(width: 120).disabled(composing)
    }

    private var shortcuts: some View {
        ForEach(keys, id: \.1) { title, code in
            Button { session.send(.key(code)) } label: {
                Text(title).font(.callout).padding(.horizontal, 4)
                    .frame(minWidth: 44, minHeight: 44)
                    .background(Ink.panel, in: RoundedRectangle(cornerRadius: 9))
            }.disabled(composing)
        }
    }

    private func handle(_ event: KeyboardField.Input) {
        guard session.canSend else { return }
        switch event {
        case .live(let text): session.sendLiveText(text)
        case .draft(let text): session.draft = text
        case .key(let key): session.send(.key(key))
        case .submit:
            if !composing, !session.draft.isEmpty { session.send(.text(session.draft)) }
        case .composing(let active):
            composing = active
            session.composingDraft = line && active
        case .invalidPaste: session.notify("请一次粘贴一行，不含换行或制表符。")
        }
    }
}
#endif
