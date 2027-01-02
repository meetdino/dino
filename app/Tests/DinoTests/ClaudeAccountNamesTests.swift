import Foundation
import XCTest
@testable import Dino

/// Claude accounts by the names the user gave them: account 1 by Claude Code's email until then,
/// the others by number ("Account 2") until named, and from an older dinod, by number as before.
final class ClaudeAccountNamesTests: XCTestCase {
    private func account(_ json: String) -> ClaudeAccountInfo {
        try! JSONDecoder().decode(ClaudeAccountInfo.self, from: Data(json.utf8))
    }

    func testAccountsAreCalledByTheirNames() {
        let own = account(#"{"number":1,"answering":true,"spent":false,"name":"me@example.com","email":"me@example.com","plan":"max"}"#)
        XCTAssertEqual(own.label, "me@example.com")
        XCTAssertEqual(own.short, "me@example.com")
        XCTAssertEqual(own.planName, "Max")
        let named = account(#"{"number":2,"answering":false,"spent":true,"name":"Work"}"#)
        XCTAssertEqual(named.label, "Work")
        XCTAssertEqual(named.short, "Work", "as the proxy names a session on it")
        // No name, or an older dinod: by number, as before.
        let plain = account(#"{"number":3,"answering":false,"spent":false}"#)
        XCTAssertEqual(plain.label, "Account 3")
        XCTAssertEqual(plain.short, "Claude account 3")
        XCTAssertNil(plain.email)
    }

    /// What an account's line says: only what dino knows, never "ready". A reading from before its
    /// week reset isn't one of now, whatever dinod still sends.
    func testAnAccountSaysWhatIsKnownOfIt() {
        let now = UInt64(Date().timeIntervalSince1970)
        let (back, past, seen) = (now + 7200, now - 2 * 86_400, now - 7200)
        let at = Clock.short
        let windows = { (used: Double, resets: UInt64, asOf: String) in
            #""windows":[{"name":"5h","utilization":0.9,"resets_at":\#(now - 60)},{"name":"7d","utilization":\#(used),"resets_at":\#(resets)\#(asOf)},{"name":"7d_oi","utilization":1,"resets_at":\#(resets)}]"#
        }
        let known = account(#"{"number":2,"answering":false,"spent":false,\#(windows(0.91, back, ""))}"#)
        XCTAssertEqual(known.state, "91% of its week used, resets \(at(back))")
        XCTAssertEqual(known.briefUse, "91% of week, resets \(at(back))")
        let old = account(#"{"number":2,"answering":false,"spent":false,\#(windows(0.91, back, #","as_of":\#(seen)"#))}"#)
        XCTAssertEqual(old.state, "91% of its week used as of 2h ago, resets \(at(back))")
        XCTAssertEqual(old.briefUse, "91%+ of week, resets \(at(back))")
        let over = account(#"{"number":2,"answering":false,"spent":false,\#(windows(1, past, ""))}"#)
        XCTAssertEqual(over.state, "Use not known since its week reset 2d ago")
        XCTAssertEqual(over.briefUse, "week reset 2d ago")
        let never = account(#"{"number":2,"answering":false,"spent":false}"#)
        XCTAssertEqual(never.state, "Use not known yet")
        XCTAssertEqual(never.briefUse, "use not known")
        XCTAssertEqual(account(#"{"number":2,"answering":false,"spent":true,"resets_at":\#(back),\#(windows(1, back, ""))}"#).state, "At its limit until \(at(back))")
        XCTAssertEqual(account(#"{"number":2,"answering":false,"spent":true,"turned_off":true,"retry_at":\#(back)}"#).state, "Turned off, trying again at \(at(back))")
        XCTAssertEqual(account(#"{"number":1,"answering":true,"chosen":true,"spent":false,\#(windows(0.27, back, ""))}"#).state, "Answering now, 27% of its week used, resets \(at(back))")
    }

    /// How long the accounts last is said of the provider that runs out first.
    func testThePaceSaysWhatRunsOutFirst() {
        let pace = { (provider: String, perDay: Float, out: UInt64?) in PaceInfo(provider: provider, per_day: perDay, left: 1.5, known: 2, unknown: 1, out_at: out) }
        let at = UInt64(Date().timeIntervalSince1970) + 7200
        let (claude, codex) = (pace("anthropic", 1.23, nil), pace("chatgpt", 0.5, at))
        XCTAssertEqual(PaceInfo.first(of: [claude, codex]), codex)
        XCTAssertEqual(codex.text, "Codex 0.5 accounts/day · out \(Clock.short(at))")
        XCTAssertEqual(claude.text, "1.2 accounts/day · lasts")
        let day = Date(timeIntervalSinceNow: 3 * 86_400)
        XCTAssertEqual(pace("anthropic", 1.23, UInt64(day.timeIntervalSince1970)).text, "1.2 accounts/day · out \(day.formatted(.dateTime.weekday(.abbreviated)))")
        // Never today's weekday for a week from now.
        let week = Date(timeIntervalSinceNow: 6.5 * 86_400)
        XCTAssertEqual(pace("anthropic", 1, UInt64(week.timeIntervalSince1970)).text, "1.0 accounts/day · out \(week.formatted(.dateTime.day().month(.abbreviated)))")
        XCTAssertEqual(pace("anthropic", 1, at - 7800).text, "1.0 accounts/day · used up")
        XCTAssertEqual(PaceInfo.first(of: [pace("chatgpt", 0.5, nil), claude]), claude)
        XCTAssertNil(PaceInfo.first(of: []))
        XCTAssertTrue(claude.explained.contains("1.5 are left of your 2 accounts"), claude.explained)
        XCTAssertTrue(claude.explained.hasSuffix("1 more isn't counted: dino doesn't know their use yet."), claude.explained)
    }

    /// A session on another account says both by name: the one answering and Claude Code's own.
    func testASessionOnAnotherAccountSaysTheirNames() {
        let before = ClaudeAccountInfo.ownShort
        defer { ClaudeAccountInfo.ownShort = before }
        ClaudeAccountInfo.ownShort = "me@example.com"
        let f = FallbackInfo(provider: "anthropic", name: "Work", model: "claude-opus-5-5", from: "Claude", reason: "limit", said: "spent", resets_at: nil, retry_at: nil, since: 0)
        XCTAssertTrue(f.isAccount)
        XCTAssertEqual(f.label, "On Work · me@example.com at its limit")
        XCTAssertEqual(f.rowLabel, "On Work")
        XCTAssertTrue(FallbackChip.detail(f, []).hasPrefix("me@example.com said: spent"), "Claude Code's own account, by its name")
    }

    /// The account chosen with Use This Account says so; account 1, which dinod marks chosen while
    /// no other is, isn't "chosen by you"; an older dinod says nothing. A session that the chosen
    /// one's limit moved to Claude Code's own sign-in ("Claude", as dinod calls it) says both by
    /// the names the list uses.
    func testAChosenAccountAndASessionMovedOffIt() {
        let before = ClaudeAccountInfo.ownShort
        defer { ClaudeAccountInfo.ownShort = before }
        ClaudeAccountInfo.ownShort = "me@example.com"
        let work = account(#"{"number":3,"answering":true,"chosen":true,"spent":false,"name":"Work"}"#)
        XCTAssertTrue(work.isChosen && work.chosenByYou)
        let own = account(#"{"number":1,"answering":true,"chosen":true,"spent":false}"#)
        XCTAssertTrue(own.isChosen && !own.chosenByYou)
        let older = account(#"{"number":2,"answering":false,"spent":false}"#)
        XCTAssertNil(older.chosen)
        XCTAssertFalse(older.isChosen)

        let f = FallbackInfo(provider: "anthropic", name: "Claude", model: "claude-opus-5-5", from: "Work", reason: "limit", said: "spent", resets_at: nil, retry_at: nil, since: 0)
        XCTAssertEqual(f.accountName, "me@example.com")
        XCTAssertEqual(f.accountFrom, "Work")
        XCTAssertEqual(f.label, "On me@example.com · Work at its limit")
        XCTAssertEqual(f.rowLabel, "On me@example.com")
        XCTAssertTrue(FallbackChip.detail(f, []).hasPrefix("Work said: spent\nAnswering: me@example.com · claude-opus-5-5"))
    }
}
