import SwiftUI

/// What a collection's item sheet edits: an item by its key, or a new one.
struct ItemRef: Identifiable, Hashable {
    let collection: OptionsCollection
    /// The item's key; nil to add one.
    let key: String?
    var id: String { collection.id + "|" + (key ?? "+") }
}

/// A collection's item (a bucket connection): its facts, Edit, its credentials and Remove,
/// presented as a sheet. Edits and removal each open their own card.
struct ItemScreen: View {
    let ref: ItemRef
    let model: OptionsModel
    @Environment(ConsoleAPI.self) private var api
    @Environment(\.dismiss) private var dismiss
    @State private var editing: ItemRef?
    var proposal = CardProposalFlow()

    private var item: OptionsItem? {
        currentCollection?.items.first { $0.key == ref.key }
    }

    /// The collection as the drawer answers it now (after a reload).
    private var currentCollection: OptionsCollection? {
        model.drawer?.connections.compactMap { c -> OptionsCollection? in
            if case .collection(let x) = c, x.id == ref.collection.id { return x }
            return nil
        }.first
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(ref.key ?? "").font(.headline.monospaced()).foregroundStyle(Theme.ink)
                            .textSelection(.enabled)
                        Text("\(ref.collection.noun.capitalized) · \(model.drawer?.title ?? "")")
                            .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    }
                }
                Section {
                    if let item {
                        ForEach(item.facts.facts) { f in KeyValueRow(f.label, f.value) }
                    }
                } header: {
                    HStack {
                        Text("Source")
                        Spacer()
                        if model.editable, item != nil {
                            Button("Change…") {
                                if let currentCollection { editing = ItemRef(collection: currentCollection, key: ref.key) }
                            }.textCase(nil)
                        }
                    }
                }
                let creds = item?.credentials ?? []
                if !creds.isEmpty {
                    Section("Credentials") {
                        ForEach(creds.filter(\.shown)) { c in
                            OptionsCredentialRow(credential: c, model: model, onVerify: verify)
                        }
                    }
                }
                if model.editable, item != nil {
                    Section {
                        Button("Remove \(ref.collection.noun)…", role: .destructive) { remove() }
                    } footer: {
                        Text("A saved key stays in the Secrets Store.")
                    }
                }
            }
            .listStyle(.insetGrouped)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) { Button("Done") { dismiss() } }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
        .sheet(item: $editing) { ItemEditSheet(ref: $0, model: model) }
    }

    private func verify(_ read: OptionsRead) async -> String? {
        do {
            let answer = try await api.op(read.op, args: read.args)
            await model.load(api)
            return OptionsEdit.summary(answer)
        } catch {
            return error.localizedDescription
        }
    }

    private func remove() {
        guard let key = ref.key else { return }
        proposal.submit {
            let record = model.base
            let path = ref.collection.recordPath
            let collection = OptionsEdit.value(record, path)
            let next = OptionsEdit.setting(record, path, OptionsEdit.settingItem(collection, key: key, nil),
                                           keep: model.drawer?.field ?? path)
            return CardProposal(space: model.instance, title: "Remove \(key)", kind: "record",
                                why: "A saved key stays in the Secrets Store.",
                                writes: [try model.recordWrite(from: record, to: next)])
        }
    }
}

/// Edit an item or add one with a new name, then open a card for that record change.
struct ItemEditSheet: View {
    let ref: ItemRef
    let model: OptionsModel
    @Environment(\.dismiss) private var dismiss
    @State private var values: JSON = .object([:])
    @State private var name = ""
    @State private var record: JSON = .null
    var proposal = CardProposalFlow()

    var body: some View {
        NavigationStack {
            Form {
                if ref.key == nil {
                    Section {
                        TextField("Name", text: $name)
                            .font(Theme.Fonts.idBody)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                    } footer: {
                        Text("The \(ref.collection.noun)’s name in the record.")
                    }
                }
                Section {
                    ForEach(ref.collection.item.filter { OptionsEdit.shown($0, field: "", in: values) }) { s in
                        SettingField(
                            setting: s,
                            value: Binding(
                                get: { OptionsEdit.value(values, s.recordPath) },
                                set: { values = RecordDiff.setting(values, path: s.recordPath, $0.present) }),
                            problem: proposal.failure == nil ? nil : OptionsEdit.problem(s, OptionsEdit.value(values, s.recordPath)))
                    }
                } footer: {
                    if let failure = proposal.failure { Text(failure).foregroundStyle(Theme.bad) }
                }
            }
            .disabled(proposal.working)
            .navigationTitle(ref.key == nil ? "Add \(ref.collection.noun)" : "Edit source")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() }.disabled(proposal.working) }
                ToolbarItem(placement: .confirmationAction) { Button("Propose card") { propose() }.disabled(proposal.working) }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
        .interactiveDismissDisabled(proposal.working)
        .onAppear(perform: start)
    }

    private func start() {
        guard record.isNull else { return }
        record = model.base
        let path = ref.collection.recordPath
        if let key = ref.key {
            let now = OptionsEdit.itemValue(OptionsEdit.value(record, path), key: key)
            values = now.object == nil ? .object([:]) : now
        }
    }

    private func propose() {
        proposal.submit(inline: true) {
            let key = (ref.key ?? name).trimmingCharacters(in: .whitespacesAndNewlines)
            guard !key.isEmpty else { throw InputError("Fill in a name.") }
            if let first = OptionsEdit.problems(ref.collection.item, field: "", in: values).values.sorted().first {
                throw InputError(first)
            }
            let path = ref.collection.recordPath
            let collection = OptionsEdit.value(record, path)
            if ref.key == nil, !OptionsEdit.itemValue(collection, key: key).isNull {
                throw InputError("A \(ref.collection.noun) named \(key) exists.")
            }
            let base = collection.isNull ? JSON.object([:]) : collection
            let item = (values.object ?? [:]).filter { !RecordDiff.isNone($0.value) && $0.value != "" }
            let next = OptionsEdit.setting(record, path, OptionsEdit.settingItem(base, key: key, .object(item)),
                                           keep: model.drawer?.field ?? path)
            return CardProposal(space: model.instance, title: "\(ref.key == nil ? "Add" : "Change") \(key)",
                                kind: "record", writes: [try model.recordWrite(from: record, to: next)])
        }
    }
}

/// Edits one setting, or collects the settings needed to enable a capability.
struct RecordOptionForm: View {
    enum Scope: Identifiable {
        case enable
        case setting(OptionsSetting)

        var id: String {
            switch self {
            case .enable: return "enable"
            case .setting(let s): return "setting:\(s.id)"
            }
        }
    }

    let model: OptionsModel
    let drawer: OptionsDrawer
    let scope: Scope
    @State private var base: JSON
    @State private var next: JSON
    @State private var choices: [String: OptionsChoice] = [:]
    var proposal = CardProposalFlow()

    init(model: OptionsModel, drawer: OptionsDrawer, scope: Scope) {
        self.model = model
        self.drawer = drawer
        self.scope = scope
        let record = model.base
        _base = State(initialValue: record)
        switch scope {
        case .enable:
            _next = State(initialValue: OptionsEdit.enabling(record, field: drawer.field, settings: drawer.settings,
                                                            onKind: drawer.onKind, enable: drawer.enable))
        case .setting:
            _next = State(initialValue: record)
        }
    }

    private var title: String {
        switch scope {
        case .enable: return "Enable \(drawer.title)"
        case .setting(let s): return "Change \(s.label)"
        }
    }

    private var settings: [OptionsSetting] {
        switch scope {
        case .enable: return drawer.settings.filter { OptionsEdit.shown($0, field: drawer.field, in: next) }
        case .setting(let s): return [s]
        }
    }

    var body: some View {
        ReviewForm(title: title, problem: proposal.failure, working: proposal.working, review: propose) {
            ForEach(settings) { s in
                let value = Binding<JSON>(get: { OptionsEdit.value(next, s.recordPath) }, set: {
                    next = OptionsEdit.setting(next, s.recordPath, $0.present, keep: drawer.field)
                })
                if s.kind == "modes" {
                    ModesField(setting: s, selected: mode(s)?.value, onChoose: { choice in
                        choices[s.recordPath] = choice
                        next = OptionsEdit.choosing(choice, in: next, keep: drawer.field)
                    })
                } else if s.kind == "rows", s.unavailable == nil {
                    RowsField(setting: s, value: value, approved: OptionsEdit.value(base, s.recordPath))
                } else {
                    SettingField(setting: s, value: value, onChoose: { choices[s.recordPath] = $0 })
                }
            }
        }
    }

    private func mode(_ s: OptionsSetting) -> OptionsChoice? {
        choices[s.recordPath] ?? OptionsEdit.mode(s, in: next) ?? s.choices.first { $0.value == s.value.text }
    }

    private func propose() {
        proposal.submit(inline: true) {
            for s in settings where s.unavailable == nil {
                if s.kind == "modes" {
                    guard let choice = mode(s) else { throw InputError("Choose \(s.label.lowercased()).") }
                    if let why = choice.why { throw InputError(why) }
                } else if let problem = OptionsEdit.problem(s, OptionsEdit.value(next, s.recordPath)) {
                    throw InputError(problem)
                }
            }
            guard drawer.version == base["version"].int else {
                throw InputError("The record has changed. Read the options again.")
            }
            let changes = settings.compactMap { choices[$0.recordPath]?.change }
            return CardProposal(space: model.instance, title: title, kind: "record",
                                writes: [try model.recordWrite(from: base, to: next, choices: changes)])
        }
    }
}
