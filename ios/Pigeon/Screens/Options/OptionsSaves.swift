import SwiftUI

/// How a save group's changed values become its write. Pure, so the tests can run it on the
/// recorded answers.
enum OptionsSaves {
    /// A save group’s target and change, as the card receives them.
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

}
/// Changes values kept outside the instance record, sending only the changed values.
struct SaveGroupForm: View {
    let group: OptionsSave
    let instance: String
    @State private var values: [String: JSON]
    var proposal = CardProposalFlow()

    init(group: OptionsSave, instance: String) {
        self.group = group
        self.instance = instance
        _values = State(initialValue: OptionsSaves.values(group))
    }

    var body: some View {
        ReviewForm(title: "Change \(group.label)", subtitle: group.hint, problem: proposal.failure,
                   working: proposal.working, review: propose) {
            ForEach(group.settings) { s in
                SettingField(setting: s, value: Binding(get: { values[s.path] ?? .null }, set: { values[s.path] = $0 }))
            }
        }
    }

    private func propose() {
        proposal.submit(inline: true) {
            guard let save = group.save, let write = try OptionsSaves.write(group, values) else {
                throw InputError("Nothing changes.")
            }
            return CardProposal(space: instance, title: save.title, kind: "setting", why: group.hint,
                                writes: [CardWrite(action: save.action, target: write.target, change: write.change)])
        }
    }
}
