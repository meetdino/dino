import Foundation
import XCTest
@testable import Dino

/// Codex's ChatGPT accounts, listed and named the way Claude's are, by the same section and usage
/// list: unnamed ones as "ChatGPT account 3" where a session names them, Codex's own login as
/// "ChatGPT" in what dinod says, and a session another account answers told from one on a fallback
/// route of the same provider (the ChatGPT plan) by the account dinod says answers it.
final class CodexAccountsTests: XCTestCase {
    private func account(_ json: String) -> ClaudeAccountInfo {
        AccountsKind.codex.mark([try! JSONDecoder().decode(ClaudeAccountInfo.self, from: Data(json.utf8))])[0]
    }

    func testCodexAccountsAreCalledByTheirNames() {
        let plain = account(#"{"number":3,"answering":false,"spent":false}"#)
        XCTAssertEqual(plain.label, "Account 3")
        XCTAssertEqual(plain.short, "ChatGPT account 3", "as the proxy names a session on it")
        let work = account(#"{"number":2,"answering":true,"chosen":true,"spent":false,"name":"Work","email":"work@example.com"}"#)
        XCTAssertEqual(work.short, "Work")
        XCTAssertEqual(AccountsSection.about(work, .codex), "work@example.com · Account 2")
        let own = account(#"{"number":1,"answering":false,"spent":true,"resets_at":1790000000,"name":"me@example.com","email":"me@example.com"}"#)
        XCTAssertEqual(AccountsSection.about(own, .codex), "Codex's sign-in")
        XCTAssertTrue(AccountsSection.status(own).hasPrefix("At its limit until"))
        XCTAssertEqual(AccountsSection.status(work), "Answering now")
        // Claude's as before.
        let claude = try! JSONDecoder().decode(ClaudeAccountInfo.self, from: Data(#"{"number":3,"answering":false,"spent":false}"#.utf8))
        XCTAssertEqual(claude.short, "Claude account 3")
        // Signed out: said so, whatever else it was found.
        let out = account(#"{"number":3,"answering":false,"spent":false,"signed_out":true}"#)
        XCTAssertTrue(out.isSignedOut)
        XCTAssertEqual(AccountsSection.status(out), "Signed out: sign in to it again")
        XCTAssertFalse(plain.isSignedOut, "from an older dinod, or signed in")
        // It answered with an error: said so, with what.
        let odd = account(#"{"number":2,"answering":false,"spent":false,"trouble":"ChatGPT answered 400: bad header"}"#)
        XCTAssertEqual(AccountsSection.status(odd), "Didn't answer (ChatGPT answered 400: bad header)")
        // At one model's limit alone: which model and until when, not "didn't answer".
        let fable = account(#"{"number":2,"answering":false,"spent":false,"retry_at":1790000000,"resets_at":1790500000,"model_limit":"claude-fable-5-2"}"#)
        XCTAssertEqual(fable.modelLimit?.model, "fable-5-2")
        XCTAssertEqual(fable.modelLimit?.back, 1_790_000_000, "when dino asks it for that model again")
        XCTAssertEqual(AccountsSection.status(fable), "Ready, but at fable-5-2's limit until \(Clock.short(1_790_000_000))")
        let on = account(#"{"number":2,"answering":true,"spent":false,"model_limit":"claude-fable-5-2"}"#)
        XCTAssertEqual(AccountsSection.status(on), "Answering now, but at fable-5-2's limit")
        XCTAssertEqual(AccountsKind.codex.title, "ChatGPT Accounts for Codex")
        XCTAssertEqual(AccountsKind.claude.title, "Claude Accounts")
    }

    func testASessionOnAnotherChatGPTAccountIsTold() {
        let before = ClaudeAccountInfo.codexOwnShort
        defer { ClaudeAccountInfo.codexOwnShort = before }
        ClaudeAccountInfo.codexOwnShort = "me@example.com"
        let json = #"{"provider":"chatgpt","name":"Work","model":"gpt-5.5","from":"ChatGPT","reason":"limit","said":"The usage limit has been reached","resets_at":null,"retry_at":null,"since":0,"account":2}"#
        let f = try! JSONDecoder().decode(FallbackInfo.self, from: Data(json.utf8))
        XCTAssertTrue(f.isAccount)
        XCTAssertEqual(f.label, "On Work · me@example.com at its limit")
        XCTAssertEqual(f.rowLabel, "On Work")
        // The ChatGPT plan as a fallback route: no account answers it.
        let plan = FallbackInfo(provider: "chatgpt", name: "ChatGPT plan", model: "gpt-5.5", from: "ChatGPT", reason: "limit", said: "", resets_at: nil, retry_at: nil, since: 0)
        XCTAssertFalse(plan.isAccount)
        // Shown in the usage panel once one is spent, or a session is on another.
        let accounts = [account(#"{"number":1,"answering":true,"spent":false}"#), account(#"{"number":2,"answering":false,"spent":false}"#)]
        XCTAssertNil(UsagePanel.split(accounts, "chatgpt", []))
        XCTAssertNil(UsagePanel.split([accounts[0]], "chatgpt", []), "one account: nothing to tell apart")
        let spent = [account(#"{"number":1,"answering":false,"spent":true}"#), account(#"{"number":2,"answering":true,"spent":false}"#)]
        XCTAssertEqual(UsagePanel.split(spent, "chatgpt", [])?.count, 2)
    }
}
