import Foundation
import SwiftUI

// The console timeline's reads (docs/plans/console-timeline.md, "Contracts"): `timeline_list`,
// `timeline_summary`, `console_manifest`'s `capability_areas` and `app_area_plan`. Every model
// here tolerates fields it does not know and optional fields that are missing, and a list skips
// a row it cannot read instead of failing the whole answer.

/// An element of a list that is nil when it cannot be decoded, so one bad row does not fail
/// the list.
struct LossyItem<T: Decodable>: Decodable {
    let value: T?

    init(from decoder: Decoder) throws {
        value = try? T(from: decoder)
    }
}

extension KeyedDecodingContainer {
    /// The list under `key`, without the items that cannot be decoded; empty when absent.
    func lossyList<T: Decodable>(_ type: T.Type, forKey key: Key) -> [T] {
        let items = (try? decodeIfPresent([LossyItem<T>].self, forKey: key)) ?? nil
        return (items ?? []).compactMap(\.value)
    }

    /// The value under `key`, or nil when it is absent, null or of another type.
    func lenient<T: Decodable>(_ type: T.Type, forKey key: Key) -> T? {
        (try? decodeIfPresent(T.self, forKey: key)) ?? nil
    }
}

// MARK: - Groups

/// The four groups of the timeline, its filters and its charts (T2).
enum TimelineGroup: String, CaseIterable, Identifiable, Hashable {
    case sites, data, platform, appr

    var id: String { rawValue }

    var title: String {
        switch self {
        case .sites: return "Sites"
        case .data: return "Data"
        case .platform: return "Platform"
        case .appr: return "Approvals"
        }
    }

    /// The group's colour in the pills and the cost chart: three distinct colours for the three
    /// groups that cost (T9), from the console's tokens, light and dark.
    var color: Color {
        switch self {
        case .sites: return Theme.costSites
        case .data: return Theme.costData
        case .platform: return Theme.costPlatform
        case .appr: return Theme.lineStrong
        }
    }

    /// The groups that carry cost, in the chart's order (bottom first).
    static let costed: [TimelineGroup] = [.platform, .data, .sites]
}

/// The range switch (T5).
enum TimelineRange: String, CaseIterable, Identifiable, Hashable {
    case day = "1d"
    case week = "7d"
    case month = "31d"
    case all = "all"

    var id: String { rawValue }

    var title: String {
        switch self {
        case .day: return "1 day"
        case .week: return "7 days"
        case .month: return "31 days"
        case .all: return "All time"
        }
    }

    /// The range's length in ms; nil for all time.
    var span: Double? {
        switch self {
        case .day: return 86_400_000
        case .week: return 7 * 86_400_000
        case .month: return 31 * 86_400_000
        case .all: return nil
        }
    }
}

// MARK: - timeline_list

/// One `[label, value]` fact of a row.
struct TimelineFact: Hashable {
    let label: String
    let value: String
}

/// One action a row offers, made through the console's one write path.
struct TimelineAction: Decodable, Hashable {
    /// `approval-approve`, `approval-deny`, `run-stop`, `land-cancel`, `site-rollback` or
    /// `data-ingest-plan`.
    let action: String
    let target: JSON
    /// `.null` when the write takes no change.
    let change: JSON
    let label: String

    private enum CodingKeys: String, CodingKey { case action, target, change, label }

    init(action: String, target: JSON, change: JSON = .null, label: String) {
        self.action = action
        self.target = target
        self.change = change
        self.label = label
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        action = try c.decode(String.self, forKey: .action)
        target = c.lenient(JSON.self, forKey: .target) ?? .null
        change = c.lenient(JSON.self, forKey: .change) ?? .null
        label = c.lenient(String.self, forKey: .label) ?? action
    }

    /// The writes the app may make with its bearer (`app(act(…))` in `console/write.rs`).
    /// `data-ingest-plan` is the web console's own.
    static let inApp: Set<String> = [
        "approval-approve", "approval-deny", "run-stop", "land-cancel", "site-rollback",
    ]

    var isInApp: Bool { Self.inApp.contains(action) }

    /// Whether the write takes something away (the confirm sheet's danger button).
    var destructive: Bool {
        ["approval-deny", "run-stop", "land-cancel", "site-rollback"].contains(action)
    }
}

/// One row of the timeline: a release, an ingest run, a landing, a CI job, an agent run or an
/// approval, with its folded thread.
struct TimelineRow: Decodable, Hashable, Identifiable {
    /// `<kind>:<source id>`.
    let id: String
    /// `sites`, `data`, `platform` or `appr`.
    let group: String
    let kind: String
    let instance: String
    let title: String
    let subtitle: String?
    /// The source's state, verbatim.
    let state: String
    /// `ok`, `bad`, `warn`, `run` or `stop`.
    let tone: String
    let startedMs: Double?
    let endedMs: Double?
    /// The newest time in the thread; the sort key.
    let atMs: Double
    let usd: Double?
    let by: String?
    let facts: [TimelineFact]
    /// The folded thread, oldest first.
    let children: [TimelineRow]
    /// The approval that started this row, kept as a list of none or one (a struct cannot hold
    /// an optional of itself).
    private let approvedByRows: [TimelineRow]
    /// The card carried by a pinned card row.
    let card: CardView?
    let actions: [TimelineAction]
    /// `release`, `run`, `landing`, `approval`, `commit`: ids, as text.
    let links: [String: String]

    var approvedBy: TimelineRow? { approvedByRows.first }

    var timelineGroup: TimelineGroup? { TimelineGroup(rawValue: group) }

    /// The status pill's tone.
    var statusTone: Tone { .timeline(tone) }

    /// The approval this row is or waits on, for a tapped notification.
    var approvalID: String? {
        if let id = links["approval"] { return id }
        if kind == "approval" { return String(id.drop(while: { $0 != ":" }).dropFirst()) }
        return nil
    }

    private enum CodingKeys: String, CodingKey {
        case id, group, kind, instance, title, subtitle, state, tone, by, facts, children, actions,
            links, usd, card
        case startedMs = "started_ms"
        case endedMs = "ended_ms"
        case atMs = "at_ms"
        case approvedBy = "approved_by"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        group = c.lenient(String.self, forKey: .group) ?? ""
        kind = c.lenient(String.self, forKey: .kind) ?? ""
        instance = c.lenient(String.self, forKey: .instance) ?? ""
        title = c.lenient(String.self, forKey: .title) ?? id
        subtitle = c.lenient(String.self, forKey: .subtitle)
        state = c.lenient(String.self, forKey: .state) ?? ""
        tone = c.lenient(String.self, forKey: .tone) ?? "stop"
        startedMs = c.lenient(Double.self, forKey: .startedMs)
        endedMs = c.lenient(Double.self, forKey: .endedMs)
        atMs = c.lenient(Double.self, forKey: .atMs) ?? startedMs ?? 0
        usd = c.lenient(Double.self, forKey: .usd)
        by = c.lenient(String.self, forKey: .by)
        let rawFacts = c.lenient([JSON].self, forKey: .facts) ?? []
        facts = rawFacts.compactMap { (pair: JSON) -> TimelineFact? in
            guard let label = pair[0].text else { return nil }
            let value = pair[1]
            return TimelineFact(label: label, value: value.text ?? (value.isNull ? "—" : value.compactText))
        }
        children = c.lossyList(TimelineRow.self, forKey: .children)
        approvedByRows = c.lenient(TimelineRow.self, forKey: .approvedBy).map { [$0] } ?? []
        card = c.lenient(CardView.self, forKey: .card)
        actions = c.lossyList(TimelineAction.self, forKey: .actions)
        let rawLinks = c.lenient([String: JSON].self, forKey: .links) ?? [:]
        links = rawLinks.compactMapValues(\.text)
    }
}

/// Something the platform could not read for this answer.
struct TimelineUnavailable: Decodable, Hashable {
    let source: String
    let why: String

    private enum CodingKeys: String, CodingKey { case source, why }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        source = c.lenient(String.self, forKey: .source) ?? "a source"
        why = c.lenient(String.self, forKey: .why) ?? ""
    }
}

/// What `timeline_list` answers: one page of the timeline, newest first.
struct TimelineList: Decodable {
    let fromMs: Double?
    let toMs: Double?
    /// The spaces the answer covers.
    let instances: [String]
    /// Live work and pending approvals; only on the first page.
    let pinned: [TimelineRow]
    let rows: [TimelineRow]
    /// The next page's cursor; nil on the last page.
    let cursor: String?
    let unavailable: [TimelineUnavailable]

    private enum CodingKeys: String, CodingKey {
        case instances, pinned, rows, cursor, unavailable
        case fromMs = "from_ms"
        case toMs = "to_ms"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        fromMs = c.lenient(Double.self, forKey: .fromMs)
        toMs = c.lenient(Double.self, forKey: .toMs)
        instances = c.lenient([String].self, forKey: .instances) ?? []
        pinned = c.lossyList(TimelineRow.self, forKey: .pinned)
        rows = c.lossyList(TimelineRow.self, forKey: .rows)
        let next = c.lenient(String.self, forKey: .cursor)
        cursor = next?.isEmpty == true ? nil : next
        unavailable = c.lossyList(TimelineUnavailable.self, forKey: .unavailable)
    }
}

// MARK: - timeline_summary

/// What `timeline_summary` answers: activity by group and cost by group over a range.
struct TimelineSummary: Decodable {
    struct Span: Decodable, Hashable {
        let id: String
        let startMs: Double
        let endMs: Double?
        let tone: String

        private enum CodingKeys: String, CodingKey {
            case id, tone
            case startMs = "start_ms"
            case endMs = "end_ms"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = c.lenient(String.self, forKey: .id) ?? ""
            startMs = c.lenient(Double.self, forKey: .startMs) ?? 0
            endMs = c.lenient(Double.self, forKey: .endMs)
            tone = c.lenient(String.self, forKey: .tone) ?? "stop"
        }
    }

    struct Event: Decodable, Hashable {
        let id: String
        let atMs: Double
        let tone: String

        private enum CodingKeys: String, CodingKey {
            case id, tone
            case atMs = "at_ms"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = c.lenient(String.self, forKey: .id) ?? ""
            atMs = c.lenient(Double.self, forKey: .atMs) ?? 0
            tone = c.lenient(String.self, forKey: .tone) ?? "stop"
        }
    }

    /// Ranked counts of individual records, including records folded into another thread.
    struct Breakdown: Decodable, Hashable {
        struct Entry: Decodable, Hashable {
            let key: String
            let count: Int
        }

        let byOutcome: [Entry]?
        let bySpace: [Entry]?
        let byTool: [Entry]?
        let failureReasons: [Entry]?

        private enum CodingKeys: String, CodingKey {
            case byOutcome = "by_outcome"
            case bySpace = "by_space"
            case byTool = "by_tool"
            case failureReasons = "failure_reasons"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            byOutcome = c.lenient([Entry].self, forKey: .byOutcome)
            bySpace = c.lenient([Entry].self, forKey: .bySpace)
            byTool = c.lenient([Entry].self, forKey: .byTool)
            failureReasons = c.lenient([Entry].self, forKey: .failureReasons)
        }
    }

    struct Activity: Decodable, Hashable {
        let count: Int
        let spans: [Span]
        let events: [Event]
        let breakdown: Breakdown?
        /// An omitted or unreadable group payload is not evidence of no activity.
        let hasMarks: Bool

        private enum CodingKeys: String, CodingKey { case count, spans, events, breakdown }

        init(count: Int = 0, spans: [Span] = [], events: [Event] = []) {
            self.count = count
            self.spans = spans
            self.events = events
            breakdown = nil
            hasMarks = false
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            let spans = c.lenient([LossyItem<Span>].self, forKey: .spans)
            let events = c.lenient([LossyItem<Event>].self, forKey: .events)
            self.spans = (spans ?? []).compactMap(\.value)
            self.events = (events ?? []).compactMap(\.value)
            count = c.lenient(Int.self, forKey: .count) ?? (self.spans.count + self.events.count)
            breakdown = c.lenient(Breakdown.self, forKey: .breakdown)
            hasMarks = spans != nil && events != nil
        }
    }

    struct GroupCost: Decodable, Hashable {
        let total: Double
        let byDay: [String: Double]
        let hasDailyCost: Bool
        let hasTotal: Bool

        private enum CodingKeys: String, CodingKey {
            case total
            case byDay = "by_day"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            let days = c.lenient([String: Double].self, forKey: .byDay)
            let reportedTotal = c.lenient(Double.self, forKey: .total)
            byDay = days ?? [:]
            hasDailyCost = days != nil
            hasTotal = reportedTotal != nil || days != nil
            total = reportedTotal ?? byDay.values.reduce(0, +)
        }
    }

    struct Cost: Decodable {
        let total: Double
        let storedFrom: String?
        let byGroup: [String: GroupCost]
        /// `included` or `excluded`.
        let modelCost: String
        let hasModelCost: Bool
        let perSpace: Bool

        private enum CodingKeys: String, CodingKey {
            case total
            case storedFrom = "stored_from"
            case byGroup = "by_group"
            case modelCost = "model_cost"
            case perSpace = "per_space"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            storedFrom = c.lenient(String.self, forKey: .storedFrom)
            var groups: [String: GroupCost] = [:]
            if let raw = c.lenient([String: LossyItem<GroupCost>].self, forKey: .byGroup) {
                for (key, item) in raw {
                    if let value = item.value { groups[key] = value }
                }
            }
            byGroup = groups
            total = c.lenient(Double.self, forKey: .total)
                ?? groups.values.map(\.total).reduce(0, +)
            let model = c.lenient(String.self, forKey: .modelCost)
            modelCost = model ?? "excluded"
            hasModelCost = model == "included" || model == "excluded"
            perSpace = c.lenient(Bool.self, forKey: .perSpace) ?? false
        }

        /// Group `group`'s cost on `day`.
        func on(_ day: String, _ group: TimelineGroup) -> Double {
            byGroup[group.rawValue]?.byDay[day] ?? 0
        }
    }

    let range: String
    let fromMs: Double?
    let toMs: Double?
    /// `YYYY-MM-DD`, oldest first.
    let days: [String]
    let groups: [String: Activity]
    let cost: Cost?
    /// Groups with at least one source missing from the summary.
    let incomplete: Set<String>
    let unavailable: [TimelineUnavailable]

    private enum CodingKeys: String, CodingKey {
        case range, days, groups, cost, incomplete, unavailable
        case fromMs = "from_ms"
        case toMs = "to_ms"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        range = c.lenient(String.self, forKey: .range) ?? "7d"
        fromMs = c.lenient(Double.self, forKey: .fromMs)
        toMs = c.lenient(Double.self, forKey: .toMs)
        days = c.lenient([String].self, forKey: .days) ?? []
        var activity: [String: Activity] = [:]
        if let raw = c.lenient([String: LossyItem<Activity>].self, forKey: .groups) {
            for (key, item) in raw {
                if let value = item.value { activity[key] = value }
            }
        }
        groups = activity
        cost = c.lenient(Cost.self, forKey: .cost)
        let missing = c.lossyList(TimelineUnavailable.self, forKey: .unavailable)
        unavailable = missing
        // Older servers only list the sources, sometimes with a space after the op name.
        incomplete = c.lenient(Set<String>.self, forKey: .incomplete) ?? Set(missing.flatMap { item in
            switch Self.sourceName(item.source) {
            case "spaces", "instance_record", "cost_daily", "stored rollups":
                return TimelineGroup.costed.map(\.rawValue)
            case "site_releases": return [TimelineGroup.sites.rawValue]
            case "jobs_list": return [TimelineGroup.data.rawValue]
            case "ci_jobs", "land_list", "ai_agents_status", "AI Gateway", "agent roles",
                "Anthropic", "model cost": return [TimelineGroup.platform.rawValue]
            case "billable usage": return [TimelineGroup.sites.rawValue, TimelineGroup.platform.rawValue]
            case "approvals_list", "app_cards", "approvals": return [TimelineGroup.appr.rawValue]
            default: return []
            }
        })
    }

    /// Per-space source names carry a suffix such as `site_releases (docs)`.
    static func sourceName(_ source: String) -> String {
        source.components(separatedBy: " (").first ?? source
    }

    func isIncomplete(_ group: TimelineGroup) -> Bool { incomplete.contains(group.rawValue) }

    /// Group `group`'s activity; none when the answer leaves it out.
    func activity(_ group: TimelineGroup) -> Activity { groups[group.rawValue] ?? Activity() }
}

// MARK: - console_manifest: capability_areas

/// One capability area of the settings sheet (T11): Site, Data, Code or Platform, with its parts.
struct CapabilityArea: Decodable, Hashable, Identifiable {
    struct Part: Decodable, Hashable, Identifiable {
        /// A `capability_options` name.
        let name: String
        let title: String
        let on: Bool
        let canEnable: Bool

        var id: String { name }

        private enum CodingKeys: String, CodingKey {
            case name, title, on
            case canEnable = "can_enable"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            name = try c.decode(String.self, forKey: .name)
            title = c.lenient(String.self, forKey: .title) ?? name
            on = c.lenient(Bool.self, forKey: .on) ?? false
            canEnable = c.lenient(Bool.self, forKey: .canEnable) ?? false
        }
    }

    struct PartGroup: Decodable, Hashable {
        let title: String?
        let parts: [Part]

        private enum CodingKeys: String, CodingKey { case title, parts }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            title = c.lenient(String.self, forKey: .title)
            parts = c.lossyList(Part.self, forKey: .parts)
        }
    }

    /// `site`, `data`, `code` or `platform`.
    let id: String
    let title: String
    let homeOnly: Bool
    let switchable: Bool
    /// `on`, `off` or `partial`.
    let state: String
    let sections: [PartGroup]

    var parts: [Part] { sections.flatMap(\.parts) }
    var isOff: Bool { state == "off" }
    var isOn: Bool { state == "on" }

    private enum CodingKeys: String, CodingKey {
        case id, title, state, sections, switchable
        case homeOnly = "home_only"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        title = c.lenient(String.self, forKey: .title) ?? id.capitalized
        homeOnly = c.lenient(Bool.self, forKey: .homeOnly) ?? false
        switchable = c.lenient(Bool.self, forKey: .switchable) ?? !homeOnly
        sections = c.lossyList(PartGroup.self, forKey: .sections)
        let parts = sections.flatMap(\.parts)
        let derived = parts.allSatisfy(\.on) ? "on" : parts.contains(where: \.on) ? "partial" : "off"
        state = c.lenient(String.self, forKey: .state) ?? derived
    }

    /// The status pill for the area.
    var pill: (String, Tone) {
        switch state {
        case "on": return ("On", .ok)
        case "partial": return ("Partly on", .warn)
        default: return ("Off", .neutral)
        }
    }

    /// The SF Symbol for the area in the settings sheet.
    var symbol: String {
        switch id {
        case "site": return "globe"
        case "data": return "externaldrive"
        case "code": return "arrow.triangle.branch"
        case "platform": return "square.3.layers.3d"
        default: return "puzzlepiece.extension"
        }
    }
}

// MARK: - app_area_plan

/// What `app_area_plan {instance, area, on}` answers: the next record and its diff. The app
/// then writes `instance-put` with change `{record, digest}`.
struct AreaPlan: Decodable {
    struct Line: Decodable, Hashable {
        let op: String
        let text: String

        private enum CodingKeys: String, CodingKey { case op, text }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            op = c.lenient(String.self, forKey: .op) ?? "note"
            text = c.lenient(String.self, forKey: .text) ?? ""
        }
    }

    let instance: String
    let version: Int?
    /// The whole next record, as JSON text.
    let record: String
    let digest: String
    let diff: [Line]

    private enum CodingKeys: String, CodingKey { case instance, version, record, digest, diff }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        instance = c.lenient(String.self, forKey: .instance) ?? ""
        version = c.lenient(Int.self, forKey: .version)
        record = try c.decode(String.self, forKey: .record)
        digest = c.lenient(String.self, forKey: .digest) ?? ""
        diff = c.lossyList(Line.self, forKey: .diff)
    }

    /// The diff as the confirm sheet draws it.
    var lines: [DiffLine] {
        let out = diff.map { line -> DiffLine in
            switch line.op {
            case "add", "+", "insert": return .add(line.text)
            case "remove", "-", "delete", "del": return .remove(line.text)
            case "stop": return .stop(line.text)
            default: return .note(line.text)
            }
        }
        if let version { return [.note("record version \(version) → \(version + 1)")] + out }
        return out
    }

    /// The `instance-put` change.
    var putChange: JSON {
        ["record": .string(record), "digest": .string(digest)]
    }
}
