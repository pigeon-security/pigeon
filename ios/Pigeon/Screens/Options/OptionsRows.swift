import SwiftUI

// The row primitives of the options screens: the list's `OptionsRowView`, `CredentialRow`,
// `CheckRow` and the floating `DiffBar`. Each draws what the drawer answered and hands its
// resolved writes to the confirm sheet unchanged.

extension OptionsAttention {
    var pillTone: Tone { tone == "danger" ? .bad : .warn }
}

/// One capability in the Capabilities list: its title, its options summary (or what it does),
/// and its attention pill.
struct OptionsRowView: View {
    let row: OptionsRow

    var body: some View {
        ListRow(title: row.title, subtitle: subtitle) {
            if let a = row.attention {
                StatusPill(a.text, tone: a.pillTone)
            } else if row.readOnly {
                StatusPill("Read-only", tone: .neutral)
            } else if !row.on {
                StatusPill(row.canEnable ? "Off" : "Needs setup", tone: .neutral)
            }
        }
    }

    private var subtitle: String {
        if row.on { return row.summary.isEmpty ? row.about : row.summary }
        if let need = row.needs.first { return "Needs: \(need.why)" }
        return row.about
    }
}

/// One credential: label, scope, state and expiry, then Verify and Set or Replace. Never a value.
struct CredentialRow: View {
    let credential: OptionsCredential
    var disabled = false
    let onSet: (OptionsWrite) -> Void
    let onVerify: (OptionsRead) async -> String?
    /// Stages an offer's writes into the record diff; nil draws no offers.
    var onOffer: ((OptionsOffer) -> Void)?
    /// Whether an offer's writes are in the draft already.
    var staged: (OptionsOffer) -> Bool = { _ in false }
    @State private var verifying = false
    @State private var result: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ListRow(title: credential.label, subtitle: detail) {
                StatusPill(stateText, tone: stateTone)
            }
            if let held = credential.held {
                // Kept outside pigeon: the sentence takes Set's place.
                Text(held).font(Theme.Fonts.meta).foregroundStyle(Theme.ink2)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            } else if let why = credential.why {
                Text(why).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            }
            if let result {
                Text(result).font(Theme.Fonts.meta).foregroundStyle(Theme.ink2)
                    .textSelection(.enabled)
            }
            HStack(spacing: 8) {
                if let verify = credential.verify, credential.state != "missing" {
                    Button {
                        Task {
                            verifying = true
                            result = await onVerify(verify)
                            verifying = false
                        }
                    } label: {
                        if verifying { ProgressView() } else { Text("Verify") }
                    }
                    .buttonStyle(RowButtonStyle(credential.state == "needs_action" ? .primary : .quiet))
                    .disabled(verifying)
                }
                if let set = credential.set, credential.held == nil, !disabled {
                    Button(credential.state == "missing" ? "Set" : "Replace") { onSet(set) }
                        .buttonStyle(RowButtonStyle(credential.state == "missing" ? .primary : .quiet))
                }
                if let onOffer, !disabled {
                    ForEach(credential.offers ?? []) { offer in
                        Button(staged(offer) ? "\(offer.label) ✓" : offer.label) { onOffer(offer) }
                            .buttonStyle(RowButtonStyle(.quiet))
                            .disabled(staged(offer))
                    }
                }
            }
            if onOffer != nil, !disabled {
                ForEach((credential.offers ?? []).filter { !$0.hint.isEmpty }) { offer in
                    Text(offer.hint).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .padding(.vertical, 4)
    }

    private var detail: String {
        var parts = [credential.scope]
        if let ms = credential.expiresMs { parts.append("expires \(ConsoleFormat.when(ms))") }
        if let action = credential.action { parts.append(action) }
        return parts.filter { !$0.isEmpty }.joined(separator: " · ")
    }

    private var stateText: String {
        switch credential.state {
        case "verified": return "Verified"
        case "saved": return "Saved"
        case "needs_action": return "Needs action"
        default: return "Missing"
        }
    }

    private var stateTone: Tone {
        switch credential.state {
        case "verified": return .ok
        case "saved": return .info
        case "needs_action": return .warn
        default: return .neutral
        }
    }
}

/// A check: a read whose answer the row shows, or a planned run with its facts, Start and
/// Cancel.
struct CheckRow: View {
    let check: OptionsCheck
    var disabled = false
    let onRead: (OptionsRead) async -> String?
    let onWrite: (OptionsWrite) -> Void
    @State private var running = false
    @State private var result: String?

    var body: some View {
        switch check {
        case .read(_, let label, let read, let auto):
            VStack(alignment: .leading, spacing: 6) {
                ListRow(title: label, subtitle: result) {
                    Button {
                        Task { await run(read) }
                    } label: {
                        if running { ProgressView() } else { Text(auto ? "Refresh" : "Check") }
                    }
                    .buttonStyle(RowButtonStyle(.quiet))
                    .disabled(running)
                }
            }
            // A read marked `auto` runs as the screen opens (a gated host's visitors).
            .task(id: read) {
                if auto, result == nil { await run(read) }
            }
        case .planned(let p):
            VStack(alignment: .leading, spacing: 8) {
                ListRow(title: p.label, subtitle: p.note) {
                    StatusPill(stateText(p.state), tone: stateTone(p.state))
                }
                if !p.facts.pairs.isEmpty { FactsGrid(facts: p.facts.facts) }
                HStack(spacing: 8) {
                    if let start = p.start, !disabled {
                        Button("Start") { onWrite(start) }.buttonStyle(RowButtonStyle(.primary))
                    }
                    if let cancel = p.cancel, !disabled {
                        Button("Cancel run") { onWrite(cancel) }.buttonStyle(RowButtonStyle(.danger))
                    }
                    Button {
                        Task {
                            running = true
                            result = await onRead(p.status)
                            running = false
                        }
                    } label: {
                        if running { ProgressView() } else { Text("Refresh") }
                    }
                    .buttonStyle(RowButtonStyle(.quiet))
                    .disabled(running)
                }
                if let result {
                    Text(result).font(Theme.Fonts.meta).foregroundStyle(Theme.ink2)
                }
            }
            .padding(.vertical, 4)
        case .unknown:
            EmptyView()
        }
    }

    private func run(_ read: OptionsRead) async {
        running = true
        result = await onRead(read)
        running = false
    }

    private func stateText(_ s: String) -> String {
        switch s {
        case "unavailable": return "Unavailable"
        case "ready": return "Ready"
        case "running": return "Running"
        case "done": return "Succeeded"
        case "failed": return "Failed"
        default: return ConsoleFormat.words(s).capitalized
        }
    }

    private func stateTone(_ s: String) -> Tone {
        switch s {
        case "ready": return .accent
        case "running": return .info
        case "done": return .ok
        case "failed": return .bad
        default: return .neutral
        }
    }
}

/// The pending record diff, floating where the tab bar is: the lines, Discard and Review.
struct DiffBar: View {
    let lines: [DiffLine]
    let count: Int
    /// What is wrong with the draft; Review waits until it is fixed.
    let problems: [String]
    let onDiscard: () -> Void
    let onReview: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Text("Record diff").font(Theme.Fonts.body.weight(.semibold)).foregroundStyle(Theme.ink)
                StatusPill(count == 1 ? "1 change" : "\(count) changes", tone: .accent)
                Spacer()
            }
            // The bar stays short; the confirm sheet shows every line.
            DiffBlock(lines: lines.count > 7
                ? Array(lines.prefix(6)) + [.note("+ \(lines.count - 6) more lines in Review")]
                : lines)
            if let first = problems.first {
                Text(first).font(Theme.Fonts.meta).foregroundStyle(Theme.bad)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: 10) {
                Button("Discard", action: onDiscard)
                    .buttonStyle(SheetButtonStyle(.quiet))
                Button("Review", action: onReview)
                    .buttonStyle(SheetButtonStyle(.primary))
                    .disabled(!problems.isEmpty)
            }
        }
        .padding(14)
        .glass(in: RoundedRectangle(cornerRadius: 24))
        .padding(.horizontal, 12)
        .padding(.bottom, 6)
    }
}

/// Facts as the confirm sheet draws them: the label, then the value.
struct FactsGrid: View {
    let facts: [Fact]

    var body: some View {
        Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 14, verticalSpacing: 6) {
            ForEach(facts) { fact in
                GridRow {
                    Text(fact.label).foregroundStyle(Theme.muted)
                    Text(fact.value)
                        .font(fact.mono ? Theme.Fonts.id : Theme.Fonts.body)
                        .foregroundStyle(Theme.ink)
                        .textSelection(.enabled)
                }
            }
        }
        .font(Theme.Fonts.meta)
    }
}
