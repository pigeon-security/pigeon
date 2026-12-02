import Foundation
import Observation

/// A capability's approved options and the full record from which proposed edits are made.
@MainActor
@Observable
final class OptionsModel {
    let instance: String
    let capability: String
    private(set) var drawer: OptionsDrawer?
    private(set) var base: JSON = .null
    private(set) var failure: String?

    init(instance: String, capability: String) {
        self.instance = instance
        self.capability = capability
    }

    var stale: Bool {
        guard let drawer else { return true }
        return base["id"].string != instance || base["version"].int != drawer.version
    }

    var editable: Bool { drawer.map { !$0.readOnly && $0.save != nil && !stale } ?? false }

    func load(_ api: ConsoleAPI) async {
        do {
            async let d = api.op("capability_options", args: ["instance": .string(instance), "capability": .string(capability)],
                                 as: OptionsDrawer.self)
            async let r = InstanceRecordLoader.load(api, id: instance)
            let (answer, record) = try await (d, r)
            try Task.checkCancellation()
            drawer = answer
            base = record ?? .null
            failure = nil
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            failure = error.localizedDescription
        }
    }

    /// The exact next record, not a redacted preview or a patch. The version remains the one read.
    func recordWrite(from record: JSON, to next: JSON, choices: [JSON] = []) throws -> CardWrite {
        guard editable, record == base, let save = drawer?.save else {
            throw InputError("The record has changed or cannot be edited here. Read the options again.")
        }
        guard !RecordDiff.changes(record, next).isEmpty else { throw InputError("Nothing changes.") }
        return CardWrite(action: save.action, target: save.target, change: OptionsEdit.saveChange(next, choices: choices))
    }

    /// The server supplies the dependent record fields, or their capability names on older versions.
    func disable(_ api: ConsoleAPI) async throws -> CardProposal {
        guard editable, let d = drawer, d.danger.canDisable else {
            throw InputError("This capability cannot be disabled here.")
        }
        let record = base
        var fields = [d.field]
        if let given = d.danger.alsoRemoveFields, given.count == d.danger.alsoRemoves.count {
            fields += given
        } else {
            for name in d.danger.alsoRemoves {
                let other = try await api.op("capability_options", args: ["instance": .string(instance), "capability": .string(name)],
                                             as: OptionsDrawer.self)
                guard other.version == d.version else { throw InputError("The record has changed. Read the options again.") }
                fields.append(other.field)
            }
        }
        let next = OptionsEdit.disabling(record, fields: fields)
        let why = ([d.danger.effect] + d.danger.alsoRemoves.map { "Also removes \($0)." }).joined(separator: " ")
        return CardProposal(space: instance, title: "Disable \(d.title)", kind: "record", why: why,
                            writes: [try recordWrite(from: record, to: next)])
    }

    /// Match the web's credential card: the offered record edit precedes the credential write.
    /// For a key pair, tell the person how to enter it in the card's single secure field.
    func credential(_ credential: OptionsCredential, write: OptionsWrite) throws -> CardProposal {
        guard let d = drawer else { throw InputError("Read the options again.") }
        let offers = credential.offers ?? []
        var writes: [CardWrite] = []
        if !offers.isEmpty {
            guard !stale else { throw InputError("The record has changed. Read the options again.") }
            let next = offers.reduce(base) { OptionsEdit.offering($1, in: $0, keep: d.field) }
            if !RecordDiff.changes(base, next).isEmpty {
                writes.append(try recordWrite(from: base, to: next))
            }
        }
        // CardWrite strips secret changes. Registration of an already stored key is nonsecret
        // and uses the drawer's resolved target and change.
        writes.append(CardWrite(action: write.action, target: write.target, change: write.change))
        let verb = CardWrite.isSecret(write.action) ? (credential.state == "missing" ? "Set" : "Replace") : "Register"
        var hints = [credential.why ?? "", credential.scope.isEmpty ? "" : "Scope: \(credential.scope)."]
        if writes.count > 1 { hints += offers.map { $0.hint.isEmpty ? $0.label : $0.hint } }
        if credential.input.isPair, CardWrite.isSecret(write.action) {
            let input = credential.input
            hints.append("Enter \(input.first ?? "the first part") and \(input.second ?? "the second part") joined by ‘\(input.sep ?? ":")’ in the secure field.")
        }
        return CardProposal(space: instance, title: "\(verb) \(credential.label)", kind: "credential",
                            why: hints.filter { !$0.isEmpty }.joined(separator: " "), writes: writes)
    }
}
