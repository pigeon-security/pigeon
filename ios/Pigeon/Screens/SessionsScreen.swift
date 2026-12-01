import SwiftUI

/// Sessions (platform-wide, home only): Compare, as the web console's `sessions.js`: ended runs
/// by model, role and kind (`ai_agents_compare`). Live, with its run and landing actions, was
/// retired: the timeline shows live runs and landings, with Stop (docs/plans/console-timeline.md,
/// phase 8).
struct SessionsScreen: View {
    let context: AreaContext

    var body: some View {
        SessionsCompare(context: context)
    }
}

// MARK: - Compare

struct SessionsCompare: View {
    let context: AreaContext
    @Environment(ConsoleAPI.self) private var api
    @Environment(\.openArea) private var openArea
    @State private var days = "7"
    @State private var role = "all"
    @State private var groups: Loadable<[CompareGroup]> = .loading

    private static let roles = ["planner", "executor", "mechanical"]

    /// One group of `ai_agents_compare`: ended runs of one model, role and kind.
    struct CompareGroup: Identifiable {
        let id: Int
        let model: String
        let route: String?
        let role: String
        let kind: String?
        let runs: Int
        let done: Int
        let failed: Int
        let overBudget: Int
        let stopped: Int
        let median: Double?
        let p90: Double?
        let total: Double?
        let turns: Double?
        let minutes: Double?

        init?(_ j: JSON, index: Int) {
            guard let model = j["model"].string else { return nil }
            id = index
            self.model = model
            route = j["route"].string
            role = j["role"].string ?? ""
            kind = j["kind"].string
            runs = j["runs"].int ?? 0
            done = j["done"].int ?? 0
            failed = j["failed"].int ?? 0
            overBudget = j["over_budget"].int ?? 0
            stopped = j["stopped"].int ?? 0
            median = j["cost_usd"]["median"].double
            p90 = j["cost_usd"]["high"].double
            total = j["cost_usd"]["total"].double
            turns = j["turns"]["median"].double
            minutes = j["minutes"]["median"].double
        }
    }

    var body: some View {
        List {
            PlatformViewPicker(context: context)
            Section {
                Picker("Window", selection: $days) {
                    Text("1 day").tag("1")
                    Text("7 days").tag("7")
                    Text("30 days").tag("30")
                }
                .pickerStyle(.segmented)
                Picker("Role", selection: $role) {
                    Text("All roles").tag("all")
                    ForEach(Self.roles, id: \.self) { Text(PlatformFormat.word($0)).tag($0) }
                }
                .font(Theme.Fonts.body)
            } footer: {
                Text("Ended runs only · outcome: done · failed · over budget · stopped")
            }
            LoadableSection(
                state: groups, emptyTitle: "No ended runs",
                emptyMessage: "No ended runs match this window and role.",
                isEmpty: { $0.isEmpty }, retry: { await load() }
            ) { list in
                ForEach(sectionRoles(list), id: \.self) { r in
                    Section(sectionTitle(r)) {
                        ForEach(list.filter { $0.role == r }) { groupRow($0) }
                    }
                }
            }
            Section {
                Button {
                    openArea("platform")
                } label: {
                    Text("Model defaults, planner by kind among them, are set in Platform › Models.")
                        .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                }
                .buttonStyle(.plain)
            }
        }
        .listStyle(.insetGrouped)
        .refreshable { await load() }
        .task(id: "\(days)|\(role)") { await load() }
    }

    private func sectionRoles(_ list: [CompareGroup]) -> [String] {
        var seen: [String] = []
        for g in list where !seen.contains(g.role) { seen.append(g.role) }
        return seen
    }

    private func sectionTitle(_ role: String) -> String {
        switch role {
        case "planner": return "Planners, by kind"
        case "executor": return "Executors"
        case "mechanical": return "Mechanical runs"
        default: return PlatformFormat.word(role)
        }
    }

    private func groupRow(_ g: CompareGroup) -> some View {
        let runs = max(g.runs, 0)
        let share: (Int) -> Double = { n in runs > 0 ? Double(n) / Double(runs) : 0 }
        let detail = [
            g.kind.map { PlatformFormat.word($0) },
            PlatformFormat.count(g.runs, "run", "runs"),
            PlatformFormat.pays(g.route) == "—" ? nil : PlatformFormat.pays(g.route),
        ].compactMap { $0 }.joined(separator: " · ")
        let said = "Done \(g.done), failed \(g.failed), over budget \(g.overBudget), stopped \(g.stopped)"
        return HStack(alignment: .top, spacing: 10) {
            VStack(alignment: .leading, spacing: 3) {
                Text(g.model).idStyle(Theme.Fonts.idBody).foregroundStyle(Theme.ink)
                Text(detail).font(Theme.Fonts.meta).foregroundStyle(Theme.muted).lineLimit(1)
                HStack(spacing: 6) {
                    ShareBar(parts: [
                        .init(fraction: share(g.done), color: Theme.ok),
                        .init(fraction: share(g.failed), color: Theme.bad),
                        .init(fraction: share(g.overBudget), color: Theme.warn),
                        .init(fraction: share(g.stopped), color: Theme.muted),
                    ])
                    Text("\(g.done) · \(g.failed) · \(g.overBudget) · \(g.stopped)")
                        .font(Theme.Fonts.caption).foregroundStyle(Theme.muted)
                }
                .accessibilityElement(children: .ignore)
                .accessibilityLabel(said)
            }
            Spacer(minLength: 8)
            VStack(alignment: .trailing, spacing: 2) {
                Text(PlatformFormat.money(g.median)).font(Theme.Fonts.id).foregroundStyle(Theme.ink)
                Text("median").font(Theme.Fonts.caption).foregroundStyle(Theme.muted)
                Text("p90 \(PlatformFormat.money(g.p90))").font(Theme.Fonts.caption).foregroundStyle(Theme.muted)
            }
        }
        .padding(.vertical, 2)
    }

    private func load() async {
        var args: [String: JSON] = ["days": .number(Double(days) ?? 7)]
        if role != "all" { args["role"] = .string(role) }
        do {
            let data = try await api.op("ai_agents_compare", args: .object(args))
            let list = data["groups"].items.enumerated().compactMap { CompareGroup($0.element, index: $0.offset) }
            let order: (String) -> Int = { Self.roles.firstIndex(of: $0) ?? Self.roles.count }
            groups = .loaded(
                list.sorted { a, b in
                    if order(a.role) != order(b.role) { return order(a.role) < order(b.role) }
                    if (a.kind ?? "") != (b.kind ?? "") { return (a.kind ?? "") < (b.kind ?? "") }
                    return a.runs > b.runs
                })
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            groups = .failed(error.localizedDescription)
        }
    }
}
