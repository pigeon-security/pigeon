import SwiftUI
import UIKit
import UserNotifications

/// What the settings sheet's pages share: the space's capability rows (`capabilities_options`)
/// and which card is being proposed.
@MainActor
@Observable
final class SettingsModel {
    let options = OpResource<OptionsList>("capabilities_options")
    /// The area or account with a proposal in flight.
    var planning: String?

    /// The capability row named `name`, once the rows are read.
    func row(_ name: String, instance: String) -> OptionsRow? {
        guard let list = options.value, list.instance == instance else { return nil }
        return list.capabilities.first { $0.name == name }
    }
}

/// The timeline's space switcher and settings for the selected space.
struct SettingsSheet: View {
    @Environment(ConsoleAPI.self) private var api
    @Environment(ManifestStore.self) private var store
    @Environment(ToastCenter.self) private var toasts
    @Environment(ShellState.self) private var shell
    @Environment(Session.self) private var session
    @Environment(\.dismiss) private var dismiss
    @State private var model = SettingsModel()
    @State private var waiting: SettingsWaiting?
    @State private var proposal: Task<Void, Never>?
    @State private var path = NavigationPath()
    @State private var selectingSpace: String?
    @State private var name: String?
    @State private var passkeys: Int?
    @State private var notifications: UNAuthorizationStatus?
    @State private var confirmSignOut = false
    @AppStorage("theme") private var theme = AppearanceChoice.system.rawValue
    @AppStorage("profileInitials") private var initials = ""

    private struct AreaRoute: Hashable { let id: String }

    var body: some View {
        NavigationStack(path: $path) {
            root
                .navigationTitle("Settings")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Done") { dismiss() }
                    }
                }
                .navigationDestination(for: AreaRoute.self) { route in
                    if let manifest = store.manifest, let area = manifest.area(route.id) {
                        AreaRoot(area: area, instance: manifest.instance)
                            .id(manifest.instance.id)
                            .navigationBarTitleDisplayMode(.inline)
                    } else {
                        ContentUnavailableView("Not on this space", systemImage: "square.dashed")
                    }
                }
        }
        .environment(\.openArea) { id in
            if id == "inbox" {
                shell.showTimeline()
                dismiss()
            } else {
                path = NavigationPath([AreaRoute(id: id)])
            }
        }
        .toasts(toasts)
        .onDisappear { proposal?.cancel() }
        .confirmationDialog("Sign out of pigeon?", isPresented: $confirmSignOut, titleVisibility: .visible) {
            Button("Sign out", role: .destructive) { Task { await session.userSignOut() } }
            Button("Cancel", role: .cancel) {}
        }
        .task(id: store.manifest?.instance.id) { await loadOptions() }
        .task { await loadAccount() }
        .task(id: store.instances) { await loadWaiting() }
        .task(id: store.instances) { await store.loadOthers(api) } // Access may need the home manifest.
        .onChange(of: store.selected?.id) { _, id in
            if shell.timelineSpace != nil { shell.timelineSpace = id }
        }
    }

    private func loadOptions() async {
        guard let id = store.manifest?.instance.id else { return }
        await model.options.load(api, args: ["instance": .string(id)])
    }

    private func reloadAfterWrite() async {
        await store.refresh(api)
        await loadOptions()
    }

    private var root: some View {
        List {
            spaces
            if let manifest = store.manifest {
                spaceSettings(manifest)
            } else if case .failed(let message) = store.phase {
                Section {
                    SectionRetryError(message: message) { await store.load(api) }
                }
            } else {
                Section { ProgressView("Loading space settings…") }
            }
            account
        }
        .listStyle(.insetGrouped)
        .refreshable {
            await store.load(api)
            await loadWaiting()
        }
    }

    @ViewBuilder
    private func spaceSettings(_ manifest: ConsoleManifest) -> some View {
        let areas = SettingsAreas.visible(manifest)
        Section {
            HStack(spacing: 12) {
                InstanceInitial(text: String(manifest.instance.title.prefix(1)).uppercased(), size: 40)
                VStack(alignment: .leading, spacing: 2) {
                    Text(manifest.instance.title).font(.headline).foregroundStyle(Theme.ink)
                    Text(manifest.instance.home ? "Home space" : (manifest.instance.host ?? manifest.instance.id))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.muted)
                }
            }
            .padding(.vertical, 2)
        }
        SettingsCloudflareAccount(instance: manifest.instance, busy: model.planning != nil) {
            relink(manifest.instance)
        }
        .id(manifest.instance.id)
        Section {
            NavigationLink {
                SettingsAccessPage(manifest: manifest)
            } label: {
                Label("Access", systemImage: "key")
            }
        } footer: {
            Text("People, passkeys and apps.")
        }
        Section("Capabilities") {
            NavigationLink {
                SettingsOverviewPage(
                    manifest: manifest, model: model,
                    onSwitch: { area, on in switchArea(area, on: on) },
                    onWrite: { Task { await reloadAfterWrite() } })
            } label: {
                Label("Overview", systemImage: "square.grid.2x2")
            }
            ForEach(areas) { area in
                areaLink(area, manifest: manifest)
            }
        }
        let views = manifest.areas.filter { SettingsAreas.retainedViews.contains($0.id) }
        if !views.isEmpty {
            Section("Views") {
                ForEach(views) { area in
                    NavigationLink(value: AreaRoute(id: area.id)) {
                        Label(area.title, systemImage: AreaSymbol.name(for: area.id))
                    }
                }
            }
        }
    }

    private var spaces: some View {
        Section("Spaces") {
            Button { shell.timelineSpace = nil } label: {
                HStack(spacing: 10) {
                    AllSpacesMark(size: 30)
                    let count = store.instances.count
                    spaceLabel("All spaces", detail: "\(count) \(count == 1 ? "space" : "spaces"), one timeline",
                               current: shell.timelineSpace == nil)
                    waitingBadge(waiting?.total(for: store.instances))
                }
            }
            .buttonStyle(.plain)
            .disabled(selectingSpace != nil)
            ForEach(store.instances) { instance in
                Button {
                    Task { await selectSpace(instance.id) }
                } label: {
                    HStack(spacing: 10) {
                        InstanceInitial(text: instance.initial, size: 30)
                        spaceLabel(instance.title, detail: recordLine(instance), current: shell.timelineSpace == instance.id)
                        if selectingSpace == instance.id {
                            ProgressView()
                        } else {
                            waitingBadge(waiting?.count(for: instance.id))
                        }
                    }
                }
                .buttonStyle(.plain)
                .disabled(selectingSpace != nil)
            }
        }
        .disabled(model.planning != nil)
    }

    private func recordLine(_ instance: InstanceSummary) -> String {
        [instance.host ?? instance.id, instance.isHome ? "Home" : "Linked"].joined(separator: " · ")
    }

    @ViewBuilder private func waitingBadge(_ count: Int?) -> some View {
        if let count, count > 0 { StatusPill("\(count) waiting", tone: .accent) }
    }

    private func loadWaiting() async {
        guard !store.instances.isEmpty else { return }
        do {
            let result = try await SettingsWaiting.load(api)
            try Task.checkCancellation()
            waiting = result
        } catch {
            if !Task.isCancelled { waiting = nil }
        }
    }

    private func spaceLabel(_ title: String, detail: String?, current: Bool) -> some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(Theme.Fonts.body).foregroundStyle(Theme.ink)
                if let detail {
                    Text(detail).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                }
            }
            Spacer(minLength: 4)
            if current {
                Image(systemName: "checkmark").foregroundStyle(Theme.accent).accessibilityLabel("Current")
            }
        }
        .frame(minHeight: 44)
        .contentShape(Rectangle())
    }

    private func selectSpace(_ id: String) async {
        guard selectingSpace == nil else { return }
        selectingSpace = id
        defer { selectingSpace = nil }
        if store.manifest?.instance.id != id {
            guard await store.select(id, api) != nil else {
                toasts.show("Couldn't open that space. Try again.", tone: .bad)
                return
            }
        }
        shell.timelineSpace = id
    }

    @ViewBuilder
    private var account: some View {
        Section("Account") {
            HStack(spacing: 10) {
                InstanceInitial(text: initials.isEmpty ? "?" : initials, size: 36)
                Text(name ?? "Signed in").font(Theme.Fonts.body)
            }
            if let passkeys { KeyValueRow("Passkeys", String(passkeys), mono: true) }
            Button {
                if let url = URL(string: UIApplication.openNotificationSettingsURLString) {
                    UIApplication.shared.open(url)
                }
            } label: {
                ListRow(title: "Notifications", subtitle: "Approvals and landings") {
                    notificationPill
                }
            }
            Picker("Theme", selection: $theme) {
                ForEach(AppearanceChoice.allCases) { Text($0.title).tag($0.rawValue) }
            }
            let info = Bundle.main.infoDictionary
            let version = info?["CFBundleShortVersionString"] as? String ?? "?"
            let build = info?["CFBundleVersion"] as? String ?? "?"
            KeyValueRow("App version", "\(version) (\(build))", mono: true)
        }
        Section {
            Button("Sign out", role: .destructive) { confirmSignOut = true }
        }
    }

    @ViewBuilder
    private var notificationPill: some View {
        switch notifications {
        case .authorized, .provisional, .ephemeral: StatusPill("On", tone: .ok)
        case .denied: StatusPill("Off", tone: .warn)
        case .notDetermined: StatusPill("Not asked", tone: .neutral)
        default: EmptyView()
        }
    }

    private func loadAccount() async {
        notifications = await UNUserNotificationCenter.current().notificationSettings().authorizationStatus
        if let who = try? await api.op("users_whoami") {
            let person = who["acting_for"]["name"].string ?? who["user"]["name"].string
            name = person
            if let person { initials = who["initials"].string ?? initialsOf(person) }
        }
        if let people = try? await api.op("app_people"), let me = people["me"].string {
            let mine = people["people"].items.first { $0["id"].string == me }
            passkeys = mine?["passkeys"].array?.count
        }
    }

    private func areaLink(_ area: CapabilityArea, manifest: ConsoleManifest) -> some View {
        NavigationLink {
            SettingsAreaPage(
                areaID: area.id, instance: manifest.instance, model: model,
                onSwitch: { area, on in switchArea(area, on: on) },
                onWrite: { Task { await reloadAfterWrite() } })
        } label: {
            Label {
                HStack {
                    Text(area.title)
                    Spacer(minLength: 8)
                    if !area.isOn {
                        StatusPill(area.pill.0, tone: area.pill.1)
                    }
                }
            } icon: {
                Image(systemName: area.symbol)
            }
        }
    }

    private func switchArea(_ area: CapabilityArea, on: Bool) {
        guard let instance = store.manifest?.instance else { return }
        let verb = on ? "Enable" : "Disable"
        propose(key: area.id) {
            let plan = try await api.op("app_area_plan", args: [
                "instance": .string(instance.id), "area": .string(area.id), "on": .bool(on),
            ])
            let write = try SettingsAreaChange.write(plan: plan, instance: instance.id)
            return try await api.proposeOrOpenCard(
                space: instance.id, writes: [write], title: "\(verb) \(area.title) on \(instance.title)",
                kind: "record", why: on
                    ? "Turns on parts of this area in one record change."
                    : "Turns off this area's parts in one record change. Nothing in the account is deleted.",
                from: "Settings › \(area.title)")
        }
    }

    private func relink(_ instance: ConsoleManifest.Instance) {
        propose(key: "account") {
            try await api.proposeOrOpenCard(
                space: instance.id, writes: [CardWrite(action: "linked-relink", target: .string(instance.id))],
                title: "Relink Cloudflare for \(instance.title)", kind: "link",
                why: "Cloudflare's new grant is checked before it replaces the current link.",
                from: "Settings › Cloudflare account")
        }
    }

    /// Leaves Settings with the proposed or matching card open for review, never applied.
    private func propose(key: String, _ make: @escaping @MainActor () async throws -> CardView) {
        guard model.planning == nil, selectingSpace == nil else { return }
        model.planning = key
        proposal = Task { @MainActor in
            defer { model.planning = nil; proposal = nil }
            do {
                let card = try await make()
                try Task.checkCancellation()
                shell.openCard(id: card.id) // Also clears shell.sheet.
            } catch is CancellationError {
            } catch ConsoleError.signedOut {
            } catch {
                if !Task.isCancelled {
                    toasts.show("Couldn't open a card: \(error.localizedDescription)", tone: .bad)
                }
            }
        }
    }
}

/// The capability areas a space shows, and the console areas that go with each.
enum SettingsAreas {
    static let retainedViews: Set<String> = ["site", "storage", "source", "metrics", "sessions", "platform"]

    /// The space's areas: Platform on the home space only.
    static func visible(_ manifest: ConsoleManifest) -> [CapabilityArea] {
        manifest.capabilityAreas.filter { !$0.homeOnly || manifest.instance.home }
    }

    /// The console areas whose screens an area page links to, when the space has them.
    static func views(for areaID: String) -> [String] {
        switch areaID {
        case "site": return ["site"]
        case "data": return ["storage", "email"]
        case "code": return ["source"]
        case "platform": return ["platform", "instances"]
        default: return []
        }
    }
}

// MARK: - Access

/// Access: the Access area's screens (people, passkeys, apps; secrets and tokens), which are
/// platform-wide and listed on the home space's manifest.
struct SettingsAccessPage: View {
    let manifest: ConsoleManifest
    @Environment(ManifestStore.self) private var store

    /// The manifest whose Access area is shown: this space's, else the home space's.
    private var source: ConsoleManifest? {
        if manifest.area("access") != nil { return manifest }
        return store.manifests.values.first { $0.instance.home && $0.area("access") != nil }
    }

    var body: some View {
        if let owner = source, let area = owner.area("access") {
            AreaRoot(area: area, instance: owner.instance)
                .navigationBarTitleDisplayMode(.inline)
        } else {
            ContentUnavailableView(
                "Access is on the home space", systemImage: "key",
                description: Text("Open the home space's settings for people, passkeys and apps."))
                .navigationTitle("Access")
        }
    }
}

// MARK: - Overview

/// Overview: every capability area of the space with its parts and one Enable or Disable each.
/// Platform, on the home space only, has no switch.
struct SettingsOverviewPage: View {
    let manifest: ConsoleManifest
    let model: SettingsModel
    let onSwitch: (CapabilityArea, Bool) -> Void
    let onWrite: () -> Void
    @Environment(ManifestStore.self) private var store

    /// The manifest as it is now (it changes after a write).
    private var current: ConsoleManifest {
        store.manifests[manifest.instance.id] ?? manifest
    }

    var body: some View {
        content(current)
    }

    private func content(_ manifest: ConsoleManifest) -> some View {
        let areas = SettingsAreas.visible(manifest)
        return List {
            if let record = manifest.area("overview") {
                Section {
                    NavigationLink {
                        AreaRoot(area: record, instance: manifest.instance)
                            .navigationBarTitleDisplayMode(.inline)
                    } label: {
                        ListRow(title: "Record", subtitle: "Title, zones, repository, Worker")
                    }
                    if let metrics = manifest.area("metrics") {
                        NavigationLink {
                            AreaRoot(area: metrics, instance: manifest.instance)
                                .navigationBarTitleDisplayMode(.inline)
                        } label: {
                            ListRow(title: metrics.title, subtitle: "The Worker's requests and errors")
                        }
                    }
                }
            }
            if areas.isEmpty {
                Section {
                    MutedNoteRow("The platform doesn't list this space's capability areas yet.")
                    if let caps = manifest.area("capabilities") {
                        NavigationLink {
                            AreaRoot(area: caps, instance: manifest.instance)
                                .navigationBarTitleDisplayMode(.inline)
                        } label: {
                            ListRow(title: caps.title, subtitle: "Every capability, one by one")
                        }
                    }
                }
            }
            ForEach(areas) { area in
                Section {
                    NavigationLink {
                        SettingsAreaPage(
                            areaID: area.id, instance: manifest.instance, model: model,
                            onSwitch: onSwitch, onWrite: onWrite)
                    } label: {
                        summary(area)
                    }
                    switchRow(area)
                }
            }
        }
        .listStyle(.insetGrouped)
        .navigationTitle("Overview")
        .navigationBarTitleDisplayMode(.inline)
    }

    private func summary(_ area: CapabilityArea) -> some View {
        let on = area.parts.filter(\.on).map(\.title)
        let off = area.parts.filter { !$0.on }.map(\.title)
        return VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 8) {
                Image(systemName: area.symbol).foregroundStyle(Theme.accent)
                Text(area.title).font(Theme.Fonts.body.weight(.semibold)).foregroundStyle(Theme.ink)
                Spacer(minLength: 8)
                StatusPill(area.pill.0, tone: area.pill.1)
            }
            if !on.isEmpty {
                Text("On: \(on.joined(separator: ", "))")
                    .font(Theme.Fonts.meta).foregroundStyle(Theme.ink2)
            }
            if !off.isEmpty {
                Text("Off: \(off.joined(separator: ", "))")
                    .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            }
        }
        .padding(.vertical, 2)
    }

    @ViewBuilder
    private func switchRow(_ area: CapabilityArea) -> some View {
        if !area.switchable {
            ListRow(title: "Home space", subtitle: "Always on for the home space, with no switch.")
        } else {
            HStack(spacing: 8) {
                if !area.isOn {
                    Button("Enable…") { onSwitch(area, true) }
                        .buttonStyle(RowButtonStyle(.primary))
                }
                if !area.isOff {
                    Button("Disable…") { onSwitch(area, false) }
                        .buttonStyle(RowButtonStyle(.danger))
                }
                Spacer(minLength: 8)
                if model.planning == area.id { ProgressView() }
            }
            .disabled(model.planning != nil)
        }
    }
}

// MARK: - Area page

/// An area's page: each part that is on opens its Manage screen (`OptionsDetailScreen`); a part
/// that is off shows only its name, Off and Enable (T12). An area that is entirely off shows one
/// Enable for the whole area first. Below, the console areas that go with it.
struct SettingsAreaPage: View {
    let areaID: String
    let instance: ConsoleManifest.Instance
    let model: SettingsModel
    let onSwitch: (CapabilityArea, Bool) -> Void
    let onWrite: () -> Void
    @Environment(ConsoleAPI.self) private var api
    @Environment(ManifestStore.self) private var store

    private var manifest: ConsoleManifest? { store.manifests[instance.id] }
    private var area: CapabilityArea? { manifest?.capabilityArea(areaID) }

    var body: some View {
        List {
            if let area {
                if area.isOff {
                    Section { offNotice(area) }
                }
                ForEach(Array(area.sections.enumerated()), id: \.offset) { _, group in
                    Section {
                        ForEach(group.parts) { part in partRow(part) }
                    } header: {
                        if let title = group.title { Text(title) }
                    }
                }
                views
                if area.switchable && !area.isOff {
                    Section {
                        Button(role: .destructive) {
                            onSwitch(area, false)
                        } label: {
                            HStack {
                                Text("Disable \(area.title)…")
                                Spacer()
                                if model.planning == area.id { ProgressView() }
                            }
                        }
                        .disabled(model.planning != nil)
                    } footer: {
                        Text("Turns off every part above in one change to the space's record, approved with your passkey.")
                    }
                }
            } else {
                Section {
                    EmptyState(
                        title: "Not on \(instance.title)", systemImage: "square.dashed",
                        message: "This space has no area called \(areaID).")
                }
            }
        }
        .listStyle(.insetGrouped)
        .navigationTitle(area?.title ?? "Area")
        .navigationBarTitleDisplayMode(.inline)
        .refreshable {
            await store.refresh(api)
            await model.options.load(api, args: ["instance": .string(instance.id)])
        }
    }

    private func offNotice(_ area: CapabilityArea) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text("\(area.title) is off on \(instance.title).")
                .font(Theme.Fonts.body.weight(.semibold))
                .foregroundStyle(Theme.ink)
            Text("Enabling turns on \(area.parts.map(\.title).joined(separator: ", ")) in one change, approved with your passkey.")
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.muted)
            if area.switchable {
                HStack(spacing: 8) {
                    Button("Enable \(area.title)…") { onSwitch(area, true) }
                        .buttonStyle(RowButtonStyle(.primary))
                    if model.planning == area.id { ProgressView() }
                }
                .disabled(model.planning != nil)
            }
        }
        .padding(.vertical, 4)
    }

    @ViewBuilder
    private func partRow(_ part: CapabilityArea.Part) -> some View {
        let row = model.row(part.name, instance: instance.id)
        if part.on {
            if let row {
                NavigationLink {
                    OptionsDetailScreen(instance: instance.id, row: row, onWrite: onWrite)
                } label: {
                    OptionsRowView(row: row)
                }
            } else {
                ListRow(title: part.title) { StatusPill("On", tone: .ok) }
            }
        } else if let row, part.canEnable || row.canEnable {
            NavigationLink {
                OptionsDetailScreen(instance: instance.id, row: row, enabling: true, onWrite: onWrite)
            } label: {
                ListRow(title: part.title) {
                    HStack(spacing: 8) {
                        StatusPill("Off", tone: .neutral)
                        Text("Enable…")
                            .font(Theme.Fonts.meta.weight(.semibold))
                            .foregroundStyle(Theme.accent)
                    }
                }
            }
        } else {
            ListRow(title: part.title, subtitle: row?.needs.first?.why) {
                StatusPill("Off", tone: .neutral)
            }
        }
    }

    @ViewBuilder
    private var views: some View {
        let related = SettingsAreas.views(for: areaID).compactMap { manifest?.area($0) }
        if !related.isEmpty {
            Section("Views") {
                ForEach(related) { a in
                    NavigationLink {
                        AreaRoot(area: a, instance: instance)
                            .navigationBarTitleDisplayMode(.inline)
                    } label: {
                        Label {
                            Text(a.title).font(Theme.Fonts.body).foregroundStyle(Theme.ink)
                        } icon: {
                            Image(systemName: AreaSymbol.name(for: a.id)).foregroundStyle(Theme.accent)
                        }
                    }
                }
            }
        }
    }
}
