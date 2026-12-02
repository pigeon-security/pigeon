import SwiftUI

/// The areas the timeline replaced (docs/plans/console-timeline.md, phase 8): the server no
/// longer sends them, and the app has no screen for them. A server from before that change still
/// lists them, so they are left out of the tab bar, More and the tab editor here too.
enum TimelineNavigation {
    static let retired: Set<String> = ["inbox", "jobs", "ingest", "ci", "cost"]

    /// The areas that can sit in the tab bar or More: the manifest's, less `retired`.
    static func navigable(_ areas: [Area]) -> [Area] {
        areas.filter { !retired.contains($0.id) }
    }

    /// The SF Symbol of the timeline's tab.
    static let symbol = "clock.arrow.circlepath"
}

/// A destination identified by a card id, never an approval action on its own.
struct CardRoute: Hashable {
    let id: String
    let approve: Bool
}

/// The signed-in shell's routes and the timeline's current scope.
@MainActor
@Observable
final class ShellState {
    enum Page { case timeline, activity }

    enum Sheet: String, Identifiable {
        case settings
        case switcher // The legacy switcher opens the same sheet.
        var id: String { rawValue }
    }

    private(set) var page: Page = .timeline
    var sheet: Sheet?
    var timelineSpace: String?
    var searchPresented = false
    private(set) var threadID: String?
    var cardPath: [CardRoute] = []
    private(set) var notificationSerial = 0

    // Kept for the old tab views until they are retired.
    static let moreTab = "more:tab"
    static let timelineTab = "home:timeline"
    var selection = ShellState.timelineTab
    var morePath = NavigationPath()
    var barHidden = false

    /// Shows the regular timeline, keeping the current space and filters.
    func showTimeline() {
        page = .timeline
        threadID = nil
        searchPresented = false
        cardPath = []
    }

    /// Selects Activity as a root screen.
    func showActivity() {
        showTimeline()
        page = .activity
    }

    /// Opens Timeline's search field even when starting from Activity.
    func searchTimeline() {
        showTimeline()
        searchPresented = true
    }

    /// Opens a timeline thread by its full row id (`<kind>:<source id>`).
    /// Unlike search, this is independent of the current space, range and group filters.
    func openThread(id: String) {
        guard !id.isEmpty else { return }
        sheet = nil
        showTimeline()
        threadID = id
    }

    /// Shows a card. `approve` asks the destination to present its review sheet, not to approve.
    func openCard(id: String, approve: Bool = false) {
        guard !id.isEmpty else { return }
        sheet = nil
        cardPath = [CardRoute(id: id, approve: approve)]
    }

    /// Keeps the existing notification route to Needs you on All spaces.
    func openNeedsYou(serial: Int) {
        guard serial != notificationSerial else { return }
        sheet = nil
        showTimeline()
        timelineSpace = nil
        notificationSerial = serial
    }
}

/// The signed-in screens and their floating navigation. The manifest is for Settings, not a
/// prerequisite for timeline reads.
struct AppShell: View {
    let session: Session
    @Environment(\.scenePhase) private var scenePhase
    @State private var store = ManifestStore()
    @State private var toasts = ToastCenter()
    @State private var shell = ShellState()

    private var api: ConsoleAPI { session.api }

    var body: some View {
        @Bindable var shell = shell
        NavigationStack(path: $shell.cardPath) {
            Group {
                switch shell.page {
                case .timeline:
                    if let id = shell.threadID {
                        TimelineThreadView(id: id)
                    } else {
                        TimelineScreen().id(shell.notificationSerial)
                    }
                case .activity: ActivityScreen()
                }
            }
            .navigationDestination(for: CardRoute.self) { route in
                CardDestination(id: route.id, approve: route.approve)
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if shell.cardPath.isEmpty && !shell.searchPresented {
                FloatingBar()
            }
        }
        .toasts(toasts)
        .sheet(item: $shell.sheet) { _ in SettingsSheet() }
        .environment(session)
        .environment(api)
        .environment(store)
        .environment(toasts)
        .environment(shell)
        .task { await store.load(api) }
        .task { await Push.shared.start(session.client) }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active { Task { await store.refresh(api) } }
        }
        .onChange(of: NotificationRoute.shared.serial, initial: true) { _, serial in
            shell.openNeedsYou(serial: serial)
        }
    }
}

/// Two root screens, a search action and a Settings sheet; no area tabs.
private struct FloatingBar: View {
    @Environment(ShellState.self) private var shell
    @ScaledMetric(relativeTo: .caption2) private var height: CGFloat = 52

    var body: some View {
        HStack(spacing: 2) {
            item("Timeline", symbol: TimelineNavigation.symbol, selected: shell.page == .timeline) {
                shell.showTimeline()
            }
            item("Activity", symbol: "chart.bar.xaxis", selected: shell.page == .activity) {
                shell.showActivity()
            }
            item("Search", symbol: "magnifyingglass") { shell.searchTimeline() }
            item("Settings", symbol: "gearshape") { shell.sheet = .settings }
        }
        .padding(4)
        .frame(maxWidth: 440)
        .glass(in: Capsule())
        .padding(.horizontal, 16)
        .padding(.vertical, 4)
    }

    private func item(
        _ title: String, symbol: String, selected: Bool = false, action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            VStack(spacing: 3) {
                Image(systemName: symbol).font(.body.weight(.medium)).accessibilityHidden(true)
                Text(title).font(Theme.Fonts.caption).lineLimit(1).minimumScaleFactor(0.65)
            }
            .foregroundStyle(selected ? Theme.accent : Theme.ink)
            .frame(maxWidth: .infinity, minHeight: height)
            .background(selected ? Theme.accentSoft : .clear, in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

// MARK: - Marks

/// An instance's letter on an accent-soft circle.
struct InstanceInitial: View {
    let text: String
    var size: CGFloat = 32

    var body: some View {
        Text(text)
            .font(.system(size: size * 0.46, weight: .semibold))
            .foregroundStyle(Theme.accent)
            .frame(width: size, height: size)
            .background(Theme.accentSoft, in: Circle())
    }
}

/// The mark for All spaces: an asterisk on an accent-soft circle.
struct AllSpacesMark: View {
    var size: CGFloat = 32

    var body: some View {
        Image(systemName: "asterisk")
            .font(.system(size: size * 0.4, weight: .semibold))
            .foregroundStyle(Theme.accent)
            .frame(width: size, height: size)
            .background(Theme.accentSoft, in: Circle())
    }
}
