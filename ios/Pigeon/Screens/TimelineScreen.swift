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
        case "approval", "card": return "Approval"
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
    let pinned: [TimelineRow]
    let cardHints: [String: TimelinePinnedCard]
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

/// Timeline Home: pinned work, persisted filters and an inline history.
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
    @State private var loadedSummaryKey: SummaryKey?
    @State private var listRevision = 0
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.dynamicTypeSize) private var typeSize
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
            TimelineMark().timelineListRow()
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
                pinned(p)
                groupsSection
                spine(p)
            }
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .background(Theme.bg)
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
        .refreshable { await reload() }
        .task(id: key) {
            await loadList()
            if !Task.isCancelled { reviewNotifiedApproval() }
        }
        .task(id: summaryKey) { await loadSummary() }
        .onChange(of: shell.cardPath.isEmpty) { _, returned in
            if returned { Task { await reload() } }
        }
        .onChange(of: shell.searchPresented) { _, presented in
            if !presented {
                query = ""
                submittedQuery = ""
            }
        }
        .confirmSheet($request)
    }

    // MARK: Loading

    private func fetch(from: Double, to: Double, cursor: String?, scope: LoadKey) async throws -> JSON {
        var args: [String: JSON] = ["from_ms": .number(from), "to_ms": .number(to)]
        if let space = scope.space { args["instance"] = .string(space) }
        if scope.groups.count < TimelineGroup.allCases.count {
            args["groups"] = .array(scope.groups.map(JSON.string))
        }
        if !scope.query.isEmpty { args["q"] = .string(scope.query) }
        if let cursor { args["cursor"] = .string(cursor) }
        return try await api.op("timeline_list", args: .object(args))
    }

    /// Reads the first page for the range, the space, the groups and the search.
    private func loadList() async {
        let key = self.key
        listRevision += 1
        let revision = listRevision
        if loadedKey != key {
            page = .loading
            expanded = []
        }
        let now = (Date().timeIntervalSince1970 * 1000).rounded()
        let from = range.span.map { now - $0 } ?? 0
        do {
            // The server applies q and group filters to pins, too. Keep Needs you in view
            // while filtering history by reading unfiltered pins in that case.
            let filtered = key.groups.count < TimelineGroup.allCases.count || !key.query.isEmpty
            async let history = fetch(from: from, to: now, cursor: nil, scope: key)
            async let pinnedOnly = fetchPinned(if: filtered, from: from, to: now, space: key.space)
            let data = try await history
            let list = try data.decode(TimelineList.self)
            let extra = try await pinnedOnly
            let pinnedData = extra ?? data
            let pins = try extra?.decode(TimelineList.self) ?? list
            let hints = pinnedData["pinned"].items.reduce(into: [String: TimelinePinnedCard]()) { hints, item in
                if let id = item["id"].string, let hint = try? item["card"].decode(TimelinePinnedCard.self) {
                    hints[id] = hint
                }
            }
            try Task.checkCancellation()
            guard key == self.key, revision == listRevision else { return }
            let unavailable = (list.unavailable + pins.unavailable).reduce(into: [TimelineUnavailable]()) {
                if !$0.contains($1) { $0.append($1) }
            }
            page = .loaded(TimelinePage(
                pinned: pins.pinned, cardHints: hints, rows: list.rows, cursor: list.cursor,
                unavailable: unavailable, fromMs: from, toMs: now))
            loadedKey = key
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            guard !Task.isCancelled, key == self.key, revision == listRevision else { return }
            if page.value == nil {
                page = .failed(error.localizedDescription)
            } else {
                toasts.show("Couldn't refresh the timeline: \(error.localizedDescription)", tone: .bad)
            }
        }
    }

    private func fetchPinned(if filtered: Bool, from: Double, to: Double, space: String?) async throws -> JSON? {
        guard filtered else { return nil }
        // The first page returns every pin, independently of the history page size.
        var args: [String: JSON] = ["from_ms": .number(from), "to_ms": .number(to), "limit": .number(1)]
        if let space { args["instance"] = .string(space) }
        return try await api.op("timeline_list", args: .object(args))
    }

    /// Reads the next page with the cursor and adds its rows.
    private func loadOlder() async {
        let key = self.key
        guard loadedKey == key, var p = page.value, let cursor = p.cursor, !loadingOlder else { return }
        let revision = listRevision
        loadingOlder = true
        defer { loadingOlder = false }
        do {
            let data = try await fetch(from: p.fromMs, to: p.toMs, cursor: cursor, scope: key)
            let list = try data.decode(TimelineList.self)
            try Task.checkCancellation()
            guard key == self.key, revision == listRevision else { return }
            let seen = Set(p.rows.map(\.id))
            p.rows += list.rows.filter { !seen.contains($0.id) }
            p.cursor = list.cursor == cursor ? nil : list.cursor
            page = .loaded(p)
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            guard !Task.isCancelled, key == self.key else { return }
            toasts.show("Couldn't load older rows: \(error.localizedDescription)", tone: .bad)
        }
    }

    private func loadSummary() async {
        let key = summaryKey
        var args: [String: JSON] = ["range": .string(key.range)]
        if let space = key.space { args["instance"] = .string(space) }
        do {
            let value = try await api.op("timeline_summary", args: .object(args), as: TimelineSummary.self)
            try Task.checkCancellation()
            guard key == summaryKey else { return }
            summary = value
            loadedSummaryKey = key
            summaryFailure = nil
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            guard !Task.isCancelled, key == summaryKey else { return }
            summary = nil
            loadedSummaryKey = key
            summaryFailure = error.localizedDescription
        }
    }

    private func reload() async {
        async let list: Void = loadList()
        async let counts: Void = loadSummary()
        _ = await (list, counts)
    }

    private func reloadAll() async {
        await reload()
        await store.refresh(api)
    }

    // MARK: Needs you

    private func pinned(_ p: TimelinePage) -> some View {
        TimelineView(.periodic(from: .now, by: 15)) { clock in
            let now = clock.date.timeIntervalSince1970 * 1000
            let items = p.pinned.compactMap { TimelinePinnedItem(row: $0, card: p.cardHints[$0.id], now: now) }
            let waiting = items.filter { !$0.isRunning }
            let running = items.filter(\.isRunning)
            let layout = typeSize.isAccessibilitySize
                ? AnyLayout(VStackLayout(spacing: 8))
                : AnyLayout(HStackLayout(alignment: .top, spacing: 8))
            VStack(alignment: .leading, spacing: 8) {
                layout {
                    TimelineHeroTile(title: "Needs you", items: waiting, incomplete: !p.unavailable.isEmpty, now: now)
                    TimelineHeroTile(title: "Running", items: running, incomplete: !p.unavailable.isEmpty, now: now)
                }
                if !items.isEmpty {
                    Text("Needs you").font(Theme.Fonts.heading).foregroundStyle(Theme.ink)
                        .accessibilityAddTraits(.isHeader)
                        .padding(.top, 8)
                    ForEach(waiting.filter { $0.cardID != nil } + waiting.filter { $0.cardID == nil } + running) { item in
                        pinnedRow(item, now: now)
                    }
                }
            }
        }
        .timelineListRow()
    }

    @ViewBuilder
    private func pinnedRow(_ item: TimelinePinnedItem, now: Double) -> some View {
        if let id = item.cardID {
            TimelinePinnedCardRow(item: item, showSpace: allSpaces) { approve in
                shell.openCard(id: id, approve: approve)
            }
        } else {
            let row = item.row
            TimelineRowView(
                row: row, showSpace: allSpaces, expanded: expanded.contains(row.id),
                pinned: item, now: now, onToggle: { toggle(row.id) }, onAction: perform)
                .padding(8)
                .background(Theme.surface, in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Theme.line))
        }
    }

    // MARK: Groups

    private var rangeBinding: Binding<TimelineRange> {
        Binding(get: { range }, set: { rangeRaw = $0.rawValue })
    }

    private var groupsSection: some View {
        let counts = loadedSummaryKey == summaryKey ? summary : nil
        let incomplete = counts.map { !$0.incomplete.isEmpty || !$0.unavailable.isEmpty } ?? false
        let total = counts.map { value in TimelineGroup.allCases.map { value.activity($0).count }.reduce(0, +) }
        return VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("History").font(Theme.Fonts.heading).accessibilityAddTraits(.isHeader)
                Spacer()
                Picker("History range", selection: rangeBinding) {
                    ForEach(TimelineRange.allCases) { Text($0.title).tag($0) }
                }
                .pickerStyle(.menu)
            }
            Button { groupsOffRaw = "" } label: {
                HStack(spacing: 8) {
                    Text("All").font(Theme.Fonts.meta.weight(.semibold))
                    if incomplete {
                        Circle().strokeBorder(Theme.muted, lineWidth: 1.5).frame(width: 8, height: 8)
                            .accessibilityHidden(true)
                        Text("didn't answer").font(Theme.Fonts.caption).foregroundStyle(Theme.muted)
                    } else if let total {
                        Text(String(total)).font(Theme.Fonts.monoCaption).foregroundStyle(Theme.muted)
                    }
                }
                .padding(.horizontal, 12)
                .frame(minHeight: 44)
                .foregroundStyle(Theme.ink)
                .background(groupsOff.isEmpty ? Theme.surface : Theme.sunk, in: Capsule())
                .overlay(Capsule().strokeBorder(groupsOff.isEmpty ? Theme.lineStrong : Theme.line))
            }
            .buttonStyle(.plain)
            .accessibilityAddTraits(groupsOff.isEmpty ? .isSelected : [])
            LazyVGrid(columns: [GridItem(.adaptive(minimum: typeSize.isAccessibilitySize ? 250 : 142), spacing: 8)], spacing: 8) {
                ForEach(TimelineGroup.allCases) { group in
                    GroupPill(
                        group: group, count: counts?.groups[group.rawValue]?.count,
                        isOn: !groupsOff.contains(group.rawValue), isOnly: enabledGroups == [group],
                        incomplete: counts?.isIncomplete(group) == true,
                        onToggle: { toggleGroup(group) }, onOnly: { onlyGroup(group) })
                }
            }
            if loadedSummaryKey == summaryKey, let summaryFailure {
                SectionRetryError(message: "Couldn't load group counts: \(summaryFailure)") { await loadSummary() }
            }
        }
        .foregroundStyle(Theme.ink)
        .timelineListRow()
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
                Text("Sources that didn't answer")
            }
        }
        if rows.isEmpty {
            Section {
                EmptyState(
                    title: submittedQuery.isEmpty ? "Nothing in this range" : "Nothing matches",
                    systemImage: "clock",
                    message: "Try a longer range, \(allSpaces ? "" : "All spaces, ")or more groups.")
            }
        }
        ForEach(TimelineDay.split(rows)) { day in
            Spine.Day(title: day.title, summary: day.note)
                .timelineListRow(vertical: 0)
            ForEach(day.rows) { row in
                Spine.Row(time: TimelineFormat.time(row.atMs), tone: row.statusTone) {
                    TimelineRowView(
                        row: row, showSpace: allSpaces, expanded: expanded.contains(row.id),
                        onToggle: { toggle(row.id) }, onAction: perform)
                }
                .timelineListRow(vertical: 0)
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
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
                }
                .disabled(loadingOlder)
            }
        }
    }

    private func toggle(_ id: String) {
        withAnimation(reduceMotion ? nil : .snappy) {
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

    private func reviewNotifiedApproval() {
        guard request == nil, let p = page.value else { return }
        guard let id = NotificationRoute.shared.takeApproval() else { return }
        for row in p.pinned {
            guard let item = TimelinePinnedItem(row: row, card: p.cardHints[row.id], now: nowMs()) else { continue }
            if item.cardID == id {
                shell.openCard(id: id)
                return
            }
            if row.approvalID == id, !item.isRunning {
                expanded.insert(row.id)
                return
            }
        }
    }

    private func perform(_ action: TimelineAction, on row: TimelineRow) {
        request = Self.actionRequest(action, on: row) { await reloadAll() }
    }

    fileprivate static func actionRequest(
        _ action: TimelineAction, on row: TimelineRow, onDone: @escaping @MainActor () async -> Void
    ) -> WriteRequest? {
        guard TimelineThreadActions.allowed.contains(action.action) else { return nil }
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
        case "land-approve":
            return ("Approve landing", "The landing continues to main if its checks pass.", "Approve with passkey")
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

private extension View {
    func timelineListRow(vertical: CGFloat = 6) -> some View {
        self.listRowBackground(Color.clear)
            .listRowInsets(EdgeInsets(top: vertical, leading: 16, bottom: vertical, trailing: 16))
            .listRowSeparator(.hidden)
    }
}

// MARK: - Cost helpers for Activity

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
                        row: row, showSpace: true, expanded: expanded,
                        onToggle: { expanded.toggle() },
                        onAction: { action, targetRow in
                            request = TimelineScreen.actionRequest(action, on: targetRow) {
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
