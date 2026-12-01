import XCTest
@testable import Pigeon

final class TabLayoutTests: XCTestCase {
    private func areas(_ ids: String...) -> [Area] { ids.map { Area(id: $0, title: $0) } }

    func testDefaultsPinTheFirstThreeAreas() {
        let layout = TabLayout.defaults(for: areas("access", "overview", "site", "source", "email"))
        XCTAssertEqual(layout.pinned, ["access", "overview", "site"])
        XCTAssertEqual(layout.overflow, ["source", "email"])
    }

    func testDefaultsWithFewAreasPinThemAll() {
        let layout = TabLayout.defaults(for: areas("access", "site"))
        XCTAssertEqual(layout.pinned, ["access", "site"])
        XCTAssertEqual(layout.overflow, [])
    }

    func testResolvedDropsAreasTheManifestLacksAndAppendsNewOnes() {
        let stored = TabLayout(pinned: ["site", "platform", "access"], overflow: ["email", "storage"])
        let layout = stored.resolved(for: areas("access", "site", "email", "metrics"))
        XCTAssertEqual(layout.pinned, ["site", "access"])
        XCTAssertEqual(layout.overflow, ["email", "metrics"])
    }

    func testResolvedFallsBackToDefaultsWhenNothingPinnedIsLeft() {
        let stored = TabLayout(pinned: ["platform"], overflow: ["access"])
        let layout = stored.resolved(for: areas("access", "overview", "site", "email"))
        XCTAssertEqual(layout, TabLayout.defaults(for: areas("access", "overview", "site", "email")))
    }

    func testResolvedRemovesDuplicatesAndCapsTheBar() {
        let stored = TabLayout(pinned: ["a", "a", "b", "c", "d"], overflow: ["b", "e"])
        let layout = stored.resolved(for: areas("a", "b", "c", "d", "e"))
        XCTAssertEqual(layout.pinned, ["a", "b", "c"])
        XCTAssertEqual(layout.overflow, ["e", "d"])
    }

    func testPinIsRefusedWhenTheBarIsFull() {
        var layout = TabLayout(pinned: ["a", "b", "c"], overflow: ["d"])
        layout.pin("d")
        XCTAssertEqual(layout.pinned, ["a", "b", "c"])
        XCTAssertEqual(layout.overflow, ["d"])
    }

    func testPinAppendsToTheBar() {
        var layout = TabLayout(pinned: ["a"], overflow: ["b", "c"])
        layout.pin("c")
        XCTAssertEqual(layout.pinned, ["a", "c"])
        XCTAssertEqual(layout.overflow, ["b"])
    }

    func testUnpinMovesToTheTopOfMoreAndKeepsOneInTheBar() {
        var layout = TabLayout(pinned: ["access", "site"], overflow: ["email"])
        layout.unpin("access")
        XCTAssertEqual(layout.pinned, ["site"])
        XCTAssertEqual(layout.overflow, ["access", "email"])
        layout.unpin("site")
        XCTAssertEqual(layout.pinned, ["site"])
    }

    func testMovedMatchesListOnMove() {
        XCTAssertEqual(TabLayout.moved(["a", "b", "c"], from: [0], to: 3), ["b", "c", "a"])
        XCTAssertEqual(TabLayout.moved(["a", "b", "c"], from: [2], to: 0), ["c", "a", "b"])
        XCTAssertEqual(TabLayout.moved(["a", "b", "c"], from: [0], to: 2), ["b", "a", "c"])
        XCTAssertEqual(TabLayout.moved(["a", "b", "c"], from: [1], to: 1), ["a", "b", "c"])
        XCTAssertEqual(TabLayout.moved(["a", "b", "c"], from: [7], to: 0), ["a", "b", "c"])
    }

    @MainActor
    func testStoreKeepsOneLayoutPerInstance() throws {
        let suite = "TabLayoutTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let all = areas("access", "overview", "site", "source")

        let store = TabLayoutStore(defaults: defaults)
        store.update("one", areas: all) { $0.unpin("access") }
        XCTAssertEqual(store.layout(for: "one", areas: all).pinned, ["overview", "site"])
        XCTAssertEqual(store.layout(for: "two", areas: all).pinned, ["access", "overview", "site"])

        let reopened = TabLayoutStore(defaults: defaults)
        XCTAssertEqual(reopened.layout(for: "one", areas: all).pinned, ["overview", "site"])
        reopened.reset("one")
        XCTAssertEqual(reopened.layout(for: "one", areas: all).pinned, ["access", "overview", "site"])
    }
}
