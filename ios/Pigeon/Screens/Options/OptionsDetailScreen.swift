import SwiftUI

/// The approved capability settings and the actions that propose changes.
struct OptionsDetailScreen: View {
    /// The row's title, until the drawer answers.
    let title: String
    /// Called after a write, so the list can read its rows again.
    var onWrite: () -> Void = {}
    @State private var model: OptionsModel
    @Environment(ConsoleAPI.self) private var api
    var proposal = CardProposalFlow()
    private let enabling: Bool
    @State private var request: WriteRequest?
    @State private var form: RecordOptionForm.Scope?
    @State private var group: OptionsSave?
    @State private var item: ItemRef?
    @State private var adding: ItemRef?

    init(instance: String, row: OptionsRow, enabling: Bool = false, onWrite: @escaping () -> Void = {}) {
        title = row.title
        self.onWrite = onWrite
        self.enabling = enabling
        _model = State(initialValue: OptionsModel(instance: instance, capability: row.name))
    }

    var body: some View {
        List {
            if let drawer = model.drawer {
                header(drawer)
                if enabling || !(drawer.settings.isEmpty && !drawer.saveGroups.isEmpty) {
                    settings(drawer)
                }
                saves(drawer)
                connections(drawer)
                checks(drawer)
                danger(drawer)
            } else if let failure = model.failure {
                Section { ErrorState(message: failure) { await model.load(api) } }
            } else {
                Section { LoadingRows(count: 4) }
            }
        }
        .listStyle(.insetGrouped)
        .navigationTitle(model.drawer?.title ?? title)
        .navigationBarTitleDisplayMode(.inline)
        .task { await model.load(api) }
        .refreshable { await model.load(api) }
        .task(id: running) { await follow() }
        .confirmSheet($request)
        .sheet(item: $form) { scope in
            if let d = model.drawer { RecordOptionForm(model: model, drawer: d, scope: scope) }
        }
        .sheet(item: $group) { SaveGroupForm(group: $0, instance: model.instance) }
        .sheet(item: $item) { ItemScreen(ref: $0, model: model) }
        .sheet(item: $adding) { ItemEditSheet(ref: $0, model: model) }
    }

    // MARK: Header

    @ViewBuilder
    private func header(_ d: OptionsDrawer) -> some View {
        Section {
            VStack(alignment: .leading, spacing: 8) {
                if !d.about.isEmpty {
                    Text(d.about).font(Theme.Fonts.body).foregroundStyle(Theme.ink2)
                        .fixedSize(horizontal: false, vertical: true)
                }
                HStack(spacing: 6) {
                    StatusPill(d.on ? "On" : "Off", tone: d.on ? .ok : .neutral)
                    if let a = d.attention { StatusPill(a.text, tone: a.pillTone) }
                    if d.readOnly { StatusPill("Read-only", tone: .neutral) }
                }
                if model.stale {
                    Text("The record has changed since this was read. Pull to read it again.")
                        .font(Theme.Fonts.meta).foregroundStyle(Theme.warn)
                }
            }
            .padding(.vertical, 4)
            KeyValueRow("Record field", d.field, mono: true)
            ForEach(d.facts.facts) { f in KeyValueRow(f.label, f.value) }
        }
    }

    // MARK: Settings

    @ViewBuilder
    private func settings(_ d: OptionsDrawer) -> some View {
        let shown = d.settings.filter { OptionsEdit.shown($0, field: d.field, in: model.base) }
        Section("Settings") {
            if shown.isEmpty {
                MutedNoteRow(d.declared ? "Nothing to set here." : "Nothing to set. It is on or off.")
            }
            ForEach(shown) { s in
                OptionValueRow(setting: s, value: s.value)
                if d.on, model.editable, s.unavailable == nil, OptionsEdit.knownKinds.contains(s.kind) {
                    Button("Change \(s.label)…") { form = .setting(s) }
                }
            }
            ForEach(d.problems.indices, id: \.self) { i in
                Text(d.problems[i].message).font(Theme.Fonts.meta).foregroundStyle(Theme.bad)
            }
            if !d.on, enabling, model.editable, d.onKind != "non_empty" || !d.settings.isEmpty {
                Button("Enable \(d.title)…") { form = .enable }
            }
        }
    }

    @ViewBuilder
    private func saves(_ d: OptionsDrawer) -> some View {
        ForEach(d.saveGroups) { g in
            Section {
                ForEach(g.settings) { s in OptionValueRow(setting: s, value: s.value) }
                if let why = g.unavailable { MutedNoteRow(why) }
                if !d.readOnly, g.save != nil { Button("Change \(g.label)…") { group = g } }
            } header: {
                Text(g.label)
            } footer: {
                if !g.hint.isEmpty { Text(g.hint) }
            }
        }
    }

    // MARK: Connections and credentials

    @ViewBuilder
    private func connections(_ d: OptionsDrawer) -> some View {
        let shown = d.connections.filter {
            if case .credential(let c) = $0 { return c.shown }
            if case .unknown = $0 { return false }
            return true
        }
        Section {
            if shown.isEmpty { MutedNoteRow("None.") }
            ForEach(shown) { c in
                switch c {
                case .credential(let cred):
                    OptionsCredentialRow(credential: cred, model: model, onVerify: { await read($0) })
                case .collection(let col):
                    collection(col)
                case .unknown:
                    EmptyView()
                }
            }
        } header: {
            Text("Connections and credentials")
        } footer: {
            if !shown.isEmpty { Text("Credential values are entered only on the card and are never shown back.") }
        }
    }

    @ViewBuilder
    private func collection(_ col: OptionsCollection) -> some View {
        ForEach(col.items) { it in
            Button {
                item = ItemRef(collection: col, key: it.key)
            } label: {
                HStack {
                    ListRow(
                        title: it.key,
                        subtitle: it.facts.pairs.map { $0.1 }.joined(separator: " · "),
                        monoTitle: true
                    ) {
                        if let worst = it.credentials.first(where: { $0.state == "needs_action" || $0.state == "missing" }) {
                            StatusPill(worst.state == "missing" ? "Key missing" : "Needs action", tone: .warn)
                        }
                    }
                    Image(systemName: "chevron.right").font(.footnote.weight(.semibold))
                        .foregroundStyle(Theme.muted)
                }
            }
            .buttonStyle(.plain)
        }
        if col.items.isEmpty { MutedNoteRow("No \(col.noun)s yet.") }
        if model.editable {
            Button {
                adding = ItemRef(collection: col, key: nil)
            } label: {
                Label("Add \(col.noun)", systemImage: "plus")
            }
        }
    }

    // MARK: Checks

    @ViewBuilder
    private func checks(_ d: OptionsDrawer) -> some View {
        let list = d.checks.filter { if case .unknown = $0 { return false } else { return true } }
        Section("Checks") {
            if list.isEmpty { MutedNoteRow("None.") }
            ForEach(list) { c in
                CheckRow(
                    check: c, disabled: d.readOnly || proposal.working,
                    onRead: { await read($0) },
                    onWrite: checkWrite)
            }
        }
    }

    // MARK: Danger zone

    @ViewBuilder
    private func danger(_ d: OptionsDrawer) -> some View {
        Section {
            if d.on, d.danger.canDisable, model.editable {
                Button(role: .destructive) {
                    proposal.submit { try await model.disable(api) }
                } label: {
                    HStack {
                        Text("Disable \(d.title)…")
                        if proposal.working { Spacer(); ProgressView() }
                    }
                }
                .disabled(proposal.working)
            } else {
                MutedNoteRow(d.on ? "This capability cannot be disabled here." : "Off on this instance.")
            }
        } header: {
            Text("Danger zone")
        } footer: {
            if d.on, d.danger.canDisable {
                Text(d.danger.alsoRemoves.isEmpty
                    ? d.danger.effect
                    : "\(d.danger.effect) Also removes \(d.danger.alsoRemoves.joined(separator: ", ")).")
            }
        }
    }

    // MARK: Actions

    /// Whether a planned check is running, so the screen follows it.
    private var running: Bool {
        model.drawer?.checks.contains {
            if case .planned(let p) = $0 { return p.state == "running" }
            return false
        } ?? false
    }

    /// Reads the drawer again every five seconds while a check runs.
    private func follow() async {
        while running {
            try? await Task.sleep(for: .seconds(5))
            if Task.isCancelled { return }
            await model.load(api)
        }
    }

    /// Runs a resolved read (Verify, a check) and answers it in one line; reads the drawer
    /// again, as the read may change a state.
    private func read(_ r: OptionsRead) async -> String? {
        do {
            let answer = try await api.op(r.op, args: r.args)
            await model.load(api)
            return OptionsEdit.summary(answer)
        } catch {
            return error.localizedDescription
        }
    }

    private func checkWrite(_ w: OptionsWrite) {
        switch w.action {
        case "digitalocean-droplet-start", "digitalocean-droplet-cancel":
            // These one-click check controls are not accepted by the card API.
            request = WriteRequest(title: w.title, facts: [Fact("Instance", model.instance, mono: true)],
                                   action: w.action, target: w.target, change: w.change, destructive: w.destructive,
                                   onDone: { _ in Task { await model.load(api); onWrite() } })
        default:
            proposal.submit {
                CardProposal(space: model.instance, title: w.title,
                             writes: [CardWrite(action: w.action, target: w.target, change: w.change)])
            }
        }
    }
}
