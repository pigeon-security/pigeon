import XCTest
@testable import Pigeon

/// The timeline's reads decoded from the console's recorded fixtures
/// (`src/capabilities/src/console/web/fixtures/timeline_*.json`, made-up data in the contract's
/// shape), read from the repository so they cannot drift, and the tolerance of every model to
/// fields it does not know and optional fields that are missing.
final class TimelineTests: XCTestCase {
    private static let fixtures = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()  // PigeonTests
        .deletingLastPathComponent()  // ios
        .deletingLastPathComponent()  // the repository
        .appendingPathComponent("src/capabilities/src/console/web/fixtures")

    private func fixture<T: Decodable>(_ name: String, as type: T.Type = T.self) throws -> T {
        let data = try Data(contentsOf: Self.fixtures.appendingPathComponent(name))
        return try JSONDecoder().decode(T.self, from: data)
    }

    private func decode<T: Decodable>(_ text: String, as type: T.Type = T.self) throws -> T {
        try JSONDecoder().decode(T.self, from: Data(text.utf8))
    }

    // MARK: timeline_list

    func testListFixtureDecodes() throws {
        let list: TimelineList = try fixture("timeline_list.json")
        XCTAssertEqual(list.instances, ["home", "docs", "notes", "blog"])
        XCTAssertNil(list.cursor)
        XCTAssertEqual(list.pinned.map(\.id), [
            "approval:crd_b2key00000000000001", "approval:crd_relink000000000000002",
            "approval:crd_dokey00000000000003", "approval:crd_fed00000000000000004",
            "approval:crd_ingest0000000000000005", "approval:crd_token000000000000006",
            "approval:apr-c0de", "landing:land-89", "agent_run:r-502",
        ])
        XCTAssertEqual(list.rows.count, 8)
        XCTAssertEqual(list.unavailable.first?.source, "ai_agents_status")

        let approval = try XCTUnwrap(list.pinned.first { $0.id == "approval:apr-c0de" })
        XCTAssertEqual(approval.timelineGroup, .appr)
        XCTAssertEqual(approval.statusTone, .warn)
        XCTAssertEqual(approval.approvalID, "apr-c0de")
        XCTAssertEqual(approval.facts, [TimelineFact(label: "Waiting", value: "6 min")])
        XCTAssertNil(approval.endedMs)
        XCTAssertEqual(approval.actions.map(\.action), ["approval-approve", "approval-deny"])
        XCTAssertEqual(approval.actions[0].target, .string("apr-c0de"))
        XCTAssertEqual(approval.actions[0].change, .null)
        XCTAssertTrue(approval.actions.allSatisfy(\.isInApp))

        let landing = try XCTUnwrap(list.pinned.first { $0.id == "landing:land-89" })
        XCTAssertEqual(landing.actions.first?.action, "land-cancel")
        XCTAssertEqual(landing.actions.first?.change, .object([:]))
        XCTAssertTrue(landing.actions.first?.destructive ?? false)

        let landed = try XCTUnwrap(list.rows.first { $0.id == "landing:land-88" })
        XCTAssertEqual(landed.children.map(\.kind), ["ci_job"])
        XCTAssertEqual(landed.links["commit"], "3f9c2ab")
        XCTAssertEqual(landed.usd, 0.02)
        XCTAssertNil(landed.approvedBy)

        let ingest = try XCTUnwrap(list.rows.first { $0.id == "ingest:run-a1b" })
        XCTAssertEqual(ingest.children.count, 1)
        XCTAssertEqual(ingest.approvedBy?.kind, "approval")
        // The ingest plan is the web console's own write; the app leaves it to the web.
        XCTAssertEqual(ingest.actions.first?.action, "data-ingest-plan")
        XCTAssertFalse(ingest.actions.first?.isInApp ?? true)

        // Release ids are the real form: `release-` and 43 characters.
        let release = "release-" + String(repeating: "b", count: 43)
        let rollback = try XCTUnwrap(list.rows.first { $0.id == "release:" + release })
        XCTAssertEqual(rollback.actions.first?.change["release"], .string(release))

        // Newest first.
        XCTAssertEqual(list.rows.map(\.atMs), list.rows.map(\.atMs).sorted(by: >))
    }

    func testListToleratesUnknownMissingAndBadRows() throws {
        let list: TimelineList = try decode(
            """
            {
              "from_ms": 1000, "to_ms": 2000, "next_field": {"a": 1},
              "rows": [
                {"id": "release:r-1", "group": "sites", "kind": "release", "instance": "demo",
                 "title": "Publish the demo site", "state": "live", "tone": "ok",
                 "started_ms": 1500, "at_ms": 1500, "facts": [["Files", 12], ["Note", null]],
                 "approved_by": {"id": "approval:a-1", "kind": "approval", "at_ms": 1400,
                                 "title": "Approve the demo", "approved_by": null},
                 "something_new": true},
                {"title": "a row with no id"},
                {"id": "ingest:x-1", "at_ms": 1200}
              ],
              "cursor": "c-2"
            }
            """)
        XCTAssertEqual(list.rows.map(\.id), ["release:r-1", "ingest:x-1"])
        XCTAssertEqual(list.pinned, [])
        XCTAssertEqual(list.instances, [])
        XCTAssertEqual(list.unavailable, [])
        XCTAssertEqual(list.cursor, "c-2")
        let release = list.rows[0]
        XCTAssertEqual(release.facts, [
            TimelineFact(label: "Files", value: "12"), TimelineFact(label: "Note", value: "—"),
        ])
        XCTAssertNil(release.subtitle)
        XCTAssertNil(release.endedMs)
        XCTAssertNil(release.usd)
        XCTAssertEqual(release.children, [])
        XCTAssertEqual(release.links, [:])
        XCTAssertEqual(release.approvedBy?.title, "Approve the demo")
        XCTAssertEqual(release.approvedBy?.approvalID, "a-1")
        let bare = list.rows[1]
        XCTAssertEqual(bare.title, "ingest:x-1")
        XCTAssertEqual(bare.statusTone, .neutral)
        XCTAssertNil(bare.timelineGroup)
    }

    func testEmptyCursorIsTheLastPage() throws {
        let list: TimelineList = try decode(#"{"rows": [], "cursor": ""}"#)
        XCTAssertNil(list.cursor)
    }

    // MARK: timeline_summary

    func testSummaryFixtureDecodes() throws {
        let s: TimelineSummary = try fixture("timeline_summary.json")
        XCTAssertEqual(s.range, "7d")
        XCTAssertEqual(s.days.count, 7)
        XCTAssertEqual(s.days.first, "2026-11-25")
        XCTAssertEqual(s.activity(.sites).count, 3)
        XCTAssertEqual(s.activity(.sites).events.count, 3)
        XCTAssertEqual(s.activity(.platform).spans.count, 5)
        XCTAssertNil(s.activity(.platform).spans.first { $0.id == "landing:land-89" }?.endMs)
        XCTAssertEqual(s.activity(.appr).count, 2)
        let cost = try XCTUnwrap(s.cost)
        XCTAssertEqual(cost.total, 19.74, accuracy: 0.0001)
        XCTAssertEqual(cost.storedFrom, "2026-11-02")
        XCTAssertEqual(cost.byGroup["platform"]?.total ?? 0, 16.41, accuracy: 0.0001)
        XCTAssertEqual(cost.on("2026-11-30", .data), 2.28, accuracy: 0.0001)
        XCTAssertEqual(cost.on("2026-11-30", .appr), 0)
        XCTAssertEqual(cost.modelCost, "excluded")
        XCTAssertFalse(cost.perSpace)
        XCTAssertEqual(s.unavailable.first?.source, "model cost")
    }

    func testSummaryToleratesMissingParts() throws {
        let s: TimelineSummary = try decode(
            """
            {"range": "1d", "groups": {"data": {"spans": [{"id": "ingest:a", "start_ms": 5}]},
             "sites": "not an object"},
             "cost": {"by_group": {"sites": {"by_day": {"2026-12-01": 0.5}}}}}
            """)
        XCTAssertEqual(s.days, [])
        XCTAssertEqual(s.activity(.data).count, 1)
        XCTAssertEqual(s.activity(.sites).count, 0)
        XCTAssertEqual(s.activity(.platform).count, 0)
        let cost = try XCTUnwrap(s.cost)
        XCTAssertEqual(cost.total, 0.5, accuracy: 0.0001)
        XCTAssertEqual(cost.byGroup["sites"]?.total ?? 0, 0.5, accuracy: 0.0001)
        XCTAssertEqual(cost.modelCost, "excluded")
    }

    // MARK: capability_areas and app_area_plan

    /// The recorded manifests decode, with or without `capability_areas` (slice D adds them).
    func testManifestFixturesDecode() throws {
        for name in ["console_manifest.json", "console_manifest.docs.json", "console_manifest.home.json"] {
            let m: ConsoleManifest = try fixture(name)
            XCTAssertFalse(m.areas.isEmpty, name)
            XCTAssertTrue(m.capabilityAreas.allSatisfy { !$0.id.isEmpty }, name)
        }
        let bare: ConsoleManifest = try decode(
            #"{"instance": {"id": "demo"}, "areas": [], "capability_areas": "not a list"}"#)
        XCTAssertEqual(bare.capabilityAreas, [])
        XCTAssertEqual(bare.instance.title, "demo")
    }

    func testCapabilityAreasDecode() throws {
        let m: ConsoleManifest = try decode(
            """
            {"instance": {"id": "demo", "title": "Demo", "home": true},
             "areas": [{"id": "overview", "title": "Overview"}],
             "capability_areas": [
               {"id": "site", "title": "Site", "home_only": false, "switchable": true,
                "state": "partial",
                "sections": [{"title": null, "parts": [
                  {"name": "publishing", "title": "Publishing", "on": true, "can_enable": true},
                  {"name": "redirects", "title": "Redirects", "on": false, "can_enable": true}]}]},
               {"id": "platform", "title": "Platform", "home_only": true, "switchable": false,
                "state": "on",
                "sections": [{"title": "Keys & tokens", "parts": [
                  {"name": "secrets", "title": "Secrets", "on": true, "can_enable": false}]}]},
               {"title": "an area with no id"}
             ]}
            """)
        XCTAssertEqual(m.capabilityAreas.map(\.id), ["site", "platform"])
        let site = try XCTUnwrap(m.capabilityArea("site"))
        XCTAssertEqual(site.parts.map(\.name), ["publishing", "redirects"])
        XCTAssertFalse(site.isOn)
        XCTAssertFalse(site.isOff)
        XCTAssertNil(site.sections.first?.title)
        let platform = try XCTUnwrap(m.capabilityArea("platform"))
        XCTAssertTrue(platform.homeOnly)
        XCTAssertFalse(platform.switchable)
        XCTAssertEqual(platform.sections.first?.title, "Keys & tokens")
        XCTAssertEqual(SettingsAreas.visible(m).map(\.id), ["site", "platform"])
    }

    func testAreaStateIsDerivedWhenMissing() throws {
        let area: CapabilityArea = try decode(
            """
            {"id": "code", "sections": [{"parts": [
              {"name": "source", "on": false}, {"name": "ci", "on": false}]}]}
            """)
        XCTAssertEqual(area.title, "Code")
        XCTAssertTrue(area.isOff)
        XCTAssertTrue(area.switchable)
        XCTAssertEqual(area.parts.map(\.title), ["source", "ci"])
    }

    func testAreaPlanLinesAndChange() throws {
        let plan: AreaPlan = try decode(
            """
            {"instance": "demo", "version": 4, "record": "{\\"id\\":\\"demo\\"}", "digest": "d-1",
             "diff": [{"op": "add", "text": "redirects: {}"}, {"op": "remove", "text": "x: 1"},
                      {"op": "unknown", "text": "a note"}]}
            """)
        XCTAssertEqual(plan.lines, [
            .note("record version 4 → 5"), .add("redirects: {}"), .remove("x: 1"), .note("a note"),
        ])
        XCTAssertEqual(plan.putChange, ["record": "{\"id\":\"demo\"}", "digest": "d-1"])
    }

    // MARK: Days

    func testRowsSplitByLocalDayNewestFirst() throws {
        let list: TimelineList = try fixture("timeline_list.json")
        let days = TimelineDay.split(list.rows)
        XCTAssertEqual(days.flatMap(\.rows).map(\.id), list.rows.map(\.id))
        XCTAssertEqual(Set(days.map(\.id)).count, days.count)
        XCTAssertFalse(days.first?.note.isEmpty ?? true)
    }
}
