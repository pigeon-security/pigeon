import SwiftUI

/// Shows the server's digest before offering the system passkey prompt.
struct CardApproveSheet: View {
    let card: CardView
    let onResult: (CardView?) -> Void
    @Environment(ConsoleAPI.self) private var api
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.dismiss) private var dismiss
    @State private var typed: [Int: String] = [:]
    @State private var prepared: CardApproval?
    @State private var task: Task<Void, Never>?
    @State private var finishing = false
    @State private var stale = false
    @State private var error: String?
    @State private var reveal: Reveal?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if let reveal { showOnce(reveal) } else { review }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(24)
        }
        .presentationDetents([.large])
        .interactiveDismissDisabled(finishing || reveal != nil)
        .onDisappear { reset() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .background {
                if finishing { onResult(nil) }
                reset()
                dismiss()
            }
        }
    }

    private var review: some View {
        Group {
            Text("Approve: \(card.title)").font(.title3.bold()).accessibilityAddTraits(.isHeader)
            Text("\(card.space) · \(card.id)").font(Theme.Fonts.id)
            Text("Your passkey approves this checked card. The platform makes its writes in order, as you.")
            CardSection("Writes, in order") { CardWrites(writes: card.writes) }
            if prepared == nil, !finishing, !stale {
                ForEach(card.writes.indices.filter { card.isSecretWrite($0) }, id: \.self) { index in
                    let label = card.secretInputs.first { $0.write == index }?.label ?? card.writes[index].title
                    CardSecureField(label: "Retype \(label)", text: Binding(get: { typed[index] ?? "" }, set: { typed[index] = $0 }))
                        .disabled(task != nil)
                }
            }
            if let prepared {
                CardSection("Passkey digest (SHA-256)") {
                    Text(prepared.digest).font(Theme.Fonts.idBody).textSelection(.enabled)
                }
                Button("Approve with passkey", action: finish)
                    .buttonStyle(.borderedProminent)
                    .disabled(task != nil || scenePhase != .active)
            } else if !stale, !finishing {
                Button("Prepare approval", action: begin)
                    .buttonStyle(.borderedProminent)
                    .disabled(task != nil || !card.canApprove || scenePhase != .active)
            }
            if task != nil { ProgressView(finishing ? "Waiting for approval…" : "Preparing digest…") }
            if let error { Text(error).foregroundStyle(Theme.bad) }
            Button(stale ? "Close" : "Cancel", role: .cancel) { reset(); dismiss() }
                .disabled(finishing)
        }
    }

    private func showOnce(_ reveal: Reveal) -> some View {
        CardSection(reveal.kind == "invite" ? "Invite link" : "Token") {
            Text(reveal.rule)
            if scenePhase == .active {
                Text(reveal.value).font(Theme.Fonts.idBody).textSelection(.disabled).privacySensitive()
            }
            Button("Done") { reset(); dismiss() }.buttonStyle(.borderedProminent)
        }
    }

    private func begin() {
        guard task == nil, card.canApprove else { return }
        error = nil
        do {
            let digests = try card.secretValues(typed, matchingCheck: true).digests
            task = Task { @MainActor in
                do {
                    // Bracket begin with matching reads so we don't review an outdated snapshot.
                    try await requireCurrentCard()
                    let latest = try await api.beginCardApproval(id: card.id, secretDigests: digests)
                    try await requireCurrentCard()
                    prepared = latest
                } catch {
                    guard !Task.isCancelled else { return }
                    typed = [:]
                    stale = true
                    onResult(nil)
                    self.error = error.localizedDescription
                }
                task = nil
            }
        } catch {
            typed = [:]
            self.error = error.localizedDescription
        }
    }

    private func requireCurrentCard() async throws {
        let current = try await api.card(id: card.id)
        try Task.checkCancellation()
        guard current == card else {
            throw ConsoleError.rejected(["This card changed. Close and reload it before approving."])
        }
    }

    private func finish() {
        guard task == nil, let approval = prepared else { return }
        defer { typed = [:] }
        do {
            let values = try card.secretValues(typed, matchingCheck: true)
            error = nil
            prepared = nil
            finishing = true
            task = Task { @MainActor in
                do {
                    try await requireCurrentCard()
                    let result = try await api.finishCardApproval(approval, values: values)
                    try Task.checkCancellation()
                    onResult(result.card)
                    reveal = result.reveal
                    finishing = false
                    task = nil
                    if reveal == nil { dismiss() }
                } catch {
                    guard !Task.isCancelled else { return }
                    finishing = false
                    task = nil
                    if (error as? ConsoleError) == .passkeyCancelled {
                        self.error = "Passkey cancelled. Prepare approval again to retry."
                    } else {
                        stale = true
                        onResult(nil)
                        self.error = error.localizedDescription
                    }
                }
            }
        } catch {
            prepared = nil
            self.error = error.localizedDescription
        }
    }

    private func reset() {
        task?.cancel()
        task = nil
        prepared = nil
        typed = [:]
        reveal = nil
        finishing = false
    }
}
