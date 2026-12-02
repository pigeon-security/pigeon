import SwiftUI

/// The short state text used on cards and prerequisites.
func cardState(_ state: String) -> String {
    state == "failed" ? "Check failed" : state.replacingOccurrences(of: "_", with: " ").capitalized
}

/// The outcome tone for a card's state.
func cardTone(_ state: String) -> Tone {
    switch state {
    case "failed", "broken": return .bad
    case "ready", "applying": return .accent
    case "waiting": return .warn
    case "done": return .ok
    default: return .neutral
    }
}

/// A labelled group shared by the card and its approval review.
struct CardSection<Content: View>: View {
    let title: String
    let content: Content

    init(_ title: String, @ViewBuilder content: () -> Content) {
        self.title = title
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title).font(Theme.Fonts.heading).accessibilityAddTraits(.isHeader)
            content
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// A value typed just for this check or approval.
struct CardSecureField: View {
    let label: String
    @Binding var text: String

    var body: some View {
        SecureField(label, text: $text)
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
            .textFieldStyle(.roundedBorder)
            .privacySensitive()
    }
}

/// An editable or read-only nonsecret input declared by the card.
struct CardInputField: View {
    let input: CardView.Input
    @Binding var value: JSON
    @Binding var number: String
    let editable: Bool

    var body: some View {
        if !editable {
            Text("\(input.label): \(value.text ?? (value.isNull ? "—" : value.compactText))")
        } else {
            switch input.kind {
            case "toggle":
                Toggle(input.label, isOn: Binding(get: { value.bool ?? false }, set: { value = .bool($0) }))
            case "number":
                TextField(input.label, text: $number).keyboardType(.numbersAndPunctuation).textFieldStyle(.roundedBorder)
            case "choice":
                Picker(input.label, selection: Binding(get: { value.string ?? "" }, set: { value = .string($0) })) {
                    if value.string == nil { Text("Select…").tag("") }
                    ForEach(input.choices ?? [], id: \.self) { Text($0).tag($0) }
                }
            case "multi":
                Text(input.label)
                ForEach(input.choices ?? [], id: \.self) { choice in
                    Toggle(choice, isOn: Binding(get: { value.items.contains(.string(choice)) }, set: { on in
                        let selection = value.items.filter { $0 != .string(choice) }
                        value = .array(on ? selection + [.string(choice)] : selection)
                    }))
                }
            case "text":
                TextField(input.label, text: Binding(get: { value.string ?? "" }, set: { value = .string($0) }))
                    .textFieldStyle(.roundedBorder)
            default: Text("\(input.label): \(value.text ?? "—")")
            }
        }
    }
}

/// Ordered, redacted writes shown before checking and signing.
struct CardWrites: View {
    let writes: [CardView.Write]

    var body: some View {
        ForEach(writes.indices, id: \.self) { index in
            let write = writes[index]
            VStack(alignment: .leading, spacing: 4) {
                Text("\(index + 1). \(write.title)").font(Theme.Fonts.heading)
                Text(write.action).font(Theme.Fonts.id).foregroundStyle(Theme.muted)
                Text(write.target.text ?? write.target.compactText).font(Theme.Fonts.idBody)
                if !write.change.isNull {
                    Text(write.change.compactText).font(Theme.Fonts.idBody).foregroundStyle(Theme.muted)
                }
            }
        }
    }
}

/// A short timeline of checks with failure diagnostics already open.
struct CardChecks: View {
    let checks: [CardView.Check]?

    var body: some View {
        CardSection("Checks") {
            if let checks, !checks.isEmpty {
                VStack(alignment: .leading, spacing: 0) {
                    ForEach(checks.indices, id: \.self) { index in
                        let check = checks[index]
                        Spine.Row(time: "\(index + 1)", tone: tone(check.status)) {
                            VStack(alignment: .leading, spacing: 4) {
                                Text(check.label).font(Theme.Fonts.heading)
                                Text(check.status.capitalized).font(Theme.Fonts.meta)
                                if !check.text.isEmpty { Text(check.text).font(Theme.Fonts.meta) }
                                if let code = check.code { Text(code).font(Theme.Fonts.idBody) }
                            }
                        }
                    }
                }
            } else { Text("Not checked yet.") }
        }
    }

    private func tone(_ status: String) -> Tone {
        switch status {
        case "ok": return .ok
        case "fail": return .bad
        case "warn": return .warn
        default: return .neutral
        }
    }
}
