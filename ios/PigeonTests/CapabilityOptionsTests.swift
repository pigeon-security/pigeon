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
        XCTAssertEqual(list.capabilities.count, 10)
        let digitalocean = try XCTUnwrap(list.capabilities.first { $0.name == "digitalocean" })
        XCTAssertEqual(digitalocean.summary, "team-7f3a2c · ams3")
        XCTAssertEqual(digitalocean.attention, OptionsAttention(tone: "warn", text: "Compute token missing"))
        let data = try XCTUnwrap(list.capabilities.first { $0.name == "data" })
        XCTAssertEqual(data.alsoRemoves, ["data-ingest"])
        let jobs = try XCTUnwrap(list.capabilities.first { $0.name == "jobs" })
        XCTAssertFalse(jobs.on)
        XCTAssertTrue(jobs.canEnable)
        XCTAssertNil(jobs.needs.first?.capability)
        XCTAssertEqual(jobs.needs.first?.why, "A linked account with an audit bucket.")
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
        XCTAssertEqual(rows.columns[2].choices.map(\.json), [301, 302, 307, 308])
        XCTAssertTrue(rows.columns[2].choices[0].matches(rows.value[0]["status"]))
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
        XCTAssertEqual(creds.map(\.state), ["verified", "saved", "missing"])
        XCTAssertEqual(creds[0].expiresMs, 1_803_513_600_000)
        XCTAssertEqual(creds[0].set?.target["team_id"], "team-7f3a2c")
        XCTAssertEqual(creds[0].set?.change, .null)
        XCTAssertEqual(creds[0].verify?.op, "digitalocean_verify")
        XCTAssertEqual(creds[1].input, OptionsInput(kind: "pair", sep: ":", first: "Access key", second: "Secret key"))
        XCTAssertNil(creds[2].verify)
        guard case .planned(let p) = try XCTUnwrap(d.checks.first) else { return XCTFail("not planned") }
        XCTAssertEqual(p.state, "unavailable")
        XCTAssertEqual(p.note, "Set the compute token first.")
        XCTAssertNil(p.start)
        XCTAssertEqual(p.facts.pairs.count, 4)
        XCTAssertEqual(p.status.op, "digitalocean_droplet_status")
    }

    func testDataIngestDecodes() throws {
        let d = try drawer("data-ingest")
        guard case .collection(let c) = try XCTUnwrap(d.connections.first) else { return XCTFail("not a collection") }
        XCTAssertEqual(c.recordPath, "data.ingest.connections")
        XCTAssertEqual(c.noun, "bucket connection")
        XCTAssertEqual(c.item.map(\.path), ["provider", "region", "bucket", "prefix"])
        XCTAssertEqual(c.items.map(\.key), ["archive", "photos"])
        XCTAssertEqual(c.items[1].credentials.first?.state, "needs_action")
        XCTAssertEqual(c.items[1].credentials.first?.action, "Scope changed. Replace the key.")
        XCTAssertEqual(c.items[0].credentials.first?.set?.target["generation"], "g2")
        guard case .read(let id, _, let read) = try XCTUnwrap(d.checks.first) else { return XCTFail("not a read") }
        XCTAssertEqual(id, "runs")
        XCTAssertEqual(read.op, "jobs_list")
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
        // `data` is recorded without on_kind, enable or also_remove_fields: the app falls back.
        let d = try drawer("data")
        XCTAssertNil(d.onKind)
        XCTAssertNil(d.enable)
        XCTAssertNil(d.danger.alsoRemoveFields)
        XCTAssertEqual(d.danger.alsoRemoves, ["data-ingest", "data-email"])
    }
}
