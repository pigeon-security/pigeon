import SwiftUI

// The sheets of the options screens. Every write is the app's one `ConfirmSheet`: a credential's
// set (its typed value only as a digest at begin and the value at finish), a check's Start and
// Cancel, Review and Disable. A collection's item opens `ItemScreen`, presented as approvals
// are (medium and large detents, drag indicator); its edits join the record diff.

/// Set or replace a credential: a secure field (two for a pair), then the passkey. The value
/// goes only to the credential's `set` write and is never shown again.
struct CredentialSheet: View {
    let credential: OptionsCredential
    let write: OptionsWrite
    let instance: String
    let onDone: () -> Void
    @State private var first = ""
    @State private var second = ""

    private var request: WriteRequest {
        let done = onDone
        var r = WriteRequest(
            write,
            subtitle: "Saved to the instance’s Secrets Store and never shown again. The record does not change.",
            facts: [
                Fact("Instance", instance, mono: true),
                Fact("Credential", credential.label),
                Fact("Scope", credential.scope),
            ],
            confirmLabel: "Save with passkey",
            onDone: { _ in done() })
        r.change = .null
        r.secret = true
        return r
    }

    var body: some View {
        ConfirmSheet(request, prepare: {
            try OptionsEdit.credentialValue(credential.input, first: first, second: second)
        }) {
            VStack(alignment: .leading, spacing: 10) {
                secure(credential.input.isPair ? (credential.input.first ?? "Key") : credential.label, $first)
                if credential.input.isPair {
                    secure(credential.input.second ?? "Secret", $second)
                }
                Text("A secure field: no autofill and no reveal. The platform keeps only what you save here.")
                    .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func secure(_ label: String, _ text: Binding<String>) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(Theme.Fonts.meta.weight(.semibold)).foregroundStyle(Theme.ink)
            SecureField(label, text: text)
                .font(Theme.Fonts.idBody)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .textFieldStyle(.roundedBorder)
        }
    }
}

/// A credential to set, with the write that sets it.
struct CredentialRef: Identifiable {
    let credential: OptionsCredential
    let write: OptionsWrite
    var id: String { credential.id + "|" + write.action + "|" + write.target.compactText }
}

/// What a collection's item sheet edits: an item by its key, or a new one.
struct ItemRef: Identifiable, Hashable {
    let collection: OptionsCollection
    /// The item's key; nil to add one.
    let key: String?
    var id: String { collection.id + "|" + (key ?? "+") }
}

/// A collection's item (a bucket connection): its facts, Edit, its credentials and Remove,
/// presented as approvals are. Edit and Remove join the record diff, shown here too.
struct ItemScreen: View {
    let ref: ItemRef
    let model: OptionsModel
    @Environment(ConsoleAPI.self) private var api
    @Environment(\.dismiss) private var dismiss
    @State private var editing: ItemRef?
    @State private var credential: CredentialRef?
    @State private var request: WriteRequest?

    private var item: OptionsItem? {
        ref.collection.items.first { $0.key == ref.key }
            ?? currentCollection?.items.first { $0.key == ref.key }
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
                        if model.editable {
                            Button("Edit") { editing = ref }.textCase(nil)
                        }
                    }
                } footer: {
                    Text("Edit adds the change to the record diff.")
                }
                let creds = (currentCollection?.items.first { $0.key == ref.key } ?? item)?.credentials ?? []
                if !creds.isEmpty {
                    Section("Credentials") {
                        ForEach(creds.filter(\.shown)) { c in
                            CredentialRow(
                                credential: c, disabled: !model.editable,
                                onSet: { credential = CredentialRef(credential: c, write: $0) },
                                onVerify: { await verify($0) },
                                onOffer: model.offerAction,
                                staged: { model.staged($0) })
                        }
                    }
                }
                if model.editable {
                    Section {
                        Button("Remove \(ref.collection.noun)…", role: .destructive) { remove() }
                    } footer: {
                        Text("Removes it from the record (one diff, approved with your passkey). A saved key stays in the Secrets Store.")
                    }
                }
            }
            .listStyle(.insetGrouped)
            .safeAreaInset(edge: .bottom) {
                if model.pending {
                    DiffBar(
                        lines: RecordDiff.lines(model.base, model.changes),
                        count: model.changes.count,
                        problems: Array(model.problems.values).sorted(),
                        onDiscard: { model.discard() },
                        onReview: { request = model.saveRequest { reload() } })
                }
            }
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) { Button("Done") { dismiss() } }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
        .sheet(item: $editing) { ItemEditSheet(ref: $0, model: model) }
        .sheet(item: $credential) { c in
            CredentialSheet(credential: c.credential, write: c.write, instance: model.instance) { reload() }
        }
        .confirmSheet($request)
    }

    private func verify(_ read: OptionsRead) async -> String? {
        do {
            let answer = try await api.op(read.op, args: read.args)
            reload()
            return OptionsEdit.summary(answer)
        } catch {
            return error.localizedDescription
        }
    }

    private func reload() {
        Task { await model.load(api, keepDraft: true) }
    }

    private func remove() {
        guard let key = ref.key else { return }
        let path = ref.collection.recordPath
        model.set(path, OptionsEdit.settingItem(model.value(path), key: key, nil))
        dismiss()
    }
}

/// Edit or Add a collection's item: its settings (and a name, to add), then Apply, which puts
/// the change in the record diff.
struct ItemEditSheet: View {
    let ref: ItemRef
    let model: OptionsModel
    @Environment(\.dismiss) private var dismiss
    @State private var values: JSON = .object([:])
    @State private var name = ""
    @State private var failure: String?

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
                            problem: failure == nil ? nil : OptionsEdit.problem(s, OptionsEdit.value(values, s.recordPath)))
                    }
                } footer: {
                    if let failure { Text(failure).foregroundStyle(Theme.bad) }
                }
            }
            .navigationTitle(ref.key == nil ? "Add \(ref.collection.noun)" : "Edit source")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) { Button("Apply") { apply() } }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
        .onAppear(perform: start)
    }

    private func start() {
        let path = ref.collection.recordPath
        if let key = ref.key {
            let now = OptionsEdit.itemValue(model.value(path), key: key)
            values = now.object == nil ? .object([:]) : now
        }
    }

    private func apply() {
        let key = (ref.key ?? name).trimmingCharacters(in: .whitespacesAndNewlines)
        let problems = OptionsEdit.problems(ref.collection.item, field: "", in: values)
        if key.isEmpty {
            failure = "Fill in a name."
            return
        }
        if let first = problems.values.sorted().first {
            failure = first
            return
        }
        let path = ref.collection.recordPath
        let collection = model.value(path)
        if ref.key == nil, !OptionsEdit.itemValue(collection, key: key).isNull {
            failure = "A \(ref.collection.noun) named \(key) exists."
            return
        }
        // An empty collection starts as a map by name.
        let base = collection.isNull ? JSON.object([:]) : collection
        var item = values.object ?? [:]
        item = item.filter { !RecordDiff.isNone($0.value) && $0.value != "" }
        model.set(path, OptionsEdit.settingItem(base, key: key, .object(item)))
        dismiss()
    }
}
