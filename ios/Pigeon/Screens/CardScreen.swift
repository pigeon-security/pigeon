import SwiftUI

/// Review a person's or an agent's card using the same routes.
struct CardScreen: View {
    let id: String
    var approve = false
    @Environment(ConsoleAPI.self) private var api
    @Environment(\.scenePhase) private var scenePhase
    @State private var consent = RelinkConsent()
    @State private var card: CardView?
    @State private var review: CardView?
    @State private var typed: [Int: String] = [:]
    @State private var edits: [Int: JSON] = [:]
    @State private var numberEdits: [Int: String] = [:]
    @State private var task: Task<Void, Never>?
    @State private var error: String?
    @State private var confirmDiscard = false
    @State private var discarded = false
    @State private var openedReview = false
    @State private var needsReload = false

    private var dirty: Bool { !edits.isEmpty || !numberEdits.isEmpty }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                if discarded {
                    Label("Card discarded", systemImage: "checkmark.circle")
                } else if let card {
                    details(card)
                } else if error == nil {
                    ProgressView("Loading card…")
                }
                if let error { Text(error).foregroundStyle(Theme.bad) }
                if task != nil, card != nil { ProgressView() }
                if !discarded, (card == nil && error != nil) || needsReload {
                    Button("Reload card", action: reload).disabled(task != nil)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding()
        }
        .background(Theme.bg)
        .navigationTitle("Card")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if !discarded, card != nil {
                Button("Reload", action: reload).disabled(task != nil || review != nil)
            }
        }
        .onAppear { if card == nil, !discarded { reload() } }
        .onDisappear { clearSecrets(); cancelWork(); consent.close() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .background {
                clearSecrets()
                if task != nil { cancelWork() }
            }
        }
        .sheet(item: $review) { reviewed in
            CardApproveSheet(card: reviewed) { result in
                if let result { replace(result) } else { needsReload = true }
            }
        }
        .confirmationDialog("Discard this card?", isPresented: $confirmDiscard, titleVisibility: .visible) {
            Button("Discard", role: .destructive, action: discard)
        } message: {
            Text("The card will close without making its writes.")
        }
    }

    @ViewBuilder private func details(_ card: CardView) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(card.title).font(.title2.bold()).accessibilityAddTraits(.isHeader)
            ViewThatFits(in: .horizontal) {
                HStack { chips(card) }
                VStack(alignment: .leading) { chips(card) }
            }
            if !card.why.isEmpty { Text(card.why) }
            Text((["Asked by \(card.asked.by)", card.asked.via] + [card.asked.from].compactMap { $0 }).joined(separator: " · "))
                .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
        }
        if !card.inputs.isEmpty {
            CardSection("Inputs") {
                ForEach(card.inputs.indices, id: \.self) { index in field(card, index: index) }
                if card.canChange, !card.canEditInputs, card.inputs.contains(where: { $0.kind != "secret" }) {
                    Text("Some changes are only available as digests. To edit these inputs, return to the original settings or requester.")
                        .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                }
            }
            .disabled(task != nil || needsReload)
        }
        CardChecks(checks: card.checks)
        CardSection("Writes, in order") { CardWrites(writes: card.writes) }
        if !card.steps.isEmpty {
            CardSection("Steps") {
                ForEach(Array(card.steps.enumerated()), id: \.offset) { index, step in Text("\(index + 1). \(step)") }
            }
        }
        if !card.waits.isEmpty {
            CardSection("Waits for") {
                ForEach(card.waits) { wait in
                    VStack(alignment: .leading) {
                        Text(wait.title)
                        Text("\(cardState(wait.state)) · \(wait.id)").font(Theme.Fonts.id)
                    }
                }
            }
        }
        if let outcome = card.outcome {
            CardSection("Outcome") {
                Text(outcome.status.capitalized).font(Theme.Fonts.heading)
                if let summary = outcome.summary { Text(summary) }
                if let error = outcome.error { Text(error).foregroundStyle(Theme.bad) }
                if let ms = outcome.finishedMs {
                    Text(Date(timeIntervalSince1970: ms / 1000).formatted()).font(Theme.Fonts.meta)
                }
            }
        }
        if card.canChange {
            CardSection("Actions") {
                if ["draft", "failed"].contains(card.state), LinkedRelink.webCardURL(card) != nil {
                    Button("Continue at Cloudflare…") {
                        do { try consent.open(card: card) }
                        catch { self.error = error.localizedDescription }
                    }
                    .disabled(dirty)
                    Text("Sign in if asked, then continue from this card in the web console. When Cloudflare returns, close the browser sheet and use Check to verify the grant.")
                        .font(Theme.Fonts.meta)
                }
                if dirty {
                    Button("Update inputs") { update(card) }.buttonStyle(.borderedProminent)
                    Button("Reset edits") { edits = [:]; numberEdits = [:] }
                }
                Button("Check") { check(card) }.disabled(dirty)
                Button("Approve…") { clearSecrets(); review = card }.disabled(!card.canApprove || dirty)
                Button("Discard…", role: .destructive) { confirmDiscard = true }
            }
            .disabled(task != nil || needsReload)
        }
    }

    @ViewBuilder private func chips(_ card: CardView) -> some View {
        StatusChip(cardState(card.state), tone: cardTone(card.state))
        StatusChip(card.label, tone: .neutral)
        StatusChip(card.space, tone: .neutral)
        StatusChip(card.canApprove ? "\(card.who.capitalized) · You may approve" : "Requires \(card.who)",
                   tone: card.canApprove ? .accent : .neutral)
    }

    @ViewBuilder private func field(_ card: CardView, index: Int) -> some View {
        let input = card.inputs[index]
        VStack(alignment: .leading, spacing: 4) {
            if input.kind == "secret" {
                if card.canChange {
                    CardSecureField(label: input.label, text: Binding(get: { typed[input.write] ?? "" }, set: { typed[input.write] = $0 }))
                } else { Label(input.label, systemImage: "lock") }
            } else {
                CardInputField(input: input, value: Binding(
                    get: { edits[index] ?? input.value ?? .null }, set: { edits[index] = $0 }
                ), number: Binding(
                    get: { numberEdits[index] ?? input.value?.text ?? "" }, set: { numberEdits[index] = $0 }
                ), editable: card.canEditInputs)
            }
            if let hint = input.hint, !hint.isEmpty {
                Text(hint).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            }
        }
    }

    private func reload() {
        clearSecrets()
        run {
            let latest = try await api.card(id: id)
            try Task.checkCancellation()
            replace(latest)
            if approve, !openedReview, latest.canApprove {
                openedReview = true
                review = latest
            }
        }
    }

    private func replace(_ latest: CardView) {
        card = latest
        edits = [:]
        numberEdits = [:]
        needsReload = false
        error = nil
        clearSecrets()
    }

    private func update(_ card: CardView) {
        do {
            let writes = try replacementWrites(card)
            clearSecrets()
            run {
                let updated = try await api.updateCard(id: id, writes: writes)
                try Task.checkCancellation()
                replace(updated)
            }
        } catch { self.error = error.localizedDescription }
    }

    private func replacementWrites(_ card: CardView) throws -> [CardWrite] {
        guard card.canEditInputs else { throw ConsoleError.rejected(["This card's full changes are not available."]) }
        var changes = card.writes.map(\.change)
        for (index, input) in card.inputs.enumerated() where input.kind != "secret" {
            let value: JSON
            if let raw = numberEdits[index] {
                guard let number = Double(raw), number.isFinite else {
                    throw ConsoleError.rejected(["\(input.label) needs a number."])
                }
                value = .number(number)
            } else if let edit = edits[index] {
                value = edit
            } else { continue }
            guard changes.indices.contains(input.write), !card.isSecretWrite(input.write) else {
                throw ConsoleError.badResponse("An input does not match its write.")
            }
            if input.required == true, value.string?.isEmpty == true {
                throw ConsoleError.rejected(["Enter \(input.label)."])
            }
            if let pattern = input.pattern, let text = value.string,
                text.range(of: pattern, options: .regularExpression) == nil {
                throw ConsoleError.rejected(["\(input.label) has the wrong format."])
            }
            let path = input.path.split(separator: ".", omittingEmptySubsequences: false)
            changes[input.write] = try setting(value, at: path[...], in: changes[input.write])
        }
        return card.writes.enumerated().map { index, write in
            CardWrite(action: write.action, target: write.target, change: card.isSecretWrite(index) ? .null : changes[index])
        }
    }

    private func setting(_ value: JSON, at path: ArraySlice<Substring>, in original: JSON) throws -> JSON {
        guard let key = path.first else { return value }
        guard !key.isEmpty, original.isNull || original.object != nil else {
            throw ConsoleError.badResponse("An input path does not match its change.")
        }
        var object = original.object ?? [:]
        object[String(key)] = try setting(value, at: path.dropFirst(), in: original[String(key)])
        return .object(object)
    }

    private func check(_ card: CardView) {
        defer { clearSecrets() }
        do {
            let values = try card.secretValues(typed, matchingCheck: false)
            run {
                let checked = try await api.checkCard(id: id, values: values)
                try Task.checkCancellation()
                replace(checked)
            }
        } catch { self.error = error.localizedDescription }
    }

    private func discard() {
        clearSecrets()
        run {
            try await api.discardCard(id: id)
            try Task.checkCancellation()
            discarded = true
        }
    }

    private func clearSecrets() { typed = [:] }

    private func cancelWork() {
        if task != nil { needsReload = true }
        task?.cancel()
        task = nil
    }

    private func run(_ work: @escaping @MainActor () async throws -> Void) {
        guard task == nil else { return }
        error = nil
        task = Task { @MainActor in
            do { try await work() }
            catch {
                if !Task.isCancelled {
                    self.error = error.localizedDescription
                    if card != nil { needsReload = true }
                }
            }
            if !Task.isCancelled { task = nil }
        }
    }
}
