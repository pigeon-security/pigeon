import SwiftUI

/// What Overview reads: the record (`instances_list`) and, for a linked instance, its link
/// (`app_linked_details`; a failure there shows as the link's error).
struct OverviewData {
    let record: JSON?
    let details: JSON
}

/// Overview (C2): the record's facts, the Cloudflare link (Unlink through `linked-unlink`), and
/// an editor for the record's fields that are not capabilities (title, zones, repository,
/// Worker), applied through `instance-put`. The web's JSON editor (sites) stays on the web.
struct OverviewScreen: View {
    let context: AreaContext
    @Environment(ConsoleAPI.self) private var api
    @Environment(ManifestStore.self) private var store
    @Environment(\.openArea) private var openArea
    @State private var state: Loadable<OverviewData> = .loading
    var proposal = CardProposalFlow()
    @State private var editing: RecordEdit?

    private var instance: ConsoleManifest.Instance { context.instance }

    var body: some View {
        List {
            ViewPickerSection(context: context)
            UpgradeSection(context: context)
            switch state {
            case .loading:
                Section { LoadingRows(count: 6) }
            case .failed(let message):
                Section { ErrorState(title: "Couldn't load the record", message: message) { await load() } }
            case .loaded(let data):
                if let record = data.record {
                    facts(record)
                    link(data.details)
                    Section {
                        Button {
                            editing = RecordEdit(record: record)
                        } label: {
                            ListRow(title: "Edit title, zones, repository, Worker", subtitle: "One change, approved with your passkey") {
                                Image(systemName: "chevron.right")
                                    .font(.footnote.weight(.semibold))
                                    .foregroundStyle(Theme.lineStrong)
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                    } header: {
                        Text("Record")
                    } footer: {
                        Text("Capabilities change in Capabilities. Sites (\(record["sites"].items.count)) are edited as JSON in the web console.")
                    }
                } else {
                    Section {
                        EmptyState(
                            title: "No record for \(instance.title)", systemImage: "questionmark.folder",
                            message: "The instance list doesn’t include it. It may have been retired.")
                    }
                }
            }
        }
        .listStyle(.insetGrouped)
        .refreshable { await load() }
        .task { await load() }
        .sheet(item: $editing) { edit in
            RecordEditSheet(record: edit.record)
        }
    }

    private func load() async {
        do {
            async let record = InstanceRecordLoader.load(api, id: instance.id)
            async let details = linkDetails()
            let r = try await record
            let d = await details
            state = .loaded(OverviewData(record: r, details: d))
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            if state.value == nil { state = .failed(error.localizedDescription) }
        }
    }

    private func linkDetails() async -> JSON {
        if instance.home { return .null }
        do {
            return try await api.op("app_linked_details", args: ["instance": .string(instance.id)])
        } catch {
            return ["link": ["status": "unknown", "error": .string("Couldn’t read the link: \(error.localizedDescription)")]]
        }
    }

    // MARK: Sections

    @ViewBuilder
    private func facts(_ r: JSON) -> some View {
        let enabled = CapabilityCatalog.all.filter { CapabilityCatalog.isOn(r, $0) }
        let zones = r["zones"].items.compactMap(\.string)
        let sections = (store.manifest?.areas ?? [])
            .filter { $0.group == "instance" && $0.id != "overview" && $0.id != "capabilities" }
            .map(\.title)
        Section("Instance") {
            KeyValueRow("Id", r["id"].text ?? instance.id, mono: true)
            KeyValueRow("Account", instance.home ? "Home account" : "Linked account")
            KeyValueRow("Host", instance.host ?? "—", mono: true)
            KeyValueRow("Zones", zones.isEmpty ? "none" : zones.joined(separator: ", "), mono: !zones.isEmpty)
            KeyValueRow("Repository", RecordEditSheet.repoText(r["repo"]).isEmpty ? "none" : RecordEditSheet.repoText(r["repo"]), mono: !RecordDiff.isNone(r["repo"]))
            KeyValueRow("Worker", r["worker"].string ?? "none (no sites yet)", mono: r["worker"].string != nil)
            KeyValueRow("Record", "v\(r["version"].int ?? 0)", mono: true)
            Button {
                openArea("capabilities")
            } label: {
                ListRow(
                    title: "Capabilities",
                    subtitle: enabled.isEmpty ? "none · Enable one" : enabled.map(\.cap).joined(separator: ", ")
                ) {
                    Image(systemName: "chevron.right")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(Theme.lineStrong)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
        }
        Section("Areas") {
            ListRow(
                title: sections.isEmpty ? "Only Overview and Capabilities" : sections.joined(separator: " · "),
                subtitle: "From console_manifest")
        }
    }

    @ViewBuilder
    private func link(_ d: JSON) -> some View {
        if instance.home {
            Section("Cloudflare link") {
                MutedNoteRow("The home account runs the platform itself. It needs no link.")
            }
        } else {
            let l = d["link"]
            let status = l["status"].string ?? "unknown"
            let tone: Tone = status == "linked" ? .ok : status == "not linked" ? .warn : .bad
            let linked = status != "not linked" && l["error"].isNull
            Section {
                ListRow(title: "Status") { StatusPill(status, tone: tone) }
                if let name = l["account_name"].string { KeyValueRow("Account", name) }
                if let id = l["account_id"].string { KeyValueRow("Account id", id, mono: true) }
                if let ms = ConsoleFormat.ms(l["linked_ms"]) { KeyValueRow("Linked", ConsoleFormat.when(ms)) }
                if let ms = ConsoleFormat.ms(l["access_expires_ms"]) {
                    KeyValueRow("Access expires", ConsoleFormat.when(ms))
                }
                if let scope = l["scope"].text { KeyValueRow("Scopes", scope, mono: true) }
                if let worker = d["worker"].string { KeyValueRow("Worker", worker, mono: true) }
                if status == "refresh failed" {
                    Text("The platform couldn’t refresh this account’s access. Link again in the web console to restore it.")
                        .font(Theme.Fonts.meta).foregroundStyle(Theme.bad)
                }
                if let error = l["error"].string {
                    Text(error).font(Theme.Fonts.meta).foregroundStyle(Theme.bad)
                }
                if linked {
                    Button("Unlink…") { unlink() }
                        .buttonStyle(RowButtonStyle(.danger))
                }
            } header: {
                Text("Cloudflare link")
            } footer: {
                Text("Linking opens Cloudflare’s consent screen, which is on the web console.")
            }
        }
    }

    private func unlink() {
        proposal.submit {
            CardProposal(space: instance.id, title: "Unlink \(instance.title)", kind: "link",
                         why: "This space loses access until it is linked again. Cloudflare resources and sites stay available.",
                         writes: [CardWrite(action: "linked-unlink", target: .string(instance.id))])
        }
    }
}

/// The record to edit in the record sheet.
struct RecordEdit: Identifiable {
    let record: JSON
    var id: String { record["id"].text ?? "record" }
}

/// Proposes changes to the record’s own fields without changing capabilities or pins.
struct RecordEditSheet: View {
    let record: JSON
    var proposal = CardProposalFlow()
    @State private var title: String
    @State private var zones: String
    @State private var repo: String
    @State private var worker: String
    @State private var override: Bool

    init(record: JSON) {
        self.record = record
        _title = State(initialValue: record["title"].string ?? "")
        _zones = State(initialValue: record["zones"].items.compactMap(\.string).joined(separator: ", "))
        _repo = State(initialValue: Self.repoText(record["repo"]))
        _worker = State(initialValue: record["worker"].string ?? "")
        _override = State(initialValue: record["worker_override"].bool ?? false)
    }

    /// A repository as the web writes it: `github:owner/name` or `artifacts:namespace/repo`.
    static func repoText(_ repo: JSON) -> String {
        if repo["kind"].isNull { return "" }
        switch repo["kind"].string {
        case "github": return "github:\(repo["full_name"].string ?? "")"
        case "artifacts": return "artifacts:\(repo["namespace"].string ?? "")/\(repo["repo"].string ?? "")"
        default: return repo.compactText
        }
    }

    private static func validPart(_ s: Substring) -> Bool {
        !s.isEmpty && s.allSatisfy { $0.isLetter || $0.isNumber || $0 == "_" || $0 == "." || $0 == "-" }
    }

    /// The repository for `text`, keeping the GitHub installation when the repository is the same.
    static func repoFrom(_ text: String, was: JSON) throws -> JSON {
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if t.isEmpty { return .null }
        let problem = InputError("A repository is github:owner/name or artifacts:namespace/repo, or empty for none.")
        guard let colon = t.firstIndex(of: ":") else { throw problem }
        let kind = String(t[..<colon])
        let rest = String(t[t.index(after: colon)...])
        let parts = rest.split(separator: "/", omittingEmptySubsequences: false)
        guard parts.count == 2 else { throw problem }
        if kind == "github", parts.allSatisfy(validPart) {
            let same = was["kind"].string == "github" && was["full_name"].string == rest
            return ["kind": "github", "full_name": .string(rest), "installation": same ? was["installation"] : .null]
        }
        if kind == "artifacts", parts.allSatisfy({ !$0.isEmpty }) {
            return ["kind": "artifacts", "namespace": .string(String(parts[0])), "repo": .string(String(parts[1]))]
        }
        throw problem
    }

    private func next() throws -> JSON {
        var o = record.object ?? [:]
        o["title"] = .string(title.trimmingCharacters(in: .whitespacesAndNewlines))
        o["zones"] = .array(ConsoleFormat.list(zones).map { JSON.string($0) })
        // `repo.source` sits beside the repository and changes in Capabilities, not here.
        var edited = try Self.repoFrom(repo, was: record["repo"])
        let source = record["repo"]["source"]
        if !source.isNull { edited = RecordDiff.setting(edited, "source", source) }
        o["repo"] = edited
        let w = worker.trimmingCharacters(in: .whitespacesAndNewlines)
        o["worker"] = w.isEmpty ? JSON.null : JSON.string(w)
        o["worker_override"] = .bool(override)
        return .object(o)
    }

    var body: some View {
        ReviewForm(title: "Change \(record["title"].string ?? "record")",
                   subtitle: "Capabilities and pins stay as they are.",
                   problem: proposal.failure, working: proposal.working, review: propose) {
            VStack(alignment: .leading, spacing: 12) {
                field("Title", text: $title, mono: false, hint: nil)
                field("Zones", text: $zones, mono: true, hint: "Comma-separated DNS zones this instance may serve hostnames in.")
                field("Repository", text: $repo, mono: true, hint: "github:owner/name or artifacts:namespace/repo; empty for none.")
                field("Worker", text: $worker, mono: true, hint: "The one Worker that serves the instance’s sites; empty for the default.")
                Toggle("The Worker’s name may differ from the default", isOn: $override)
                    .font(Theme.Fonts.meta)
            }
        }
    }

    private func field(_ label: String, text: Binding<String>, mono: Bool, hint: String?) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(Theme.Fonts.meta.weight(.semibold)).foregroundStyle(Theme.ink)
            TextField(label, text: text)
                .font(mono ? Theme.Fonts.idBody : Theme.Fonts.body)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .textFieldStyle(.roundedBorder)
            if let hint {
                Text(hint).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            }
        }
    }

    private func propose() {
        proposal.submit(inline: true) {
            guard let id = record["id"].string else { throw InputError("The record has no space id.") }
            let to = try next()
            guard !RecordDiff.changes(record, to).isEmpty else { throw InputError("Nothing changes.") }
            return CardProposal(space: id, title: "Change record details on \(id)", kind: "record",
                                writes: [CardWrite(action: "instance-put", target: .string(id), change: RecordDiff.putChange(to))])
        }
    }
}
