import Foundation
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

/// ⌘K's search: dino's own sessions are listed with the rest, by what they're called or by what
/// was said in them.
final class SessionSearchTests: XCTestCase {
    private let sessions = [
        session("s1", "Harbor rewrite", conversation: "c1"),
        session("s2", "Docs", conversation: "c2", cwd: "/code/handbook"),
        session("s3", "zsh", agent: "shell"),
        session("s4", "zsh", agent: "shell"),
    ]
    private let kept = [archived("a1", "Old login work", conversation: "c3")]
    private let searched: (SessionInfo) -> [String] = { [$0.name, $0.cwd ?? "", $0.agent_id] }

    private func ours(_ query: String, said: [String: Said] = [:]) -> [FoundSession] {
        ContinueSheet.ours(words: ContinueSheet.words(query), sessions: sessions, archived: kept, said: said, searched: searched)
    }

    func testDinosOwnAreListedByWhatTheyreCalled() {
        let found = ours("HARBOR")
        XCTAssertEqual(found.map(\.ours), ["s1"])
        XCTAssertEqual(found[0], FoundSession(source: "dino", agent: "claude", session_id: "c1", title: "Harbor rewrite", cwd: "/code/acme-api", updated_at: 0, args: [], ours: "s1"))
        // Every word, wherever it is: one in the name, one in the folder.
        XCTAssertEqual(ours("api harbor").map(\.ours), ["s1"])
        XCTAssertEqual(ours("handbook harbor").map(\.ours), [])
        // Archived ones after the sessions, as what they are.
        XCTAssertEqual(ours("code").map(\.source), ["dino", "dino", "dino", "dino", "archived"])
        XCTAssertEqual(ours("login").map(\.ours), ["a1"])
        XCTAssertEqual(ours("login")[0].session_id, "c3")
        // Without a search they're where they always are: in the sidebar.
        XCTAssertEqual(ours("  ").count, 0)
        // Two with no conversation are still two rows.
        XCTAssertEqual(Set(ours("zsh").map(\.id)).count, 2)
    }

    func testDinosOwnAreListedByWhatWasSaidInThem() {
        let said = ["c2": Said(role: "assistant", text: "The Pelican migration broke it.", at: 120), "c3": Said(role: "user", text: "pelican?", at: 9), "elsewhere": Said(role: "user", text: "pelican", at: 1)]
        XCTAssertEqual(ours("pelican").count, 0)
        XCTAssertEqual(ours("pelican", said: said).map(\.ours), ["s2", "a1"])
        // By its name or by what was said: once.
        XCTAssertEqual(ours("docs", said: ["c2": said["c2"]!]).map(\.ours), ["s2"])
    }

    func testWordsAreLookedForInAnyCaseAndOrder() {
        XCTAssertEqual(ContinueSheet.words("  Fable   LIMIT\t"), ["fable", "limit"])
        XCTAssertTrue(ContinueSheet.has(["api", "harbor"], in: ["Harbor rewrite", "/code/acme-api"]))
        XCTAssertFalse(ContinueSheet.has(["api", "heron"], in: ["Harbor rewrite", "/code/acme-api"]))
        XCTAssertTrue(ContinueSheet.has([], in: []))
    }

    func testTheSearchsWordsAreSetOffWhereTheyWereSaid() {
        let line = ContinueSheet.marked("The Pelican migration: pelicans", words: ["pelican", "mig"])
        XCTAssertEqual(String(line.characters), "The Pelican migration: pelicans")
        let strong = line.runs.filter { $0.inlinePresentationIntent == .stronglyEmphasized }.map { String(line[$0.range].characters) }
        XCTAssertEqual(strong, ["Pelican", "mig", "pelican"])
        XCTAssertEqual(String(ContinueSheet.marked("nothing here", words: ["pelican"]).characters), "nothing here")
    }
}
