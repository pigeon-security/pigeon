import SwiftUI

/// Counts what is waiting for this person's approval, like the web space switcher. A manifest's
/// legacy inbox count does not include ready cards.
struct SettingsWaiting {
    private let counts: [String: Int]
    private let covered: Set<String>
    private let complete: Bool

    @MainActor
    static func load(_ api: ConsoleAPI) async throws -> Self {
        let now = (Date().timeIntervalSince1970 * 1000).rounded()
        let page = try await api.op("timeline_list", args: [
            "from_ms": .number(now), "to_ms": .number(now), "groups": ["appr"], "limit": 1,
        ], as: TimelineList.self)
        // Pinned rows are independent of the date window and the page limit.
        let pending = page.pinned.filter { row in
            if let card = row.card { return card.canApprove }
            return row.kind == "approval"
        }
        let complete = !page.unavailable.contains { ["approvals_list", "app_cards"].contains($0.source) }
        return Self(counts: Dictionary(grouping: pending, by: \.instance).mapValues(\.count),
                    covered: Set(page.instances), complete: complete)
    }

    func count(for space: String) -> Int? {
        guard complete, covered.contains(space) else { return nil }
        return counts[space, default: 0]
    }

    func total(for spaces: [InstanceSummary]) -> Int? {
        guard complete, spaces.allSatisfy({ covered.contains($0.id) }) else { return nil }
        return spaces.reduce(0) { $0 + counts[$1.id, default: 0] }
    }
}

/// Turns a server plan into a proposal, keeping the whole nonsecret change, not the card view's
/// redacted digest. The Jobs audit disposition must travel with the plan when supplied.
enum SettingsAreaChange {
    static func write(plan: JSON, instance: String) throws -> CardWrite {
        guard plan["instance"].string == instance,
              let record = plan["record"].string, !record.isEmpty,
              let digest = plan["digest"].string, !digest.isEmpty else {
            throw ConsoleError.badResponse("The platform did not return a complete plan for this space.")
        }
        var change: [String: JSON] = ["record": .string(record), "digest": .string(digest)]
        if !plan["jobs_audit"].isNull { change["jobs_audit"] = plan["jobs_audit"] }
        return CardWrite(action: "instance-put", target: .string(instance), change: .object(change))
    }
}

/// Reads the selected space's own link. The home account is platform-owned and has no relink.
struct SettingsCloudflareAccount: View {
    let instance: ConsoleManifest.Instance
    let busy: Bool
    let onRelink: () -> Void
    @Environment(ConsoleAPI.self) private var api
    @State private var details = OpResource<JSON>("app_linked_details")

    var body: some View {
        Section("Cloudflare account") {
            if instance.home {
                ListRow(title: "Platform account", subtitle: "Managed by the home space.")
            } else {
                switch details.state {
                case .loading:
                    ProgressView("Loading account…")
                case .failed(let message):
                    SectionRetryError(message: message) { await load() }
                case .loaded(let data):
                    link(data["link"])
                }
                Button("Relink…", action: onRelink)
                    .disabled(busy)
            }
        }
        .task { await load() }
    }

    @ViewBuilder private func link(_ link: JSON) -> some View {
        let status = link["status"].string ?? "unknown"
        ListRow(title: link["account_name"].string ?? "Linked account", subtitle: link["account_id"].string) {
            StatusPill(status.capitalized, tone: status == "linked" ? .ok : .warn)
        }
        if let scope = link["scope"].string, !scope.isEmpty {
            ListRow(title: "Scopes", subtitle: scope)
        }
        if let ms = link["access_expires_ms"].double {
            KeyValueRow("Access expires", Date(timeIntervalSince1970: ms / 1000).formatted())
        }
    }

    private func load() async {
        guard !instance.home else { return }
        await details.load(api, args: ["instance": .string(instance.id)])
    }
}
