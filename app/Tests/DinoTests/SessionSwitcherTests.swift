import AppKit
import SwiftUI
import XCTest
@testable import Dino

private func session(_ id: String, _ name: String, conversation: String? = nil, cwd: String = "/code/acme-api", agent: String = "claude") -> SessionInfo {
    var json: [String: Any] = [
        "id": id, "name": name, "agent_id": agent, "exited": false, "bells": 0, "requests": 0,
        "in_flight": 0, "input_tokens": 0, "output_tokens": 0, "cwd": cwd,
    ]
    if let conversation { json["conversation"] = conversation }
    return try! JSONDecoder().decode(SessionInfo.self, from: JSONSerialization.data(withJSONObject: json))
}

private func archived(_ id: String, _ name: String, conversation: String) -> ArchivedInfo {
    let json: [String: Any] = [
        "id": id, "name": name, "launcher": "codex", "cwd": "/code/old-site", "archived_at": 1_700_000_000, "resumable": true,
        "worktree_removed": false, "agent": "codex", "agent_session": conversation,
    ]
    return try! JSONDecoder().decode(ArchivedInfo.self, from: JSONSerialization.data(withJSONObject: json))
}

private func outside(_ source: String, _ conversation: String, _ title: String) -> FoundSession {
    FoundSession(source: source, agent: "claude", session_id: conversation, title: title, cwd: "/code/elsewhere", updated_at: 1_700_000_000, pid: source == "running" ? 77 : nil, args: [])
}

private let sessions = [
    session("s1", "Harbor rewrite", conversation: "c1"),
    session("s2", "Docs", conversation: "c2", cwd: "/code/handbook"),
    session("s3", "Harbor watcher", conversation: "c3"),
    session("s4", "zsh", agent: "shell"),
]
private let kept = [archived("a1", "Old harbor notes", conversation: "c9")]
private let searched: (SessionInfo) -> [String] = { [$0.name, $0.cwd ?? "", $0.agent_id] }

/// ⌘K: what it lists, in which order, from what the app has and from what dinod answers.
final class SessionSwitcherTests: XCTestCase {
    private func rows(_ query: String, selected: String? = "s1", order: [String] = ["s3", "s2", "s1", "s4"], answer: SessionSearchList.Answer = .init()) -> [FoundSession] {
        SessionSearchList.rows(words: ContinueSheet.words(query), sessions: sessions, order: order, selected: selected, archived: kept, answer: answer, searched: searched)
    }

    func testWithNothingTypedEverySessionIsThereTheOneShownLast() {
        XCTAssertEqual(rows("").map(\.ours), ["s3", "s2", "s4", "s1"])
        XCTAssertEqual(rows("", selected: nil).map(\.ours), ["s3", "s2", "s1", "s4"])
        // One the sidebar doesn't list yet comes after those it does.
        XCTAssertEqual(rows("", selected: nil, order: ["s2"]).map(\.ours), ["s2", "s1", "s3", "s4"])
    }

    func testTheAppsOwnSessionsNeedNothingFromDinod() {
        // By name, in the sidebar's order, the one shown now among them; then archived ones.
        XCTAssertEqual(rows("harbor").map(\.ours), ["s3", "s1", "a1"])
        XCTAssertEqual(rows("harbor").map(\.source), ["dino", "dino", "archived"])
        XCTAssertEqual(rows("handbook").map(\.ours), ["s2"])
        XCTAssertEqual(rows("heron").count, 0)
    }

    func testWhatDinodFindsComesBelow() {
        let said = ["c2": Said(role: "assistant", text: "The harbor is up.", at: 10), "c9": Said(role: "user", text: "harbor?", at: 5), "x2": Said(role: "user", text: "the harbor", at: 7)]
        let found = [outside("running", "x1", "Unrelated"), outside("running", "x3", "Harbor in iTerm"), outside("recent", "x2", "Capacity plan"), outside("recent", "x4", "Harbor budget"), outside("cloud", "x5", "Harbor in the cloud")]
        let answer = SessionSearchList.Answer(words: ["harbor"], found: found, said: said)
        let listed = rows("harbor", answer: answer)
        // Named sessions, then the one it was said in, archived, running outside dino, finished.
        XCTAssertEqual(listed.map { $0.ours ?? $0.session_id }, ["s3", "s1", "s2", "a1", "x3", "x2", "x4"])
        // The same row, wherever it's listed from: a named one keeps its place when the answer comes.
        XCTAssertEqual(Array(listed.prefix(2)), Array(rows("harbor").prefix(2)))
        // Typed on: the answer is for other words. What it has by name still lists; what was said waits.
        XCTAssertEqual(rows("harbor bu", answer: answer).map { $0.ours ?? $0.session_id }, ["x4"])
        XCTAssertNil(SessionSearchList.valid(answer, ["harbor", "bu"]))
        XCTAssertNotNil(SessionSearchList.valid(answer, ["harbor"]))
    }
}

/// A window that holds the keyboard without being shown: SwiftUI puts the keyboard in a field
/// only in the key window.
private final class KeyWindow: NSWindow {
    override var isKeyWindow: Bool { true }
    override var canBecomeKey: Bool { true }
}

/// Keys sent to a view in a window that's never shown.
@MainActor
private enum Keys {
    static func host(_ view: some View, width: CGFloat, height: CGFloat) -> NSWindow {
        let w = KeyWindow(contentRect: NSRect(x: 0, y: 0, width: width, height: height), styleMask: [.titled], backing: .buffered, defer: false)
        w.isReleasedWhenClosed = false
        w.contentView = NSHostingView(rootView: view)
        w.contentView?.layoutSubtreeIfNeeded()
        NotificationCenter.default.post(name: NSWindow.didBecomeKeyNotification, object: w)
        spin()
        // (In the app the field takes the keyboard as the sheet appears; a window that was never
        // shown doesn't get there by itself.)
        if !(w.firstResponder is NSTextView), let field = field(in: w.contentView) { w.makeFirstResponder(field) }
        spin(0.1)
        return w
    }

    static func field(in view: NSView?) -> NSTextField? {
        guard let view else { return nil }
        if let f = view as? NSTextField, f.isEditable { return f }
        return view.subviews.lazy.compactMap { field(in: $0) }.first
    }

    static func spin(_ seconds: TimeInterval = 0.3) {
        RunLoop.main.run(until: Date().addingTimeInterval(seconds))
    }

    static func press(_ w: NSWindow, _ code: UInt16, _ chars: String) {
        let flags: NSEvent.ModifierFlags = code == 36 ? [] : [.numericPad, .function]
        for type in [NSEvent.EventType.keyDown, .keyUp] {
            let e = NSEvent.keyEvent(with: type, location: .zero, modifierFlags: flags, timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: w.windowNumber, context: nil, characters: chars, charactersIgnoringModifiers: chars, isARepeat: false, keyCode: code)!
            w.sendEvent(e)
        }
        spin(0.1)
    }

    static func type(_ w: NSWindow, _ text: String) {
        (w.firstResponder as? NSTextView)?.insertText(text, replacementRange: NSRange(location: NSNotFound, length: 0))
        spin()
    }
}

/// ⇧⌘K's sheet: Return in its search field opens the row selected, one of dino's own too (it's
/// listed there by a search, and isn't among what dinod found).
@MainActor
final class SessionBrowserKeyTests: XCTestCase {
    /// The sheet asks dinod as it's typed in: no dino of this Mac's is asked from a test, where
    /// that's still to be decided (`DinoEnvironment.home` is read once).
    override class func setUp() {
        setenv("DINO_HOME", NSTemporaryDirectory() + "dino-tests-no-dinod", 0)
    }

    func testReturnGoesToTheSessionOfDinosThatASearchSelected() throws {
        let model = DinoModel()
        model.sessions = sessions
        model.selected = "s2"
        model.showContinue = true
        model.found = [outside("recent", "x1", "Harbor budget")]
        let w = Keys.host(ContinueSheet().environmentObject(model), width: 1040, height: 660)
        XCTAssertTrue(w.firstResponder is NSTextView, "the keyboard is in the search field: \(String(describing: w.firstResponder))")
        Keys.type(w, "watcher")
        Keys.press(w, 36, "\r")
        XCTAssertEqual(model.selected, "s3")
        XCTAssertFalse(model.showContinue)
    }
}

/// The keys, in a window that's never shown: type, ↓, Return opens the row picked.
@MainActor
final class SessionSwitcherKeyTests: XCTestCase {
    private var opened: [FoundSession] = []
    private var asked: [String] = []

    private func window(answer: SessionSearchList.Answer? = nil) -> NSWindow {
        let list = SessionSearchList(
            sessions: sessions, order: ["s3", "s2", "s1", "s4"], selected: "s1", archived: kept, searched: searched,
            search: { [weak self] q in
                await MainActor.run { self?.asked.append(q) }
                return answer
            },
            open: { [weak self] f in self?.opened.append(f) }, browse: {}, close: {}
        )
        return Keys.host(list, width: 620, height: 440)
    }

    private func spin(_ seconds: TimeInterval = 0.3) { Keys.spin(seconds) }
    private func key(_ w: NSWindow, _ code: UInt16, _ chars: String) { Keys.press(w, code, chars) }
    private func type(_ w: NSWindow, _ text: String) { Keys.type(w, text) }

    func testReturnOpensTheFirstSessionWithNothingTyped() throws {
        let w = window()
        spin()
        XCTAssertTrue(w.firstResponder is NSTextView, "the keyboard starts in the search field: \(String(describing: w.firstResponder))")
        key(w, 36, "\r")
        XCTAssertEqual(opened.map(\.ours), ["s3"])
    }

    func testTypingNarrowsAndReturnOpensTheOnePicked() throws {
        let w = window()
        spin()
        type(w, "harbor")
        key(w, 125, String(UnicodeScalar(NSDownArrowFunctionKey)!))
        key(w, 36, "\r")
        XCTAssertEqual(opened.map(\.ours), ["s1"], "harbor lists s3, s1, a1: one down is s1")
        XCTAssertEqual(asked.last, "harbor")
        // Up again, past the top, stays on the first.
        key(w, 126, String(UnicodeScalar(NSUpArrowFunctionKey)!))
        key(w, 126, String(UnicodeScalar(NSUpArrowFunctionKey)!))
        key(w, 36, "\r")
        XCTAssertEqual(opened.map(\.ours), ["s1", "s3"])
    }

    func testReturnOpensAConversationDinodFound() throws {
        let said = ["x2": Said(role: "user", text: "the pelican", at: 7)]
        let w = window(answer: .init(words: ["pelican"], found: [outside("recent", "x2", "Capacity plan")], said: said))
        spin()
        type(w, "pelican")
        spin(0.5)
        XCTAssertEqual(asked, ["pelican"])
        key(w, 36, "\r")
        XCTAssertEqual(opened.map(\.session_id), ["x2"])
    }
}
