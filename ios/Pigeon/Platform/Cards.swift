import CryptoKit
import Foundation

/// The redacted card returned by `app_cards`, the card routes and pinned timeline rows.
struct CardView: Decodable, Hashable, Identifiable {
    struct Asked: Decodable, Hashable {
        let by: String
        let via: String
        let from: String?
    }

    struct Write: Decodable, Hashable {
        let action: String
        let title: String
        let target: JSON
        let change: JSON
    }

    struct Input: Decodable, Hashable {
        let write: Int
        let kind: String
        let path: String
        let label: String
        let hint: String?
        let required: Bool?
        let pattern: String?
        let value: JSON?
        let choices: [String]?
    }

    struct Check: Decodable, Hashable, Identifiable {
        let id: String
        let label: String
        let status: String
        let text: String
        let code: String?
    }

    struct Wait: Decodable, Hashable, Identifiable {
        let id: String
        let title: String
        let state: String
    }

    struct Outcome: Decodable, Hashable {
        let status: String
        let summary: String?
        let error: String?
        let finishedMs: Double?

        private enum CodingKeys: String, CodingKey {
            case status, summary, error
            case finishedMs = "finished_ms"
        }
    }

    let id: String
    let space: String
    let kind: String
    let label: String
    let title: String
    let why: String
    let asked: Asked
    let state: String
    let who: String
    let mayApprove: Bool
    let writes: [Write]
    let inputs: [Input]
    let checks: [Check]?
    let steps: [String]
    let waits: [Wait]
    let outcome: Outcome?
    let createdMs: Double
    let expiresMs: Double

    private enum CodingKeys: String, CodingKey {
        case id, space, kind, label, title, why, asked, state, who, writes, inputs, checks,
            steps, waits, outcome
        case mayApprove = "may_approve"
        case createdMs = "created_ms"
        case expiresMs = "expires_ms"
    }

    var canChange: Bool { ["draft", "failed", "waiting", "ready"].contains(state) }
    var isOpen: Bool { canChange || state == "applying" }
    var canApprove: Bool { state == "ready" && mayApprove }
    var secretInputs: [Input] { inputs.filter { $0.kind == "secret" } }
    func isSecretWrite(_ index: Int) -> Bool {
        secretInputs.contains { $0.write == index } || CardWrite.isSecret(writes[index].action)
    }

    /// Updates replace all writes. Don't round-trip redacted changes.
    var canEditInputs: Bool {
        canChange && writes.indices.allSatisfy { index in
            let change = writes[index].change
            return isSecretWrite(index) || (change["digest"].isNull && change["link_digest"].isNull)
        }
    }

    /// Matches the web's findCard: ordered actions and targets, plus a title for record changes.
    static func find(in cards: [Self], space: String, writes: [CardWrite], title: String?) -> Self? {
        cards.first { card in
            card.isOpen && card.space == space && card.writes.count == writes.count
                && zip(card.writes, writes).allSatisfy { $0.0.action == $0.1.action && $0.0.target == $0.1.target }
                && (writes.first?.action != "instance-put" || title == nil || title == "" || card.title == title)
        }
    }

    /// Normalizes values like Rust str::trim before checking the checked SHA-256.
    func secretValues(_ typed: [Int: String], matchingCheck: Bool) throws -> CardSecretValues {
        var values: [Int: String] = [:]
        for index in writes.indices where isSecretWrite(index) {
            let scalars = (typed[index] ?? "").unicodeScalars
            let start = scalars.firstIndex { !$0.properties.isWhitespace }
            let end = scalars.lastIndex { !$0.properties.isWhitespace }
            guard let start, let end else {
                throw ConsoleError.rejected(["Enter the secret for write \(index + 1)."])
            }
            let value = String(scalars[start...end])
            if matchingCheck && CardSecretValues.digest(value) != writes[index].change["digest"].string {
                throw ConsoleError.rejected(["The secret for write \(index + 1) does not match the checked value."])
            }
            values[index] = value
        }
        return CardSecretValues(values: values)
    }
}

/// A proposed or replacement write. Pass the full change for a nonsecret action.
struct CardWrite: Hashable {
    let action: String
    let target: JSON
    let change: JSON

    init(action: String, target: JSON, change: JSON = .null) {
        self.action = action
        self.target = target
        self.change = Self.isSecret(action) ? .null : change
    }

    /// The `Change::Secret` actions in the console write table.
    static func isSecret(_ action: String) -> Bool {
        switch action {
        case "secret-set", "data-ingest-scaleway-compute-store", "data-ingest-digitalocean-compute-store",
            "data-ingest-connection-key-set", "data-multipart-key-set", "digitalocean-token-set",
            "digitalocean-spaces-key-set", "digitalocean-droplet-token-set": return true
        default: return false
        }
    }

    var payload: JSON { ["action": .string(action), "target": target, "change": change] }
}

/// Short-lived request material. Only its digests go to approval begin.
struct CardSecretValues {
    let values: [Int: String]

    static func digest(_ value: String) -> String {
        Base64URL.encode(Data(SHA256.hash(data: Data(value.utf8))))
    }

    var digests: JSON { payload { ["digest": .string(Self.digest($0))] } }
    var raw: JSON { payload { ["value": .string($0)] } }

    private func payload(_ wrap: (String) -> JSON) -> JSON {
        .object(Dictionary(uniqueKeysWithValues: values.map { (String($0.key), wrap($0.value)) }))
    }

    /// Don't display a provider diagnostic that contains the submitted secret.
    func maskingDiagnostics(in json: JSON) -> JSON {
        guard !values.isEmpty, var card = json.object else { return json }
        func mask(_ row: JSON, keys: [String]) -> JSON {
            guard var fields = row.object else { return row }
            for key in keys {
                if let text = fields[key]?.string, values.values.contains(where: { text.contains($0) }) {
                    fields[key] = .string("Details withheld because they contain the submitted value.")
                }
            }
            return .object(fields)
        }
        if let checks = card["checks"]?.array {
            card["checks"] = .array(checks.map { mask($0, keys: ["title", "label", "text", "code"]) })
        }
        if let outcome = card["outcome"] { card["outcome"] = mask(outcome, keys: ["summary", "error"]) }
        return .object(card)
    }
}

/// A challenge bound to the card and secret digests, never the raw values.
struct CardApproval {
    let cardID: String
    let digest: String
    let challengeID: String
    let options: JSON
    let secretDigests: JSON
}

/// Keep the reveal only in the show-once UI, not with the card.
struct CardApprovalResult {
    let card: CardView?
    let reveal: Reveal?
}

extension ConsoleAPI {
    /// Lists open and recently ended visible cards, optionally scoped to one space.
    func cards(space: String? = nil) async throws -> [CardView] {
        let args: JSON = space.map { ["space": .string($0)] } ?? [:]
        return try await op("app_cards", args: args, as: [CardView].self)
    }

    /// Reads a card by ID from the visible list (there is no single-card read).
    func card(id: String) async throws -> CardView {
        guard let card = try await cards().first(where: { $0.id == id }) else {
            throw ConsoleError.badResponse("This card is no longer in your visible cards.")
        }
        return card
    }

    /// Opens an existing match or proposes the full nonsecret writes. Never checks or applies.
    func proposeOrOpenCard(
        space: String, writes: [CardWrite], title: String? = nil, kind: String? = nil,
        why: String? = nil, waits: [String] = [], from: String? = nil
    ) async throws -> CardView {
        guard !writes.isEmpty else { throw ConsoleError.rejected(["A card needs at least one write."]) }
        let list = try await cards(space: space)
        try Task.checkCancellation()
        if let existing = CardView.find(in: list, space: space, writes: writes, title: title) { return existing }
        var body: [String: JSON] = ["space": .string(space), "writes": .array(writes.map(\.payload))]
        body["title"] = title.map(JSON.string)
        body["kind"] = kind.map(JSON.string)
        body["why"] = why.map(JSON.string)
        body["from"] = from.map(JSON.string)
        if !waits.isEmpty { body["waits"] = .array(waits.map(JSON.string)) }
        return try cardAnswer(await cardPost(.propose, .object(body)))
    }

    /// Replaces all writes and resets the checks. Changes must not be redacted copies.
    func updateCard(id: String, writes: [CardWrite]) async throws -> CardView {
        try cardAnswer(await cardPost(.update, ["id": .string(id), "writes": .array(writes.map(\.payload))]), id: id)
    }

    /// Probes the writes without applying them, then drops the submitted values.
    func checkCard(id: String, values: CardSecretValues) async throws -> CardView {
        let answer = try await cardPost(.check, ["id": .string(id), "values": values.raw], quiet: !values.values.isEmpty)
        return try cardAnswer(["card": values.maskingDiagnostics(in: answer["card"])], id: id)
    }

    /// Ends the card without applying its writes.
    func discardCard(id: String) async throws {
        let answer = try await cardPost(.discard, ["id": .string(id)])
        guard answer["ok"].bool == true else { throw ConsoleError.badResponse("The discard was not confirmed.") }
    }

    private func cardAnswer(_ answer: JSON, id: String? = nil) throws -> CardView {
        guard let card = try? answer["card"].decode(CardView.self), id == nil || card.id == id else {
            throw ConsoleError.badResponse("The platform did not answer with the expected card.")
        }
        return card
    }
}
