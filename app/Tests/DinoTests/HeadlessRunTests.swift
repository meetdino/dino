import AppKit
import SwiftUI
import XCTest
@testable import Dino

/// Stays where it's put, off every screen.
private final class OffscreenWindow: NSWindow {
    override func constrainFrameRect(_ rect: NSRect, to _: NSScreen?) -> NSRect { rect }
}

/// Runs that answer one prompt and leave (`dino new claude -p …`), as dinod marks them: no screen
/// to open, so dino never lists one or lands on it by itself, and still counts it as running work.
@MainActor
final class HeadlessRunTests: XCTestCase {
    override func setUp() async throws { _ = NSApplication.shared }

    private func session(_ id: String, _ name: String, _ extra: [String: Any] = [:]) -> SessionInfo {
        var json: [String: Any] = [
            "id": id, "name": name, "agent_id": "claude", "exited": false, "bells": 0, "requests": 0,
            "in_flight": 0, "input_tokens": 0, "output_tokens": 0, "cwd": "/code/acme-api", "output_ms_ago": 60000,
        ]
        json.merge(extra) { $1 }
        return try! JSONDecoder().decode(SessionInfo.self, from: JSONSerialization.data(withJSONObject: json))
    }

    private func archived(_ id: String, _ name: String, _ extra: [String: Any] = [:]) -> ArchivedInfo {
        var json: [String: Any] = ["id": id, "name": name, "launcher": "claude", "cwd": "/code/acme-api", "archived_at": 0, "resumable": true, "worktree_removed": false]
        json.merge(extra) { $1 }
        return try! JSONDecoder().decode(ArchivedInfo.self, from: JSONSerialization.data(withJSONObject: json))
    }

    private var fleet: SessionInfo { session("a1", "Fleet rewrite", ["activity": "working"]) }
    private var docs: SessionInfo { session("a2", "Docs", ["activity": "done"]) }
    /// The one that wrote last, which a fallback would pick first.
    private var run: SessionInfo { session("run", "lin-rea-1", ["headless": true, "activity": "working", "output_ms_ago": 0]) }

    func testNotInTheSidebarNorCycledTo() {
        let model = DinoModel()
        model.sessions = [fleet, run, docs]
        XCTAssertEqual(model.sidebarSessions.map(\.id), ["a1", "a2"])
        XCTAssertEqual(model.sidebarOrder, ["a1", "a2"])
        model.selected = "a1"
        model.cycle(by: 1)
        XCTAssertEqual(model.selected, "a2")
        model.cycle(by: 1)
        XCTAssertEqual(model.selected, "a1", "round past it")
        // Finished with nobody looking: not where Jump to Attention goes either.
        model.markUnread("run")
        model.jumpToAttention()
        XCTAssertEqual(model.selected, "a1")
        // Still a session: what counts running work (the question before quitting) sees it.
        XCTAssertEqual(model.sessions.count, 3)
    }

    func testNeverFallenBackTo() {
        let model = DinoModel()
        model.apply([run, docs], [])
        XCTAssertEqual(model.selected, "a2", "opening dino")
        let alone = DinoModel()
        alone.apply([run], [])
        XCTAssertNil(alone.selected, "nothing to come back to")
    }

    func testNotInTheArchivesList() {
        let model = DinoModel()
        model.archived = [archived("r1", "lin-rea-2", ["headless": true]), archived("k1", "Old login work")]
        XCTAssertEqual(model.listedArchive.map(\.id), ["k1"])
    }

    /// ⌘K lists what the sidebar does until something is typed; a run is then found by its name.
    func testFoundOnlyWhenSearchedFor() {
        let rows = { (words: [String]) in
            SessionSearchList.rows(words: words, sessions: [self.run, self.docs], order: ["a2"], selected: nil, archived: [], answer: .init(), searched: { [$0.name] }).map(\.ours)
        }
        XCTAssertEqual(rows([]), ["a2"])
        XCTAssertEqual(rows(["lin"]), ["run"])
    }

    private static func table(in view: NSView?) -> NSTableView? {
        guard let view else { return nil }
        return view as? NSTableView ?? view.subviews.lazy.compactMap { table(in: $0) }.first
    }

    /// The sidebar with a run among its sessions, drawn to `DINO_SHOTS`.
    func testDrawTheSidebar() throws {
        guard let dir = ProcessInfo.processInfo.environment["DINO_SHOTS"] else { throw XCTSkip("set DINO_SHOTS to draw it") }
        let model = DinoModel()
        // The run in a worktree of its own, as the Linear watcher's are (`-w`).
        let tree = "/code/acme-api/.claude/worktrees/lin-rea-1"
        model.repos = [RepoInfo(path: "/code/acme-api", name: "acme-api", worktrees: [
            Worktree(path: "/code/acme-api", branch: "main", dino: false),
            Worktree(path: tree, branch: "worktree-lin-rea-1", dino: false, madeBy: "claude", users: ["claude"], inUse: true),
        ])]
        model.archived = [archived("r1", "lin-rea-2", ["headless": true]), archived("k1", "Old login work")]
        model.sessions = [fleet, session("run", "lin-rea-1", ["headless": true, "activity": "working", "cwd": tree]), docs]
        model.notePolled(sessions: true, schedule: true, tree: true, elsewhere: true)
        let w = OffscreenWindow(contentRect: NSRect(x: 0, y: 0, width: 280, height: 420), styleMask: [.titled, .fullSizeContentView], backing: .buffered, defer: false)
        w.isReleasedWhenClosed = false
        w.titleVisibility = .hidden
        w.titlebarAppearsTransparent = true
        w.appearance = NSAppearance(named: .aqua)
        w.contentView = NSHostingView(rootView: Sidebar().environmentObject(model).frame(width: 280, height: 420))
        // A list draws its rows only in a window that's in: this one off every screen.
        w.setFrameOrigin(NSPoint(x: -20000, y: -20000))
        w.orderBack(nil)
        w.layoutIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(1.5))
        // Rows, or the picture says nothing.
        XCTAssertGreaterThan(Self.table(in: w.contentView)?.numberOfRows ?? 0, 2)
        let v = try XCTUnwrap(w.contentView?.superview)
        let rep = try XCTUnwrap(v.bitmapImageRepForCachingDisplay(in: v.bounds))
        v.cacheDisplay(in: v.bounds, to: rep)
        try XCTUnwrap(rep.representation(using: .png, properties: [:])).write(to: URL(fileURLWithPath: dir).appendingPathComponent("sidebar-headless.png"))
        w.close()
    }
}
