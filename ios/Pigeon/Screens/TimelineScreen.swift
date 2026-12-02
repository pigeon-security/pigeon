import SwiftUI

/// The console's short formats for the timeline.
enum TimelineFormat {
    private static func formatter(_ format: String) -> DateFormatter {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_GB")
        f.timeZone = .autoupdatingCurrent
        f.dateFormat = format
        return f
    }

    private static let clock = formatter("HH:mm")
    private static let dayKeyFormat = formatter("yyyy-MM-dd")
    private static let dayTitleFormat = formatter("EEEE d MMMM")
    private static let shortDayFormat = formatter("d MMM")

    private static func date(_ ms: Double) -> Date { Date(timeIntervalSince1970: ms / 1000) }

    /// "03:57".
    static func time(_ ms: Double) -> String { clock.string(from: date(ms)) }

    /// The local day of `ms`, "2026-12-01".
    static func dayKey(_ ms: Double) -> String { dayKeyFormat.string(from: date(ms)) }

    /// "Tuesday 1 December".
    static func dayTitle(_ ms: Double) -> String { dayTitleFormat.string(from: date(ms)) }

    /// A summary day "2026-11-25" as "25 Nov"; the text itself when it is not a day.
    static func shortDay(_ day: String) -> String {
        guard let d = dayKeyFormat.date(from: day) else { return day }
        return shortDayFormat.string(from: d)
    }

    /// "$19.74".
    static func money(_ usd: Double) -> String { String(format: "$%.2f", usd) }

    /// "Landed", "Timed out".
    static func state(_ s: String) -> String {
        let words = ConsoleFormat.words(s)
        return words.prefix(1).uppercased() + words.dropFirst()
    }

    /// A row's kind as a label.
    static func kind(_ kind: String) -> String {
        switch kind {
        case "release": return "Release"
        case "ingest": return "Ingest run"
        case "landing": return "Landing"
        case "ci_job": return "CI job"
        case "agent_run": return "Agent run"
        case "approval": return "Approval"
        default: return state(kind)
        }
    }

    /// "1 landing", "3 landings".
    static func count(_ n: Int, of kind: String) -> String {
        let noun = self.kind(kind).lowercased().replacingOccurrences(of: "ci job", with: "CI job")
        return n == 1 ? "1 \(noun)" : "\(n) \(noun)s"
    }

    /// How long from `start` to `end` (or now): "12 min".
    static func duration(_ start: Double?, _ end: Double?) -> String? {
        guard let start else { return nil }
        let stop = end ?? Date().timeIntervalSince1970 * 1000
        guard stop >= start else { return nil }
        return ConsoleFormat.duration(.number(stop - start))
    }
}

/// One loaded run of timeline pages: the first page's Needs you, and every row so far.
struct TimelinePage {
    var pinned: [TimelineRow]
    var rows: [TimelineRow]
    var cursor: String?
    var unavailable: [TimelineUnavailable]
    /// The window the first page asked for; older pages ask for the same.
    let fromMs: Double
    let toMs: Double
}

/// One day of the spine.
struct TimelineDay: Identifiable {
    let id: String
    let title: String
    let rows: [TimelineRow]

    /// "3 landings · 1 release · $1.67".
    var note: String {
        var order: [String] = []
        var counts: [String: Int] = [:]
        for row in rows {
            if counts[row.kind] == nil { order.append(row.kind) }
            counts[row.kind, default: 0] += 1
        }
        var parts = order.map { TimelineFormat.count(counts[$0] ?? 0, of: $0) }
        let usd = rows.compactMap(\.usd).reduce(0, +)
        if usd > 0 { parts.append(TimelineFormat.money(usd)) }
        return parts.joined(separator: " · ")
    }

    /// `rows` by local day, newest first, in their order.
    static func split(_ rows: [TimelineRow]) -> [TimelineDay] {
        var order: [String] = []
        var byDay: [String: [TimelineRow]] = [:]
        var titles: [String: String] = [:]
        for row in rows {
            let key = TimelineFormat.dayKey(row.atMs)
            if byDay[key] == nil {
                order.append(key)
                titles[key] = TimelineFormat.dayTitle(row.atMs)
            }
            byDay[key, default: []].append(row)
        }
        return order.map { TimelineDay(id: $0, title: titles[$0] ?? $0, rows: byDay[$0] ?? []) }
    }
}

/// Timeline (docs/plans/console-timeline.md): the app's home. What waits for the person is
/// pinned in Needs you, with Approve and Deny; the Summary shows cost by group over the chosen
/// range (1 day, 7 days, 31 days, All time); the group pills switch Sites, Data, Platform and
/// Approvals on or off (Only shows one alone); and below, every row newest first by day, each
/// one line until opened in place to show its thread, facts and actions. All spaces by default;
/// the space menu narrows it. Reads `timeline_list` and `timeline_summary`; every action goes
/// through the confirm sheet and the console's write path.
struct TimelineScreen: View {
    @Environment(ConsoleAPI.self) private var api
    @Environment(ManifestStore.self) private var store
    @Environment(ShellState.self) private var shell
    @Environment(ToastCenter.self) private var toasts
    /// The range, remembered on this device (T5).
    @AppStorage("timelineRange") private var rangeRaw = TimelineRange.week.rawValue
    /// The groups switched off, comma-separated, remembered on this device (T6).
    @AppStorage("timelineGroupsOff") private var groupsOffRaw = ""
    @State private var page: Loadable<TimelinePage> = .loading
    @State private var loadedKey: LoadKey?
    @State private var summary: TimelineSummary?
    @State private var summaryFailure: String?
    @State private var expanded: Set<String> = []
    @State private var loadingOlder = false
    @State private var query = ""
    @State private var submittedQuery = ""
    @State private var request: WriteRequest?

    private struct LoadKey: Hashable {
        let space: String?
        let range: String
        let groups: [String]
        let query: String
    }

    private struct SummaryKey: Hashable {
        let space: String?
        let range: String
    }

    private var range: TimelineRange { TimelineRange(rawValue: rangeRaw) ?? .week }

    private var groupsOff: Set<String> {
        Set(groupsOffRaw.split(separator: ",").map(String.init))
    }

    private var enabledGroups: [TimelineGroup] {
        TimelineGroup.allCases.filter { !groupsOff.contains($0.rawValue) }
    }

    private var key: LoadKey {
        LoadKey(
            space: shell.timelineSpace, range: range.rawValue,
            groups: enabledGroups.map(\.rawValue), query: submittedQuery)
    }

    private var summaryKey: SummaryKey {
        SummaryKey(space: shell.timelineSpace, range: range.rawValue)
    }

    /// Rows name their space only on All spaces.
    private var allSpaces: Bool { shell.timelineSpace == nil }

    private var spaceTitle: String {
        guard let id = shell.timelineSpace else { return "All spaces" }
        return store.instances.first { $0.id == id }?.title ?? id
    }

    var body: some View {
        @Bindable var shell = shell
        List {
            switch page {
            case .loading:
                Section { LoadingRows(count: 5) }
            case .failed(let message):
                Section {
                    ErrorState(title: "Couldn't load the timeline", message: message) {
                        await loadList()
                    }
                }
            case .loaded(let p):
                needsYou(p)
                summarySection
                groupsSection
                spine(p)
            }
        }
        .listStyle(.insetGrouped)
        .navigationTitle("Timeline")
        .navigationBarTitleDisplayMode(.large)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) { spaceButton }
        }
        .searchable(text: $query, isPresented: $shell.searchPresented,
                    placement: .navigationBarDrawer(displayMode: .always),
                    prompt: "Search runs, branches, buckets")
        .onSubmit(of: .search) {
            submittedQuery = query.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        .onChange(of: query) { _, text in
            if text.isEmpty { submittedQuery = "" }
        }
        .refreshable {
            await loadList()
            await loadSummary()
        }
        .task(id: key) {
            await loadList()
            if !Task.isCancelled { reviewNotifiedApproval() }
        }
        .task(id: summaryKey) { await loadSummary() }
        .onChange(of: shell.searchPresented) { _, presented in
            if !presented {
                query = ""
                submittedQuery = ""
            }
        }
        .confirmSheet($request)
    }

    // MARK: Loading

    private func fetch(from: Double, to: Double, cursor: String?) async throws -> TimelineList {
        var args: [String: JSON] = ["from_ms": .number(from), "to_ms": .number(to)]
        if let space = shell.timelineSpace { args["instance"] = .string(space) }
        let groups = enabledGroups
        if groups.count < TimelineGroup.allCases.count {
            args["groups"] = .array(groups.map { JSON.string($0.rawValue) })
        }
        if !submittedQuery.isEmpty { args["q"] = .string(submittedQuery) }
        if let cursor { args["cursor"] = .string(cursor) }
        return try await api.op("timeline_list", args: .object(args), as: TimelineList.self)
    }

    /// Reads the first page for the range, the space, the groups and the search.
    private func loadList() async {
        let key = self.key
        if loadedKey != key {
            page = .loading
            expanded = []
        }
        let now = (Date().timeIntervalSince1970 * 1000).rounded()
        let from = range.span.map { now - $0 } ?? 0
        do {
            let list = try await fetch(from: from, to: now, cursor: nil)
            try Task.checkCancellation()
            guard key == self.key else { return }
            page = .loaded(TimelinePage(
                pinned: list.pinned, rows: list.rows, cursor: list.cursor,
                unavailable: list.unavailable, fromMs: from, toMs: now))
            loadedKey = key
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            guard !Task.isCancelled, key == self.key else { return }
            if page.value == nil {
                page = .failed(error.localizedDescription)
            } else {
                toasts.show("Couldn't refresh the timeline: \(error.localizedDescription)", tone: .bad)
            }
        }
    }

    /// Reads the next page with the cursor and adds its rows.
    private func loadOlder() async {
        guard var p = page.value, let cursor = p.cursor, !loadingOlder else { return }
        let key = self.key
        loadingOlder = true
        defer { loadingOlder = false }
        do {
            let list = try await fetch(from: p.fromMs, to: p.toMs, cursor: cursor)
            try Task.checkCancellation()
            guard key == self.key else { return }
            let seen = Set(p.rows.map(\.id))
            p.rows += list.rows.filter { !seen.contains($0.id) }
            p.cursor = list.cursor
            page = .loaded(p)
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            guard !Task.isCancelled, key == self.key else { return }
            toasts.show("Couldn't load older rows: \(error.localizedDescription)", tone: .bad)
        }
    }

    private func loadSummary() async {
        var args: [String: JSON] = ["range": .string(range.rawValue)]
        if let space = shell.timelineSpace { args["instance"] = .string(space) }
        do {
            summary = try await api.op("timeline_summary", args: .object(args), as: TimelineSummary.self)
            summaryFailure = nil
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            summary = nil
            summaryFailure = error.localizedDescription
        }
    }

    private func reloadAll() async {
        await loadList()
        await loadSummary()
        await store.refresh(api)
    }

    // MARK: Needs you

    @ViewBuilder
    private func needsYou(_ p: TimelinePage) -> some View {
        if !p.pinned.isEmpty {
            let waiting = p.pinned.filter { $0.kind == "approval" }.count
            let running = p.pinned.count - waiting
            let counts: [String] =
                (waiting > 0 ? ["\(waiting) waiting for your passkey"] : [])
                + (running > 0 ? ["\(running) running"] : [])
            Section {
                ForEach(p.pinned) { row in
                    TimelineRowView(
                        row: row, showSpace: allSpaces, pinned: true,
                        expanded: expanded.contains(row.id),
                        onToggle: { toggle(row.id) },
                        onAction: { perform($0, on: row) })
                }
            } header: {
                Text("Needs you")
            } footer: {
                Text(counts.joined(separator: " · "))
            }
        }
    }

    // MARK: Summary

    private var rangeBinding: Binding<TimelineRange> {
        Binding(get: { range }, set: { rangeRaw = $0.rawValue })
    }

    @ViewBuilder
    private var summarySection: some View {
        Section {
            Picker("Range", selection: rangeBinding) {
                ForEach(TimelineRange.allCases) { Text($0.title).tag($0) }
            }
            .pickerStyle(.segmented)
            if let summary, let cost = summary.cost {
                TimelineCostView(summary: summary, cost: cost)
            } else if let summaryFailure {
                SectionRetryError(message: summaryFailure) { await loadSummary() }
            } else {
                LoadingRows(count: 1)
            }
        } header: {
            Text("Summary")
        } footer: {
            if let summary, !summary.unavailable.isEmpty {
                Text(summary.unavailable.map { "\($0.source): \($0.why)" }.joined(separator: "\n"))
            }
        }
    }

    // MARK: Groups

    private var groupsSection: some View {
        Section {
            LazyVGrid(
                columns: [GridItem(.flexible(), spacing: 8), GridItem(.flexible(), spacing: 8)],
                spacing: 8
            ) {
                ForEach(TimelineGroup.allCases) { group in
                    groupPill(group, count: summary?.groups[group.rawValue]?.count)
                }
            }
            .listRowInsets(EdgeInsets(top: 4, leading: 0, bottom: 4, trailing: 0))
            .listRowBackground(Color.clear)
        } footer: {
            Text("Tap a group to show or hide it. Only shows it alone; All shows every group again.")
        }
    }

    private func groupPill(_ group: TimelineGroup, count: Int?) -> some View {
        GroupPill(
            group: group, count: count, isOn: !groupsOff.contains(group.rawValue),
            isOnly: enabledGroups == [group], incomplete: summary?.isIncomplete(group) == true,
            onToggle: { toggleGroup(group) }, onOnly: { onlyGroup(group) })
    }

    /// Switches a group on or off; the last group on stays on.
    private func toggleGroup(_ group: TimelineGroup) {
        var off = groupsOff
        if off.contains(group.rawValue) {
            off.remove(group.rawValue)
        } else if enabledGroups.count > 1 {
            off.insert(group.rawValue)
        } else {
            return
        }
        groupsOffRaw = TimelineGroup.allCases.map(\.rawValue).filter { off.contains($0) }
            .joined(separator: ",")
    }

    /// Only shows `group`; when it already shows alone, every group shows again.
    private func onlyGroup(_ group: TimelineGroup) {
        if enabledGroups == [group] {
            groupsOffRaw = ""
        } else {
            groupsOffRaw = TimelineGroup.allCases.filter { $0 != group }.map(\.rawValue)
                .joined(separator: ",")
        }
    }

    // MARK: Spine

    @ViewBuilder
    private func spine(_ p: TimelinePage) -> some View {
        let shown = enabledGroups.map(\.rawValue)
        let rows = p.rows.filter { TimelineGroup(rawValue: $0.group) == nil || shown.contains($0.group) }
        if !p.unavailable.isEmpty {
            Section {
                ForEach(p.unavailable, id: \.self) { u in
                    MutedNoteRow("\(u.source): \(u.why)")
                }
            } header: {
                Text("Not shown")
            }
        }
        if rows.isEmpty && p.pinned.isEmpty {
            Section {
                EmptyState(
                    title: submittedQuery.isEmpty ? "Nothing in this range" : "Nothing matches",
                    systemImage: "clock",
                    message: "Try a longer range, \(allSpaces ? "" : "All spaces, ")or more groups.")
            }
        }
        ForEach(TimelineDay.split(rows)) { day in
            Section {
                Spine.Day(title: day.title, summary: day.note)
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0))
                    .listRowSeparator(.hidden)
                ForEach(day.rows) { row in
                    Spine.Row(time: TimelineFormat.time(row.atMs), tone: row.statusTone) {
                        TimelineRowView(
                            row: row, showSpace: allSpaces, pinned: false,
                            expanded: expanded.contains(row.id), showTime: false,
                            onToggle: { toggle(row.id) },
                            onAction: { perform($0, on: row) })
                    }
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0))
                    .listRowSeparator(.hidden)
                }
            }
        }
        if p.cursor != nil {
            Section {
                Button {
                    Task { await loadOlder() }
                } label: {
                    HStack {
                        Spacer()
                        if loadingOlder {
                            ProgressView()
                        } else {
                            Text("Show older").font(Theme.Fonts.body.weight(.semibold))
                        }
                        Spacer()
                    }
                    .frame(minHeight: 32)
                    .contentShape(Rectangle())
                }
                .disabled(loadingOlder)
            }
        }
    }

    private func toggle(_ id: String) {
        withAnimation(.snappy) {
            if expanded.contains(id) {
                expanded.remove(id)
            } else {
                expanded.insert(id)
            }
        }
    }

    // MARK: Space

    private var spaceButton: some View {
        Button {
            shell.sheet = .settings
        } label: {
            Label(spaceTitle, systemImage: "chevron.down")
                .font(Theme.Fonts.meta.weight(.semibold))
                .lineLimit(1)
        }
        .accessibilityLabel("Space")
        .accessibilityValue(spaceTitle)
    }

    // MARK: Actions

    /// A tapped approval notification names an approval: open its confirm sheet (approve), so
    /// the person still decides here with the passkey.
    private func reviewNotifiedApproval() {
        guard request == nil, let p = page.value else { return }
        guard let id = NotificationRoute.shared.takeApproval() else { return }
        let row = p.pinned.first { $0.approvalID == id }
        if let row, let approve = row.actions.first(where: { $0.action == "approval-approve" }) {
            perform(approve, on: row)
        }
    }

    private func perform(_ action: TimelineAction, on row: TimelineRow) {
        request = Self.actionRequest(action, on: row) { await reloadAll() }
    }

    fileprivate static func actionRequest(
        _ action: TimelineAction, on row: TimelineRow, onDone: @escaping @MainActor () async -> Void
    ) -> WriteRequest? {
        guard action.isInApp else { return nil }
        var facts: [Fact] = [
            Fact("Space", row.instance, mono: true),
            Fact(TimelineFormat.kind(row.kind), row.title),
        ]
        if let subtitle = row.subtitle { facts.append(Fact("About", subtitle)) }
        if let by = row.by { facts.append(Fact(row.kind == "approval" ? "Requested by" : "By", by)) }
        for fact in row.facts where !facts.contains(where: { $0.label == fact.label }) {
            facts.append(Fact(fact.label, fact.value))
        }
        facts.append(Fact("Id", action.target.text ?? action.target.compactText, mono: true))
        let words = Self.words(action)
        return WriteRequest(
            title: words.title,
            subtitle: words.effect,
            facts: facts,
            action: action.action,
            target: action.target,
            change: action.change,
            destructive: action.destructive,
            confirmLabel: words.confirm,
            onDone: { _ in Task { await onDone() } })
    }

    /// The confirm sheet's title, effect and button for each write the app makes.
    private static func words(_ action: TimelineAction) -> (title: String, effect: String?, confirm: String) {
        switch action.action {
        case "approval-approve":
            return (
                "Approve request",
                "Approving runs exactly this once, now, as the caller that asked, if it still holds.",
                "Approve with passkey")
        case "approval-deny":
            return ("Deny request", "The caller is told it was denied. Nothing runs.", "Deny with passkey")
        case "run-stop":
            return ("Stop run", "Stops this run. Its branch is kept.", "Stop with passkey")
        case "land-cancel":
            return (
                "Cancel landing", "Stops this landing. Nothing lands on main; the branch is kept.",
                "Cancel with passkey")
        case "site-rollback":
            return (
                "Roll back the site",
                "Visitors get this release as soon as it is live. Nothing is deleted: you can roll forward the same way.",
                "Roll back with passkey")
        default:
            return (action.label, nil, "\(action.label) with passkey")
        }
    }
}

// MARK: - Cost

/// The Summary's cost: the total over the range, each group's figure, and a stacked bar a day
/// (Platform at the bottom, then Data, then Sites).
struct TimelineCostView: View {
    let summary: TimelineSummary
    let cost: TimelineSummary.Cost

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text("Cost").font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                Text(TimelineFormat.money(cost.total))
                    .font(Theme.Fonts.figure)
                    .foregroundStyle(Theme.ink)
                Spacer(minLength: 4)
                if let first = summary.days.first, let last = summary.days.last {
                    Text(first == last
                        ? TimelineFormat.shortDay(first)
                        : "\(TimelineFormat.shortDay(first)) – \(TimelineFormat.shortDay(last))")
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.muted)
                }
            }
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 12) { legend }
                VStack(alignment: .leading, spacing: 4) { legend }
            }
            if summary.days.isEmpty {
                MutedNoteRow("No cost recorded in this range.")
            } else {
                TimelineCostBars(days: summary.days, cost: cost)
                    .frame(height: 110)
            }
            if cost.modelCost != "included" {
                MutedNoteRow("Model cost is not included.")
            }
        }
        .padding(.vertical, 4)
    }

    @ViewBuilder
    private var legend: some View {
        ForEach(Array(TimelineGroup.costed.reversed())) { group in
            HStack(spacing: 4) {
                Circle().fill(group.color).frame(width: 7, height: 7)
                Text(group.title).foregroundStyle(Theme.ink2)
                Text(TimelineFormat.money(cost.byGroup[group.rawValue]?.total ?? 0))
                    .font(Theme.Fonts.id)
                    .foregroundStyle(Theme.ink)
            }
            .font(Theme.Fonts.meta)
        }
    }
}

/// One stacked bar a day, in plain shapes.
struct TimelineCostBars: View {
    let days: [String]
    let cost: TimelineSummary.Cost

    private func total(_ day: String) -> Double {
        TimelineGroup.costed.map { cost.on(day, $0) }.reduce(0, +)
    }

    var body: some View {
        let top = max(days.map(total).max() ?? 0, 0.01)
        GeometryReader { geo in
            HStack(alignment: .bottom, spacing: days.count > 20 ? 1 : 3) {
                ForEach(days, id: \.self) { day in
                    VStack(spacing: 0) {
                        ForEach(Array(TimelineGroup.costed.reversed())) { group in
                            Rectangle()
                                .fill(group.color)
                                .frame(height: geo.size.height * CGFloat(max(cost.on(day, group), 0) / top))
                        }
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .bottom)
                    .clipShape(RoundedRectangle(cornerRadius: 2))
                }
            }
        }
        .background(alignment: .bottom) {
            Rectangle().fill(Theme.line).frame(height: 1)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Cost by day")
        .accessibilityValue(
            days.map { "\(TimelineFormat.shortDay($0)): \(TimelineFormat.money(total($0)))" }
                .joined(separator: ", "))
    }
}

// MARK: - Row

/// One row of the timeline: one line until opened (T7), then its facts, the approval that
/// started it, its folded thread and its actions, in place. A pinned row always shows its
/// actions.
struct TimelineRowView: View {
    let row: TimelineRow
    let showSpace: Bool
    let pinned: Bool
    let expanded: Bool
    var showTime = true
    let onToggle: () -> Void
    let onAction: (TimelineAction) -> Void

    private var meta: String {
        var parts: [String] = []
        if showSpace, !row.instance.isEmpty { parts.append(row.instance) }
        if let by = row.by { parts.append(by) }
        if row.kind == "approval", row.endedMs == nil {
            parts.append("waiting \(ConsoleFormat.ago(row.startedMs ?? row.atMs))")
        } else if let d = TimelineFormat.duration(row.startedMs, row.endedMs) {
            parts.append(d)
        }
        if let usd = row.usd { parts.append(TimelineFormat.money(usd)) }
        return parts.joined(separator: " · ")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            header
            if expanded { detail }
            if pinned || expanded { actions }
        }
        .padding(.vertical, 2)
        .padding(.leading, 10)
        .overlay(alignment: .leading) {
            RoundedRectangle(cornerRadius: 1.5)
                .fill(row.timelineGroup?.color ?? Theme.line)
                .frame(width: 3)
        }
    }

    private var header: some View {
        HStack(alignment: .top, spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    if showTime {
                        Text(TimelineFormat.time(row.atMs))
                            .font(Theme.Fonts.id)
                            .foregroundStyle(Theme.muted)
                    }
                    TagLabel(TimelineFormat.kind(row.kind))
                    Spacer(minLength: 4)
                    StatusChip(TimelineFormat.state(row.state), tone: row.statusTone)
                }
                Text(row.title)
                    .font(Theme.Fonts.body.weight(.semibold))
                    .foregroundStyle(Theme.ink)
                    .lineLimit(expanded ? 4 : 1)
                    .truncationMode(.middle)
                if let subtitle = row.subtitle, !subtitle.isEmpty {
                    Text(subtitle)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.ink2)
                        .lineLimit(expanded ? 4 : 1)
                }
                if !meta.isEmpty {
                    Text(meta)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.muted)
                        .lineLimit(expanded ? 3 : 1)
                }
            }
            Image(systemName: expanded ? "chevron.up" : "chevron.down")
                .font(.caption.weight(.semibold))
                .foregroundStyle(Theme.lineStrong)
                .padding(.top, 4)
                .accessibilityHidden(true)
        }
        .contentShape(Rectangle())
        .onTapGesture(perform: onToggle)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
        .accessibilityHint(expanded ? "Closes the thread" : "Opens the thread")
    }

    // MARK: Opened

    private var detailFacts: [TimelineFact] {
        var out = row.facts
        if let started = row.startedMs {
            out.append(TimelineFact(label: "Started", value: ConsoleFormat.when(started)))
        }
        if let ended = row.endedMs {
            out.append(TimelineFact(label: "Ended", value: ConsoleFormat.when(ended)))
        }
        for key in ["landing", "run", "release", "approval", "commit"] {
            if let value = row.links[key] {
                out.append(TimelineFact(label: TimelineFormat.state(key), value: value))
            }
        }
        return out
    }

    @ViewBuilder
    private var detail: some View {
        let facts = detailFacts
        if !facts.isEmpty {
            Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: 12, verticalSpacing: 4) {
                ForEach(Array(facts.enumerated()), id: \.offset) { _, fact in
                    GridRow {
                        Text(fact.label).foregroundStyle(Theme.muted)
                        Text(fact.value)
                            .foregroundStyle(Theme.ink)
                            .textSelection(.enabled)
                    }
                }
            }
            .font(Theme.Fonts.meta)
        }
        if let approval = row.approvedBy {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Image(systemName: "checkmark.seal")
                    .foregroundStyle(Theme.ok)
                VStack(alignment: .leading, spacing: 1) {
                    Text(approval.title).font(Theme.Fonts.meta).foregroundStyle(Theme.ink)
                    Text(
                        [approval.by, TimelineFormat.state(approval.state), ConsoleFormat.when(approval.atMs)]
                            .compactMap { $0 }.joined(separator: " · ")
                    )
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.muted)
                }
            }
            .font(Theme.Fonts.meta)
            .accessibilityElement(children: .combine)
        }
        if !row.children.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Text("Thread · \(row.children.count)")
                    .font(Theme.Fonts.caption)
                    .foregroundStyle(Theme.muted)
                ForEach(row.children) { child in
                    TimelineChildRow(row: child, onAction: onAction)
                }
            }
            .padding(.top, 2)
        }
        let elsewhere = row.actions.filter { !$0.isInApp }
        if !elsewhere.isEmpty {
            Text("\(elsewhere.map(\.label).joined(separator: ", ")): in the web console.")
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.muted)
        }
    }

    @ViewBuilder
    private var actions: some View {
        let inApp = row.actions.filter(\.isInApp)
        if !inApp.isEmpty {
            HStack(spacing: 8) {
                ForEach(inApp, id: \.self) { action in
                    Button(action.label) { onAction(action) }
                        .buttonStyle(RowButtonStyle(Self.style(action)))
                }
                Spacer(minLength: 0)
            }
            .padding(.top, 2)
        }
    }

    static func style(_ action: TimelineAction) -> RowButtonStyle.Kind {
        if action.action == "approval-approve" { return .primary }
        if action.action == "approval-deny" { return .quiet }
        return action.destructive ? .danger : .quiet
    }
}

/// A row of a thread, inside its opened parent: its state, title and times, and its actions.
struct TimelineChildRow: View {
    let row: TimelineRow
    let onAction: (TimelineAction) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Spine.Dot(tone: row.statusTone)
                Text(TimelineFormat.kind(row.kind))
                    .font(Theme.Fonts.caption)
                    .foregroundStyle(Theme.muted)
                Text(row.title)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.ink)
                    .lineLimit(2)
                    .truncationMode(.middle)
                Spacer(minLength: 4)
                StatusChip(TimelineFormat.state(row.state), tone: row.statusTone)
            }
            Text(
                [
                    TimelineFormat.time(row.atMs),
                    TimelineFormat.duration(row.startedMs, row.endedMs),
                    row.usd.map(TimelineFormat.money),
                    row.facts.first.map { "\($0.label) \($0.value)" },
                    row.children.isEmpty ? nil : "\(row.children.count) more in the thread",
                ].compactMap { $0 }.joined(separator: " · ")
            )
            .font(Theme.Fonts.meta)
            .foregroundStyle(Theme.muted)
            .lineLimit(2)
            let inApp = row.actions.filter(\.isInApp)
            if !inApp.isEmpty {
                HStack(spacing: 8) {
                    ForEach(inApp, id: \.self) { action in
                        Button(action.label) { onAction(action) }
                            .buttonStyle(RowButtonStyle(TimelineRowView.style(action)))
                    }
                }
            }
        }
        .padding(.leading, 8)
    }
}

/// An exact thread route, used by Activity marks independently of the timeline filters.
/// `timeline_list` has no id filter; `q` is a text search, so page until the row id matches.
struct TimelineThreadView: View {
    let id: String
    @Environment(ConsoleAPI.self) private var api
    @Environment(ShellState.self) private var shell
    @Environment(ManifestStore.self) private var store
    @State private var result: Loadable<TimelineRow?> = .loading
    @State private var expanded = true
    @State private var request: WriteRequest?

    var body: some View {
        List {
            switch result {
            case .loading:
                ProgressView("Finding thread…")
            case .loaded(let row?):
                Spine.Row(time: TimelineFormat.time(row.atMs), tone: row.statusTone) {
                    TimelineRowView(
                        row: row, showSpace: true, pinned: false, expanded: expanded,
                        showTime: false, onToggle: { expanded.toggle() },
                        onAction: { action in
                            request = TimelineScreen.actionRequest(action, on: row) {
                                await load()
                                await store.refresh(api)
                            }
                        })
                }
                .listRowBackground(Color.clear)
                .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0))
            case .loaded(nil):
                ContentUnavailableView(
                    "Thread unavailable", systemImage: "clock",
                    description: Text("The timeline didn't return this thread. It may have moved or a source may not have answered."))
                Button("Try again") { Task { await load() } }
            case .failed(let message):
                SectionRetryError(message: message) { await load() }
            }
        }
        .listStyle(.insetGrouped)
        .navigationTitle("Timeline thread")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                Button("Done") { shell.showTimeline() }
            }
        }
        .task(id: id) { await load() }
        .refreshable { await load() }
        .confirmSheet($request)
    }

    private func load() async {
        result = .loading
        var args: [String: JSON] = [
            "from_ms": .number(0),
            "to_ms": .number((Date().timeIntervalSince1970 * 1000).rounded()),
            "limit": .number(100),
        ]
        var seen = Set<String>()
        do {
            while true {
                try Task.checkCancellation()
                let list = try await api.op("timeline_list", args: .object(args), as: TimelineList.self)
                try Task.checkCancellation()
                if let row = (list.pinned + list.rows).first(where: { $0.id == id }) {
                    result = .loaded(row)
                    return
                }
                guard let cursor = list.cursor, seen.insert(cursor).inserted else {
                    result = .loaded(nil)
                    return
                }
                args["cursor"] = .string(cursor)
            }
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            guard !Task.isCancelled else { return }
            result = .failed(error.localizedDescription)
        }
    }
}
