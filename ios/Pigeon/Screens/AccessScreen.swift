import SwiftUI

/// Access for the home space. Changes open cards; credential values are entered only on the card.
struct AccessScreen: View {
    let context: AreaContext

    var body: some View {
        switch context.viewID.wrappedValue {
        case "tokens": AccessTokens(context: context)
        case "people": AccessPeople(context: context)
        default: AccessSecrets(context: context)
        }
    }
}

// MARK: - Secrets

struct AccessSecrets: View {
    let context: AreaContext
    @Environment(ConsoleAPI.self) private var api
    @State private var state: Loadable<Listing> = .loading
    var proposal = CardProposalFlow()

    struct Secret: Identifiable, Hashable {
        let name: String
        let owner: String?
        let purpose: String?
        let isSet: Bool
        let modified: String?
        var expiry: Expiry?
        var id: String { name }

        init?(_ j: JSON) {
            guard let name = j["name"].string else { return nil }
            self.name = name
            owner = j["owner"].string
            purpose = j["purpose"].string
            isSet = j["set"].bool ?? false
            modified = j["modified"].text.map { String($0.prefix(10)) }
        }
    }

    struct Expiry: Hashable {
        let status: String
        let expires: String?
        let daysLeft: Int?
        let refused: Bool

        var pill: (String, Tone)? {
            switch status {
            case "ok": return (expires.map { "Expires \($0)" } ?? "No expiry", Tone.neutral)
            case "soon":
                if daysLeft == 0 { return ("Expires today", Tone.warn) }
                return ("Expires in \(daysLeft ?? 0) days", Tone.warn)
            case "expired": return (refused ? "Refused by issuer" : "Expired", Tone.bad)
            case "missing": return nil
            default: return ("Unknown", Tone.neutral)
            }
        }
    }

    struct Listing {
        let missing: [Secret]
        let present: [Secret]
        let undeclared: [Secret]
    }

    var body: some View {
        List {
            PlatformViewPicker(context: context)
            Section {
                Text("Values are never shown. Open a card to set or replace a secret.")
                    .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            }
            LoadableSection(
                state: state, emptyTitle: "No secrets",
                emptyMessage: "No capability declares a secret.",
                isEmpty: { $0.missing.isEmpty && $0.present.isEmpty && $0.undeclared.isEmpty },
                retry: { await load() }
            ) { listing in
                if !listing.missing.isEmpty {
                    Section("Missing") {
                        ForEach(listing.missing) { secretRow($0) }
                    }
                }
                if !listing.present.isEmpty {
                    Section("Set") {
                        ForEach(listing.present) { secretRow($0) }
                    }
                }
                if !listing.undeclared.isEmpty {
                    Section {
                        DisclosureGroup {
                            ForEach(listing.undeclared) { s in
                                ListRow(title: s.name, subtitle: "Listed only. No capability reads it.", monoTitle: true) {
                                    Text(s.modified ?? "—").font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                                }
                            }
                        } label: {
                            Text(
                                "\(PlatformFormat.count(listing.undeclared.count, "secret", "secrets")) in the store that no capability declares"
                            )
                            .font(Theme.Fonts.body)
                        }
                    }
                }
            }
        }
        .listStyle(.insetGrouped)
        .refreshable { await load() }
        .task { await load() }

    }

    private func secretRow(_ s: Secret) -> some View {
        Button {
            proposal.submit {
                CardProposal(space: context.instance.id, title: "\(s.isSet ? "Replace" : "Set") \(s.name)",
                             kind: "credential", why: s.purpose, from: "Settings › Access › Secrets",
                             writes: [CardWrite(action: "secret-set", target: .string(s.name))])
            }
        } label: {
            ListRow(
                title: s.name,
                subtitle: [s.owner, s.purpose, s.modified.map { "changed \($0)" }]
                    .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · "),
                monoTitle: true
            ) {
                if !s.isSet {
                    StatusPill("Missing", tone: .bad)
                } else if let pill = s.expiry?.pill {
                    StatusPill(pill.0, tone: pill.1)
                } else {
                    StatusPill("Set", tone: .ok)
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityHint(s.isSet ? "Replace the value" : "Set the value")
    }

    private func load() async {
        do {
            let list = try await api.op("secrets_list")
            let expiry = try? await api.op("credentials_expiry")
            var expiries: [String: Expiry] = [:]
            for r in expiry?["credentials"].items ?? [] where r["kind"].string == "secret" {
                guard let name = r["name"].string else { continue }
                expiries[name] = Expiry(
                    status: r["status"].string ?? "unknown", expires: r["expires"].string,
                    daysLeft: r["days_left"].int, refused: r["expiry"]["kind"].string == "refused")
            }
            let rows: [Secret] = (list.array ?? list["secrets"].items).compactMap { (j: JSON) -> Secret? in
                guard var s = Secret(j) else { return nil }
                s.expiry = expiries[s.name]
                return s
            }
            let declared = rows.filter { ($0.owner ?? "").isEmpty == false }
                .sorted { $0.name < $1.name }
            state = .loaded(
                Listing(
                    missing: declared.filter { !$0.isSet },
                    present: declared.filter { $0.isSet },
                    undeclared: rows.filter { ($0.owner ?? "").isEmpty }))
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            if state.value == nil { state = .failed(error.localizedDescription) }
        }
    }
}

// MARK: - Tokens

struct AccessTokens: View {
    let context: AreaContext
    @Environment(ConsoleAPI.self) private var api
    @State private var state: Loadable<[Token]> = .loading
    @State private var issuing = false
    var proposal = CardProposalFlow()

    struct Token: Identifiable, Hashable {
        let id: String
        let label: String
        let person: String?
        let createdAt: Double?
        let expiresAt: Double

        init?(_ j: JSON) {
            guard let id = j["id"].string, let expires = j["expires_at"].double else { return nil }
            self.id = id
            label = j["label"].string ?? id
            person = j["person"].string
            createdAt = j["created_at"].double
            expiresAt = expires
        }

        var live: Bool { expiresAt > nowMs() }
        var daysLeft: Int { Int(((expiresAt - nowMs()) / 86_400_000).rounded(.down)) }
    }

    var body: some View {
        List {
            PlatformViewPicker(context: context)
            Section {
                Text("A proxy token lets a cloud session reach the platform's git and Cloudflare proxies, and nothing else. Each is shown once, when issued.")
                    .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                Button {
                    issuing = true
                } label: {
                    Label("Issue token…", systemImage: "plus")
                }
                .font(Theme.Fonts.body)
            }
            LoadableSection(
                state: state, emptyTitle: "No proxy tokens",
                emptyMessage: "Issue one for a cloud session that needs the proxies.",
                isEmpty: { $0.isEmpty }, retry: { await load() }
            ) { tokens in
                let live = tokens.filter { $0.live }
                let ended = tokens.filter { !$0.live }
                Section("Live") {
                    if live.isEmpty {
                        Text("No live proxy tokens.").font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    }
                    ForEach(live) { t in
                        Button {
                            revoke(t)
                        } label: {
                            ListRow(title: t.label, subtitle: "\(t.id) · \(t.person ?? "someone removed")") {
                                let days = t.daysLeft
                                StatusPill(
                                    days <= 0 ? "Ends today" : PlatformFormat.count(days, "day left", "days left"),
                                    tone: days <= 7 ? .warn : .ok)
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityHint("Revoke this token")
                        .swipeActions(edge: .trailing) {
                            Button("Revoke", role: .destructive) { revoke(t) }
                        }
                    }
                }
                if !ended.isEmpty {
                    Section("Expired in the last 14 days") {
                        ForEach(ended) { t in
                            ListRow(title: t.label, subtitle: "\(t.id) · \(t.person ?? "someone removed")") {
                                Text(PlatformFormat.day(t.expiresAt))
                                    .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                            }
                        }
                    }
                }
            }
        }
        .listStyle(.insetGrouped)
        .refreshable { await load() }
        .task { await load() }
        .sheet(isPresented: $issuing) {
            IssueTokenSheet(space: context.instance.id)
        }
    }

    private func revoke(_ t: Token) {
        proposal.submit {
            CardProposal(space: context.instance.id, title: "Revoke \(t.label)",
                         why: "Sessions using it lose proxy access at once.", from: "Settings › Access › Tokens",
                         writes: [CardWrite(action: "token-revoke", target: .string(t.id))])
        }
    }

    private func load() async {
        do {
            let data = try await api.op("app_proxy_tokens")
            let all = data["tokens"].items.compactMap { Token($0) }
            state = .loaded(all.sorted { $0.expiresAt > $1.expiresAt })
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            if state.value == nil { state = .failed(error.localizedDescription) }
        }
    }
}

/// Enter a proxy token label and lifetime. The approved card reveals the token once.
private struct IssueTokenSheet: View {
    let space: String
    @State private var label = ""
    @State private var days = 30
    @State private var problem: String?
    var proposal = CardProposalFlow()

    var body: some View {
        ReviewForm(
            title: "Issue proxy token",
            subtitle: "The token is shown once, after your passkey. Put it in the cloud session's environment then.",
            problem: problem ?? proposal.failure, working: proposal.working, review: review
        ) {
            FormField(label: "Label", hint: "Names the cloud session or machine that will hold it.") {
                TextField("ci-gateway session", text: $label)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
            }
            FormField(label: "Lifetime", hint: "1 to 90 days.") {
                Stepper(PlatformFormat.count(days, "day", "days"), value: $days, in: 1...90)
            }
        }
    }

    private func review() {
        let text = label.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else {
            problem = "Give the token a label."
            return
        }
        guard text.count <= 64 else {
            problem = "A label is at most 64 characters."
            return
        }
        problem = nil
        proposal.submit(inline: true) {
            CardProposal(space: space, title: "Issue proxy token", from: "Settings › Access › Tokens",
                         writes: [CardWrite(action: "token-issue", target: .string(text), change: ["days": .number(Double(days))])])
        }
    }
}

// MARK: - People

/// What `app_people` answers: the people, their passkeys, and the apps acting for them, rolled
/// up one per real app and person (`app_groups`, src/capabilities/src/delegates.rs), with each
/// app's clients and service users as its members.
struct PeopleListing {
    struct Passkey: Identifiable, Hashable {
        let id: String
        let name: String
        let createdAt: Double?
        let lastUsedAt: Double?
    }

    /// One role an app's clients take, such as the AI Gateway's planner and executor.
    struct Role: Identifiable, Hashable {
        let id: String
        let label: String
    }

    /// One client or service user of an app.
    struct Member: Identifiable, Hashable {
        let id: String
        let name: String
        let kind: String
        let role: String?
        let redirectHost: String?
        let tokens: Int
        let lastUsedAt: Double?
    }

    /// One real app acting for one person, or for no one.
    struct App: Identifiable, Hashable {
        let app: String
        let label: String
        let person: String?
        let kinds: [String]
        let roles: [Role]
        let clients: Int
        let tokens: Int
        let lastUsedAt: Double?
        let members: [Member]
        var id: String { "\(app)|\(person ?? "")" }

        init?(_ j: JSON) {
            guard let app = j["app"].string else { return nil }
            self.app = app
            label = j["label"].string ?? app
            person = j["person"].string
            kinds = j["kinds"].items.compactMap { $0.string }
            roles = j["roles"].items.compactMap { (r: JSON) -> Role? in
                guard let id = r["id"].string else { return nil }
                return Role(id: id, label: r["label"].string ?? id)
            }
            let members = j["members"].items.compactMap { (m: JSON) -> Member? in
                guard let id = m["id"].string else { return nil }
                return Member(
                    id: id, name: m["name"].string ?? id, kind: m["kind"].string ?? "oauth",
                    role: m["role"].string, redirectHost: m["redirect_host"].string,
                    tokens: m["tokens"].int ?? 0, lastUsedAt: m["last_used_at"].double)
            }
            self.members = members
            clients = j["clients"].int ?? members.count
            tokens = j["tokens"].int ?? 0
            lastUsedAt = j["last_used_at"].double
        }

        var kindText: String { kinds.map(PeopleListing.kindText).joined(separator: ", ") }

        /// The label of the role `id`, as the app names it.
        func roleLabel(_ id: String?) -> String? {
            guard let id else { return nil }
            return roles.first { $0.id == id }?.label ?? id
        }
    }

    struct Person: Identifiable, Hashable {
        let id: String
        let name: String
        let initials: String
        let isMe: Bool
        let isAdmin: Bool
        let passkeys: [Passkey]
        let apps: [App]

        var lastSignIn: Double? { passkeys.compactMap { $0.lastUsedAt }.max() }
    }

    /// Whether the one asking is an admin, from the read; the server checks every write again.
    let meAdmin: Bool
    let people: [Person]
    /// The apps acting for no one: an admin's to see and disconnect, under the people.
    let unassigned: [App]

    static func kindText(_ kind: String) -> String {
        switch kind {
        case "oauth": return "OAuth app"
        case "service": return "Service user"
        case "leftover": return "No client"
        default: return kind
        }
    }

    init(_ data: JSON) {
        let me = data["me"].string
        meAdmin = data["me_admin"].bool ?? false
        let groups = data["app_groups"].items.compactMap { App($0) }
        people = data["people"].items.compactMap { (p: JSON) -> Person? in
            guard let id = p["id"].string else { return nil }
            let name = p["name"].string ?? id
            let keys = p["passkeys"].items.compactMap { (k: JSON) -> Passkey? in
                guard let kid = k["id"].string else { return nil }
                return Passkey(
                    id: kid, name: k["name"].string ?? "Unnamed passkey",
                    createdAt: k["created_at"].double, lastUsedAt: k["last_used_at"].double)
            }
            return Person(
                id: id, name: name, initials: p["initials"].string ?? initialsOf(name),
                isMe: id == me, isAdmin: p["admin"].bool ?? false, passkeys: keys,
                apps: groups.filter { $0.person == id })
        }
        .sorted { a, b in a.isMe && !b.isMe }
        unassigned = groups.filter { $0.person == nil }
    }
}

struct AccessPeople: View {
    let context: AreaContext
    @Environment(ConsoleAPI.self) private var api
    @State private var state: Loadable<PeopleListing> = .loading
    @State private var inviting = false
    var proposal = CardProposalFlow()

    var body: some View {
        List {
            PlatformViewPicker(context: context)
            Section {
                Text("Who can sign in to the platform and approve with a passkey, and the apps acting for them. Expand a person for their passkeys and apps.")
                    .font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                if state.value?.meAdmin == true {
                    Button {
                        inviting = true
                    } label: {
                        Label("Invite person…", systemImage: "person.badge.plus")
                    }
                    .font(Theme.Fonts.body)
                }
            }
            LoadableSection(
                state: state, emptyTitle: "No people yet", isEmpty: { $0.people.isEmpty },
                retry: { await load() }
            ) { listing in
                Section("People") {
                    ForEach(listing.people) { person in
                        DisclosureGroup {
                            if person.passkeys.isEmpty {
                                Text("No passkeys registered.").font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                            }
                            ForEach(person.passkeys) { key in
                                passkeyRow(key, of: person, meAdmin: listing.meAdmin)
                            }
                            if person.apps.isEmpty {
                                Text("No apps act for them.").font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                            }
                            ForEach(person.apps) { app in
                                appRow(app, meAdmin: listing.meAdmin)
                            }
                        } label: {
                            personRow(person)
                        }
                    }
                }
                if listing.meAdmin && !listing.unassigned.isEmpty {
                    Section {
                        ForEach(listing.unassigned) { app in
                            appRow(app, meAdmin: true)
                        }
                    } header: {
                        Text("Apps acting for no one")
                    } footer: {
                        Text("Only admins see this section.")
                    }
                }
            }
        }
        .listStyle(.insetGrouped)
        .refreshable { await load() }
        .task { await load() }
        .sheet(isPresented: $inviting) {
            InviteSheet(space: context.instance.id)
        }
    }

    private func personRow(_ p: PeopleListing.Person) -> some View {
        HStack(spacing: 10) {
            Text(p.initials)
                .font(.footnote.weight(.semibold))
                .foregroundStyle(Theme.ink)
                .frame(width: 30, height: 30)
                .background(Theme.hover, in: Circle())
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 6) {
                    Text(p.name).font(Theme.Fonts.body).foregroundStyle(Theme.ink).lineLimit(1)
                    if p.isMe { StatusPill("You", tone: .accent) }
                    if p.isAdmin { StatusPill("Admin", tone: .neutral) }
                }
                Text(personDetail(p)).font(Theme.Fonts.meta).foregroundStyle(Theme.muted).lineLimit(1)
            }
        }
    }

    private func personDetail(_ p: PeopleListing.Person) -> String {
        var parts = [PlatformFormat.count(p.passkeys.count, "passkey", "passkeys")]
        parts.append("last sign-in \(p.lastSignIn.map { PlatformFormat.day($0) } ?? "never")")
        if !p.apps.isEmpty { parts.append(PlatformFormat.count(p.apps.count, "app", "apps")) }
        return parts.joined(separator: " · ")
    }

    private func passkeyRow(
        _ key: PeopleListing.Passkey, of person: PeopleListing.Person, meAdmin: Bool
    ) -> some View {
        ListRow(
            title: key.name,
            subtitle: "Added \(PlatformFormat.day(key.createdAt)) · last used \(key.lastUsedAt.map { PlatformFormat.day($0) } ?? "never")"
        ) {
            if person.passkeys.count <= 1 {
                Text("Only passkey").font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            } else if person.isMe || meAdmin {
                Button("Remove…") { remove(key, of: person) }
                    .buttonStyle(RowButtonStyle(.danger))
            }
        }
    }

    /// One app acting for a person (or for no one). An app with one client disconnects it with
    /// `app-disconnect`; one with several expands to its clients, each disconnected on its own.
    /// `app-group-disconnect`, which disconnects every client at once, is the console's only: the
    /// server refuses it by bearer.
    @ViewBuilder
    private func appRow(_ a: PeopleListing.App, meAdmin: Bool) -> some View {
        if a.members.count > 1 {
            DisclosureGroup {
                ForEach(a.members) { m in
                    ListRow(title: m.name, subtitle: clientDetail(m, of: a)) {
                        if meAdmin {
                            Button("Disconnect…") { disconnect(m, of: a) }
                                .buttonStyle(RowButtonStyle(.danger))
                        }
                    }
                }
            } label: {
                ListRow(title: a.label, subtitle: appDetail(a))
            }
        } else {
            ListRow(title: a.label, subtitle: appDetail(a)) {
                if meAdmin, let m = a.members.first {
                    Button("Disconnect…") { disconnect(m, of: a) }
                        .buttonStyle(RowButtonStyle(.danger))
                }
            }
        }
    }

    private func appDetail(_ a: PeopleListing.App) -> String {
        var parts = [String]()
        if !a.kinds.isEmpty { parts.append(a.kindText) }
        parts.append(PlatformFormat.count(a.clients, "client", "clients"))
        parts.append(PlatformFormat.count(a.tokens, "token", "tokens"))
        parts.append("last active \(a.lastUsedAt.map { PlatformFormat.day($0) } ?? "never")")
        if !a.roles.isEmpty { parts.append(a.roles.map { $0.label.lowercased() }.joined(separator: ", ")) }
        return parts.joined(separator: " · ")
    }

    private func clientDetail(_ m: PeopleListing.Member, of a: PeopleListing.App) -> String {
        var parts = [PeopleListing.kindText(m.kind)]
        if let role = a.roleLabel(m.role) { parts.append(role.lowercased()) }
        if let host = m.redirectHost { parts.append(host) }
        parts.append(PlatformFormat.count(m.tokens, "token", "tokens"))
        parts.append("last active \(m.lastUsedAt.map { PlatformFormat.day($0) } ?? "never")")
        return parts.joined(separator: " · ")
    }

    private func remove(_ key: PeopleListing.Passkey, of person: PeopleListing.Person) {
        proposal.submit {
            CardProposal(space: context.instance.id, title: "Remove \(key.name) from \(person.name)",
                         why: "That device can no longer sign in or approve.", from: "Settings › Access › People",
                         writes: [CardWrite(action: "passkey-remove", target: .string(key.id))])
        }
    }

    private func disconnect(_ member: PeopleListing.Member, of app: PeopleListing.App) {
        proposal.submit {
            CardProposal(space: context.instance.id, title: "Disconnect \(app.members.count == 1 ? app.label : member.name)",
                         why: "Revokes the client's tokens and its link. Proxy tokens a person issued stay.",
                         from: "Settings › Access › People",
                         writes: [CardWrite(action: "app-disconnect", target: .string(member.id))])
        }
    }

    private func load() async {
        do {
            state = .loaded(PeopleListing(try await api.op("app_people")))
        } catch is CancellationError {
        } catch ConsoleError.signedOut {
        } catch {
            if state.value == nil { state = .failed(error.localizedDescription) }
        }
    }
}

/// Enter a name. The approved card reveals the invite once.
private struct InviteSheet: View {
    let space: String
    @State private var name = ""
    @State private var problem: String?
    var proposal = CardProposalFlow()

    var body: some View {
        ReviewForm(
            title: "Invite person",
            subtitle: "They register their own passkey from the link, which works once, within 15 minutes.",
            problem: problem ?? proposal.failure, working: proposal.working, review: review
        ) {
            FormField(label: "Name") {
                TextField("Their name", text: $name)
                    .textInputAutocapitalization(.words)
            }
        }
    }

    private func review() {
        let text = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else {
            problem = "Give them a name first."
            return
        }
        guard text.count <= 64 else {
            problem = "A name is at most 64 characters."
            return
        }
        problem = nil
        proposal.submit(inline: true) {
            CardProposal(space: space, title: "Invite person", from: "Settings › Access › People",
                         writes: [CardWrite(action: "invite", target: .string(text))])
        }
    }
}
