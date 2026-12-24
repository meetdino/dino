import AppKit
import SwiftUI
import XCTest
@testable import Dino

private func session(_ id: String, _ name: String, agent: String, cwd: String = "/code/acme-api", _ extra: [String: Any] = [:]) -> SessionInfo {
    var json: [String: Any] = [
        "id": id, "name": name, "agent_id": agent, "exited": false, "bells": 0, "requests": 0,
        "in_flight": 0, "input_tokens": 0, "output_tokens": 0, "cwd": cwd,
    ]
    json.merge(extra) { $1 }
    return try! JSONDecoder().decode(SessionInfo.self, from: JSONSerialization.data(withJSONObject: json))
}

/// Two shells, three agents (one answered by a fallback, one with subagents running), and a split
/// of the second shell with the second agent.
private let shells = [
    session("sh1", "zsh", agent: "shell"),
    session("sh2", "zsh", agent: "shell", cwd: "/code/handbook"),
]
private let agents = [
    session("a1", "Harbor rewrite", agent: "claude", ["tasks": ["todos": [], "subagents": [["id": "t1", "running": true, "started": 0]], "background": []]]),
    session("a2", "Docs", agent: "codex", cwd: "/code/handbook"),
    session("a3", "Fix CI", agent: "claude", ["fallback": [
        "provider": "plan-zai", "name": "Z.ai", "model": "glm-5", "from": "Claude", "reason": "limit",
        "said": "You've hit your limit", "since": 1_700_000_000,
    ]]),
]
private let mixed = SplitTree(root: .split(.init(vertical: false, ratio: 0.5, first: .pane("sh2"), second: .pane("a2"))))

@MainActor
private func fixture(selected: String) -> DinoModel {
    let model = DinoModel()
    model.sessions = shells + agents
    // As an older dino left them: agents it had opened among the tabs.
    model.tabs = ["sh1", "a1", "sh2", "a3"]
    model.syncTabs(model.sessions)
    model.splits = [mixed]
    model.selected = selected
    return model
}

/// The tabs along the top are the terminals only: an agent is picked in the sidebar and shown
/// without a tab. The window is never shown.
@MainActor
final class TabStripTests: XCTestCase {
    override class func setUp() {
        setenv("DINO_HOME", NSTemporaryDirectory() + "dino-tests-no-dinod", 0)
        _ = NSApplication.shared
    }

    func testOnlyShellsHaveTabs() {
        let model = fixture(selected: "a1")
        XCTAssertEqual(model.tabs, ["sh1", "sh2"], "the agents an older dino opened leave the tabs")
        model.openTab("a1")
        XCTAssertEqual(model.tabs, ["sh1", "sh2"], "picking an agent opens no tab")
        XCTAssertNil(model.tab(of: "a1"))
        // A split with a shell in it is that shell's tab, whichever of its panes is picked.
        XCTAssertEqual(model.shownTabs, ["sh1", "sh2"])
        XCTAssertEqual(model.tab(of: "a2"), "sh2")
    }

    func testCommandWLeavesAnAgentWithNoTabBe() {
        guard case .nothing = fixture(selected: "a1").closeTarget else { return XCTFail("⌘W would close something") }
        guard case .tab(let s) = fixture(selected: "sh1").closeTarget else { return XCTFail("⌘W closes a shell's tab") }
        XCTAssertEqual(s.id, "sh1")
    }

    /// Rename… opens the field where the name is shown: an agent's in the sidebar (opened if it
    /// was hidden), as it has no tab of its own; a shell's in its tab.
    func testRenameOpensWhereTheNameIsShown() {
        let model = fixture(selected: "a1")
        model.columns = .detailOnly
        model.startRenaming("a1")
        XCTAssertEqual(model.renaming, Renaming(id: "a1", place: .sidebar))
        XCTAssertEqual(model.columns, .all, "the sidebar opens to rename in")
        model.startRenaming("a2")
        XCTAssertEqual(model.renaming, Renaming(id: "a2", place: .sidebar), "a split's tab names its panes, and isn't renamed in place")
        model.startRenaming("sh1")
        XCTAssertEqual(model.renaming, Renaming(id: "sh1", place: .tab))
    }

    /// With no shell open, the agent shown going (ended, killed) shows the one beside it in the
    /// sidebar, not an empty window still on the one gone.
    func testAnAgentThatGoesIsFollowedByTheOneBesideIt() {
        let model = DinoModel()
        model.apply(agents, [])
        model.select("a2")
        model.apply(agents.filter { $0.id != "a2" }, [])
        XCTAssertNotNil(model.selected)
        XCTAssertTrue(["a1", "a3"].contains(model.selected ?? ""), "\(String(describing: model.selected))")
    }

    /// ⌘W never ends or archives an agent: its pane in a split only leaves the split.
    func testCommandWOnAnAgentsPaneLeavesTheAgent() {
        let model = fixture(selected: "a2")
        model.closePaneAndSession("a2")
        XCTAssertNil(model.split(of: "a2"))
        XCTAssertTrue(model.sessions.contains { $0.id == "a2" })
        XCTAssertEqual(model.selected, "sh2", "the pane beside it")
        RunLoop.main.run(until: Date().addingTimeInterval(0.5))
        XCTAssertNil(model.error, "nothing was asked of dinod: no archive")
    }

    /// Closing the last tab, split with an agent, shows that agent rather than nothing.
    func testClosingTheLastTabShowsTheAgentItWasSplitWith() {
        let model = DinoModel()
        model.sessions = [shells[1], agents[1]]
        model.syncTabs(model.sessions)
        model.splits = [mixed]
        model.selected = "sh2"
        model.dropTab("sh2")
        XCTAssertEqual(model.selected, "a2")
    }

    /// ⇧⌘] and ⇧⌘[ go to the one tab from an agent shown on its own.
    func testTheOneTabCanBeReachedFromAnAgent() {
        let model = DinoModel()
        model.sessions = [shells[0], agents[0]]
        model.syncTabs(model.sessions)
        model.selected = "a1"
        XCTAssertTrue(model.canCycleTabs)
        model.selected = "sh1"
        XCTAssertFalse(model.canCycleTabs, "already there")
    }

    /// Under the toolbar it scrolls sideways only, and only once the tabs don't fit. Touching the
    /// toolbar's edge, its scroll view reached under the toolbar and took its height as room to
    /// scroll: the strip went up and down by that much.
    func testTheStripScrollsOnlySidewaysAndOnlyWhenItOverflows() throws {
        let few = fixture(selected: "sh1")
        let fit = try scroller(in: window(few, width: 900))
        XCTAssertEqual(fit.contentInsets.top, 0, "none of the toolbar's height to scroll through")
        XCTAssertEqual(fit.frame.height, 22)
        XCTAssertLessThanOrEqual(try XCTUnwrap(fit.documentView).frame.height, fit.contentView.bounds.height)
        XCTAssertEqual(fit.horizontalScrollElasticity, .none, "two tabs fit: no bounce either")
        XCTAssertEqual(fit.verticalScrollElasticity, .none)

        let many = fixture(selected: "sh1")
        many.sessions += (3...16).map { session("sh\($0)", "zsh", agent: "shell", cwd: "/code/project-\($0)") }
        many.syncTabs(many.sessions)
        let over = try scroller(in: window(many, width: 900))
        XCTAssertEqual(over.contentInsets.top, 0)
        XCTAssertLessThanOrEqual(try XCTUnwrap(over.documentView).frame.height, over.contentView.bounds.height)
        XCTAssertGreaterThan(try XCTUnwrap(over.documentView).frame.width, over.contentView.bounds.width, "sixteen tabs scroll sideways")
    }

    /// The window's top as it's drawn, the app's own toolbar over the tab strip, for a person to
    /// look at: written as PNGs to $DINO_SHOTS when it's set.
    func testDrawTheWindowTop() throws {
        guard let dir = ProcessInfo.processInfo.environment["DINO_SHOTS"] else { throw XCTSkip("DINO_SHOTS isn't set") }
        try FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
        for (name, selected) in [("agent-selected", "a1"), ("fallback-agent", "a3"), ("split-agent", "a2"), ("shell-selected", "sh1")] {
            let w = window(fixture(selected: selected), width: 900)
            // The frame around the content view draws the title bar and toolbar too.
            let view = try XCTUnwrap(w.contentView?.superview)
            let rep = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: view.bounds))
            view.cacheDisplay(in: view.bounds, to: rep)
            let path = (dir as NSString).appendingPathComponent("\(name).png")
            try XCTUnwrap(rep.representation(using: .png, properties: [:])).write(to: URL(fileURLWithPath: path))
            print("drew \(path)")
        }
    }

    /// A window as the app's: its toolbar from the view, the tab strip under it, never shown.
    private func window(_ model: DinoModel, width: CGFloat) -> NSWindow {
        let w = NSWindow(contentRect: NSRect(x: 0, y: 0, width: width, height: 160), styleMask: [.titled, .fullSizeContentView, .resizable, .closable, .miniaturizable], backing: .buffered, defer: false)
        w.isReleasedWhenClosed = false
        // As the app's (`.hiddenTitleBar`): no title over the toolbar.
        w.titleVisibility = .hidden
        w.titlebarAppearsTransparent = true
        let root = VStack(spacing: 0) {
            TabStrip()
            Color(nsColor: .textBackgroundColor)
                .overlay(Text("shown: \(model.selectedSession?.display ?? "nothing")").font(.caption).foregroundStyle(.secondary))
        }
        .toolbar { WindowToolbar(model: model) }
        .environmentObject(model)
        let host = NSHostingView(rootView: root)
        host.sceneBridgingOptions = [.toolbars]
        w.contentView = host
        w.contentView?.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.4))
        return w
    }

    private func scroller(in w: NSWindow) throws -> NSScrollView {
        func find(_ v: NSView) -> NSScrollView? {
            if let s = v as? NSScrollView { return s }
            return v.subviews.lazy.compactMap(find).first
        }
        return try XCTUnwrap(w.contentView.flatMap(find), "the strip's scroll view")
    }
}
