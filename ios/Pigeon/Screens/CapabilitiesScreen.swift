import SwiftUI

/// What Capabilities reads: each capability's row (`capabilities_options`) and the upgrade
/// plan (`capabilities_upgrade_plan`).
struct CapabilitiesData {
    let list: OptionsList
    let plan: JSON
}

/// Capabilities: every capability's row from `capabilities_options`, enabled then available,
/// each opening its Manage screen (`OptionsDetailScreen`), drawn from `capability_options`
/// with no capability names in the app. Enable opens the same screen with the capability
/// turned on in the draft. Upgrades move a pin as `capabilities_upgrade_plan` suggests. Every
/// change is one diff of the instance record, approved with the passkey through `instance-put`.
struct CapabilitiesScreen: View {
    let context: AreaContext
    @Environment(ConsoleAPI.self) private var api
    @Environment(ManifestStore.self) private var store
    @Environment(ToastCenter.self) private var toasts
    @State private var state: Loadable<CapabilitiesData> = .loading
    @State private var request: WriteRequest?

    private var instance: ConsoleManifest.Instance { context.instance }

    /// The first view each capability's version is too old for, from the manifest.
    private var gated: [String: AreaView] {
        var out: [String: AreaView] = [:]
        for area in store.manifest?.areas ?? [] {
            for view in area.views where view.upgrade != nil {
                if let cap = view.capability, out[cap] == nil { out[cap] = view }
            }
        }
        return out
    }

    var body: some View {
        List {
            ViewPickerSection(context: context)
            UpgradeSection(context: context)
            switch state {
            case .loading:
                Section { LoadingRows(count: 5) }
            case .failed(let message):
                Section { ErrorState(message: message) { await load() } }
            case .loaded(let data):
                sections(data)
            }
        }
        .listStyle(.insetGrouped)
        .refreshable { await load() }
        .task { await load() }
        .confirmSheet($request)
    }

    // MARK: Loading

    private func load() async {
        do {
            async let list = api.op(
                "capabilities_options", args: ["instance": .string(instance.id)], as: OptionsList.self)
            async let plan = softRead("capabilities_upgrade_plan")
            let l = try await list
            let p = await plan
            state = .loaded(CapabilitiesData(list: l, plan: p))
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            if state.value == nil { state = .failed(error.localizedDescription) }
        }
    }

    /// A read whose failure only leaves its section out, as on the web.
    private func softRead(_ name: String) async -> JSON {
        (try? await api.op(name, args: ["instance": .string(instance.id)])) ?? .null
    }

    private func reloadAll() async {
        await load()
        await store.refresh(api)
    }

    // MARK: Rows

    @ViewBuilder
    private func sections(_ data: CapabilitiesData) -> some View {
        let enabled = data.list.capabilities.filter(\.on)
        let available = data.list.capabilities.filter { !$0.on }
        Section {
            if enabled.isEmpty { MutedNoteRow("None yet. Enable one below.") }
            ForEach(enabled) { row in link(row, enabling: false) }
        } header: {
            Text("Enabled · \(enabled.count)")
        } footer: {
            Text("Every change is one diff of the instance record (version \(data.list.version)), approved with your passkey. Agents propose the same diff; it waits on the timeline, under Needs you.")
        }
        if !available.isEmpty {
            Section("Available · \(available.count)") {
                ForEach(available) { row in link(row, enabling: row.canEnable) }
            }
        }
        let steps = data.plan["instances"].items.first { $0["id"].string == instance.id }?["steps"].items ?? []
        if !steps.isEmpty {
            Section {
                ForEach(steps, id: \.self) { step in upgradeRow(step) }
            } header: {
                Text("Updates · \(steps.count)")
            } footer: {
                Text("Upgrade moves the instance’s pin as the upgrade plan suggests.")
            }
        }
    }

    private func link(_ row: OptionsRow, enabling: Bool) -> some View {
        NavigationLink {
            OptionsDetailScreen(instance: instance.id, row: row, enabling: enabling) {
                Task { await load() }
            }
        } label: {
            OptionsRowView(row: row)
        }
    }

    // MARK: Upgrades

    private func upgradeRow(_ step: JSON) -> some View {
        let component = step["component"].string ?? "—"
        let major = Self.major(step["to"]) > Self.major(step["from"])
        let view = gated[component]
        return ListRow(
            title: component,
            subtitle: "\(step["from"].text ?? "held") → \(step["to"].text ?? "—")"
                + (view.map { " · unlocks \($0.title)" } ?? ""),
            monoTitle: true
        ) {
            Button("Upgrade") { Task { await upgrade(step) } }
                .buttonStyle(RowButtonStyle(view != nil || major ? .primary : .quiet))
        }
    }

    private static func major(_ v: JSON) -> Int {
        let text = v.text ?? "0"
        return Int(text.split(separator: ".").first ?? "0") ?? 0
    }

    /// Moves the pin on the step's component to the suggested requirement: one record diff.
    private func upgrade(_ step: JSON) async {
        guard let record = try? await InstanceRecordLoader.load(api, id: instance.id) else {
            toasts.show("Couldn't read the record. Try again.", tone: .bad)
            return
        }
        let component = step["component"].string ?? ""
        let suggested = step["suggested"]
        let next = RecordDiff.setting(record, "pins", RecordDiff.setting(record["pins"], component, suggested))
        let list = RecordDiff.changes(record, next)
        guard !list.isEmpty else {
            toasts.show("Nothing changes.", tone: .info)
            return
        }
        var facts = [
            Fact("Instance", instance.id, mono: true),
            Fact("Component", component, mono: true),
            Fact("Version", "\(step["from"].text ?? "held") → \(step["to"].text ?? "—")", mono: true),
        ]
        let work = step["work"].items.map { w -> String in
            var line = "\(w["version"].text ?? ""): \(w["summary"].text ?? "")"
            if let m = w["migration"].string, !m.isEmpty { line += " Migration: \(m)" }
            return line
        }
        if !work.isEmpty { facts.append(Fact("Breaking on the way", work.joined(separator: "\n"))) }
        let unlocks = gated[component].map { " It unlocks \($0.title)." } ?? ""
        request = WriteRequest(
            title: "Upgrade \(component) on \(instance.title)",
            subtitle: "Moves the pin on \(component) to \(suggested.text ?? "—"), which selects \(step["to"].text ?? "—").\(unlocks)",
            facts: facts,
            lines: RecordDiff.lines(record, list),
            action: "instance-put",
            target: .string(instance.id),
            change: RecordDiff.putChange(next),
            confirmLabel: "Upgrade with passkey",
            onDone: { _ in Task { await reloadAll() } })
    }
}
