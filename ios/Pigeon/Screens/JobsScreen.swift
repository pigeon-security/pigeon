import SwiftUI

/// The formats of Jobs › Runs, as the web's (`views/data.js`, docs/plans/jobs-unified.md).
private enum JobFormat {
    /// An estimated cost: "<0.01 USD", "0.02 USD"; "—" when unknown.
    static func estimatedUsd(_ value: JSON) -> String {
        guard let amount = value.double, amount.isFinite else { return "—" }
        if amount > 0 && amount < 0.01 { return "<0.01 USD" }
        return String(format: "%.2f USD", amount)
    }

    /// The audit export's state in words.
    static func auditStatus(_ s: String) -> String {
        switch s {
        case "not_configured": return "No audit bucket"
        case "retrying": return "Delivery failed · retry scheduled"
        case "pending": return "Pending"
        case "stored": return "Stored in R2"
        case "verified": return "Verified in R2"
        default: return s
        }
    }

    static func auditTone(_ s: String?) -> Tone {
        switch s {
        case "stored", "verified": return .ok
        case "retrying": return .warn
        case "pending": return .info
        default: return .neutral
        }
    }

    /// The tone of a job's normalized state.
    static func stateTone(_ s: String?) -> Tone {
        switch s {
        case "queued", "running", "cleaning_up": return .info
        case "done": return .ok
        case "failed": return .bad
        case "stopped": return .warn
        default: return .neutral
        }
    }

    /// A job's state as a pill, in the words the server gives it ("Stopped (cap)").
    static func statePill(_ job: JSON) -> StatusPill {
        let label = job["label"].string ?? ConsoleFormat.words(job["state"].string ?? "unknown").capitalized
        return StatusPill(label, tone: stateTone(job["state"].string))
    }

    static func isCheck(_ job: JSON) -> Bool { job["kind"].string == "runner_check" }

    /// The source bucket (and prefix), or "Runner check".
    static func source(_ job: JSON) -> String {
        isCheck(job) ? "Runner check" : (job["subject"].string ?? "—")
    }

    static func provider(_ s: String?) -> String {
        switch s {
        case "cloudflare": return "Cloudflare"
        case "digitalocean": return "DigitalOcean"
        case "scaleway": return "Scaleway"
        default: return s ?? "—"
        }
    }

    static func machine(_ s: String?) -> String {
        switch s {
        case "container": return "Container"
        case "droplet": return "Droplet"
        case "instance": return "Instance"
        default: return s ?? ""
        }
    }

    /// Where it runs: "Cloudflare · Container", with the region when asked.
    static func place(_ job: JSON, region: Bool = false) -> String {
        [provider(job["provider"].string), machine(job["machine"].string), region ? job["region"].string : nil]
            .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
    }

    /// The share of the listed files done, once the whole listing is known.
    static func percent(_ job: JSON) -> Int? {
        job["progress"]["percent"].int
    }

    /// Two sizes in the larger one's unit: "211.3 of 211.4 GB".
    static func bytesOf(_ done: JSON, _ total: JSON) -> String {
        guard let d = done.double, let t = total.double, t > 0 else { return ConsoleFormat.bytes(done) }
        let units = ["B", "KB", "MB", "GB", "TB"]
        var i = 0
        var scale = 1.0
        while t / scale >= 1000 && i < units.count - 1 {
            scale *= 1000
            i += 1
        }
        let f = i == 0 ? "%.0f" : "%.1f"
        return String(format: f, d / scale) + " of " + String(format: f, t / scale) + " " + units[i]
    }

    /// A stage's typical time: "p50 200 ms", "p50 1 s".
    static func latency(_ v: JSON) -> String {
        guard let ms = v.double, ms.isFinite else { return "—" }
        if ms >= 1000 {
            let s = ms / 1000
            return s < 10 && s != s.rounded() ? String(format: "%.1f s", s) : String(format: "%.0f s", s)
        }
        return String(format: ms < 10 ? "%.1f ms" : "%.0f ms", ms)
    }

    /// A job's id as a title: its start and end.
    static func shortID(_ job: JSON) -> String {
        let id = job["id"].string ?? ""
        guard id.count > 16 else { return id.isEmpty ? "—" : id }
        return "…" + String(id.suffix(11))
    }
}

/// Jobs › Runs: everything the instance ran on temporary compute (`jobs_list`), newest first:
/// copy and dry runs, pick-ups and runner checks. Each opens its detail (`jobs_get`).
/// Read-only: starting, stopping and planning stay in MCP and the web console.
struct JobsScreen: View {
    let context: AreaContext
    @Environment(ConsoleAPI.self) private var api
    @State private var jobs = OpResource<JSON>("jobs_list")
    @State private var kind = "all"

    private struct KindChoice {
        let id: String
        let title: String
    }

    private static let kinds = [
        KindChoice(id: "all", title: "All"), KindChoice(id: "copy", title: "Copy"),
        KindChoice(id: "dry", title: "Dry run"), KindChoice(id: "check", title: "Checks"),
    ]

    var body: some View {
        List {
            ViewPickerSection(context: context)
            UpgradeSection(context: context)
            Section {
                Picker("Kind", selection: $kind) {
                    ForEach(Self.kinds, id: \.id) { k in
                        Text(k.title).tag(k.id)
                    }
                }
                .pickerStyle(.segmented)
                .listRowInsets(EdgeInsets())
                .listRowBackground(Color.clear)
            }
            LoadableSection(
                state: jobs.state,
                emptyTitle: "No jobs yet",
                emptyMessage: "Nothing has run on temporary compute for this instance yet.",
                isEmpty: { $0["jobs"].items.isEmpty },
                retry: { await load() }
            ) { data in
                Section {
                    ForEach(shown(data), id: \.self) { j in
                        NavigationLink {
                            JobDetailView(instance: context.instance.id, job: j)
                        } label: {
                            JobCell(job: j)
                        }
                    }
                }
            }
        }
        .listStyle(.insetGrouped)
        .refreshable { await load() }
        .task { await load() }
    }

    private func shown(_ data: JSON) -> [JSON] {
        data["jobs"].items.filter { j in
            switch (kind, j["kind"].string ?? "") {
            case ("all", _): return true
            case ("copy", let k): return ["copy", "continuation", "too_large_pickup", "failed_pickup"].contains(k)
            case ("dry", let k): return k == "dry_run"
            case ("check", let k): return k == "runner_check"
            default: return false
            }
        }
    }

    private func load() async {
        await jobs.load(api, args: ["instance": .string(context.instance.id)])
    }
}

/// One job in the list: the source bucket and its state; where it runs and how far it got.
private struct JobCell: View {
    let job: JSON

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Text(JobFormat.source(job))
                    .font(JobFormat.isCheck(job) ? Theme.Fonts.body : Theme.Fonts.idBody)
                    .foregroundStyle(Theme.ink)
                    .lineLimit(1).truncationMode(.middle)
                Spacer(minLength: 8)
                JobFormat.statePill(job)
            }
            HStack(spacing: 8) {
                Text(JobFormat.place(job))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.muted)
                    .lineLimit(1)
                Spacer(minLength: 8)
                if !JobFormat.isCheck(job), let p = JobFormat.percent(job) {
                    Text("\(p)%")
                        .font(Theme.Fonts.meta.monospacedDigit())
                        .foregroundStyle(Theme.ink2)
                }
            }
        }
        .padding(.vertical, 4)
        .accessibilityElement(children: .combine)
    }
}

/// A thin bar of `fraction`, in `tone`.
private struct ProgressBar: View {
    let fraction: Double
    let tone: Tone

    var body: some View {
        GeometryReader { geo in
            ZStack(alignment: .leading) {
                Capsule().fill(Theme.line)
                Capsule().fill(tone.ink).frame(width: geo.size.width * min(max(fraction, 0), 1))
            }
        }
        .frame(height: 6)
        .accessibilityHidden(true)
    }
}

/// One job (`jobs_get`): a summary card, what the run did, and its slowest stages; a runner
/// check's stages. Read-only.
private struct JobDetailView: View {
    let instance: String
    let job: JSON
    @Environment(ConsoleAPI.self) private var api
    @State private var detail = OpResource<JSON>("jobs_get")

    var body: some View {
        List {
            switch detail.state {
            case .loading:
                Section { LoadingRows(count: 6) }
            case .failed(let message):
                Section { ErrorState(message: message) { await load() } }
            case .loaded(let data):
                content(data, data["job"].isNull ? job : data["job"])
            }
        }
        .listStyle(.insetGrouped)
        .navigationTitle(JobFormat.shortID(job))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                Text(JobFormat.shortID(job))
                    .font(Theme.Fonts.idBody.weight(.semibold))
                    .foregroundStyle(Theme.ink)
                    .lineLimit(1)
            }
        }
        .refreshable { await load() }
        .task { await load() }
    }

    private func load() async {
        await detail.load(api, args: ["instance": .string(instance), "id": job["id"]])
    }

    @ViewBuilder
    private func content(_ d: JSON, _ j: JSON) -> some View {
        Section { summary(j) }
        if JobFormat.isCheck(j) {
            checkRows(d, j)
        } else {
            runRows(d, j)
            stageRows(d["timings"])
        }
    }

    private func summary(_ j: JSON) -> some View {
        let p = j["progress"]
        let tone = JobFormat.stateTone(j["state"].string)
        return VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Text(JobFormat.source(j))
                    .font(JobFormat.isCheck(j) ? Theme.Fonts.body : Theme.Fonts.idBody)
                    .foregroundStyle(Theme.ink)
                    .lineLimit(1).truncationMode(.middle)
                    .textSelection(.enabled)
                Spacer(minLength: 8)
                JobFormat.statePill(j)
            }
            Text(JobFormat.place(j, region: true))
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.muted)
            if !JobFormat.isCheck(j), !p.isNull {
                if let pct = JobFormat.percent(j) {
                    HStack(alignment: .firstTextBaseline, spacing: 10) {
                        Text("\(pct)%").font(Theme.Fonts.figure)
                        Text("of files").font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    }
                    ProgressBar(fraction: Double(pct) / 100, tone: tone == .neutral ? .info : tone)
                }
                Text("\(ConsoleFormat.count(p["files_done"])) of \(ConsoleFormat.count(p["files_listed"])) files · \(JobFormat.bytesOf(p["bytes_done"], p["bytes_listed"])) listed")
                    .font(Theme.Fonts.meta.monospacedDigit())
                    .foregroundStyle(Theme.ink2)
            }
        }
        .padding(.vertical, 6)
    }

    @ViewBuilder
    private func runRows(_ d: JSON, _ j: JSON) -> some View {
        let r = d["run"]
        Section("Run") {
            if !r.isNull {
                if j["dry_run"].bool == true {
                    KeyValueRow("Would copy", "\(ConsoleFormat.count(r["would_upload"])) · \(ConsoleFormat.bytes(r["would_upload_bytes"]))")
                } else {
                    KeyValueRow("Uploaded", "\(ConsoleFormat.count(r["uploaded"])) · \(ConsoleFormat.bytes(r["uploaded_bytes"]))")
                }
                KeyValueRow("Duplicates", ConsoleFormat.count(r["duplicates"]))
                KeyValueRow("Too large", ConsoleFormat.count(r["too_large"]))
                LabeledContent {
                    Text(ConsoleFormat.count(r["failed"]))
                        .font(Theme.Fonts.body.monospacedDigit())
                        .foregroundStyle((r["failed"].double ?? 0) > 0 ? Theme.bad : Theme.ink2)
                } label: {
                    Text("Failed").font(Theme.Fonts.body).foregroundStyle(Theme.ink)
                }
            }
            KeyValueRow("Estimated cost", JobFormat.estimatedUsd(j["estimated_usd"]))
            KeyValueRow("Started", ConsoleFormat.agoPhrase(ConsoleFormat.ms(j["started_ms"])))
            audit(j)
        }
    }

    @ViewBuilder
    private func audit(_ j: JSON) -> some View {
        if let status = j["audit_status"].string {
            LabeledContent {
                Text(JobFormat.auditStatus(status))
                    .font(Theme.Fonts.body)
                    .foregroundStyle(JobFormat.auditTone(status) == .neutral ? Theme.ink2 : JobFormat.auditTone(status).ink)
            } label: {
                Text("Audit export").font(Theme.Fonts.body).foregroundStyle(Theme.ink)
            }
        }
    }

    @ViewBuilder
    private func stageRows(_ t: JSON) -> some View {
        let stages = Array(t["stages"].items.prefix(3))
        if !stages.isEmpty {
            Section {
                ForEach(stages, id: \.self) { s in
                    LabeledContent {
                        Text("p50 \(JobFormat.latency(s["p50_ms"]))")
                            .font(Theme.Fonts.body.monospacedDigit())
                            .foregroundStyle(s["slowest"].bool == true ? Theme.bad : Theme.ink2)
                    } label: {
                        Text(s["label"].string ?? "—").font(Theme.Fonts.body).foregroundStyle(Theme.ink)
                    }
                }
            } header: {
                Text("Slowest stages")
            } footer: {
                if let workers = t["workers"].int, let busy = t["busy_share"].double {
                    Text("\(workers) workers, busy \(Int((busy * 100).rounded()))% of the time. The web console shows every stage.")
                }
            }
        }
    }

    @ViewBuilder
    private func checkRows(_ d: JSON, _ j: JSON) -> some View {
        Section("Run") {
            KeyValueRow("Provider state", ConsoleFormat.words(j["provider_state"].string ?? "—"))
            KeyValueRow("Estimated cost", JobFormat.estimatedUsd(j["estimated_usd"]))
            KeyValueRow("Started", ConsoleFormat.agoPhrase(ConsoleFormat.ms(j["started_ms"])))
            audit(j)
            if let error = d["error"].string, !error.isEmpty {
                Text(error)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.bad)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        let events = d["events"].items
        if !events.isEmpty {
            Section("Runner stages") {
                ForEach(events, id: \.self) { e in
                    KeyValueRow(
                        ConsoleFormat.words(e["stage"].string ?? "—"),
                        ConsoleFormat.words(e["outcome"].string ?? "—"))
                }
            }
        }
    }
}
