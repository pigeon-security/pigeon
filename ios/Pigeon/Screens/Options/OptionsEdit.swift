import Foundation

/// How the options screens edit a record: values at a setting's record path, rows, collection
/// items, Enable and Disable, and the checks the app makes as one types. Pure, so the tests can
/// run it on the recorded answers. Nothing here knows a capability by name: every path comes
/// from the drawer (`capability_options`).
enum OptionsEdit {
    // MARK: Values

    /// The value at dotted `path` of `record`.
    static func value(_ record: JSON, _ path: String) -> JSON {
        path.isEmpty ? record : RecordDiff.at(record, path)
    }

    /// `record` with dotted `path` set to `value` (removed when nil). An object below `keep`
    /// left empty by a removal is removed too, so the record never gains `spaces: {}`; `keep`
    /// (the capability's field) and what is above it stay as `RecordDiff.setting` leaves them.
    static func setting(_ record: JSON, _ path: String, _ value: JSON?, keep: String) -> JSON {
        var next = RecordDiff.setting(record, path: path, value)
        guard case .none = value else { return next }
        var parts = path.split(separator: ".").map(String.init)
        let floor = keep.split(separator: ".").count
        while parts.count > floor + 1 {
            parts.removeLast()
            let parent = parts.joined(separator: ".")
            guard RecordDiff.at(next, parent).object?.isEmpty == true else { break }
            next = RecordDiff.setting(next, path: parent, nil)
        }
        return next
    }

    /// What a field's typed text is in the record: nil (absent) when empty.
    static func text(_ s: String) -> JSON? { JSON.string(s).present }

    /// What a toggle is in the record: `false` is written as absent, as the record does.
    static func toggle(_ on: Bool) -> JSON? { on ? JSON.bool(true).present : JSON?.none }

    /// A list field's text as the record's array: comma-separated, blanks dropped; nil when empty.
    static func list(_ text: String) -> JSON? {
        let items = ConsoleFormat.list(text)
        if items.isEmpty { return JSON?.none }
        return JSON.array(items.map { .string($0) }).present
    }

    /// A list value as the field's text.
    static func listText(_ value: JSON) -> String {
        value.items.compactMap(\.text).joined(separator: ", ")
    }

    // MARK: Rows

    /// A rows setting's value as rows: a list as it is, a map as one row per entry with its key
    /// in the `key` column, sorted by key.
    static func rows(_ value: JSON, map: Bool, key: String?) -> [JSON] {
        if !map { return value.items }
        let k = key ?? "key"
        return (value.object ?? [:]).sorted { $0.key < $1.key }.map { entry in
            var row = entry.value.object ?? [:]
            row[k] = .string(entry.key)
            return .object(row)
        }
    }

    /// Rows as the record's value (nil when there are none): a list, or a map keyed by `key`.
    static func rowsValue(_ rows: [JSON], map: Bool, key: String?) -> JSON? {
        guard !rows.isEmpty else { return nil }
        if !map { return .array(rows) }
        let k = key ?? "key"
        var out: [String: JSON] = [:]
        for row in rows {
            var o = row.object ?? [:]
            let name = o.removeValue(forKey: k)?.text ?? ""
            out[name] = .object(o)
        }
        return .object(out)
    }

    /// `row` with column `column` set to `value` (removed when nil).
    static func row(_ row: JSON, _ column: String, _ value: JSON?) -> JSON {
        RecordDiff.setting(row.object == nil ? .object([:]) : row, path: column, value)
    }

    // MARK: Collections

    /// The items of a collection's record value: a map by name, or a list whose items carry a
    /// `name`.
    static func itemValue(_ collection: JSON, key: String) -> JSON {
        if collection.object != nil { return collection[key] }
        return collection.items.first { $0["name"].string == key } ?? .null
    }

    /// `collection` with the item `key` set to `item` (removed when nil), keeping its form.
    static func settingItem(_ collection: JSON, key: String, _ item: JSON?) -> JSON? {
        if let list = collection.array {
            var out = list.filter { $0["name"].string != key }
            if var o = item?.object {
                o["name"] = .string(key)
                if let i = list.firstIndex(where: { $0["name"].string == key }) {
                    out.insert(.object(o), at: Swift.min(i, out.count))
                } else {
                    out.append(.object(o))
                }
            }
            if out.isEmpty { return JSON?.none }
            return JSON.array(out).present
        }
        let next = RecordDiff.setting(collection, key, item)
        if next.object?.isEmpty == true { return JSON?.none }
        return next.present
    }

    // MARK: Enable and Disable

    /// Whether `field` is a catalogue entry, on by being present (`data = {}` turns it on),
    /// rather than a profile on by `{state: "enabled"}`. As `RecordDiff.changes` counts it.
    static func isEntry(_ field: String) -> Bool {
        if RecordDiff.entryPaths.contains(field) { return true }
        guard field.hasPrefix("capabilities.") else { return false }
        let rest = field.dropFirst("capabilities.".count)
        return !rest.isEmpty && !rest.contains(".")
    }

    /// `record` with the drawer's capability turned on, its settings as they are. With the
    /// drawer's `on_kind` and `enable`, `enable` is written at `field` (merged into what is
    /// there, so its settings stay); `non_empty` is turned on by its first row, so nothing is
    /// added. Without them (an older server) it is worked out from `field`: an entry gains its
    /// object, a profile `state: "enabled"`, and a field that is itself a rows setting waits
    /// for its first row.
    static func enabling(
        _ record: JSON, field: String, settings: [OptionsSetting], onKind: String? = nil,
        enable: JSON? = nil
    ) -> JSON {
        if onKind == "non_empty" { return record }
        if onKind != nil, let enable, enable != .null {
            guard let add = enable.object else { return RecordDiff.setting(record, path: field, enable) }
            var o = value(record, field).object ?? [:]
            for (k, v) in add { o[k] = v }
            return RecordDiff.setting(record, path: field, .object(o))
        }
        if settings.contains(where: { $0.path.isEmpty }) { return record }
        var o = value(record, field).object ?? [:]
        if !isEntry(field) { o["state"] = "enabled" }
        return RecordDiff.setting(record, path: field, .object(o))
    }

    /// `record` without each of `fields` (the capability's own, then what Disable also removes).
    static func disabling(_ record: JSON, fields: [String]) -> JSON {
        fields.reduce(record) { RecordDiff.setting($0, path: $1, nil) }
    }

    // MARK: Checks as one types

    /// Whether `text` matches `pattern` (JavaScript source, anchored). A pattern this platform
    /// cannot compile accepts everything: the platform's own check is the one that counts.
    static func matches(_ text: String, _ pattern: String?) -> Bool {
        guard let pattern, !pattern.isEmpty,
            let re = try? NSRegularExpression(pattern: pattern)
        else { return true }
        let range = NSRange(text.startIndex..., in: text)
        guard let m = re.firstMatch(in: text, range: range) else { return false }
        return m.range == range
    }

    /// Whether `setting` is shown: its `shown_if` path (under `field`) has a value in `record`.
    static func shown(_ setting: OptionsSetting, field: String, in record: JSON) -> Bool {
        guard let path = setting.shownIf, !path.isEmpty else { return true }
        let full = field.isEmpty ? path : "\(field).\(path)"
        return !RecordDiff.isNone(value(record, full))
    }

    /// What is wrong with `value` for `setting`, or nil: a required value missing, a value not
    /// matching its pattern, one too long, or too many rows.
    static func problem(_ setting: OptionsSetting, _ v: JSON) -> String? {
        if RecordDiff.isNone(v) || v == "" {
            return setting.optional || setting.kind == "toggle" ? nil : "Fill in \(setting.label.lowercased())."
        }
        switch setting.kind {
        case "text", "choice", "placement":
            let s = v.text ?? ""
            if setting.max > 0, s.count > setting.max {
                return "\(setting.label): at most \(setting.max) characters."
            }
            if !matches(s, setting.pattern) { return invalid(setting) }
        case "list":
            for item in v.items {
                let s = item.text ?? ""
                if setting.max > 0, s.count > setting.max {
                    return "\(setting.label): each at most \(setting.max) characters."
                }
                if !matches(s, setting.pattern) { return invalid(setting) }
            }
        case "rows":
            let list = rows(v, map: setting.map, key: setting.key)
            if setting.max > 0, list.count > setting.max {
                return "\(setting.label): at most \(setting.max)."
            }
            for (i, row) in list.enumerated() {
                for column in setting.columns {
                    if let p = problem(column, Self.value(row, column.recordPath)) {
                        return "\(setting.label) \(i + 1): \(p)"
                    }
                }
            }
        default:
            break
        }
        return nil
    }

    private static func invalid(_ setting: OptionsSetting) -> String {
        setting.hint.isEmpty ? "Enter a valid \(setting.label.lowercased())." : "\(setting.label): \(setting.hint)"
    }

    /// The problems with the drawer's shown settings in `record`, by record path.
    static func problems(_ settings: [OptionsSetting], field: String, in record: JSON) -> [String: String] {
        var out: [String: String] = [:]
        for s in settings where shown(s, field: field, in: record) {
            if let p = problem(s, value(record, s.recordPath)) { out[s.recordPath] = p }
        }
        return out
    }

    // MARK: Writes

    /// The `instance-put` change for `next`: the record as text, with each chosen choice's
    /// `change` merged in (Jobs' audit bucket).
    static func saveChange(_ next: JSON, choices: [JSON]) -> JSON {
        var change = RecordDiff.putChange(next).object ?? [:]
        for c in choices {
            for (k, v) in c.object ?? [:] { change[k] = v }
        }
        return .object(change)
    }

    /// A credential's typed value: the single value, or the pair joined by its separator.
    /// Throws when a part is empty.
    static func credentialValue(_ input: OptionsInput, first: String, second: String) throws -> JSON {
        let a = first.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !a.isEmpty else { throw InputError("Enter \((input.first ?? "the value").lowercased()).") }
        guard input.isPair else { return ["value": .string(a)] }
        let b = second.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !b.isEmpty else { throw InputError("Enter \((input.second ?? "the second part").lowercased()).") }
        return ["value": .string(a + (input.sep ?? ":") + b)]
    }

    /// A read's answer in one line, for a check row.
    static func summary(_ answer: JSON) -> String {
        for k in ["message", "summary", "state", "status"] {
            if let s = answer[k].text, !s.isEmpty { return s }
        }
        if let list = answer.array { return list.count == 1 ? "1 item" : "\(list.count) items" }
        if let o = answer.object {
            for (k, v) in o.sorted(by: { $0.key < $1.key }) {
                if let list = v.array { return "\(list.count) \(ConsoleFormat.words(k))" }
            }
        }
        let text = answer.compactText
        return text.count > 120 ? String(text.prefix(120)) + "…" : text
    }
}

extension JSON {
    /// This value as an optional for a record edit: absent (`.none`) when null or an empty
    /// string. A ternary such as `x ? nil : value` must not be used for that: `JSON` takes the
    /// `nil` literal itself, so it would answer `.some(.null)`.
    var present: JSON? {
        switch self {
        case .null: return Optional<JSON>.none
        case .string(let s) where s.isEmpty: return Optional<JSON>.none
        default: return Optional<JSON>.some(self)
        }
    }
}
