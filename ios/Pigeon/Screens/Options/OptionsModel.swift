import Foundation
import Observation

/// One capability's Manage screen: its drawer (`capability_options`), the approved record it
/// was resolved from (`instances_list`), and the draft the person is editing. Every settings
/// change is one `instance-put` of the draft, through the drawer's `save`.
@MainActor
@Observable
final class OptionsModel {
    let instance: String
    let capability: String
    /// Whether the screen was opened to turn the capability on (the list's Enable).
    let enabling: Bool

    private(set) var drawer: OptionsDrawer?
    /// The record as approved.
    private(set) var base: JSON = .null
    /// The record as edited.
    var record: JSON = .null
    /// The `change` of each chosen choice that adds to the write, by record path.
    var choiceChanges: [String: JSON] = [:]
    /// The mode the person chose for each `modes` setting, by its record path. Kept through a
    /// reload (a credential set), whose answer may carry new writes for it.
    private(set) var modes: [String: String] = [:]
    private(set) var failure: String?
    /// Set when the record has moved on since the drawer was resolved.
    private(set) var stale = false

    init(instance: String, capability: String, enabling: Bool) {
        self.instance = instance
        self.capability = capability
        self.enabling = enabling
    }

    var field: String { drawer?.field ?? "" }

    /// Whether the record may be edited here.
    var editable: Bool { drawer.map { !$0.readOnly && $0.save != nil } ?? false }

    // MARK: Loading

    /// Reads the drawer and the record. A pending draft is kept when `keepDraft` and the
    /// record has not moved on; otherwise the draft starts again from the record.
    func load(_ api: ConsoleAPI, keepDraft: Bool = false) async {
        do {
            async let d = api.op(
                "capability_options",
                args: ["instance": .string(instance), "capability": .string(capability)],
                as: OptionsDrawer.self)
            async let r = InstanceRecordLoader.load(api, id: instance)
            let drawer = try await d
            let record = try await r ?? .null
            let moved = record != base
            self.drawer = drawer
            stale = (record["version"].int ?? drawer.version) != drawer.version
            failure = nil
            if moved || !keepDraft {
                base = record
                self.record = record
                choiceChanges = [:]
                modes = [:]
                if enabling, !drawer.on, editable {
                    self.record = OptionsEdit.enabling(
                        record, field: drawer.field, settings: drawer.settings,
                        onKind: drawer.onKind, enable: drawer.enable)
                }
            } else {
                // The same record: the chosen modes again, with the reloaded writes (a key
                // just saved adds its fingerprint).
                for s in drawer.settings where s.kind == "modes" {
                    if let v = modes[s.recordPath], let m = s.choices.first(where: { $0.value == v }), m.why == nil {
                        self.record = OptionsEdit.choosing(m, in: self.record, keep: drawer.field)
                    }
                }
            }
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            failure = error.localizedDescription
        }
    }

    // MARK: The draft

    var changes: [RecordChange] { RecordDiff.changes(base, record) }
    var pending: Bool { !changes.isEmpty }

    func discard() {
        record = base
        choiceChanges = [:]
        modes = [:]
    }

    // MARK: Modes

    /// The chosen mode of a `modes` setting: the person's choice, else what the draft holds,
    /// else what the server says the record holds.
    func mode(_ setting: OptionsSetting) -> String? {
        if let v = modes[setting.recordPath] { return v }
        if record != base, let m = OptionsEdit.mode(setting, in: record) { return m.value }
        return setting.value.text
    }

    /// Chooses `mode`: every one of its writes goes into the draft. A mode with a `why` cannot
    /// be chosen yet.
    func choose(_ mode: OptionsChoice, for setting: OptionsSetting) {
        guard mode.why == nil else { return }
        modes[setting.recordPath] = mode.value
        record = OptionsEdit.choosing(mode, in: record, keep: field)
        choiceChanges[setting.recordPath] = mode.change
    }

    /// Stages every write of a credential's offer into the draft; the drawer's save sends it.
    func stage(_ offer: OptionsOffer) {
        record = OptionsEdit.offering(offer, in: record, keep: field)
    }

    /// What a credential's offer button does: stage it, while the record may be edited here.
    var offerAction: ((OptionsOffer) -> Void)? {
        guard editable else { return nil }
        return { [weak self] offer in self?.stage(offer) }
    }

    /// Whether the draft already holds an offer's writes.
    func staged(_ offer: OptionsOffer) -> Bool { OptionsEdit.holds(offer, in: record) }

    /// Whether a credential is shown: one a mode lists, only while a mode listing it is chosen
    /// (the server's `shown` until the person chooses); any other, as the server says.
    func shows(_ credential: OptionsCredential) -> Bool {
        guard let drawer, OptionsEdit.modeCredentials(drawer.settings).contains(credential.id) else {
            return credential.shown
        }
        let settings = drawer.settings.filter { $0.kind == "modes" && modes[$0.recordPath] != nil }
        if settings.isEmpty { return credential.shown }
        return settings.contains { s in
            s.choices.first { $0.value == modes[s.recordPath] }?.credentials?.contains(credential.id) == true
        }
    }

    /// The value at `path` in the draft.
    func value(_ path: String) -> JSON { OptionsEdit.value(record, path) }

    /// Sets `path` in the draft (removes it when nil).
    func set(_ path: String, _ value: JSON?) {
        record = OptionsEdit.setting(record, path, value, keep: field)
    }

    /// Whether `setting` is shown, as the draft stands.
    func shown(_ setting: OptionsSetting) -> Bool {
        OptionsEdit.shown(setting, field: field, in: record)
    }

    /// What is wrong with the draft's settings, by record path, while the capability is on in it.
    var problems: [String: String] {
        guard let drawer, pending else { return [:] }
        var out = OptionsEdit.problems(drawer.settings, field: field, in: record)
        for s in drawer.settings where s.kind == "modes" && s.unavailable == nil && shown(s) {
            let chosen = s.choices.first { $0.value == mode(s) }
            if let why = chosen?.why {
                out[s.recordPath] = why
            } else if chosen == nil, !s.optional {
                out[s.recordPath] = "Choose \(s.label.lowercased())."
            }
        }
        return out
    }

    /// The server's problems with the approved record on `path`.
    func serverProblems(_ setting: OptionsSetting) -> [String] {
        // `fields` may name paths under the capability's field or whole record paths.
        let own = Set(setting.fields ?? [])
        let field = self.field
        return (drawer?.problems ?? []).filter {
            own.contains($0.path) || own.contains(field.isEmpty ? $0.path : "\(field).\($0.path)")
                || $0.path == setting.path
                || $0.path.hasPrefix(setting.path.isEmpty ? "" : setting.path + ".")
        }.map(\.message)
    }

    // MARK: Writes

    /// Review: the draft as one `instance-put`, through the drawer's `save`.
    func saveRequest(onDone: @escaping () -> Void) -> WriteRequest? {
        guard let drawer, let save = drawer.save, pending else { return nil }
        let turningOn = !drawer.on
        return WriteRequest(
            title: turningOn ? "Enable \(drawer.title)?" : "Save \(drawer.title)?",
            subtitle: save.title,
            facts: [Fact("Instance", instance, mono: true), Fact("Capability", drawer.title)],
            lines: RecordDiff.lines(base, changes),
            action: save.action,
            target: save.target,
            change: OptionsEdit.saveChange(record, choices: choiceChanges.values.sorted { $0.compactText < $1.compactText }),
            destructive: save.destructive,
            confirmLabel: turningOn ? "Enable with passkey" : "Approve with passkey",
            onDone: { _ in onDone() })
    }

    /// Disable: the approved record without the capability's field and those of what it also
    /// removes (`also_remove_fields`; from an older server, each read from its own drawer),
    /// as one destructive `instance-put`.
    func disableRequest(_ api: ConsoleAPI, onDone: @escaping () -> Void) async throws -> WriteRequest? {
        guard let drawer, let save = drawer.save, drawer.danger.canDisable else { return nil }
        var fields = [drawer.field]
        var titles: [String] = []
        if let given = drawer.danger.alsoRemoveFields, given.count == drawer.danger.alsoRemoves.count {
            fields += given
            titles = drawer.danger.alsoRemoves
        } else {
            for name in drawer.danger.alsoRemoves {
                let other = try await api.op(
                    "capability_options",
                    args: ["instance": .string(instance), "capability": .string(name)],
                    as: OptionsDrawer.self)
                fields.append(other.field)
                titles.append(other.title)
            }
        }
        let next = OptionsEdit.disabling(base, fields: fields)
        let list = RecordDiff.changes(base, next)
        guard !list.isEmpty else { return nil }
        var facts = [Fact("Instance", instance, mono: true), Fact("Capability", drawer.title)]
        if !titles.isEmpty { facts.append(Fact("Also removes", titles.joined(separator: ", "))) }
        return WriteRequest(
            title: "Disable \(drawer.title)?",
            subtitle: drawer.danger.effect,
            facts: facts,
            lines: RecordDiff.lines(base, list),
            action: save.action,
            target: save.target,
            change: RecordDiff.putChange(next),
            destructive: true,
            confirmLabel: "Disable with passkey",
            onDone: { _ in onDone() })
    }
}

extension WriteRequest {
    /// The confirm sheet's request for a resolved write, sent as the drawer gave it.
    init(_ write: OptionsWrite, subtitle: String? = nil, facts: [Fact] = [], confirmLabel: String? = nil,
         onDone: @escaping @MainActor (WriteResult) -> Void)
    {
        self.init(
            title: write.title, subtitle: subtitle, facts: facts, action: write.action,
            target: write.target, change: write.change, destructive: write.destructive,
            confirmLabel: confirmLabel, onDone: onDone)
    }
}
