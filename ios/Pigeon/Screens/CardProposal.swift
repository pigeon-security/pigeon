import SwiftUI

/// A draft to open on the timeline. A proposal does not check or apply its writes.
struct CardProposal {
    let space: String
    let title: String
    var kind: String? = nil
    var why: String? = nil
    var from = "Settings"
    let writes: [CardWrite]
}

/// Runs a settings action once at a time and opens the server's card, including an existing match.
@MainActor
struct CardProposalFlow: DynamicProperty {
    @Environment(ConsoleAPI.self) private var api
    @Environment(ShellState.self) private var shell
    @Environment(ToastCenter.self) private var toasts
    @State private(set) var working = false
    @State private(set) var failure: String?

    func submit(inline: Bool = false, _ prepare: @escaping @MainActor () async throws -> CardProposal) {
        guard !working else { return }
        working = true
        failure = nil
        Task { @MainActor in
            defer { working = false }
            do {
                let p = try await prepare()
                let card = try await api.proposeOrOpenCard(
                    space: p.space, writes: p.writes, title: p.title, kind: p.kind, why: p.why, from: p.from)
                shell.openCard(id: card.id)
            } catch is CancellationError {
            } catch ConsoleError.signedOut {
            } catch {
                if inline { failure = error.localizedDescription }
                else { toasts.show(error.localizedDescription, tone: .bad) }
            }
        }
    }
}
