import SwiftUI

/// What the settings sheet's pages share: the space's capability rows (`capabilities_options`)
/// and which area's Enable or Disable is being planned.
@MainActor
@Observable
final class SettingsModel {
    let options = OpResource<OptionsList>("capabilities_options")
    /// The id of the area whose `app_area_plan` is being read.
    var planning: String?

    /// The capability row named `name`, once the rows are read.
    func row(_ name: String) -> OptionsRow? {
        options.value?.capabilities.first { $0.name == name }
    }
}

/// Settings (docs/plans/console-timeline.md, T10–T12): one sheet per space. The space's name,
/// Access (people, passkeys, apps: the Access area's screens), then Capabilities: Overview, which
/// lists the space's capability areas (`console_manifest`'s `capability_areas`) with their parts
/// and one Enable or Disable each, and a page for each area that is on, laying out the existing
/// Manage screens by part. An area's Enable or Disable is planned by `app_area_plan` and written
/// as one `instance-put`, approved with the passkey.
struct SettingsSheet: View {
    @Environment(ConsoleAPI.self) private var api
    @Environment(ManifestStore.self) private var store
    @Environment(ToastCenter.self) private var toasts
    @Environment(\.openArea) private var openArea
    @Environment(\.dismiss) private var dismiss
    @State private var model = SettingsModel()
    @State private var request: WriteRequest?

    var body: some View {
        NavigationStack {
            Group {
                if let manifest = store.manifest {
                    root(manifest)
                } else {
                    ProgressView("Loading the space…")
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        // A screen in the sheet that opens an area closes the sheet first.
        .environment(\.openArea) { id in
            dismiss()
            openArea(id)
        }
        .toasts(toasts)
        .confirmSheet($request)
        .task(id: store.manifest?.instance.id) { await loadOptions() }
    }

    private func loadOptions() async {
        guard let id = store.manifest?.instance.id else { return }
        await model.options.load(api, args: ["instance": .string(id)])
    }

    private func reloadAfterWrite() async {
        await store.refresh(api)
        await loadOptions()
    }

    private func root(_ manifest: ConsoleManifest) -> some View {
        let areas = SettingsAreas.visible(manifest)
        return List {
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
                ForEach(areas.filter { !$0.isOff }) { area in
                    areaLink(area, manifest: manifest)
                }
            }
        }
        .listStyle(.insetGrouped)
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

    /// Plans area `area` on or off (`app_area_plan`), then opens the confirm sheet for the one
    /// `instance-put` it answers.
    private func switchArea(_ area: CapabilityArea, on: Bool) {
        guard let instance = store.manifest?.instance, model.planning == nil else { return }
        model.planning = area.id
        Task {
            defer { model.planning = nil }
            do {
                let args: JSON = [
                    "instance": .string(instance.id), "area": .string(area.id), "on": .bool(on),
                ]
                let plan = try await api.op("app_area_plan", args: args, as: AreaPlan.self)
                let verb = on ? "Enable" : "Disable"
                let parts = area.parts.filter { $0.on != on }.map(\.title)
                var facts = [
                    Fact("Space", instance.id, mono: true),
                    Fact(on ? "Turns on" : "Turns off", parts.isEmpty ? "—" : parts.joined(separator: ", ")),
                ]
                if let version = plan.version {
                    facts.append(Fact("Record", "v\(version) → v\(version + 1)", mono: true))
                }
                request = WriteRequest(
                    title: "\(verb) \(area.title) on \(instance.title)",
                    subtitle: on
                        ? "One change to the space's record turns on every part listed."
                        : "One change to the space's record turns off every part listed. Their settings are removed from the record.",
                    facts: facts,
                    lines: plan.lines,
                    action: "instance-put",
                    target: .string(plan.instance.isEmpty ? instance.id : plan.instance),
                    change: plan.putChange,
                    destructive: !on,
                    confirmLabel: "\(verb) with passkey",
                    onDone: { _ in Task { await reloadAfterWrite() } })
            } catch is CancellationError {
            } catch ConsoleError.signedOut {
            } catch {
                toasts.show("Couldn't plan \(area.title): \(error.localizedDescription)", tone: .bad)
            }
        }
    }
}

/// The capability areas a space shows, and the console areas that go with each.
enum SettingsAreas {
    /// The space's areas: Platform on the home space only.
    static func visible(_ manifest: ConsoleManifest) -> [CapabilityArea] {
        manifest.capabilityAreas.filter { !$0.homeOnly || manifest.instance.home }
    }

    /// The console areas whose screens an area page links to, when the space has them.
    static func views(for areaID: String) -> [String] {
        switch areaID {
        case "site": return ["site"]
        case "data": return ["storage", "email"]
        case "code": return ["source", "ci"]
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
                    Button("Enable") { onSwitch(area, true) }
                        .buttonStyle(RowButtonStyle(.primary))
                }
                if !area.isOff {
                    Button("Disable") { onSwitch(area, false) }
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
                                Text("Disable \(area.title)")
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
                    Button("Enable \(area.title)") { onSwitch(area, true) }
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
        let row = model.row(part.name)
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
                        Text("Enable")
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
