import Charts
import SwiftUI

/// The summary's reported cost, not a projection or a sum of the timeline rows.
struct ActivityCost: View {
    let summary: TimelineSummary
    let scoped: Bool

    var body: some View {
        activityPanel("Cost") {
            if let cost = summary.cost {
                totals(cost)
                daily(cost)
                if !cost.hasModelCost {
                    activityNote("Model cost coverage wasn’t provided.")
                } else if cost.modelCost == "excluded" {
                    activityNote("Model cost is not included.")
                }
                if let since = cost.storedFrom { activityNote("Daily cost records kept from \(since).") }
                if cost.perSpace {
                    activityNote("Only space-level Data estimates are available; Sites and Platform costs aren’t included.")
                } else if scoped {
                    activityNote("Sites and Platform costs are shared, not split by space.")
                }
            } else {
                activityNote("Cost wasn’t provided by the server.")
            }
        }
    }

    private func incomplete(_ group: TimelineGroup, _ cost: TimelineSummary.Cost) -> Bool {
        cost.byGroup[group.rawValue]?.hasTotal != true || summary.isIncomplete(group) || (cost.perSpace && group != .data)
    }

    private func totals(_ cost: TimelineSummary.Cost) -> some View {
        let partial = TimelineGroup.costed.contains { incomplete($0, cost) }
        let peak = TimelineGroup.costed.compactMap { cost.byGroup[$0.rawValue]?.total }.max() ?? 0
        return VStack(alignment: .leading, spacing: 10) {
            Text(partial ? "Reported subtotal" : "Total cost")
                .font(Theme.Fonts.heading)
            if partial && cost.total == 0 {
                activityNote("Cost is incomplete.")
            } else {
                Text(money(cost.total)).font(Theme.Fonts.figure)
            }
            ForEach(TimelineGroup.costed) { group in
                let total = cost.byGroup[group.rawValue]?.total ?? 0
                let partial = incomplete(group, cost)
                VStack(alignment: .leading, spacing: 4) {
                    Text(group.title).font(Theme.Fonts.body.weight(.medium))
                    if !partial || total != 0 {
                        Text(money(total)).font(Theme.Fonts.id)
                    }
                    if partial { activityNote("Incomplete") }
                    if peak > 0 && total > 0 {
                        GeometryReader { geometry in
                            Capsule().fill(group.color)
                                .frame(width: geometry.size.width * min(1, total / peak))
                        }
                        .frame(height: 5)
                        .accessibilityHidden(true)
                    }
                }
                .accessibilityElement(children: .combine)
            }
        }
    }

    private struct DayCost: Identifiable {
        let day: String
        let group: TimelineGroup
        let usd: Double

        var id: String { "\(day)/\(group.rawValue)" }
    }

    @ViewBuilder
    private func daily(_ cost: TimelineSummary.Cost) -> some View {
        let days = summary.days
        let values = days.flatMap { day in
            TimelineGroup.costed.compactMap { group -> DayCost? in
                // The API's daily maps are sparse. An absent value in a partial source cannot be
                // interpreted as zero. Plot only amounts actually reported.
                guard let usd = cost.byGroup[group.rawValue]?.byDay[day], usd != 0 else { return nil }
                return DayCost(day: day, group: group, usd: usd)
            }
        }
        Text("Daily cost · UTC").font(Theme.Fonts.heading).accessibilityAddTraits(.isHeader)
        if values.isEmpty {
            let missing = days.isEmpty || TimelineGroup.costed.contains {
                incomplete($0, cost) || cost.byGroup[$0.rawValue]?.hasDailyCost != true
            }
            activityNote(missing ? "Daily costs aren’t available for all sources." : "No daily charges recorded.")
        } else {
            if TimelineGroup.costed.contains(where: { incomplete($0, cost) || cost.byGroup[$0.rawValue]?.hasDailyCost != true }) {
                activityNote("Incomplete · The bars show only reported amounts.")
            }
            Chart(values) { entry in
                BarMark(x: .value("UTC day", entry.day), y: .value("USD", entry.usd))
                    .foregroundStyle(by: .value("Group", entry.group.title))
                    .accessibilityLabel(Text("\(entry.day), \(entry.group.title)"))
                    .accessibilityValue(Text(money(entry.usd)))
            }
            .chartXScale(domain: days)
            .chartForegroundStyleScale(domain: TimelineGroup.costed.map(\.title), range: TimelineGroup.costed.map(\.color))
            .chartLegend(.hidden)
            .chartXAxis {
                AxisMarks(values: axisDays(days)) { value in
                    AxisTick()
                    if let day = value.as(String.self) {
                        AxisValueLabel { Text(String(day.suffix(5))) }
                    }
                }
            }
            .frame(height: 160)
            .accessibilityLabel("Reported daily cost in US dollars")
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 12) { legend }
                VStack(alignment: .leading, spacing: 4) { legend }
            }
            .font(Theme.Fonts.meta)
            .accessibilityHidden(true)
        }
    }

    private var legend: some View {
        ForEach(TimelineGroup.costed) { group in
            Label { Text(group.title) } icon: {
                Circle().fill(group.color).frame(width: 7, height: 7)
            }
        }
    }

    private func axisDays(_ days: [String]) -> [String] {
        guard let first = days.first, let last = days.last, first != last else { return days }
        return [first, last]
    }

    private func money(_ amount: Double) -> String {
        amount.formatted(.currency(code: "USD").precision(.fractionLength(2...(abs(amount) < 0.01 ? 6 : 2))))
    }
}

/// Time-aligned lanes. Colliding marks are put onto another track so each has its own hit target.
struct ActivityLanes: View {
    let summary: TimelineSummary
    let rows: [TimelineRow]
    let open: (String) -> Void
    @ScaledMetric(relativeTo: .body) private var trackHeight = 44.0

    private struct Mark: Identifiable {
        let id: String
        let start: Double
        let end: Double?
        let tone: String
        let event: Bool
    }

    private struct Target: Identifiable {
        let mark: Mark
        let track: Int
        let left: CGFloat
        let width: CGFloat
        let offset: CGFloat
        let markWidth: CGFloat

        var id: String { mark.id }
    }

    var body: some View {
        activityPanel("What happened") {
            if let from = summary.fromMs, let to = summary.toMs, from < to {
                Text("\(date(from)) – \(date(to))")
                    .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                activityNote("Earlier events are on the left. Tap a mark to open its thread.")
                ForEach(TimelineGroup.allCases) { group in
                    lane(group, from: from, to: to)
                }
            } else {
                activityNote("The server didn’t provide a time window for these lanes.")
            }
        }
    }

    private func lane(_ group: TimelineGroup, from: Double, to: Double) -> some View {
        let data = summary.groups[group.rawValue]
        let incomplete = summary.isIncomplete(group)
        let marks = marks(data)
        return VStack(alignment: .leading, spacing: 4) {
            Label {
                Text(group.title).font(Theme.Fonts.heading)
            } icon: {
                Circle().fill(group.color).frame(width: 7, height: 7)
            }
            .accessibilityAddTraits(.isHeader)
            if incomplete { activityNote("Incomplete") }
            if !marks.isEmpty {
                tracks(marks, from: from, to: to)
            } else if incomplete || data?.hasMarks != true || (data?.count ?? 0) > 0 {
                activityNote("No activity marks available.")
            } else {
                activityNote("No activity reported in this range.")
            }
        }
    }

    private func marks(_ data: TimelineSummary.Activity?) -> [Mark] {
        let spans = (data?.spans ?? []).map { Mark(id: $0.id, start: $0.startMs, end: $0.endMs, tone: $0.tone, event: false) }
        let events = (data?.events ?? []).map { Mark(id: $0.id, start: $0.atMs, end: $0.atMs, tone: $0.tone, event: true) }
        var ids = Set<String>()
        return (spans + events).filter { !$0.id.isEmpty && $0.start > 0 && ids.insert($0.id).inserted }
            .sorted { ($0.start, $0.id) < ($1.start, $1.id) }
    }

    private func tracks(_ marks: [Mark], from: Double, to: Double) -> some View {
        // The invisible measuring row provides the available width. The layout itself grows
        // vertically with the number of occupied tracks and with Dynamic Type.
        TrackLayout(marks: marks, from: from, to: to, trackHeight: trackHeight, rows: rows, open: open)
    }

    private struct TrackLayout: View {
        let marks: [Mark]
        let from: Double
        let to: Double
        let trackHeight: CGFloat
        let rows: [TimelineRow]
        let open: (String) -> Void
        @State private var width: CGFloat = 0

        var body: some View {
            let targets = pack(width: width)
            let count = (targets.map(\.track).max() ?? 0) + 1
            let titles = Dictionary(rows.map { ($0.id, $0.title) }, uniquingKeysWith: { first, _ in first })
            ZStack(alignment: .topLeading) {
                VStack(spacing: 0) {
                    ForEach(0..<count, id: \.self) { _ in
                        Rectangle().fill(Theme.line).frame(height: 1)
                            .frame(maxWidth: .infinity).frame(height: trackHeight)
                    }
                }
                .accessibilityHidden(true)
                ForEach(targets) { target in
                    markButton(target, title: titles[target.id] ?? fallback(target.id))
                        .offset(x: target.left, y: CGFloat(target.track) * trackHeight)
                }
            }
            .background(Theme.sunk, in: RoundedRectangle(cornerRadius: 6))
            .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width = $0 }
        }

        private func pack(width: CGFloat) -> [Target] {
            guard width > 0 else { return [] }
            let size = min(44, width)
            let inset = min(5, width / 2)
            func x(_ time: Double) -> CGFloat {
                inset + (width - 2 * inset) * min(1, max(0, (time - from) / (to - from)))
            }
            var ends: [CGFloat] = []
            return marks.map { mark in
                let start = x(mark.start)
                let end = x(mark.end ?? to)
                let markWidth = mark.event ? min(8, width) : max(min(8, width), end - start)
                let markLeft = max(0, min(start - (mark.event ? markWidth / 2 : 0), width - markWidth))
                let hitWidth = max(size, markWidth)
                let left = max(0, min(markLeft - (hitWidth - markWidth) / 2, width - hitWidth))
                let track = ends.firstIndex { $0 <= left } ?? ends.count
                if track == ends.count { ends.append(left + hitWidth) }
                else { ends[track] = left + hitWidth }
                return Target(mark: mark, track: track, left: left, width: hitWidth,
                              offset: markLeft - left, markWidth: markWidth)
            }
        }

        private func markButton(_ target: Target, title: String) -> some View {
            let mark = target.mark
            return Button { open(mark.id) } label: {
                Capsule()
                    .fill(Tone.timeline(mark.tone).ink)
                    .frame(width: target.markWidth, height: 8)
                    .offset(x: target.offset)
                    .frame(width: target.width, height: trackHeight, alignment: .leading)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(title)
            .accessibilityValue(markDescription(mark))
            .accessibilityHint("Opens the timeline thread")
        }

        private func fallback(_ id: String) -> String {
            let parts = id.split(separator: ":", maxSplits: 1)
            guard let kind = parts.first, let identifier = parts.last, parts.count == 2 else { return id }
            return "\(activityWords(String(kind))) \(identifier)"
        }

        private func markDescription(_ mark: Mark) -> String {
            let status: String
            switch mark.tone {
            case "ok": status = "Successful"
            case "bad": status = "Failed"
            case "warn": status = "Waiting"
            case "run": status = "Running"
            default: status = "Neutral or stopped"
            }
            if mark.event { return "\(status), \(date(mark.start))" }
            if let end = mark.end { return "\(status), \(date(mark.start)) to \(date(end))" }
            return "\(status), started \(date(mark.start)), no end time yet"
        }
    }
}

private func date(_ ms: Double) -> String {
    Date(timeIntervalSince1970: ms / 1_000).formatted(date: .abbreviated, time: .shortened)
}
