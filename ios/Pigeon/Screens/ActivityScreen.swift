import SwiftUI

/// Activity is a root of its own. Only opening a row takes the person to Timeline.
struct ActivityScreen: View {
    @Environment(ConsoleAPI.self) private var api
    @Environment(ManifestStore.self) private var store
    @Environment(ShellState.self) private var shell
    @AppStorage("activityRange") private var range = TimelineRange.week.rawValue
    @State private var snapshot: Snapshot?
    @State private var retry = 0

    private struct Query: Equatable {
        let space: String?
        let range: TimelineRange
    }

    private struct Request: Equatable {
        let query: Query
        let retry: Int
    }

    private struct Snapshot {
        let request: Request
        let summary: Result<TimelineSummary, Error>
        let list: Result<TimelineList, Error>
    }

    private var request: Request {
        Request(query: Query(space: shell.timelineSpace, range: TimelineRange(rawValue: range) ?? .week), retry: retry)
    }

    var body: some View {
        let request = self.request
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                rangeControl
                if let snapshot, snapshot.request == request {
                    content(snapshot)
                } else {
                    ProgressView("Loading activity…")
                        .frame(maxWidth: .infinity, minHeight: 100)
                }
            }
            .padding(16)
            .frame(maxWidth: 760)
            .frame(maxWidth: .infinity)
        }
        .background(Theme.bg)
        .foregroundStyle(Theme.ink)
        .navigationTitle("Activity")
        .task(id: request) { await load(request) }
    }

    private var rangeControl: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(shell.timelineSpace.map(spaceName) ?? "All spaces")
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.muted)
            Picker("Activity range", selection: $range) {
                ForEach(TimelineRange.allCases) { range in
                    Text(range.title).tag(range.rawValue)
                }
            }
            .pickerStyle(.menu)
            .tint(Theme.accentInk)
            .frame(minHeight: 44)
            .accessibilityValue(request.query.range.title)
        }
    }

    private func spaceName(_ id: String) -> String {
        store.instances.first { $0.id == id }?.title ?? id
    }

    private func load(_ request: Request) async {
        var scope: [String: JSON] = [:]
        if let space = request.query.space { scope["instance"] = .string(space) }
        var summaryArgs = scope
        summaryArgs["range"] = .string(request.query.range.rawValue)
        let now = (Date().timeIntervalSince1970 * 1000).rounded()
        var listArgs = scope
        listArgs["from_ms"] = .number(request.query.range.span.map { now - $0 } ?? 0)
        listArgs["to_ms"] = .number(now)
        listArgs["limit"] = .number(100)
        async let summary = read("timeline_summary", args: summaryArgs, as: TimelineSummary.self)
        async let list = read("timeline_list", args: listArgs, as: TimelineList.self)
        let answer = await Snapshot(request: request, summary: summary, list: list)
        guard !Task.isCancelled, request == self.request else { return }
        snapshot = answer
    }

    private func read<T: Decodable>(_ op: String, args: [String: JSON], as type: T.Type) async -> Result<T, Error> {
        do { return .success(try await api.op(op, args: .object(args), as: type)) }
        catch { return .failure(error) }
    }

    @ViewBuilder
    private func content(_ snapshot: Snapshot) -> some View {
        let summary = try? snapshot.summary.get()
        let list = try? snapshot.list.get()
        let sources = Array(Set((summary?.unavailable ?? []) + (list?.unavailable ?? [])))
            .sorted { ($0.source, $0.why) < ($1.source, $1.why) }
        let openings = (list?.pinned ?? []) + (list?.rows ?? [])
        pending(list, incomplete: summary?.isIncomplete(.appr) == true || sources.contains(where: approvalSource))
        if let summary {
            ActivityCost(summary: summary, scoped: snapshot.request.query.space != nil)
            ActivityLanes(summary: summary, rows: openings, open: { shell.openThread(id: $0) })
            approvals(summary)
        } else {
            activityPanel("Summary") {
                activityNote("Cost, activity lanes and approval outcomes are unavailable.")
            }
        }
        landings(list, summary: summary, sources: sources)
        unavailable(snapshot, sources: sources, incomplete: summary?.incomplete ?? [])
    }

    private func approvalSource(_ item: TimelineUnavailable) -> Bool {
        ["approvals_list", "app_cards", "approvals"].contains(TimelineSummary.sourceName(item.source))
    }

    @ViewBuilder
    private func pending(_ list: TimelineList?, incomplete: Bool) -> some View {
        let rows = (list?.pinned ?? []).filter { row in
            // Older console fixtures put cards under approval: and state pending.
            (row.kind == "approval" && row.state == "pending") ||
                (row.kind == "card" && ["draft", "ready", "waiting", "failed", "pending"].contains(row.state))
        }
        if !rows.isEmpty || incomplete || list == nil {
            activityPanel("Pending approvals", fill: Theme.accentSoft) {
                if !rows.isEmpty {
                    DisclosureGroup {
                        ForEach(rows) { row in threadButton(row) }
                    } label: {
                        Text(incomplete ? "\(rows.count) found · Incomplete" : "\(rows.count) pending")
                            .font(Theme.Fonts.heading)
                            .foregroundStyle(Theme.accentInk)
                            .frame(minHeight: 44, alignment: .leading)
                    }
                    .tint(Theme.accentInk)
                } else {
                    activityNote("Pending approvals couldn’t be confirmed.")
                }
            }
        }
    }

    private func approvals(_ summary: TimelineSummary) -> some View {
        let breakdown = summary.groups[TimelineGroup.appr.rawValue]?.breakdown
        let partial = summary.isIncomplete(.appr)
        return activityPanel("Approvals") {
            if partial { activityNote("Incomplete · Showing only the records received.") }
            if let breakdown {
                activityNote("Top counts for individual approvals, including steps folded into threads.")
                breakdownList("By outcome", entries: breakdown.byOutcome, incomplete: partial,
                              empty: "No approval outcomes recorded.", label: activityWords)
                breakdownList("Failure reasons", entries: breakdown.failureReasons, incomplete: partial,
                              empty: "No failure reasons recorded.", label: activityWords)
                breakdownList("By tool", entries: breakdown.byTool, incomplete: partial,
                              empty: "No tools recorded.", label: activityWords)
                breakdownList("By space", entries: breakdown.bySpace, incomplete: partial,
                              empty: "No spaces recorded.", label: spaceName)
            } else {
                activityNote("Approval breakdowns weren’t provided by the server.")
            }
        }
    }

    private func breakdownList(
        _ title: String, entries: [TimelineSummary.Breakdown.Entry]?, incomplete: Bool,
        empty: String, label: @escaping (String) -> String
    ) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(Theme.Fonts.heading).accessibilityAddTraits(.isHeader)
            if let entries, !entries.isEmpty {
                ForEach(entries, id: \.key) { entry in
                    countRow(label(entry.key), count: entry.count)
                }
            } else {
                activityNote(entries == nil || incomplete ? "Not available." : empty)
            }
        }
    }

    private func landings(_ list: TimelineList?, summary: TimelineSummary?, sources: [TimelineUnavailable]) -> some View {
        // Platform outcome counts combine landings, CI jobs and agent runs. Only landing rows
        // carry landing-specific states and a title for the latest failure.
        let rows = ((list?.pinned ?? []) + (list?.rows ?? [])).filter { $0.kind == "landing" }
        let counts = Dictionary(grouping: rows.filter { !$0.state.isEmpty }, by: \.state).mapValues(\.count)
        let latestFailure = rows.filter { $0.tone == "bad" }
            .max { ($0.endedMs ?? $0.atMs) < ($1.endedMs ?? $1.atMs) }
        let expected = summary?.groups[TimelineGroup.platform.rawValue]?.spans
            .filter { $0.id.hasPrefix("landing:") }.map(\.id)
        let missingRows = expected.map { !Set($0).isSubset(of: Set(rows.map(\.id))) } ?? false
        let partial = list == nil || list?.cursor != nil || missingRows || sources.contains {
            TimelineSummary.sourceName($0.source) == "land_list"
        }
        return activityPanel("Landings") {
            if partial { activityNote("Incomplete · Showing only the landing rows received.") }
            if !counts.isEmpty {
                Text("By outcome").font(Theme.Fonts.heading).accessibilityAddTraits(.isHeader)
                ForEach(counts.keys.sorted(), id: \.self) { key in
                    if let count = counts[key] { countRow(activityWords(key), count: count) }
                }
            } else {
                activityNote(partial ? "Landing outcomes aren’t available." : "No landings reported in this range.")
            }
            if let latestFailure {
                Divider()
                Text(partial ? "Latest reported failure" : "Latest failure")
                    .font(Theme.Fonts.heading).accessibilityAddTraits(.isHeader)
                threadButton(latestFailure, detail: [activityWords(latestFailure.state), latestFailure.subtitle]
                    .compactMap { $0 }.joined(separator: " · "))
            } else if !counts.isEmpty {
                activityNote(partial ? "No failure details available." : "No landing failures reported in this range.")
            }
        }
    }

    private func countRow(_ label: String, count: Int) -> some View {
        HStack(alignment: .firstTextBaseline) {
            Text(label).fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 8)
            Text(count, format: .number).font(Theme.Fonts.idBody)
        }
        .font(Theme.Fonts.body)
        .accessibilityElement(children: .combine)
    }

    private func threadButton(_ row: TimelineRow, detail: String? = nil) -> some View {
        Button { shell.openThread(id: row.id) } label: {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(row.title).font(Theme.Fonts.body.weight(.medium))
                    if let detail { activityNote(detail) }
                }
                .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 8)
                Image(systemName: "chevron.right").font(Theme.Fonts.caption).accessibilityHidden(true)
            }
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityHint("Opens the timeline thread")
    }

    @ViewBuilder
    private func unavailable(_ snapshot: Snapshot, sources: [TimelineUnavailable], incomplete: Set<String>) -> some View {
        if case .failure(let error) = snapshot.summary {
            sourceError("Activity summary", error: error)
        }
        if case .failure(let error) = snapshot.list {
            sourceError("Timeline rows", error: error)
        }
        if !sources.isEmpty || !incomplete.isEmpty {
            activityPanel("Some sources didn’t answer") {
                if sources.isEmpty { activityNote("The server marked some groups incomplete without listing their sources.") }
                ForEach(sources, id: \.self) { source in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(source.source).font(Theme.Fonts.body.weight(.medium))
                        activityNote(source.why.isEmpty ? "No answer." : source.why)
                    }
                    .accessibilityElement(children: .combine)
                }
                retryButton
            }
        }
    }

    private func sourceError(_ title: String, error: Error) -> some View {
        activityPanel("Couldn’t load \(title.lowercased())") {
            activityNote(error.localizedDescription)
            retryButton
        }
    }

    private var retryButton: some View {
        Button { retry += 1 } label: {
            Text("Try again").frame(minHeight: 44)
        }
        .tint(Theme.accentInk)
    }
}

/// The flat sections shared by the Activity root and its charts.
func activityPanel<Content: View>(
    _ title: String, fill: Color = Theme.surface, @ViewBuilder content: () -> Content
) -> some View {
    VStack(alignment: .leading, spacing: 10) {
        Text(title).font(.headline).accessibilityAddTraits(.isHeader)
        content()
    }
    .frame(maxWidth: .infinity, alignment: .leading)
    .padding(14)
    .background(fill, in: RoundedRectangle(cornerRadius: 8))
    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Theme.line).allowsHitTesting(false))
}

/// Secondary text for scope, source gaps and chart notes.
func activityNote(_ text: String) -> some View {
    Text(text).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
        .fixedSize(horizontal: false, vertical: true)
}

/// Makes a wire status, tool or kind readable without inventing a meaning for it.
func activityWords(_ value: String) -> String {
    let words = value.replacingOccurrences(of: "_", with: " ").replacingOccurrences(of: "-", with: " ")
    return words.prefix(1).uppercased() + words.dropFirst()
}
