import SwiftUI

// Phase 7: settings whose values are not in any record (`Drawer.saves`). Each group is its own
// section, drawn with the ordinary setting rows, and its own "Save with passkey" sends only the
// settings the person changed through the group's write. It never joins the record diff.

/// How a save group's changed values become its write. Pure, so the tests can run it on the
/// recorded answers.
enum OptionsSaves {
    /// A save group's write, as the confirm sheet sends it.
    struct Write: Equatable {
        let target: JSON
        let change: JSON
    }

    /// The group's values as read, by setting path.
    static func values(_ group: OptionsSave) -> [String: JSON] {
        var out: [String: JSON] = [:]
        for s in group.settings where out[s.path] == nil { out[s.path] = s.value }
        return out
    }

    /// Whether a toggle's value is on (a value may come back as text).
    static func isOn(_ v: JSON) -> Bool { v.bool == true || v.string == "true" || v.string == "on" }

    /// The settings the person changed, with their new values, in the group's order. An
    /// optional slot left unset is not sent: the write has no unset.
    static func changed(_ group: OptionsSave, _ values: [String: JSON]) -> [(setting: OptionsSetting, value: JSON)] {
        group.settings.compactMap { s in
            guard s.unavailable == nil else { return nil }
            let now = values[s.path] ?? s.value
            if s.kind == "toggle" {
                return isOn(now) == isOn(s.value) ? nil : (s, JSON.bool(isOn(now)))
            }
            if RecordDiff.isNone(now) || now == "" { return nil }
            if now == s.value || (now.text != nil && now.text == s.value.text) { return nil }
            return (s, now)
        }
    }

    /// The group's write for `values`: nil when nothing changed or the group cannot be saved.
    /// Throws an `InputError` for a value its setting does not accept.
    static func write(_ group: OptionsSave, _ values: [String: JSON]) throws -> Write? {
        guard let save = group.save else { return nil }
        let list = changed(group, values)
        guard !list.isEmpty else { return nil }
        if group.into == "target" {
            // The one toggle is the target; the save's own target is the current value.
            return Write(target: .string(isOn(list[0].value) ? "on" : "off"), change: .null)
        }
        var change = JSON.object([:])
        for (s, v) in list {
            if let p = OptionsEdit.problem(s, v) { throw InputError(p) }
            let text = (v.text ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            let out: JSON
            if group.into == "numbers" {
                guard let n = Int(text) else { throw InputError("\(s.label): enter a whole number.") }
                out = .number(Double(n))
            } else {
                out = .string(text)
            }
            change = at(change, s.path, out)
        }
        return Write(target: save.target, change: change)
    }

    /// `object` with `value` at dotted `path`, making the objects on the way.
    static func at(_ object: JSON, _ path: String, _ value: JSON) -> JSON {
        let keys = path.split(separator: ".").map(String.init)
        guard let first = keys.first else { return value }
        var o = object.object ?? [:]
        o[first] = keys.count == 1 ? value : at(o[first] ?? .object([:]), keys.dropFirst().joined(separator: "."), value)
        return .object(o)
    }

    /// The confirm sheet's request for the group's write.
    static func request(
        _ group: OptionsSave, _ values: [String: JSON], instance: String, onDone: @escaping () -> Void
    ) throws -> WriteRequest? {
        guard let save = group.save, let w = try write(group, values) else { return nil }
        var facts = [Fact("Instance", instance, mono: true)]
        var lines: [DiffLine] = []
        for (s, v) in changed(group, values) {
            let label = s.kind == "toggle" ? s.label : "\(s.label) (\(s.path))"
            if s.kind == "toggle" {
                lines.append(.remove("\(label): \(isOn(s.value) ? "on" : "off")"))
                lines.append(.add("\(label): \(isOn(v) ? "on" : "off")"))
            } else {
                lines.append(.remove("\(label): \(display(s, s.value))"))
                lines.append(.add("\(label): \(display(s, v))"))
            }
        }
        facts.append(Fact("Settings", group.label))
        return WriteRequest(
            title: save.title, subtitle: group.hint.isEmpty ? nil : group.hint, facts: facts, lines: lines,
            action: save.action, target: w.target, change: w.change, destructive: save.destructive,
            confirmLabel: "Save with passkey", onDone: { _ in onDone() })
    }

    private static func display(_ s: OptionsSetting, _ v: JSON) -> String {
        if RecordDiff.isNone(v) || v == "" { return "unset" }
        return s.choices.first { $0.matches(v) }?.label ?? v.text ?? v.compactText
    }
}

/// One save group: its settings as ordinary rows, and its own Save with passkey. Its values
/// start again whenever the drawer answers new ones (the view is identified by the group).
struct SaveGroupSection: View {
    let group: OptionsSave
    let instance: String
    var disabled = false
    let onRequest: (WriteRequest) -> Void
    let onDone: () -> Void
    @State private var values: [String: JSON]
    @State private var failure: String?

    init(
        group: OptionsSave, instance: String, disabled: Bool = false,
        onRequest: @escaping (WriteRequest) -> Void, onDone: @escaping () -> Void
    ) {
        self.group = group
        self.instance = instance
        self.disabled = disabled
        self.onRequest = onRequest
        self.onDone = onDone
        _values = State(initialValue: OptionsSaves.values(group))
    }

    private var changed: Int { OptionsSaves.changed(group, values).count }

    var body: some View {
        Section {
            ForEach(group.settings) { s in
                SettingField(
                    setting: s,
                    value: Binding(
                        get: { values[s.path] ?? .null },
                        set: { values[s.path] = $0 }),
                    disabled: disabled || group.save == nil,
                    problem: problem(s),
                    changed: OptionsSaves.changed(group, values).contains { $0.setting.path == s.path })
            }
            if let why = group.unavailable, group.save == nil {
                Text(why).font(Theme.Fonts.meta).foregroundStyle(Theme.warn)
                    .fixedSize(horizontal: false, vertical: true)
            } else if group.save != nil, !disabled {
                if let failure {
                    Text(failure).font(Theme.Fonts.meta).foregroundStyle(Theme.bad)
                }
                HStack(spacing: 8) {
                    Button("Save with passkey") { save() }
                        .buttonStyle(RowButtonStyle(.primary))
                        .disabled(changed == 0)
                    if changed > 0 {
                        Button("Discard") {
                            values = OptionsSaves.values(group)
                            failure = nil
                        }
                        .buttonStyle(RowButtonStyle(.quiet))
                    }
                }
            }
        } header: {
            Text(group.label)
        } footer: {
            if !group.hint.isEmpty { Text(group.hint) }
        }
    }

    /// A changed value its setting does not accept.
    private func problem(_ s: OptionsSetting) -> String? {
        guard let v = OptionsSaves.changed(group, values).first(where: { $0.setting.path == s.path })?.value
        else { return nil }
        return OptionsEdit.problem(s, v)
    }

    private func save() {
        do {
            failure = nil
            if let r = try OptionsSaves.request(group, values, instance: instance, onDone: onDone) {
                onRequest(r)
            }
        } catch {
            failure = error.localizedDescription
        }
    }
}
