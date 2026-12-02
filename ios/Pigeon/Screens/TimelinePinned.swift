import SwiftUI

/// The small part of an embedded card needed by Home before the full card screen is opened.
/// Older timeline fixtures label even card rows `approval` and put their state inside `card`.
struct TimelinePinnedCard: Decodable {
    let state: String?
    let mayApprove: Bool?
    let expiresMs: Double?

    private enum CodingKeys: String, CodingKey {
        case state
        case mayApprove = "may_approve"
        case expiresMs = "expires_ms"
    }
}

/// A pinned item, classified without depending on the card screen's model.
struct TimelinePinnedItem: Identifiable {
    let row: TimelineRow
    let cardID: String?
    let state: String
    let tone: Tone
    let canApprove: Bool
    let isRunning: Bool

    var id: String { row.id }
    var status: String {
        if state == "failed", cardID != nil { return "Check failed" }
        if state == "pending" { return "Pending approval" }
        if state == "awaiting_approval" { return "Needs approval" }
        return TimelineFormat.state(state)
    }

    init?(row: TimelineRow, card: TimelinePinnedCard?, now: Double) {
        self.row = row
        guard row.endedMs == nil else { return nil }
        let sourceID = row.links["card"] ?? row.approvalID ?? row.id.split(separator: ":", maxSplits: 1).last.map(String.init)
        let isCard = row.kind == "card" || row.links["card"] != nil
            || (row.kind == "approval" && (card != nil || sourceID?.hasPrefix("crd_") == true))
        cardID = isCard ? sourceID : nil
        let state = isCard ? (card?.state ?? row.state) : row.state
        self.state = state
        canApprove = isCard && state == "ready" && card?.mayApprove != false
        let expires = card?.expiresMs ?? row.facts.first(where: { $0.label == "Expires" }).flatMap { Double($0.value) }
        if let expires, expires <= now { return nil }

        if isCard {
            guard ["pending", "draft", "ready", "failed", "waiting", "applying"].contains(state) else { return nil }
            isRunning = state == "applying"
            tone = state == "failed" ? .bad : .accent
        } else if row.kind == "approval" || (row.kind == "landing" && state == "awaiting_approval") {
            guard state == "pending" || state == "awaiting_approval" else { return nil }
            isRunning = false
            tone = .accent
        } else {
            guard row.tone == "run" || row.kind == "agent_run" else { return nil }
            isRunning = true
            tone = row.statusTone
        }
    }
}

/// The decorative mark and dotted ground at the top of Home.
struct TimelineMark: View {
    var body: some View {
        Image("PigeonMark")
            .resizable()
            .scaledToFill()
            .frame(width: 56, height: 56)
            .background(Theme.markGround)
            .clipShape(RoundedRectangle(cornerRadius: 8))
            .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Theme.markEdge))
            .padding(.vertical, 18)
            .frame(maxWidth: .infinity)
            .background {
                Canvas { context, size in
                    let step: CGFloat = 12
                    for x in stride(from: step / 2, to: size.width, by: step) {
                        for y in stride(from: step / 2, to: size.height, by: step) {
                            let radius = hypot(x - size.width / 2, y - size.height / 2)
                            let opacity = min(max((radius - 28) / 38, 0), 1) * (1 - y / size.height)
                            context.fill(Path(ellipseIn: CGRect(x: x, y: y, width: 2, height: 2)),
                                         with: .color(Theme.lineStrong.opacity(opacity)))
                        }
                    }
                }
            }
            .accessibilityHidden(true)
    }
}

/// One line per pinned item. Elapsed time ticks locally; cost is the last server reading.
struct TimelineHeroTile: View {
    let title: String
    let items: [TimelinePinnedItem]
    let incomplete: Bool
    let now: Double

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(Theme.Fonts.heading).foregroundStyle(Theme.ink)
                .accessibilityAddTraits(.isHeader)
            Text(incomplete && items.isEmpty ? "—" : "\(items.count)")
                .font(Theme.Fonts.figure).foregroundStyle(Theme.accent)
                .accessibilityLabel(incomplete ? "\(items.count) reported, incomplete" : "\(items.count) items")
            ForEach(items) { item in
                let row = item.row
                let value = item.isRunning
                    ? [TimelineFormat.duration(row.startedMs, row.endedMs ?? now), row.usd.map(TimelineFormat.money)]
                        .compactMap { $0 }.joined(separator: " · ")
                    : item.status
                HStack(spacing: 4) {
                    Text(row.title).font(Theme.Fonts.meta).foregroundStyle(Theme.ink)
                        .lineLimit(1).truncationMode(.middle)
                    Spacer(minLength: 0)
                    if !value.isEmpty {
                        Text(value).font(item.isRunning ? Theme.Fonts.monoCaption : Theme.Fonts.caption)
                            .foregroundStyle(Theme.muted).lineLimit(1)
                            .layoutPriority(1)
                    }
                }
                .accessibilityElement(children: .combine)
            }
            if incomplete {
                Text("Some sources didn't answer").font(Theme.Fonts.caption).foregroundStyle(Theme.muted)
            }
            Spacer(minLength: 0)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Theme.line))
    }
}

/// The pinned card's review link is distinct from the ready-only approval entry point.
struct TimelinePinnedCardRow: View {
    let item: TimelinePinnedItem
    let showSpace: Bool
    let open: (_ approve: Bool) -> Void
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        let layout = typeSize.isAccessibilitySize
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 2))
            : AnyLayout(HStackLayout(spacing: 8))
        layout {
            Button { open(false) } label: {
                VStack(alignment: .leading, spacing: 3) {
                    Text(item.row.title).font(Theme.Fonts.body.weight(.semibold)).foregroundStyle(Theme.ink)
                    if showSpace, !item.row.instance.isEmpty {
                        Text(item.row.instance).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .frame(minHeight: 44)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityElement(children: .combine)
            .accessibilityHint("Opens the card")
            StatusChip(item.status, tone: item.tone)
            if item.canApprove {
                Button { open(true) } label: {
                    Text("Approve").font(Theme.Fonts.meta.weight(.semibold))
                        .foregroundStyle(Theme.accentInk)
                        .padding(.horizontal, 10)
                        .frame(minHeight: 44)
                        .background(Theme.accent, in: RoundedRectangle(cornerRadius: 6))
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Approve \(item.row.title)")
                .accessibilityHint("Opens approval review")
            }
        }
        .padding(8)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Theme.line))
    }
}
