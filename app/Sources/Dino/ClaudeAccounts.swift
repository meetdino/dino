import AppKit
import SwiftUI

/// One of your Claude accounts as dinod holds it: never its token.
struct ClaudeAccountInfo: Codable, Equatable, Identifiable {
    /// 1 for the account Claude Code signed in with, 2 on for the others.
    var number: UInt32
    /// Claude Code's calls go to this one now.
    var answering: Bool
    /// The one Claude Code's calls go to first: the one chosen with Use This Account, else account
    /// 1. While it's at its limit, the accounts after it answer, then the ones before it. Nil from
    /// an older dinod, which has no choice.
    var chosen: Bool?
    /// Found at its subscription limit, and not tried again yet; or, from a dinod that says so, with
    /// a window used up when last heard from.
    var spent: Bool
    /// Found turned off by its organization: Anthropic refuses its calls, and nothing resets it.
    /// Spent too. Nil from an older dinod.
    var turned_off: Bool?
    var resets_at: UInt64?
    var retry_at: UInt64?
    /// Its usage windows as Anthropic last reported them on a call it signed; nil until then.
    var windows: [WindowInfo]?
    /// The name the user gave it, else for account 1 the email Claude Code is signed in with; nil
    /// for "Account 2". From an older dinod, always nil.
    var name: String?
    /// Account 1's email and plan ("max"), as `claude auth status` says; never known for the others.
    var email: String?
    var plan: String?
    /// Its sign-in stopped working: it answers nothing until signed in to again (Sign In Again…,
    /// which keeps its name and place). Nil from an older dinod.
    var signed_out: Bool?
    /// What it answered instead of an answer, other than a limit or a refused sign-in ("ChatGPT
    /// answered 400: …"): passed over until `retry_at`. Nil from an older dinod.
    var trouble: String?
    /// The one model it's at its limit for ("claude-fable-5-2"), while its other models still
    /// answer; it isn't `spent`. Nil from an older dinod (which says it as `trouble`).
    var model_limit: String?

    /// Whose accounts these are, as the proxy names a session on one: "Claude", or "ChatGPT" for
    /// Codex's. Not in dinod's answer: set as the list comes in.
    var agent = "Claude"

    enum CodingKeys: String, CodingKey { case number, answering, chosen, spent, turned_off, resets_at, retry_at, windows, name, email, plan, signed_out, trouble, model_limit }

    var isSignedOut: Bool { signed_out == true }

    var id: UInt32 { number }
    /// What it's called: "Work", "you@example.com", "Account 2".
    var label: String { name ?? "Account \(number)" }
    /// As the sidebar says it: "Work", or "Claude account 2" with no name. The same as the proxy
    /// names a session on it, so the two can be matched.
    var short: String { name ?? "\(agent) account \(number)" }
    /// When it can answer again: its reset, or else when dino tries it again.
    var backAt: UInt64? { resets_at ?? retry_at }
    /// The model it's at its limit for, as dino names models ("fable-5-2"), and when dino asks it
    /// for that model again.
    var modelLimit: (model: String, back: UInt64?)? { model_limit.map { (shortModel($0), retry_at ?? resets_at) } }
    var isOwn: Bool { number == 1 }
    var isChosen: Bool { chosen == true }
    /// Chosen with Use This Account: another account than the one Claude Code signed in with.
    var chosenByYou: Bool { isChosen && !isOwn }
    /// Its plan as Anthropic names it: "Max", "Pro".
    var planName: String? { plan.map { $0.prefix(1).uppercased() + $0.dropFirst() } }

    /// Account 1 as the state last named it: for what doesn't hold the list, such as a session's
    /// "On Work · you@example.com back at 14:00". Set by the model as the state comes in.
    static var ownShort = "Claude account 1"
    /// Codex's own login the same way: "ChatGPT", as dinod calls it, is this.
    static var codexOwnShort = "ChatGPT account 1"
    /// "5h 27% · 7d 98% used": every window whose last reading still holds, for a tooltip.
    var usage: String? {
        let w = (windows ?? []).filter { $0.isWindow && !$0.isPast }
        guard !w.isEmpty else { return nil }
        return w.map { "\($0.name) \(Int((Double($0.utilization) * 100).rounded()))%" }.joined(separator: " · ") + " used"
    }

    /// The longest of its windows, its week as a rule: the one still running, whose use holds; else
    /// the last one it had, over since, which says only when it reset. Nil: nothing is known of its
    /// use. As dinod's `AccountInfo::week`.
    var week: (window: WindowInfo, holds: Bool)? {
        let all = (windows ?? []).filter { $0.hours != nil }
        let longest = { (w: [WindowInfo]) in w.max { ($0.hours ?? 0) < ($1.hours ?? 0) } }
        return longest(all.filter { !$0.isPast }).map { ($0, true) } ?? longest(all).map { ($0, false) }
    }

    /// How much of its week it has used and when that resets, as last reported, or that dino doesn't
    /// know: "91% of its week used as of 2d ago, resets Fri 14:00", "use not known since its week
    /// reset 3d ago", "use not known yet". What's past by its age: a weekday could be last week's
    /// or the next. `dino claude-token` says the same.
    var use: String {
        guard let (w, holds) = week else { return "use not known yet" }
        if !holds { return "use not known since its \(w.span) reset" + (w.resets_at.map { " \(ago($0))" } ?? "") }
        return "\(w.percent) of its \(w.span) used" + (w.as_of.map { " as of \(ago($0))" } ?? "") + (w.resets_at.map { ", resets \(Clock.short($0))" } ?? "")
    }

    /// The same for the sidebar's list, short: "91% of week, resets Fri 14:00", "week reset 2d
    /// ago", "use not known".
    var briefUse: String {
        guard let (w, holds) = week else { return "use not known" }
        if !holds { return w.resets_at.map { "\(w.span) reset \(ago($0))" } ?? "use not known" }
        return "\(w.atLeast) of \(w.span)" + (w.resets_at.map { ", resets \(Clock.short($0))" } ?? "")
    }

    /// What it's doing now, and what dino knows of its use: "Answering now, 27% of its week used,
    /// resets Fri 14:00", "At its limit until 14:00", "Use not known yet".
    var state: String {
        var said: [String] = []
        if chosenByYou { said.append("chosen") }
        if answering { said.append("answering now") }
        let again = retry_at.map { ", trying again at \(Clock.short($0))" } ?? ""
        // What it can't do now, which says it all; or else how much of it is used.
        if isSignedOut {
            said.append("signed out: sign in to it again")
        } else if let t = trouble {
            said.append("didn't answer (\(t))\(again)")
        } else if turned_off == true {
            said.append("turned off\(again)")
        } else if spent {
            said.append(resets_at.map { "at its limit until \(Clock.short($0))" } ?? "at its limit\(again)")
        } else {
            // At the limit of one model alone, it still answers the others.
            if let m = modelLimit { said.append("at \(m.model)'s limit" + (m.back.map { " until \(Clock.short($0))" } ?? "")) }
            said.append(use)
        }
        let line = said.joined(separator: ", ")
        return line.prefix(1).uppercased() + line.dropFirst()
    }
}

/// How fast a provider's accounts are being used up, in accounts' weeks (see crates/dino-core/src/ipc.rs).
struct PaceInfo: Codable, Equatable {
    var provider: String
    var per_day: Float
    var left: Float
    var known: Int
    var unknown: Int
    /// When they're all used up at this pace, resets counted in; nil: not within a week.
    var out_at: UInt64?

    /// The one to say: what runs out first, else what's used fastest.
    static func first(of paces: [PaceInfo]) -> PaceInfo? {
        paces.min { ($0.out_at ?? .max, -$0.per_day) < ($1.out_at ?? .max, -$1.per_day) }
    }

    private static func number(_ x: Float) -> String { String(format: "%.1f", x) }
    private var isCodex: Bool { provider == "chatgpt" }
    private var usedUp: Bool { out_at.map { Double($0) <= Date().timeIntervalSince1970 } ?? false }

    /// "14:00" within a day, then "Tue", then "8 Jan": a pace says no more of a time further off.
    private static func roughly(_ unix: UInt64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(unix))
        guard date.timeIntervalSinceNow > 86_400 else { return Clock.short(unix) }
        return date.timeIntervalSinceNow < 6 * 86_400 ? date.formatted(.dateTime.weekday(.abbreviated)) : date.formatted(.dateTime.day().month(.abbreviated))
    }

    /// "1.2 accounts/day · out Tue", "0.3 accounts/day · lasts".
    var text: String {
        "\(isCodex ? "Codex " : "")\(Self.number(per_day)) accounts/day · " + (usedUp ? "used up" : out_at.map { "out \(Self.roughly($0))" } ?? "lasts")
    }

    var explained: String {
        let who = isCodex ? "Codex" : "Claude Code"
        let all = known == 1 ? "your account" : "your \(known) accounts"
        return "\(who) used accounts at \(Self.number(per_day)) a day over the last 3 hours (1 is one account's whole week). "
            + "\(Self.number(left)) \(known == 1 ? "is" : "are") left of \(all). "
            + (usedUp ? "They're used up now." : out_at.map { "At this pace they run out about \(Clock.short($0)), with each account's reset counted in." } ?? "At this pace they last the week, with each account's reset counted in.")
            + (unknown > 0 ? " \(unknown) more \(unknown == 1 ? "isn't" : "aren't") counted: dino doesn't know their use yet." : "")
    }
}

/// Adding an account by signing in to it in the browser: dinod runs Claude Code's own
/// `claude setup-token` out of sight and adds the token it prints. Never the token.
struct ClaudeLoginInfo: Codable, Equatable {
    var id: UInt64
    /// `starting`, `browser`, `checking`, `added`, `failed` or `cancelled`.
    var stage: String
    /// claude.ai's sign-in page, for another browser or a private window: it ends on a code to paste.
    var url: String?
    var account: UInt32?
    var error: String?
    /// Failed because that account is here already: its number (1 for Claude Code's own).
    var duplicate: UInt32?
    /// Added by signing in again to one here already: its name and place kept.
    var again: Bool?

    var underWay: Bool { ["starting", "browser", "checking"].contains(stage) }
}

struct ClaudeAccountsInfo: Codable, Equatable {
    var accounts: [ClaudeAccountInfo]
    var added: UInt32?
    /// The shell running `claude setup-token`.
    var creating: String?
    var error: String?
    /// The browser sign-in under way, or how the last one ended.
    var login: ClaudeLoginInfo?
}

private struct ClaudeAccountsResponse: Decodable {
    var accounts: ClaudeAccountsInfo
}

/// Whose accounts a list is: Claude Code's Claude accounts, or Codex's ChatGPT accounts. What
/// differs between the two in what the list says, and how dinod is asked.
enum AccountsKind: String {
    case claude, codex

    /// The agent whose calls the accounts sign: "Claude Code", "Codex".
    var agent: String { self == .claude ? "Claude Code" : "Codex" }
    /// As the proxy names a session on one, and the usage panel calls them.
    var short: String { self == .claude ? "Claude" : "ChatGPT" }
    /// Who reports an account's use.
    var company: String { self == .claude ? "Anthropic" : "OpenAI" }
    var title: String { self == .claude ? "Claude Accounts" : "ChatGPT Accounts for Codex" }
    /// Beside account 1: whose sign-in it is.
    var ownSignIn: String { self == .claude ? "Claude Code's sign-in" : "Codex's sign-in" }

    /// Accounts as dinod's answer has them, marked as this kind's.
    func mark(_ accounts: [ClaudeAccountInfo]) -> [ClaudeAccountInfo] {
        accounts.map { var a = $0; a.agent = short; return a }
    }
}

extension DinoConnection {
    /// `status`, `add` (`value`: a token), `login` (sign in in the browser), `login_code` (`value`:
    /// the code claude.ai showed), `login_cancel`, `rename` (`account`, `value`: its name, empty
    /// for none), `remove` (`account`), `order` (`order`) or `use` (`account`: the one Claude
    /// Code's calls go to first, 1 for its own sign-in).
    func claudeAccounts(_ action: String, value: String? = nil, account: UInt32? = nil, order: [UInt32] = []) throws -> ClaudeAccountsInfo {
        var body: [String: Any] = ["type": "claude_accounts", "action": action]
        if let value { body["value"] = value }
        if let account { body["account"] = account }
        if !order.isEmpty { body["order"] = order }
        return try JSONDecoder().decode(ClaudeAccountsResponse.self, from: send(body)).accounts
    }

    /// The same for `kind`'s accounts: Claude's as above, Codex's (`accounts`, provider `codex`) the
    /// same way, but `login` signs in through Codex's own sign-in, its page the sign-in's `url`.
    func accounts(_ kind: AccountsKind, _ action: String, value: String? = nil, account: UInt32? = nil, order: [UInt32] = []) throws -> ClaudeAccountsInfo {
        var info: ClaudeAccountsInfo
        if kind == .claude {
            info = try claudeAccounts(action, value: value, account: account, order: order)
        } else {
            var body: [String: Any] = ["type": "accounts", "provider": kind.rawValue, "action": action]
            if let value { body["value"] = value }
            if let account { body["account"] = account }
            if !order.isEmpty { body["order"] = order }
            info = try JSONDecoder().decode(ClaudeAccountsResponse.self, from: send(body)).accounts
        }
        info.accounts = kind.mark(info.accounts)
        return info
    }
}

/// Settings → Accounts: your Claude accounts (or Codex's ChatGPT accounts, `kind`), the one the
/// agent's calls go to (Use This Account), and the others it goes on with when that one is at its
/// limit. Which answers now, how much each has used, and when a spent one resets. Add Account…
/// signs in to another in the browser: the one way to add one.
struct AccountsSection: View {
    let kind: AccountsKind
    @State private var info: ClaudeAccountsInfo?
    @State private var adding = false
    @State private var renaming: ClaudeAccountInfo?
    @State private var error: String?
    /// The account just chosen with Use This Account, said once while this is on screen: sessions
    /// move at their next turn, and that answer can't use the prompt cache.
    @State private var switched: ClaudeAccountInfo?

    private var others: [ClaudeAccountInfo] { info?.accounts.filter { !$0.isOwn } ?? [] }
    private var signingIn: Bool { info?.login?.underWay == true }
    /// dinod can choose an account: one from before that says nothing of it.
    private var choosing: Bool { info?.accounts.contains { $0.chosen != nil } == true }
    private var chosenByYou: ClaudeAccountInfo? { info?.accounts.first(where: \.chosenByYou) }

    var body: some View {
        // One row holding them all: the grouped form is a list, which lost row views when an
        // account's row went in among rows already laid out (drawn outside the group, or not at
        // all). The buttons sit below, as System Settings puts a list's.
        Section {
            VStack(spacing: 0) {
                ForEach(Array((info?.accounts ?? []).enumerated()), id: \.element.number) { i, a in
                    if i > 0 { Divider().padding(.vertical, 8) }
                    row(a)
                }
            }
        } header: {
            Text(kind.title)
        } footer: {
            VStack(alignment: .leading, spacing: 8) {
                if let e = error ?? info?.error {
                    Text(e).font(.callout).foregroundStyle(.red).padding(.leading, 10)
                }
                if let s = switched {
                    Text(s.isOwn
                         ? "Sessions go back to \(s.label) at their next turn."
                         : "Sessions move to \(s.label) at their next turn. That first answer can't use the prompt cache, so it's slower and uses more of \(s.label)'s limit.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.leading, 10)
                }
                HStack(alignment: .firstTextBaseline) {
                    if let c = chosenByYou {
                        Footnote("\(kind.agent) uses \(c.label). At its limit, it switches to the next account.")
                    } else {
                        Footnote("At an account's limit, \(kind.agent) switches to the next one.")
                    }
                    Button("Add Account…") { adding = true }
                        .disabled(info == nil)
                }
            }
        }
        .task { refresh() }
        // What the proxy finds (a limit, a reset) shows while this is on screen; while a sign-in
        // runs, much sooner, so the sheet follows it.
        .task(id: signingIn) {
            while !Task.isCancelled {
                try? await Task.sleep(for: signingIn ? .milliseconds(500) : .seconds(5))
                refresh()
            }
        }
        .sheet(isPresented: $adding) {
            // Named apart from `call(_:value:account:order:then:)`: a Swift before 6.4 takes a `call`
            // here for this closure itself, in its own initializer.
            let perform: (String, String?, UInt32?, @escaping @MainActor (Result<ClaudeAccountsInfo, Error>) -> Void) -> Void = { action, value, account, done in self.call(action, value: value, account: account, then: done) }
            if kind == .claude {
                AddClaudeAccountSheet(info: info, call: perform, close: { adding = false })
            } else {
                AddCodexAccountSheet(info: info, ask: perform, close: { adding = false })
            }
        }
        .sheet(item: $renaming) { a in
            NameClaudeAccount(account: a, initial: a.label, title: "Rename \(a.label)", skip: "Cancel", standalone: true, kind: kind) { name in
                call("rename", value: name, account: a.number) { r in
                    if case .success = r { renaming = nil }
                }
            } close: {
                renaming = nil
            }
        }
    }

    private func row(_ a: ClaudeAccountInfo) -> some View {
        HStack(spacing: 10) {
            Image(systemName: "person.crop.circle")
                .font(.title2)
                .foregroundStyle(.secondary)
                .symbolRenderingMode(.hierarchical)
            VStack(alignment: .leading, spacing: 2) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(a.label).lineLimit(1).truncationMode(.middle)
                    if let about = about(a) {
                        Text(about).font(.callout).foregroundStyle(.tertiary).lineLimit(1).truncationMode(.middle)
                    }
                }
                HStack(spacing: 5) {
                    Circle().fill(color(a)).frame(width: 7, height: 7)
                    Text(a.state).monospacedDigit()
                }
                .font(.callout)
                .foregroundStyle(.secondary)
                .help(a.usage ?? "")
            }
            Spacer()
            Menu {
                menuItems(a)
            } label: {
                Image(systemName: "ellipsis.circle")
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .help(a.isOwn ? "Use or rename \(a.label)" : "Use, rename, move or remove \(a.label)")
        }
        .contextMenu { menuItems(a) }
    }

    /// Beside its name: which it is, where the name doesn't say. Account 1 is Claude Code's own
    /// sign-in (with its email, once it has a name of its own, and its plan); a named one keeps
    /// its number, as `dino claude-token` knows it.
    private func about(_ a: ClaudeAccountInfo) -> String? {
        Self.about(a, kind)
    }

    /// Beside an account's name: account 1 is the agent's own sign-in (with its email, once it has
    /// a name of its own, and its plan); a named one keeps its number, as `dino` knows it; another
    /// called by its email says its number too.
    static func about(_ a: ClaudeAccountInfo, _ kind: AccountsKind) -> String? {
        let email = a.email.flatMap { $0 == a.name ? nil : $0 }
        if a.isOwn {
            return ([kind.ownSignIn, email, a.planName]).compactMap { $0 }.joined(separator: " · ")
        }
        return a.name == nil ? nil : ([email, "Account \(a.number)"]).compactMap { $0 }.joined(separator: " · ")
    }

    @ViewBuilder
    private func menuItems(_ a: ClaudeAccountInfo) -> some View {
        if choosing {
            Button("Use This Account") { use(a) }.disabled(a.isChosen)
            Divider()
        }
        if a.isSignedOut {
            Button("Sign In Again…") { adding = true }
            Divider()
        }
        Button("Rename…") { renaming = a }
        if !a.isOwn {
            let at = others.firstIndex(of: a) ?? 0
            Divider()
            Button("Move Up") { reorder(a, by: -1) }.disabled(at == 0)
            Button("Move Down") { reorder(a, by: 1) }.disabled(at == others.count - 1)
            Divider()
            Button("Remove…", role: .destructive) { confirmRemove(a) }
        }
    }

    private func color(_ a: ClaudeAccountInfo) -> Color {
        a.answering ? .green : a.spent || a.isSignedOut || a.trouble != nil || a.model_limit != nil ? .orange : .secondary
    }

    private func call(_ action: String, value: String? = nil, account: UInt32? = nil, order: [UInt32] = [], then: @escaping @MainActor (Result<ClaudeAccountsInfo, Error>) -> Void = { _ in }) {
        Task.detached {
            do {
                let i = try DinoConnection(path: DinoEnvironment.socketPath).accounts(kind, action, value: value, account: account, order: order)
                await MainActor.run {
                    if info != i { info = i }
                    error = nil
                    then(.success(i))
                }
            } catch {
                await MainActor.run {
                    // The sheet says what's wrong with what it was given itself.
                    if !["add", "login", "login_code", "login_cancel", "rename"].contains(action) { self.error = error.localizedDescription }
                    then(.failure(error))
                }
            }
        }
    }

    private func refresh() {
        call("status")
    }

    /// The agent's calls go to `a` first, from each session's next turn.
    private func use(_ a: ClaudeAccountInfo) {
        call("use", account: a.number) { r in
            if case .success = r { switched = a }
        }
    }

    private func reorder(_ a: ClaudeAccountInfo, by step: Int) {
        var numbers = others.map(\.number)
        guard let at = numbers.firstIndex(of: a.number), numbers.indices.contains(at + step) else { return }
        numbers.swapAt(at, at + step)
        call("order", order: numbers)
    }

    private func confirmRemove(_ a: ClaudeAccountInfo) {
        let alert = NSAlert()
        alert.messageText = "Remove \(a.label)?"
        let kept = kind == .claude ? "The token stays valid until it expires or you revoke it." : "dino deletes its Codex sign-in for it."
        alert.informativeText = a.chosenByYou
            ? "\(kind.agent)'s calls go back to the account it signed in with, and no longer switch to this one. \(kept)"
            : "\(kind.agent) will no longer switch to this account when another reaches its limit. \(kept)"
        alert.addButton(withTitle: "Remove")
        alert.addButton(withTitle: "Cancel")
        alert.buttons.first?.hasDestructiveAction = true
        if alert.runModal() == .alertFirstButtonReturn {
            call("remove", account: a.number)
        }
    }
}

/// Add Account…: one way in. "Sign in with Claude" runs Claude Code's own `claude setup-token`
/// in dinod, which opens claude.ai in the browser; once the user signs in there, the account is
/// checked and added. A small link pastes a token instead. Every state says plainly where it is:
/// signing in, checking, added, already added (which account), or failed (why, and Try Again).
private struct AddClaudeAccountSheet: View {
    /// What dinod says now, polled by the section while a sign-in runs.
    let info: ClaudeAccountsInfo?
    /// A `claude_accounts` action, with its value and account; the answer to `done`.
    let call: (String, String?, UInt32?, @escaping @MainActor (Result<ClaudeAccountsInfo, Error>) -> Void) -> Void
    let close: () -> Void

    /// The sign-in this sheet started, by its id.
    @State private var login: UInt64?
    @State private var pasting = false
    @State private var otherBrowser = false
    @State private var token = ""
    @State private var code = ""
    @State private var error: String?
    @State private var busy = false
    /// The account a pasted token just added.
    @State private var pasted: UInt32?

    private var current: ClaudeLoginInfo? {
        guard let l = info?.login, l.id == login else { return nil }
        return l
    }
    /// The account just added, by signing in or from a pasted token.
    private var addedNumber: UInt32? {
        if let pasted { return pasted }
        guard let n = current?.account, current?.stage == "added" else { return nil }
        return n
    }
    private var added: ClaudeAccountInfo? {
        guard let n = addedNumber else { return nil }
        return info?.accounts.first { $0.number == n }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Add a Claude Account").font(.headline)
            if addedNumber != nil {
                done
            } else if pasting {
                pasteToken
            } else {
                switch current?.stage {
                case "starting", "browser": signingIn
                case "checking": checking
                case "added": done
                case "failed" where current?.duplicate != nil: already
                case "failed": failed
                default: start
                }
            }
        }
        .padding(20)
        .frame(width: 440)
        .onAppear {
            if let l = info?.login, l.underWay { login = l.id }
        }
        .onChange(of: current?.stage) { _, stage in
            busy = false
            if stage == "cancelled" { login = nil }
        }
    }

    // MARK: States

    private var start: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Sign in with the account you want to add.")
                .fixedSize(horizontal: false, vertical: true)
            failure(error)
            HStack {
                link("Paste a token instead") { error = nil; pasting = true }
                Spacer()
                Button("Cancel") { close() }.keyboardShortcut(.cancelAction)
                Button("Sign in with Claude") { signIn() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(busy || info == nil)
            }
        }
    }

    private var signingIn: some View {
        VStack(alignment: .leading, spacing: 14) {
            progress("Signing in… Finish in your browser.")
            if otherBrowser, let url = current?.url {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Open this in a browser that's on the right account, then paste the code claude.ai shows.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                    HStack {
                        link("Copy the sign-in link") {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(url, forType: .string)
                        }
                        Spacer()
                    }
                    HStack {
                        TextField("Code from claude.ai", text: $code)
                            .textFieldStyle(.roundedBorder)
                            .onSubmit(sendCode)
                        Button("Continue") { sendCode() }
                            .disabled(busy || code.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                    failure(error)
                }
            }
            HStack {
                if !otherBrowser, current?.url != nil {
                    link("Browser on a different account?") { otherBrowser = true }
                }
                Spacer()
                Button("Cancel") { cancel() }.keyboardShortcut(.cancelAction)
            }
        }
    }

    private var checking: some View {
        progress("Signed in. Checking the account with Anthropic…")
            .padding(.bottom, 8)
    }

    /// Added: the account, then its name, asked at once, while the user knows which they signed in to.
    private var done: some View {
        let n = addedNumber ?? 0
        return VStack(alignment: .leading, spacing: 14) {
            outcome("checkmark.circle.fill", .green, "Account \(n) added", added.flatMap { $0.week?.holds == true ? "Signed in · \($0.use)" : nil } ?? "Signed in")
            if let note = pasted == nil ? current?.error : nil {
                Text(note).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            Divider()
            NameClaudeAccount(account: added, initial: added?.email ?? "Account \(n)", title: "Name this account", skip: "Skip") { name in
                call("rename", name, n) { r in
                    if case .success = r { close() }
                }
            } close: {
                close()
            }
        }
    }

    private var already: some View {
        let n = current?.duplicate ?? 0
        let name = info?.accounts.first { $0.number == n }?.label ?? "Account \(n)"
        let which = n == 1 ? "\(name), the one Claude Code is signed in with" : name
        return VStack(alignment: .leading, spacing: 14) {
            outcome("person.crop.circle.badge.checkmark", .secondary, "Already added", "You signed in to \(which).")
            Text("To add another, switch accounts on claude.ai first, then sign in again.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            HStack {
                Spacer()
                Button("Cancel") { close() }.keyboardShortcut(.cancelAction)
                Button("Sign in Again") { signIn() }.keyboardShortcut(.defaultAction).disabled(busy)
            }
        }
    }

    private var failed: some View {
        VStack(alignment: .leading, spacing: 14) {
            outcome("exclamationmark.triangle.fill", .orange, "Couldn't add the account", current?.error ?? "The sign-in didn't finish.")
            HStack {
                link("Paste a token instead") { error = nil; pasting = true }
                Spacer()
                Button("Cancel") { close() }.keyboardShortcut(.cancelAction)
                Button("Try Again") { signIn() }.keyboardShortcut(.defaultAction).disabled(busy)
            }
        }
    }

    private var pasteToken: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Paste the token `claude setup-token` printed for the account. It starts with sk-ant-oat.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            SecureField("sk-ant-oat01-…", text: $token)
                .onSubmit(keep)
            failure(error)
            HStack {
                link("Sign in with Claude instead") { token = ""; error = nil; pasting = false }
                Spacer()
                Button("Cancel") { token = ""; close() }.keyboardShortcut(.cancelAction)
                Button("Add Account") { keep() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(busy || token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
    }

    // MARK: Parts

    @ViewBuilder
    private func failure(_ text: String?) -> some View {
        if let text {
            Text(text).font(.callout).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
        }
    }

    private func outcome(_ symbol: String, _ color: Color, _ title: String, _ detail: String) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: symbol).foregroundStyle(color).font(.title2)
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                Text(detail).font(.callout).foregroundStyle(.secondary).monospacedDigit().fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func progress(_ text: String) -> some View {
        HStack(spacing: 8) {
            ProgressView().controlSize(.small)
            Text(text)
        }
    }

    private func link(_ title: String, _ action: @escaping () -> Void) -> some View {
        Button(title, action: action).buttonStyle(.link).font(.callout)
    }

    // MARK: Actions

    private func signIn() {
        busy = true
        error = nil
        code = ""
        otherBrowser = false
        call("login", nil, nil) { r in
            switch r {
            case .success(let i): login = i.login?.id
            case .failure(let e): error = e.localizedDescription
            }
            busy = false
        }
    }

    private func sendCode() {
        let value = code.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty, !busy else { return }
        busy = true
        error = nil
        call("login_code", value, nil) { r in
            busy = false
            if case .failure(let e) = r { error = e.localizedDescription } else { code = "" }
        }
    }

    private func cancel() {
        call("login_cancel", nil, nil) { _ in }
        login = nil
        close()
    }

    private func keep() {
        let value = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty, !busy else { return }
        busy = true
        call("add", value, nil) { r in
            busy = false
            switch r {
            case .success(let i):
                token = ""
                // Named next, as one signed in to is.
                if let n = i.added { pasted = n } else { close() }
            case .failure(let e):
                error = e.localizedDescription
            }
        }
    }
}

/// Add Account… for Codex: "Sign in with ChatGPT" has dinod start Codex's own sign-in, in a Codex
/// home of dino's; its page opens in the browser (or, copied, in a private window for another
/// account), and once Codex has signed in the account is added, then named. Every state says plainly
/// where it is: signing in, added, already added (which account), or failed (why, and Try Again).
private struct AddCodexAccountSheet: View {
    let info: ClaudeAccountsInfo?
    /// An `accounts` action for Codex, with its value and account; the answer to `done`.
    let ask: (String, String?, UInt32?, @escaping @MainActor (Result<ClaudeAccountsInfo, Error>) -> Void) -> Void
    let close: () -> Void

    @State private var login: UInt64?
    @State private var opened: UInt64?
    @State private var error: String?
    @State private var busy = false

    private var current: ClaudeLoginInfo? {
        guard let l = info?.login, l.id == login else { return nil }
        return l
    }
    private var added: ClaudeAccountInfo? {
        guard current?.stage == "added", let n = current?.account else { return nil }
        return info?.accounts.first { $0.number == n }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Add a ChatGPT Account").font(.headline)
            switch current?.stage {
            case "starting", "browser": signingIn
            case "added": done
            case "failed": failed
            default: start
            }
        }
        .padding(20)
        .frame(width: 440)
        .onAppear {
            if let l = info?.login, l.underWay { login = l.id }
        }
        .onChange(of: current?.url) { _, url in
            // Its page, once: in the browser the user is in.
            guard let url, let id = current?.id, opened != id, let u = URL(string: url) else { return }
            opened = id
            NSWorkspace.shared.open(u)
        }
        .onChange(of: current?.stage) { _, stage in
            busy = false
            if stage == "cancelled" { login = nil }
        }
    }

    private var start: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Sign in with the account you want to add.")
                .fixedSize(horizontal: false, vertical: true)
            if let error { Text(error).font(.callout).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true) }
            HStack {
                Spacer()
                Button("Cancel") { close() }.keyboardShortcut(.cancelAction)
                Button("Sign in with ChatGPT") { signIn() }.keyboardShortcut(.defaultAction).disabled(busy || info == nil || DinoEnvironment.isRemote)
                    .help(DinoEnvironment.remote?.signInThere ?? "")
            }
        }
    }

    private var signingIn: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Signing in… Finish in your browser.")
            }
            if let url = current?.url {
                Text("Browser on another ChatGPT account? Copy the link into a private window, and sign in with the one to add.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Button("Copy the sign-in link") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(url, forType: .string)
                }
                .buttonStyle(.link)
                .font(.callout)
            }
            HStack {
                Spacer()
                Button("Cancel") {
                    ask("login_cancel", nil, nil) { _ in }
                    login = nil
                    close()
                }
                .keyboardShortcut(.cancelAction)
            }
        }
    }

    @ViewBuilder
    private var done: some View {
        let n = current?.account ?? 0
        if current?.again == true {
            // One here already, signed in to again: it keeps its name, so nothing to ask.
            VStack(alignment: .leading, spacing: 14) {
                HStack(alignment: .top, spacing: 10) {
                    Image(systemName: "checkmark.circle.fill").foregroundStyle(.green).font(.title2)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Signed in to \(added?.label ?? "Account \(n)") again")
                    }
                }
                HStack {
                    Spacer()
                    Button("Done") { close() }.keyboardShortcut(.defaultAction)
                }
            }
        } else {
            named(n)
        }
    }

    private func named(_ n: UInt32) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .top, spacing: 10) {
                Image(systemName: "checkmark.circle.fill").foregroundStyle(.green).font(.title2)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Account \(n) added")
                    Text(added?.email ?? "Signed in").font(.callout).foregroundStyle(.secondary)
                }
            }
            Divider()
            NameClaudeAccount(account: added, initial: added?.email ?? "Account \(n)", title: "Name this account", skip: "Skip", kind: .codex) { name in
                ask("rename", name, n) { r in
                    if case .success = r { close() }
                }
            } close: {
                close()
            }
        }
    }

    private var failed: some View {
        let n = current?.duplicate
        let name = n.flatMap { n in info?.accounts.first { $0.number == n }?.label } ?? n.map { "Account \($0)" }
        return VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .top, spacing: 10) {
                Image(systemName: n == nil ? "exclamationmark.triangle.fill" : "person.crop.circle.badge.checkmark").foregroundStyle(n == nil ? .orange : .secondary).font(.title2)
                VStack(alignment: .leading, spacing: 2) {
                    Text(n == nil ? "Couldn't add the account" : "Already added")
                    Text(name.map { n == 1 ? "You signed in to \($0), the one Codex is signed in with." : "You signed in to \($0)." } ?? current?.error ?? "The sign-in didn't finish.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            HStack {
                Spacer()
                Button("Cancel") { close() }.keyboardShortcut(.cancelAction)
                Button("Try Again") { signIn() }.keyboardShortcut(.defaultAction).disabled(busy)
            }
        }
    }

    private func signIn() {
        busy = true
        error = nil
        ask("login", nil, nil) { r in
            switch r {
            case .success(let i): login = i.login?.id
            case .failure(let e): error = e.localizedDescription
            }
            busy = false
        }
    }
}

/// "Name this account": a name for one of the user's Claude accounts, so they can tell them apart
/// ("Work", "Personal"). Anthropic tells dino nothing of whose an added account is (its token can
/// only make model calls), so the user names it; account 1 starts as Claude Code's email. Asked
/// right after an account is added, and from a row's Rename….
struct NameClaudeAccount: View {
    let account: ClaudeAccountInfo?
    /// What the field starts with: the account's email when known, else "Account 3".
    let initial: String
    let title: String
    /// The button that leaves it as it is: "Skip" after adding, "Cancel" from Rename….
    let skip: String
    /// A sheet of its own (Rename…), not a part of Add Account's.
    var standalone = false
    var kind = AccountsKind.claude
    let save: (String) -> Void
    let close: () -> Void

    @State private var name = ""
    @State private var started = false
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(title).font(.headline)
            Text(account?.isOwn == true
                 ? "Leave it empty to use \(kind.agent)'s email."
                 : kind == .claude
                 ? "Anthropic doesn't say whose account this is, so name it now."
                 : "Leave it empty to use the account's email.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            TextField("Work, Personal…", text: $name)
                .textFieldStyle(.roundedBorder)
                .focused($focused)
                .onSubmit { save(name) }
                .accessibilityLabel("Account name")
            HStack {
                Spacer()
                Button(skip) { close() }.keyboardShortcut(.cancelAction)
                Button("Save") { save(name) }.keyboardShortcut(.defaultAction)
            }
        }
        .padding(standalone ? 20 : 0)
        .frame(width: standalone ? 400 : nil)
        .onAppear {
            guard !started else { return }
            started = true
            name = initial
            focused = true
        }
    }
}
