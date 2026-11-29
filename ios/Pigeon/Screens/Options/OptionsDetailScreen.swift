import SwiftUI

/// A capability's Manage screen, drawn from `capability_options` alone: the header and facts,
/// then Settings, Connections and credentials, Checks and the Danger zone, always in that
/// order, in one scroll. Settings edit a draft of the record; while it differs, the diff bar
/// takes the tab bar's place, and Review sends it as one `instance-put` through the confirm
/// sheet. Credentials and checks send the drawer's resolved writes as they are.
struct OptionsDetailScreen: View {
    /// The row's title, until the drawer answers.
    let title: String
    /// Called after a write, so the list can read its rows again.
    var onWrite: () -> Void = {}
    @State private var model: OptionsModel
    @Environment(ConsoleAPI.self) private var api
    @Environment(ToastCenter.self) private var toasts
    @Environment(ShellState.self) private var shell
    @Environment(ManifestStore.self) private var store
    @State private var request: WriteRequest?
    @State private var credential: CredentialRef?
    @State private var item: ItemRef?
    @State private var adding: ItemRef?
    @State private var preparing = false

    init(instance: String, row: OptionsRow, enabling: Bool = false, onWrite: @escaping () -> Void = {}) {
        title = row.title
        self.onWrite = onWrite
        _model = State(initialValue: OptionsModel(instance: instance, capability: row.name, enabling: enabling))
    }

    var body: some View {
        List {
            if let drawer = model.drawer {
                header(drawer)
                if !(drawer.settings.isEmpty && !drawer.saveGroups.isEmpty) {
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
        .refreshable { await model.load(api, keepDraft: true) }
        .task(id: running) { await follow() }
        .safeAreaInset(edge: .bottom) {
            if model.pending {
                DiffBar(
                    lines: RecordDiff.lines(model.base, model.changes),
                    count: model.changes.count,
                    problems: Array(model.problems.values).sorted(),
                    onDiscard: { model.discard() },
                    onReview: { request = model.saveRequest { written() } })
            }
        }
        .onChange(of: model.pending) { _, pending in shell.barHidden = pending }
        .onDisappear { shell.barHidden = false }
        .confirmSheet($request)
        .sheet(item: $credential) { c in
            CredentialSheet(credential: c.credential, write: c.write, instance: model.instance) {
                credentialWritten()
            }
        }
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
                    if model.pending {
                        StatusPill(model.changes.count == 1 ? "1 unsaved change" : "\(model.changes.count) unsaved changes", tone: .accent)
                    }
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
        let shown = d.settings.filter { model.shown($0) }
        Section {
            if shown.isEmpty {
                MutedNoteRow(d.declared ? "Nothing to set here." : "Nothing to set. It is on or off.")
            }
            ForEach(shown) { s in
                let binding = Binding<JSON>(
                    get: { model.value(s.recordPath) },
                    set: { model.set(s.recordPath, $0.present) })
                if s.kind == "modes" {
                    ModesField(
                        setting: s, selected: model.mode(s), disabled: !model.editable,
                        problem: model.problems[s.recordPath],
                        onChoose: { model.choose($0, for: s) })
                } else if s.kind == "rows" {
                    RowsField(
                        setting: s, value: binding,
                        approved: OptionsEdit.value(model.base, s.recordPath),
                        disabled: !model.editable)
                } else {
                    SettingField(
                        setting: s, value: binding, disabled: !model.editable,
                        problem: model.problems[s.recordPath],
                        changed: model.value(s.recordPath) != OptionsEdit.value(model.base, s.recordPath),
                        onChoose: { model.choiceChanges[s.recordPath] = $0?.change })
                }
                ForEach(model.serverProblems(s), id: \.self) { p in
                    Text(p).font(Theme.Fonts.meta).foregroundStyle(Theme.bad)
                }
            }
        } header: {
            Text("Settings")
        } footer: {
            if !shown.isEmpty, model.editable {
                Text("Writes \(d.field). Changes wait in the record diff until you review them.")
            }
        }
    }

    // MARK: Saves

    /// Settings kept outside the record: each group its own section with its own Save with
    /// passkey, sending only what changed. Never part of the record diff.
    @ViewBuilder
    private func saves(_ d: OptionsDrawer) -> some View {
        ForEach(d.saveGroups) { g in
            SaveGroupSection(
                group: g, instance: model.instance,
                onRequest: { request = $0 },
                onDone: { credentialWritten() })
                .id(g)
        }
    }

    // MARK: Connections and credentials

    @ViewBuilder
    private func connections(_ d: OptionsDrawer) -> some View {
        let shown = d.connections.filter {
            if case .credential(let c) = $0 { return model.shows(c) }
            if case .unknown = $0 { return false }
            return true
        }
        Section {
            if shown.isEmpty { MutedNoteRow("None.") }
            ForEach(shown) { c in
                switch c {
                case .credential(let cred):
                    CredentialRow(
                        credential: cred, disabled: d.readOnly,
                        onSet: { credential = CredentialRef(credential: cred, write: $0) },
                        onVerify: { await read($0) },
                        onOffer: model.offerAction,
                        staged: { model.staged($0) })
                case .collection(let col):
                    collection(col)
                case .unknown:
                    EmptyView()
                }
            }
        } header: {
            Text("Connections and credentials")
        } footer: {
            if !shown.isEmpty { Text("Each credential is saved with its own passkey approval. Values are never shown back.") }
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
                    check: c, disabled: d.readOnly,
                    onRead: { await read($0) },
                    onWrite: { w in
                        request = WriteRequest(w, facts: [Fact("Instance", model.instance, mono: true)]) { _ in
                            Task { await model.load(api, keepDraft: true) }
                        }
                    })
            }
        }
    }

    // MARK: Danger zone

    @ViewBuilder
    private func danger(_ d: OptionsDrawer) -> some View {
        Section {
            if d.on, d.danger.canDisable, model.editable {
                Button(role: .destructive) {
                    disable()
                } label: {
                    HStack {
                        Text("Disable \(d.title)…")
                        if preparing { Spacer(); ProgressView() }
                    }
                }
                .disabled(preparing)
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
            await model.load(api, keepDraft: true)
        }
    }

    /// Runs a resolved read (Verify, a check) and answers it in one line; reads the drawer
    /// again, as the read may change a state.
    private func read(_ r: OptionsRead) async -> String? {
        do {
            let answer = try await api.op(r.op, args: r.args)
            await model.load(api, keepDraft: true)
            return OptionsEdit.summary(answer)
        } catch {
            return error.localizedDescription
        }
    }

    private func disable() {
        preparing = true
        Task {
            defer { preparing = false }
            do {
                if let r = try await model.disableRequest(api, onDone: { written() }) {
                    request = r
                } else {
                    toasts.show("Nothing changes.", tone: .info)
                }
            } catch {
                toasts.show(error.localizedDescription, tone: .bad)
            }
        }
    }

    /// After Review or Disable: the record moved on, so the draft starts again.
    private func written() {
        Task {
            await model.load(api)
            await store.refresh(api)
            onWrite()
        }
    }

    private func credentialWritten() {
        Task {
            await model.load(api, keepDraft: true)
            onWrite()
        }
    }
}
