import SwiftUI

/// Pieces of the timeline and check spines. Adjacent rows join their rail segments.
enum Spine {
    /// The vertical rule behind a column of markers.
    struct Rail: View {
        var body: some View {
            Rectangle().fill(Theme.lineStrong).frame(width: 2).accessibilityHidden(true)
        }
    }

    /// The 14 pt hollow marker at the start of a day.
    struct DayMarker: View {
        var body: some View {
            Circle().fill(Theme.bg)
                .overlay(Circle().strokeBorder(Theme.ink2, lineWidth: 2))
                .frame(width: 14, height: 14)
                .accessibilityHidden(true)
        }
    }

    /// The 8 pt outcome marker used in rows and checks.
    struct Dot: View {
        let tone: Tone

        var body: some View {
            Circle().fill(tone.ink).frame(width: 8, height: 8).accessibilityHidden(true)
        }
    }

    /// A day heading with its marker and optional summary.
    struct Day: View {
        let title: String
        var summary: String? = nil

        var body: some View {
            HStack(alignment: .top, spacing: 8) {
                DayMarker().padding(.top, 4)
                VStack(alignment: .leading, spacing: 2) {
                    Text(title).font(Theme.Fonts.heading).foregroundStyle(Theme.ink)
                        .accessibilityAddTraits(.isHeader)
                    if let summary, !summary.isEmpty {
                        Text(summary).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    }
                }
                .padding(.bottom, 4)
            }
            .background(alignment: .leading) { Rail().frame(width: 14) }
        }
    }

    /// A tone marker and SF Mono time column next to a flat card supplied by the caller.
    struct Row<Content: View>: View {
        let time: String
        let tone: Tone
        let content: Content
        @ScaledMetric(relativeTo: .footnote) private var timeWidth: CGFloat = 42

        init(time: String, tone: Tone, @ViewBuilder content: () -> Content) {
            self.time = time
            self.tone = tone
            self.content = content()
        }

        var body: some View {
            HStack(alignment: .top, spacing: 8) {
                Dot(tone: tone).frame(width: 14).padding(.top, 12)
                Text(time).font(Theme.Fonts.id).foregroundStyle(Theme.muted)
                    .frame(width: timeWidth, alignment: .leading)
                    .padding(.top, 9)
                content.frame(maxWidth: .infinity, alignment: .leading)
                    .padding(8)
                    .background(Theme.surface, in: RoundedRectangle(cornerRadius: 8))
                    .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Theme.line))
                    .padding(.vertical, 2)
            }
            .background(alignment: .leading) { Rail().frame(width: 14) }
        }
    }
}

/// A short state label such as Ready, Check failed or Landed.
struct StatusChip: View {
    let title: String
    let tone: Tone

    init(_ title: String, tone: Tone) {
        self.title = title
        self.tone = tone
    }

    var body: some View {
        Text(title)
            .font(Theme.Fonts.caption)
            .foregroundStyle(tone.ink)
            .padding(.horizontal, 6)
            .padding(.vertical, 3)
            .background(tone.soft, in: RoundedRectangle(cornerRadius: 6))
    }
}

/// A flat summary tile such as Needs you or Running now. Compose with Button for navigation.
struct HeroTile: View {
    let title: String
    let value: String
    var subtitle: String? = nil
    var tone: Tone = .accent

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(Theme.Fonts.meta.weight(.semibold)).foregroundStyle(Theme.ink)
            Text(value).font(Theme.Fonts.figure).foregroundStyle(tone.ink)
            if let subtitle {
                Text(subtitle).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(Theme.line))
        .accessibilityElement(children: .combine)
    }
}

/// A group filter. `isOnly` switches the auxiliary action to All; `incomplete` hides the count.
/// The caller persists selection and supplies both actions.
struct GroupPill: View {
    let group: TimelineGroup
    var count: Int? = nil
    let isOn: Bool
    let isOnly: Bool
    var incomplete: Bool = false
    let onToggle: () -> Void
    let onOnly: () -> Void

    var body: some View {
        HStack(spacing: 0) {
            Button(action: onToggle) {
                HStack(spacing: 6) {
                    GroupMarker(group: group, incomplete: incomplete)
                        .opacity(isOn ? 1 : 0.45)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(group.title).font(Theme.Fonts.meta.weight(.semibold))
                            .foregroundStyle(isOn ? Theme.ink : Theme.muted)
                        if incomplete {
                            Text("didn't answer").font(Theme.Fonts.caption).foregroundStyle(Theme.muted)
                        } else if let count {
                            Text(String(count)).font(Theme.Fonts.monoCaption).foregroundStyle(Theme.muted)
                        }
                    }
                    Spacer(minLength: 0)
                }
                .padding(.leading, 10)
                .frame(maxWidth: .infinity, minHeight: 44)
                .contentShape(Rectangle())
            }
            .buttonStyle(.borderless)
            .accessibilityLabel(group.title)
            .accessibilityValue(accessibilityState)
            .accessibilityAddTraits(isOn ? .isSelected : [])
            Button(isOnly ? "All" : "Only", action: onOnly)
                .font(Theme.Fonts.caption)
                .foregroundStyle(Theme.accent)
                .padding(.horizontal, 8)
                .frame(minHeight: 44)
                .contentShape(Rectangle())
                .buttonStyle(.borderless)
                .accessibilityLabel(isOnly ? "Show all groups" : "Show only \(group.title)")
        }
        .background(isOn ? Theme.surface : Theme.sunk, in: Capsule())
        .overlay(Capsule().strokeBorder(isOn ? Theme.lineStrong : Theme.line))
    }

    private var accessibilityState: String {
        let state = isOn ? "Shown" : "Hidden"
        if incomplete { return "\(state), didn't answer" }
        if let count { return "\(state), \(count)" }
        return state
    }
}

/// A filled group key or a hollow key when the source did not answer.
private struct GroupMarker: View {
    let group: TimelineGroup
    let incomplete: Bool

    var body: some View {
        Group {
            if incomplete {
                Circle().strokeBorder(group.color, lineWidth: 1.5)
            } else {
                Circle().fill(group.color)
            }
        }
        .frame(width: 8, height: 8)
        .accessibilityHidden(true)
    }
}
