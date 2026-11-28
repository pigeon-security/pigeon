import XCTest
@testable import Pigeon

/// The capability-options answers decoded from the console's recorded fixtures
/// (`src/capabilities/src/console/web/fixtures/`), read from the repository so they cannot
/// drift from the contract, and the record edits the Manage screen makes with them.
final class CapabilityOptionsTests: XCTestCase {
    private static let fixtures = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()  // PigeonTests
        .deletingLastPathComponent()  // ios
        .deletingLastPathComponent()  // the repository
        .appendingPathComponent("src/capabilities/src/console/web/fixtures")

    private func fixture<T: Decodable>(_ name: String, as type: T.Type = T.self) throws -> T {
        let data = try Data(contentsOf: Self.fixtures.appendingPathComponent(name))
        return try JSONDecoder().decode(T.self, from: data)
    }

    private func drawer(_ capability: String) throws -> OptionsDrawer {
        try fixture("capability_options.\(capability).json")
    }

    // MARK: Decoding

    func testListDecodes() throws {
        let list: OptionsList = try fixture("capabilities_options.json")
        XCTAssertEqual(list.instance, "docs")
        XCTAssertEqual(list.version, 4)
        XCTAssertEqual(list.capabilities.count, 12)
        let digitalocean = try XCTUnwrap(list.capabilities.first { $0.name == "digitalocean" })
        XCTAssertEqual(digitalocean.summary, "team-7f3a2c · ams3")
        XCTAssertEqual(digitalocean.attention?.tone, "warn")
        XCTAssertEqual(digitalocean.attention?.text, "The Spaces source changed. Replace the Spaces key.")
        let data = try XCTUnwrap(list.capabilities.first { $0.name == "data" })
        XCTAssertEqual(data.alsoRemoves, ["data-email"])
        let ci = try XCTUnwrap(list.capabilities.first { $0.name == "ci" })
        XCTAssertFalse(ci.on)
        XCTAssertFalse(ci.canEnable)
        XCTAssertNil(ci.needs.first?.capability)
        XCTAssertEqual(ci.needs.first?.why, "Needs a home-account Artifacts repository.")
    }

    func testRedirectsDecodes() throws {
        let d = try drawer("redirects")
        XCTAssertEqual(d.field, "network.redirects")
        XCTAssertEqual(d.facts.pairs.first?.0, "Served by")
        XCTAssertEqual(d.save?.action, "instance-put")
        XCTAssertEqual(d.save?.target, "docs")
        XCTAssertEqual(d.save?.change, .null)
        let rows = try XCTUnwrap(d.settings.first)
        XCTAssertEqual(rows.kind, "rows")
        XCTAssertEqual(rows.path, "")
        XCTAssertEqual(rows.key, "host")
        XCTAssertEqual(rows.max, 20)
        XCTAssertEqual(rows.columns.map(\.path), ["host", "to", "status", "keep_path"])
        XCTAssertEqual(rows.columns[2].choices.map(\.value), ["301", "302", "307", "308"])
        // 301 is the record's default, written as absent.
        XCTAssertEqual(rows.columns[2].choices.map(\.json), [.null, 302, 307, 308])
        XCTAssertNil(rows.columns[2].choices[0].recordValue)
        XCTAssertTrue(rows.columns[2].choices[0].matches(rows.value[0]["status"]))
        XCTAssertTrue(rows.columns[2].choices[0].matches(.null))
        XCTAssertTrue(rows.columns[2].choices[1].matches(rows.value[1]["status"]))
        XCTAssertEqual(rows.value.items.count, 2)
        XCTAssertTrue(d.danger.canDisable)
        XCTAssertEqual(d.onKind, "non_empty")
        XCTAssertEqual(d.enable, Optional<JSON>.none)
        XCTAssertEqual(d.danger.alsoRemoveFields, [])
    }

    func testDigitalOceanDecodes() throws {
        let d = try drawer("digitalocean")
        XCTAssertEqual(d.settings.map(\.recordPath), [
            "cloud.digitalocean.team_id", "cloud.digitalocean.spaces.region",
            "cloud.digitalocean.spaces.bucket", "cloud.digitalocean.spaces.prefix",
            "cloud.digitalocean.droplet_health",
        ])
        let creds = d.connections.compactMap { c -> OptionsCredential? in
            if case .credential(let x) = c { return x }
            return nil
        }
        XCTAssertEqual(creds.map(\.state), ["verified", "needs_action", "missing"])
        XCTAssertNil(creds[0].expiresMs)
        XCTAssertEqual(creds[0].set?.target["team_id"], "team-7f3a2c")
        XCTAssertEqual(creds[0].set?.change, .null)
        XCTAssertEqual(creds[0].verify?.op, "digitalocean_verify")
        XCTAssertEqual(creds[1].input, OptionsInput(kind: "pair", sep: ":", first: "Access key ID", second: "Secret access key"))
        XCTAssertNil(creds[2].verify)
        guard case .planned(let p) = try XCTUnwrap(d.checks.first) else { return XCTFail("not planned") }
        XCTAssertEqual(p.state, "unavailable")
        XCTAssertEqual(p.note, "Set the compute token first.")
        XCTAssertNil(p.start)
        XCTAssertEqual(p.facts.pairs.first?.0, "Region")
        XCTAssertEqual(p.status.op, "digitalocean_droplet_status")
    }

    func testDataIngestDecodes() throws {
        let d = try drawer("data-ingest")
        guard case .collection(let c) = try XCTUnwrap(d.connections.first) else { return XCTFail("not a collection") }
        XCTAssertEqual(c.recordPath, "data.ingest.connections")
        XCTAssertEqual(c.noun, "bucket connection")
        XCTAssertEqual(Array(c.item.map(\.path).prefix(4)), ["provider", "region", "bucket", "prefix"])
        let photos = try XCTUnwrap(c.items.first { $0.key == "photos" })
        XCTAssertEqual(photos.credentials.first?.state, "needs_action")
        XCTAssertEqual(photos.credentials.first?.action, "Scope changed. Replace the key.")
        let archive = try XCTUnwrap(c.items.first { $0.key == "archive" })
        XCTAssertEqual(archive.credentials.first?.set?.target["generation"], "g2")
        // A credential that cannot be set yet has no write.
        XCTAssertNil(archive.credentials.last?.set)
        guard case .read(let id, _, let read, let auto) = try XCTUnwrap(d.checks.first) else { return XCTFail("not a read") }
        XCTAssertEqual(id, "runs")
        XCTAssertEqual(read.op, "jobs_list")
        XCTAssertFalse(auto)
        XCTAssertEqual(read.args, ["instance": "docs"])
    }

    func testSourceDeclaresNothing() throws {
        let d = try drawer("source")
        XCTAssertFalse(d.declared)
        XCTAssertTrue(d.settings.isEmpty)
        XCTAssertTrue(d.connections.isEmpty)
        XCTAssertTrue(d.checks.isEmpty)
        XCTAssertEqual(d.danger.effect, "Stops reading the repository's files.")
        XCTAssertEqual(d.onKind, "state")
        XCTAssertEqual(d.enable, ["state": "enabled"])
    }

    // MARK: Editing

    func testRowsRoundTripAsListAndMap() {
        let list: JSON = [["host": "a.example", "to": "https://b/"]]
        XCTAssertEqual(OptionsEdit.rowsValue(OptionsEdit.rows(list, map: false, key: "host"), map: false, key: "host"), list)
        let map: JSON = ["docs": ["allow": ["site"]], "blog": ["allow": []]]
        let rows = OptionsEdit.rows(map, map: true, key: "site")
        XCTAssertEqual(rows.map { $0["site"] }, ["blog", "docs"])
        XCTAssertEqual(OptionsEdit.rowsValue(rows, map: true, key: "site"), map)
        XCTAssertNil(OptionsEdit.rowsValue([], map: false, key: nil))
    }

    func testEditingARedirectChangesOnlyItsRecordPath() throws {
        let d = try drawer("redirects")
        let s = try XCTUnwrap(d.settings.first)
        let record: JSON = ["id": "docs", "version": 4, "network": ["redirects": s.value]]
        var rows = OptionsEdit.rows(OptionsEdit.value(record, s.recordPath), map: s.map, key: s.key)
        rows[0] = OptionsEdit.row(rows[0], "status", "308")
        let next = OptionsEdit.setting(record, s.recordPath, OptionsEdit.rowsValue(rows, map: false, key: "host"), keep: d.field)
        let changes = RecordDiff.changes(record, next)
        XCTAssertEqual(changes.map(\.path), ["network.redirects"])
        XCTAssertNil(OptionsEdit.problem(s, OptionsEdit.value(next, s.recordPath)))
    }

    func testRemovingALastValuePrunesItsEmptyObjectButKeepsTheField() {
        let record: JSON = ["cloud": ["digitalocean": ["team_id": "t", "spaces": ["prefix": "p/"]]]]
        let next = OptionsEdit.setting(record, "cloud.digitalocean.spaces.prefix", nil, keep: "cloud.digitalocean")
        XCTAssertEqual(next, ["cloud": ["digitalocean": ["team_id": "t"]]])
        let field = OptionsEdit.setting(["data": ["ingest": ["x": true]]], "data.ingest.x", nil, keep: "data.ingest")
        XCTAssertEqual(field, ["data": ["ingest": [:]]])
    }

    func testEnablingAnEntryAndAProfile() {
        let record: JSON = ["id": "docs"]
        XCTAssertEqual(OptionsEdit.enabling(record, field: "data.ingest", settings: []), ["id": "docs", "data": ["ingest": [:]]])
        XCTAssertEqual(OptionsEdit.enabling(record, field: "capabilities.secrets", settings: []), ["id": "docs", "capabilities": ["secrets": [:]]])
        XCTAssertEqual(
            OptionsEdit.enabling(["repo": ["source": ["state": "disabled"]]], field: "repo.source", settings: []),
            ["repo": ["source": ["state": "enabled"]]])
    }

    func testEnablingARowsCapabilityWaitsForItsFirstRow() throws {
        let s = try XCTUnwrap(drawer("redirects").settings.first)
        XCTAssertEqual(OptionsEdit.enabling(["id": "docs"], field: "network.redirects", settings: [s]), ["id": "docs"])
    }

    func testDisablingRemovesEachField() {
        let record: JSON = ["id": "docs", "data": ["ingest": [:], "email": ["to": "x"]], "cloud": ["gateway": [:]]]
        XCTAssertEqual(OptionsEdit.disabling(record, fields: ["data", "cloud.gateway"]), ["id": "docs"])
    }

    func testPatternsAndRequiredSettings() throws {
        let d = try drawer("digitalocean")
        let team = d.settings[0]
        XCTAssertNil(OptionsEdit.problem(team, "team-7f3a2c"))
        XCTAssertNotNil(OptionsEdit.problem(team, "team 7f"))
        XCTAssertEqual(OptionsEdit.problem(team, .null), "Fill in digitalocean team id.")
        XCTAssertNil(OptionsEdit.problem(d.settings[1], .null))
        XCTAssertNotNil(OptionsEdit.problem(d.settings[1], "amsterdam"))
        let host = try XCTUnwrap(drawer("redirects").settings.first?.columns.first)
        XCTAssertTrue(OptionsEdit.matches("www.docs.example.org", host.pattern))
        XCTAssertFalse(OptionsEdit.matches("not a host", host.pattern))
    }

    func testSaveChangeMergesChosenChoices() {
        let record: JSON = ["id": "docs"]
        let change = OptionsEdit.saveChange(record, choices: [["jobs_audit": "create"]])
        XCTAssertEqual(change["jobs_audit"], "create")
        XCTAssertEqual(change["record"], .string(record.compactText))
    }

    func testCredentialValueJoinsAPair() throws {
        let pair = OptionsInput(kind: "pair", sep: ":", first: "Key ID", second: "Secret")
        XCTAssertEqual(try OptionsEdit.credentialValue(pair, first: " id ", second: "s"), ["value": "id:s"])
        XCTAssertThrowsError(try OptionsEdit.credentialValue(pair, first: "id", second: ""))
        let single = OptionsInput(kind: "single", sep: nil, first: nil, second: nil)
        XCTAssertEqual(try OptionsEdit.credentialValue(single, first: "tok", second: ""), ["value": "tok"])
    }

    func testItemsInAMapOrAList() {
        let map: JSON = ["archive": ["bucket": "a"]]
        XCTAssertEqual(OptionsEdit.itemValue(map, key: "archive"), ["bucket": "a"])
        XCTAssertEqual(OptionsEdit.settingItem(map, key: "photos", ["bucket": "p"]), ["archive": ["bucket": "a"], "photos": ["bucket": "p"]])
        XCTAssertNil(OptionsEdit.settingItem(map, key: "archive", nil))
        let list: JSON = [["name": "archive", "bucket": "a"]]
        XCTAssertEqual(OptionsEdit.itemValue(list, key: "archive")["bucket"], "a")
        XCTAssertEqual(OptionsEdit.settingItem(list, key: "archive", ["bucket": "b"]), [["name": "archive", "bucket": "b"]])
    }

    func testAChoiceWritesItsJSONAndIsShownByValue() throws {
        let text = #"[{"value":"308","label":"308","json":308},{"value":"none","label":"None","json":null},{"value":"a","label":"A"}]"#
        let choices = try JSONDecoder().decode([OptionsChoice].self, from: Data(text.utf8))
        XCTAssertEqual(choices[0].json, .number(308))
        XCTAssertEqual(choices[0].recordValue, .number(308))
        XCTAssertTrue(choices[0].matches(.number(308)))
        XCTAssertFalse(choices[0].matches("301"))
        XCTAssertEqual(choices[1].json, .null)
        XCTAssertNil(choices[1].recordValue)
        XCTAssertNil(choices[2].json)
        XCTAssertEqual(choices[2].recordValue, "a")
        XCTAssertTrue(choices[2].matches("a"))
    }

    func testEnablingFollowsTheDrawersOnKindAndEnable() throws {
        let source = try drawer("source")
        XCTAssertEqual(
            OptionsEdit.enabling(
                ["repo": ["source": ["state": "disabled", "path": "docs/"]]], field: source.field,
                settings: source.settings, onKind: source.onKind, enable: source.enable),
            ["repo": ["source": ["state": "enabled", "path": "docs/"]]])
        let ingest = try drawer("data-ingest")
        XCTAssertEqual(ingest.enable, [:])
        XCTAssertEqual(
            OptionsEdit.enabling(["id": "docs"], field: ingest.field, settings: ingest.settings,
                                 onKind: ingest.onKind, enable: ingest.enable),
            ["id": "docs", "data": ["ingest": [:]]])
        let redirects = try drawer("redirects")
        XCTAssertEqual(
            OptionsEdit.enabling(["id": "docs"], field: redirects.field, settings: redirects.settings,
                                 onKind: redirects.onKind, enable: redirects.enable),
            ["id": "docs"])
    }

    func testADrawerWithoutTheNewFieldsStillDecodes() throws {
        // An older server sends no on_kind, enable or also_remove_fields: the app falls back.
        let data = try Data(contentsOf: Self.fixtures.appendingPathComponent("capability_options.data.json"))
        guard var o = try JSONDecoder().decode(JSON.self, from: data).object else { return XCTFail("not an object") }
        o.removeValue(forKey: "on_kind")
        o.removeValue(forKey: "enable")
        if var danger = o["danger"]?.object {
            danger.removeValue(forKey: "also_remove_fields")
            o["danger"] = .object(danger)
        }
        let d = try JSON.object(o).decode(OptionsDrawer.self)
        XCTAssertNil(d.onKind)
        XCTAssertNil(d.enable)
        XCTAssertNil(d.danger.alsoRemoveFields)
        XCTAssertFalse(d.danger.alsoRemoves.isEmpty)
        // With the fields, Disable gets one record field per capability it also removes.
        let full = try drawer("data")
        XCTAssertEqual(full.danger.alsoRemoveFields?.count, full.danger.alsoRemoves.count)
    }

    // MARK: Follow-up kinds (modes, multi, auto reads, unavailable)

    private func modes(_ d: OptionsDrawer) throws -> OptionsSetting {
        try XCTUnwrap(d.settings.first { $0.kind == "modes" })
    }

    func testModesDecode() throws {
        let d = try drawer("data")
        let s = try modes(d)
        XCTAssertEqual(s.value, "mint")
        XCTAssertEqual(s.fields, ["multipart_mint", "multipart_publisher"])
        XCTAssertEqual(s.choices.map(\.value), ["off", "mint", "own"])
        XCTAssertEqual(s.choices.map(\.json), [.null, .null, .null])
        XCTAssertNotNil(s.choices[0].hint)
        XCTAssertEqual(s.choices[1].writes?.map(\.json), [true, .null])
        XCTAssertEqual(s.choices[2].writes?.map(\.recordPath), ["data.multipart_mint", "data.multipart_publisher"])
        XCTAssertEqual(s.choices[2].credentials, ["multipart"])
        XCTAssertNil(s.choices[1].credentials)
        XCTAssertNil(s.choices[2].why)
        XCTAssertEqual(OptionsEdit.modeCredentials(d.settings), ["multipart"])
    }

    func testChoosingAModeWritesEveryField() throws {
        let d = try drawer("data")
        let s = try modes(d)
        let minted: JSON = ["id": "docs", "data": ["placement": "inline", "multipart_mint": true]]
        XCTAssertEqual(OptionsEdit.mode(s, in: minted)?.value, "mint")
        let own = OptionsEdit.choosing(s.choices[2], in: minted, keep: d.field)
        XCTAssertEqual(own["data"]["multipart_mint"], .null)
        XCTAssertEqual(own["data"]["multipart_publisher"], s.choices[2].writes?[1].json)
        XCTAssertEqual(own["data"]["placement"], "inline")
        XCTAssertEqual(OptionsEdit.mode(s, in: own)?.value, "own")
        let off = OptionsEdit.choosing(s.choices[0], in: own, keep: d.field)
        XCTAssertEqual(off, ["id": "docs", "data": ["placement": "inline"]])
        XCTAssertEqual(OptionsEdit.mode(s, in: off)?.value, "off")
    }

    func testMultiChoosesAndWritesAnArray() throws {
        let d = try drawer("mcp-federation")
        let tools = try XCTUnwrap(d.settings.first?.columns.first { $0.kind == "multi" })
        let row = try XCTUnwrap(d.settings.first?.value[0])
        XCTAssertEqual(OptionsEdit.chosen(tools, row["tools"]), ["digitalocean_droplet_status"])
        XCTAssertEqual(
            OptionsEdit.multiValue(tools, ["digitalocean_droplet_jobs", "digitalocean_droplet_status"]),
            ["digitalocean_droplet_status", "digitalocean_droplet_jobs"])
        XCTAssertNil(OptionsEdit.multiValue(tools, []))
        XCTAssertNil(OptionsEdit.problem(tools, row["tools"]))
    }

    func testAnAutoReadCheckDecodes() throws {
        let d = try drawer("site_passkeys")
        guard case .read(let id, let label, let read, let auto) = try XCTUnwrap(d.checks.first) else {
            return XCTFail("not a read")
        }
        XCTAssertEqual(id, "visitors:docs:docs.example.dev")
        XCTAssertEqual(label, "Visitors of docs.example.dev")
        XCTAssertEqual(read.op, "app_site_visitors")
        XCTAssertEqual(read.args["host"], "docs.example.dev")
        XCTAssertTrue(auto)
        let answer: JSON = ["visitors": [["id": "v1", "name": "Ann", "enrolled": true]], "can_invite": true]
        XCTAssertEqual(OptionsEdit.summary(answer), "1 visitor: Ann")
    }

    func testAnUnavailableSettingDecodesAndIsNotChecked() throws {
        let text = #"{"path":"audit_bucket","record_path":"jobs.audit_bucket","label":"Audit bucket","hint":"","kind":"choice","mono":false,"pattern":null,"max":0,"optional":false,"shown_if":null,"shown":true,"value":null,"choices":[],"key":null,"map":false,"columns":[],"unavailable":"Only an operator may choose."}"#
        let s = try JSONDecoder().decode(OptionsSetting.self, from: Data(text.utf8))
        XCTAssertEqual(s.unavailable, "Only an operator may choose.")
        XCTAssertNil(s.fields)
        XCTAssertTrue(OptionsEdit.problems([s], field: "jobs", in: ["id": "docs"]).isEmpty)
    }

    func testAnUnknownKindIsNeverChecked() throws {
        let text = #"{"path":"x","record_path":"data.x","label":"X","hint":"","kind":"future","mono":false,"pattern":null,"max":0,"optional":false,"shown_if":null,"shown":true,"value":null,"choices":[],"key":null,"map":false,"columns":[]}"#
        let s = try JSONDecoder().decode(OptionsSetting.self, from: Data(text.utf8))
        XCTAssertNil(OptionsEdit.problem(s, .null))
        XCTAssertTrue(OptionsEdit.problems([s], field: "data", in: ["data": [:]]).isEmpty)
    }
}
