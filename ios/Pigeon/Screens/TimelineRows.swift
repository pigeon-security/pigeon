import SwiftUI

// MARK: - Row

/// A flat history or pinned row with inline details and actions.
struct TimelineRowView: View {
    let row: TimelineRow
    let showSpace: Bool
    let expanded: Bool
    var pinned: TimelinePinnedItem? = nil
    var now: Double? = nil
    let onToggle: () -> Void
    let onAction: (TimelineAction, TimelineRow) -> Void
    @Environment(\.dynamicTypeSize) private var typeSize

    private var meta: String {
        var parts: [String] = []
        if showSpace, !row.instance.isEmpty { parts.append(row.instance) }
        if let by = row.by { parts.append(by) }
        if row.kind == "approval", row.endedMs == nil {
            parts.append("waiting \(ConsoleFormat.ago(row.startedMs ?? row.atMs))")
        } else if let d = TimelineFormat.duration(row.startedMs, row.endedMs ?? (pinned?.isRunning == true ? now : nil)) {
            parts.append(d)
        }
        if let usd = row.usd { parts.append(TimelineFormat.money(usd)) }
        return parts.joined(separator: " · ")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            header
            if expanded { detail }
            if expanded { TimelineThreadActions(row: row, onAction: onAction) }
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
        Button(action: onToggle) {
            let layout = typeSize.isAccessibilitySize
                ? AnyLayout(VStackLayout(alignment: .leading, spacing: 4))
                : AnyLayout(HStackLayout(spacing: 6))
            layout {
                Text(row.title)
                    .font(Theme.Fonts.body.weight(.semibold)).foregroundStyle(Theme.ink)
                    .lineLimit(expanded || typeSize.isAccessibilitySize ? nil : 1)
                    .truncationMode(.middle)
                    .frame(maxWidth: .infinity, alignment: .leading)
                StatusChip(pinned?.status ?? TimelineFormat.state(row.state), tone: pinned?.tone ?? row.statusTone)
                Image(systemName: expanded ? "chevron.up" : "chevron.down")
                    .font(.caption.weight(.semibold)).foregroundStyle(Theme.muted)
                    .accessibilityHidden(true)
            }
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .combine)
        .accessibilityHint(expanded ? "Closes the thread" : "Opens the thread")
    }

    // MARK: Opened

    private var detailFacts: [TimelineFact] {
        var out = [TimelineFact(label: "Kind", value: TimelineFormat.kind(row.kind))]
        if let subtitle = row.subtitle { out.append(TimelineFact(label: "About", value: subtitle)) }
        if !meta.isEmpty { out.append(TimelineFact(label: "Details", value: meta)) }
        out += row.facts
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
        if row.kind == "landing", row.children.contains(where: { $0.kind == "ci_job" }) {
            TimelineLandingJobs(landing: row)
        }
        let children = row.children.filter { row.kind != "landing" || $0.kind != "ci_job" }
        if !children.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Text("Thread · \(children.count)")
                    .font(Theme.Fonts.caption)
                    .foregroundStyle(Theme.muted)
                ForEach(children) { child in
                    TimelineChildRow(row: child, onAction: onAction)
                }
            }
            .padding(.top, 2)
        }
        let elsewhere = row.actions.filter { !TimelineThreadActions.allowed.contains($0.action) }
        if !elsewhere.isEmpty {
            Text("\(elsewhere.map(\.label).joined(separator: ", ")): in the web console.")
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.muted)
        }
    }

}

/// A row of a thread, inside its opened parent: its state, title and times, and its actions.
struct TimelineChildRow: View {
    let row: TimelineRow
    let onAction: (TimelineAction, TimelineRow) -> Void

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
            TimelineThreadActions(row: row, onAction: onAction)
        }
        .padding(.leading, 8)
    }
}

/// Only the existing one-click writes are offered in a thread; all still require passkey review.
struct TimelineThreadActions: View {
    static let allowed: Set<String> = ["run-stop", "land-cancel", "land-approve", "site-rollback"]

    let row: TimelineRow
    let onAction: (TimelineAction, TimelineRow) -> Void

    private var actions: [TimelineAction] {
        var actions = row.actions.filter { Self.allowed.contains($0.action) }
        // Both writes need Operator on home. The server sends cancel and checks the role
        // and current landing state again when the person chooses to approve.
        if row.kind == "landing", row.state == "awaiting_approval", row.endedMs == nil,
           !actions.contains(where: { $0.action == "land-approve" }),
           let cancel = actions.first(where: { $0.action == "land-cancel" }), !cancel.target.isNull {
            actions.insert(TimelineAction(action: "land-approve", target: cancel.target, label: "Approve landing"), at: 0)
        }
        return actions
    }

    var body: some View {
        if !actions.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                ForEach(actions, id: \.self) { action in
                    Button { onAction(action, row) } label: {
                        Text(action.label).frame(minHeight: 44)
                    }
                    .buttonStyle(RowButtonStyle(action.destructive ? .danger : action.action == "land-approve" ? .primary : .quiet))
                }
            }
        }
    }
}

/// Each CI job occupies its actual interval on the same scale as other jobs in the landing.
struct TimelineLandingJobs: View {
    let landing: TimelineRow

    var body: some View {
        TimelineView(.periodic(from: .now, by: 15)) { clock in
            let jobs = landing.children.filter { $0.kind == "ci_job" }
            let now = clock.date.timeIntervalSince1970 * 1000
            let first = jobs.compactMap(\.startedMs).min() ?? landing.atMs
            let last = jobs.compactMap { end($0, now: now) }.max() ?? first
            VStack(alignment: .leading, spacing: 8) {
                Text("CI jobs").font(Theme.Fonts.meta.weight(.semibold)).foregroundStyle(Theme.ink)
                    .accessibilityAddTraits(.isHeader)
                ForEach(jobs) { job in
                    jobRow(job, first: first, last: last, now: now)
                }
            }
        }
    }

    private func end(_ job: TimelineRow, now: Double) -> Double? {
        job.endedMs ?? (job.state == "running" && landing.endedMs == nil ? now : job.startedMs)
    }

    private func jobRow(_ job: TimelineRow, first: Double, last: Double, now: Double) -> some View {
        let retry = job.facts.first { $0.label == "Attempt" }.map { "Retry · attempt \($0.value)" }
        let started = job.startedMs.map { "Start \(TimelineFormat.time($0))" }
        let ended = job.endedMs.map { "End \(TimelineFormat.time($0))" }
        let labels = [started, ended, retry].compactMap { $0 }.joined(separator: " · ")
        return VStack(alignment: .leading, spacing: 4) {
            ViewThatFits(in: .horizontal) {
                HStack { Text(job.title); StatusChip(TimelineFormat.state(job.state), tone: job.statusTone) }
                VStack(alignment: .leading) { Text(job.title); StatusChip(TimelineFormat.state(job.state), tone: job.statusTone) }
            }
            .font(Theme.Fonts.meta).foregroundStyle(Theme.ink)
            if !labels.isEmpty {
                Text(labels).font(Theme.Fonts.monoCaption).foregroundStyle(Theme.muted)
            }
            if let start = job.startedMs, let stop = end(job, now: now) {
                GeometryReader { geo in
                    let span = max(last - first, 1)
                    let offset = geo.size.width * CGFloat(min(max((start - first) / span, 0), 1))
                    let width = geo.size.width * CGFloat(min(max((stop - start) / span, 0), 1))
                    Capsule().fill(job.statusTone.ink)
                        .frame(width: min(max(width, 3), geo.size.width))
                        .offset(x: min(offset, max(geo.size.width - 3, 0)))
                }
                .frame(height: 6)
                .background(Theme.sunk, in: Capsule())
                .accessibilityHidden(true)
            }
            if let detail = job.facts.first(where: { $0.label == "Detail" }) {
                Text(detail.value).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            }
        }
        .accessibilityElement(children: .combine)
    }
}
