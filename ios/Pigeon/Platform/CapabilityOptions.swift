import Foundation

// The two capability-options reads, decoded exactly as `src/capabilities/src/console/options.rs`
// serializes them (docs/plans/capability-options.md):
//
// - `capabilities_options {instance}` answers an [`OptionsList`]: each capability's row.
// - `capability_options {instance, capability}` answers an [`OptionsDrawer`]: one capability's
//   settings, connections, checks and Danger zone, every write resolved.
//
// The app draws both with fixed primitives (`Screens/Options/`), with no capability names.

/// `capabilities_options {instance}`.
struct OptionsList: Decodable, Equatable {
    let instance: String
    let version: Int
    let capabilities: [OptionsRow]
}

/// One capability's row in the list.
struct OptionsRow: Decodable, Equatable, Identifiable, Hashable {
    let name: String
    let title: String
    let about: String
    /// What it adds to the console: "Access › Secrets".
    let adds: [String]
    /// `always`, `on` or `opt_in`.
    let enablement: String
    let on: Bool
    let declared: Bool
    let readOnly: Bool
    /// The options summary; empty when nothing is set.
    let summary: String
    let attention: OptionsAttention?
    let needs: [OptionsNeed]
    let canEnable: Bool
    let canDisable: Bool
    let alsoRemoves: [String]

    var id: String { name }

    enum CodingKeys: String, CodingKey {
        case name, title, about, adds, enablement, on, declared, summary, attention, needs
        case readOnly = "read_only"
        case canEnable = "can_enable"
        case canDisable = "can_disable"
        case alsoRemoves = "also_removes"
    }
}

/// What a capability needs before it can be on.
struct OptionsNeed: Decodable, Equatable, Hashable {
    /// The capability needed, or nil for a need in the record.
    let capability: String?
    let why: String
}

/// The pill on a row or a screen's header.
struct OptionsAttention: Decodable, Equatable, Hashable {
    /// `warn` or `danger`.
    let tone: String
    let text: String
}

/// A write ready for `/console/write/<action>/{begin,finish}`, sent as it is.
struct OptionsWrite: Decodable, Equatable, Hashable {
    let action: String
    /// The action's title, for the sheet.
    let title: String
    let destructive: Bool
    let target: JSON
    /// Null for a credential's set (the typed value goes there) and for the drawer's `save`
    /// (the record goes there).
    let change: JSON
}

/// A read ready for `/app/op`.
struct OptionsRead: Decodable, Equatable, Hashable {
    let op: String
    let args: JSON
}

/// A problem with the record, naming the setting path it is about.
struct OptionsProblem: Decodable, Equatable, Hashable {
    let capability: String
    let path: String
    let message: String
}

/// `(label, value)` pairs, sent as two-item arrays.
struct OptionsFacts: Decodable, Equatable, Hashable {
    let pairs: [(String, String)]

    init(_ pairs: [(String, String)]) { self.pairs = pairs }

    init(from decoder: Decoder) throws {
        let rows = try decoder.singleValueContainer().decode([[String]].self)
        pairs = rows.compactMap { $0.count == 2 ? ($0[0], $0[1]) : nil }
    }

    var facts: [Fact] { pairs.map { Fact($0.0, $0.1) } }

    static func == (a: Self, b: Self) -> Bool {
        a.pairs.map { [$0.0, $0.1] } == b.pairs.map { [$0.0, $0.1] }
    }

    func hash(into h: inout Hasher) {
        for p in pairs {
            h.combine(p.0)
            h.combine(p.1)
        }
    }
}

/// `capability_options {instance, capability}`.
struct OptionsDrawer: Decodable, Equatable {
    let instance: String
    let capability: String
    let title: String
    let about: String
    let declared: Bool
    let on: Bool
    /// How it is on: `state`, `entry` or `non_empty`. Nil from a server that does not say;
    /// the app then works it out from `field` (`OptionsEdit.enabling`).
    let onKind: String?
    /// The value to write at `field` to turn it on (`{"state": "enabled"}`, `{}`); null or
    /// absent for `non_empty`, where the first row turns it on.
    let enable: JSON?
    let readOnly: Bool
    /// The record version this was resolved from; an `instance-put` names it.
    let version: Int
    /// Where the settings sit in the record, dotted.
    let field: String
    let facts: OptionsFacts
    let attention: OptionsAttention?
    let settings: [OptionsSetting]
    let connections: [OptionsConnection]
    let checks: [OptionsCheck]
    let danger: OptionsDanger
    let problems: [OptionsProblem]
    /// How a settings change is saved (`instance-put`); nil when read-only.
    let save: OptionsWrite?
    let reads: [String]
    let writes: [String]
    /// Settings whose values are not in the record, each group saved by its own write
    /// (phase 7). Absent when there are none, and from an older server.
    let saves: [OptionsSave]?

    /// `saves`, or none.
    var saveGroups: [OptionsSave] { saves ?? [] }

    enum CodingKeys: String, CodingKey {
        case instance, capability, title, about, declared, on, version, field, facts, attention
        case settings, connections, checks, danger, problems, save, reads, writes, saves
        case readOnly = "read_only"
        case onKind = "on_kind"
        case enable
    }
}

/// A group of settings whose current values come from a read, not the record, saved by its own
/// write with only the settings changed: never through the record diff.
struct OptionsSave: Decodable, Equatable, Hashable, Identifiable {
    let id: String
    let label: String
    let hint: String
    /// How the changed values become the write: `change` (each as text at its dotted path),
    /// `numbers` (each as a whole number at its path) or `target` (the one toggle as the
    /// target, `on`/`off`, change null).
    let into: String
    /// `record_path` is empty; `path` is where the value goes in the change.
    let settings: [OptionsSetting]
    /// The write; nil when the current values could not be read (`unavailable` says why).
    let save: OptionsWrite?
    let unavailable: String?

    private enum Keys: String, CodingKey { case id, label, hint, into, settings, save, unavailable }

    init(
        id: String, label: String, hint: String = "", into: String, settings: [OptionsSetting],
        save: OptionsWrite?, unavailable: String? = nil
    ) {
        self.id = id
        self.label = label
        self.hint = hint
        self.into = into
        self.settings = settings
        self.save = save
        self.unavailable = unavailable
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        id = try c.decode(String.self, forKey: .id)
        label = try c.decode(String.self, forKey: .label)
        hint = try c.decodeIfPresent(String.self, forKey: .hint) ?? ""
        into = try c.decode(String.self, forKey: .into)
        settings = try c.decodeIfPresent([OptionsSetting].self, forKey: .settings) ?? []
        save = try c.decodeIfPresent(OptionsWrite.self, forKey: .save)
        unavailable = try c.decodeIfPresent(String.self, forKey: .unavailable)
    }
}

/// A setting with its value and, for a choice, its options.
struct OptionsSetting: Decodable, Equatable, Hashable, Identifiable {
    let path: String
    /// `<field>.<path>`, dotted; for a column or an item's setting, the path inside the row.
    let recordPath: String
    let label: String
    let hint: String
    /// `text`, `choice`, `toggle`, `list`, `rows` or `placement`.
    let kind: String
    let mono: Bool
    /// A JavaScript regex, anchored; nil for none.
    let pattern: String?
    /// The longest value in characters (for rows, the most rows); 0 for no limit.
    let max: Int
    let optional: Bool
    let shownIf: String?
    let shown: Bool
    let value: JSON
    let choices: [OptionsChoice]
    /// For `rows`: the key column, whether a map, and the columns.
    let key: String?
    let map: Bool
    let columns: [OptionsSetting]
    /// For `modes`: the record paths this setting's modes write, so a problem on any of them
    /// is shown here.
    let fields: [String]?
    /// Why the setting cannot be set here now; shown instead of a control.
    let unavailable: String?

    var id: String { recordPath + "|" + path }

    enum CodingKeys: String, CodingKey {
        case path, label, hint, kind, mono, pattern, max, optional, shown, value, choices, key, map
        case columns, fields, unavailable
        case recordPath = "record_path"
        case shownIf = "shown_if"
    }
}

/// One option of a choice. Shown and compared by `value`; written into the record as `json`.
struct OptionsChoice: Decodable, Equatable, Hashable, Identifiable {
    let value: String
    let label: String
    /// The choice as the record stores it (a redirect status as a number); `.null` removes the
    /// setting. Nil when the answer has no `json`: the record stores `value`.
    let json: JSON?
    /// Merged into the `instance-put` change when this is chosen.
    let change: JSON?
    /// One line under the choice (a mode).
    let hint: String?
    /// For a mode: every record field it writes (`json` null removes the field).
    let writes: [OptionsModeWrite]?
    /// For a mode: the connection credentials shown while it is chosen.
    let credentials: [String]?
    /// Why the mode cannot be chosen yet; nil when it can.
    let why: String?

    var id: String { value }

    /// What choosing this writes into the record: nil to remove the setting.
    var recordValue: JSON? {
        guard let json else { return JSON.string(value).present }
        return json.present
    }

    /// Whether `v`, a value in the record, is this choice.
    func matches(_ v: JSON) -> Bool {
        if let json, json != .null, json == v { return true }
        if json == .null, v == .null { return true }
        return v.text == value
    }

    init(
        value: String, label: String, json: JSON? = nil, change: JSON? = nil, hint: String? = nil,
        writes: [OptionsModeWrite]? = nil, credentials: [String]? = nil, why: String? = nil
    ) {
        self.value = value
        self.label = label
        self.json = json
        self.change = change
        self.hint = hint
        self.writes = writes
        self.credentials = credentials
        self.why = why
    }

    private enum Keys: String, CodingKey { case value, label, json, change, hint, writes, credentials, why }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        value = try c.decode(String.self, forKey: .value)
        label = try c.decode(String.self, forKey: .label)
        // Present and null means "remove"; absent means "the record stores `value`".
        if c.contains(.json) {
            json = try c.decode(JSON.self, forKey: .json)
        } else {
            json = Optional<JSON>.none
        }
        change = try c.decodeIfPresent(JSON.self, forKey: .change)
        hint = try c.decodeIfPresent(String.self, forKey: .hint)
        writes = try c.decodeIfPresent([OptionsModeWrite].self, forKey: .writes)
        credentials = try c.decodeIfPresent([String].self, forKey: .credentials)
        why = try c.decodeIfPresent(String.self, forKey: .why)
    }
}

/// One record field a mode writes.
struct OptionsModeWrite: Decodable, Equatable, Hashable {
    let path: String
    let recordPath: String
    /// The value to write; null removes the field.
    let json: JSON

    init(path: String, recordPath: String, json: JSON) {
        self.path = path
        self.recordPath = recordPath
        self.json = json
    }

    private enum Keys: String, CodingKey {
        case path, json
        case recordPath = "record_path"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        path = try c.decodeIfPresent(String.self, forKey: .path) ?? ""
        recordPath = try c.decode(String.self, forKey: .recordPath)
        if c.contains(.json) {
            json = try c.decode(JSON.self, forKey: .json)
        } else {
            json = JSON.null
        }
    }
}

/// How a credential's value is typed.
struct OptionsInput: Decodable, Equatable, Hashable {
    /// `single` or `pair`.
    let kind: String
    /// For a pair: the separator and the two parts' names.
    let sep: String?
    let first: String?
    let second: String?

    var isPair: Bool { kind == "pair" }
}

/// A credential, resolved. Never a value.
struct OptionsCredential: Decodable, Equatable, Hashable, Identifiable {
    let id: String
    let label: String
    let scope: String
    let input: OptionsInput
    let shown: Bool
    /// `missing`, `saved`, `verified` or `needs_action`.
    let state: String
    /// What to do, for `needs_action`.
    let action: String?
    let expiresMs: Double?
    /// The write that sets it; nil when it cannot be set yet (`why` says what is first).
    let set: OptionsWrite?
    let verify: OptionsRead?
    let why: String?
    /// Where the credential is kept outside pigeon, as a sentence shown in place of Set (`set`
    /// and `why` are null then). Absent when pigeon keeps it.
    let held: String?
    /// Record changes offered beside Set; absent when none.
    let offers: [OptionsOffer]?

    enum CodingKeys: String, CodingKey {
        case id, label, scope, input, shown, state, action, set, verify, why, held, offers
        case expiresMs = "expires_ms"
    }
}

/// A record change a credential offers ("Use owning account"): choosing it stages every write
/// into the record diff, as a chosen mode's.
struct OptionsOffer: Decodable, Equatable, Hashable, Identifiable {
    let id: String
    let label: String
    let hint: String
    /// `json` null writes the field absent.
    let writes: [OptionsModeWrite]

    private enum Keys: String, CodingKey { case id, label, hint, writes }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        id = try c.decode(String.self, forKey: .id)
        label = try c.decode(String.self, forKey: .label)
        hint = try c.decodeIfPresent(String.self, forKey: .hint) ?? ""
        writes = try c.decodeIfPresent([OptionsModeWrite].self, forKey: .writes) ?? []
    }
}

/// An item of a collection: a bucket connection.
struct OptionsItem: Decodable, Equatable, Hashable, Identifiable {
    let key: String
    let facts: OptionsFacts
    /// The item's values by setting path.
    let values: JSON
    let credentials: [OptionsCredential]

    var id: String { key }
}

/// A collection in the record, resolved.
struct OptionsCollection: Decodable, Equatable, Hashable, Identifiable {
    let id: String
    let path: String
    let recordPath: String
    let noun: String
    /// The item's settings, values null, for Add and Edit.
    let item: [OptionsSetting]
    let items: [OptionsItem]

    enum CodingKeys: String, CodingKey {
        case id, path, noun, item, items
        case recordPath = "record_path"
    }
}

/// A credential or a collection.
enum OptionsConnection: Decodable, Equatable, Hashable, Identifiable {
    case credential(OptionsCredential)
    case collection(OptionsCollection)
    /// A kind this app does not know yet: drawn as nothing.
    case unknown(String)

    var id: String {
        switch self {
        case .credential(let c): return "credential:" + c.id
        case .collection(let c): return "collection:" + c.id
        case .unknown(let k): return "unknown:" + k
        }
    }

    private enum Kind: String, CodingKey { case kind }

    init(from decoder: Decoder) throws {
        let kind = try decoder.container(keyedBy: Kind.self).decode(String.self, forKey: .kind)
        switch kind {
        case "credential": self = .credential(try OptionsCredential(from: decoder))
        case "collection": self = .collection(try OptionsCollection(from: decoder))
        default: self = .unknown(kind)
        }
    }
}

/// A check: a read the row shows, or a planned run.
enum OptionsCheck: Decodable, Equatable, Hashable, Identifiable {
    /// `auto`: run as the screen opens.
    case read(id: String, label: String, read: OptionsRead, auto: Bool)
    case planned(OptionsPlanned)
    case unknown(String)

    var id: String {
        switch self {
        case .read(let id, _, _, _): return "read:" + id
        case .planned(let p): return "planned:" + p.id
        case .unknown(let k): return "unknown:" + k
        }
    }

    private enum Keys: String, CodingKey { case kind, id, label, read, auto }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: Keys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "read":
            self = .read(
                id: try c.decode(String.self, forKey: .id),
                label: try c.decode(String.self, forKey: .label),
                read: try c.decode(OptionsRead.self, forKey: .read),
                auto: try c.decodeIfPresent(Bool.self, forKey: .auto) ?? false)
        case "planned": self = .planned(try OptionsPlanned(from: decoder))
        default: self = .unknown(kind)
        }
    }
}

/// Plan → approve → follow → cancel.
struct OptionsPlanned: Decodable, Equatable, Hashable {
    let id: String
    let label: String
    /// `unavailable`, `ready`, `running`, `done` or `failed`.
    let state: String
    let note: String?
    let facts: OptionsFacts
    let status: OptionsRead
    /// Set only when `ready`.
    let start: OptionsWrite?
    /// Set only when `running`.
    let cancel: OptionsWrite?
}

/// The Danger zone, the same for every capability.
struct OptionsDanger: Decodable, Equatable, Hashable {
    let canDisable: Bool
    let effect: String
    let alsoRemoves: [String]
    /// The record field of each of `alsoRemoves`, in the same order. Nil from a server that
    /// does not say; the app then reads each one's drawer.
    let alsoRemoveFields: [String]?

    enum CodingKeys: String, CodingKey {
        case effect
        case canDisable = "can_disable"
        case alsoRemoves = "also_removes"
        case alsoRemoveFields = "also_remove_fields"
    }
}
