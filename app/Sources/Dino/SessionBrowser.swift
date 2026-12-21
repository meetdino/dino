import SwiftUI

/// ⇧⌘K. Every agent session on this Mac and in the cloud: running elsewhere, idle, done. Pick one to
/// read its conversation, then resume or move it into dino. A search looks in what was said in
/// conversations too, and lists dino's own sessions with the rest: Return goes to one.
struct ContinueSheet: View {
    @EnvironmentObject var model: DinoModel
    @Environment(\.dismiss) private var dismiss
    @State private var query = ""
    @State private var agent = "all"
    @State private var folder: String?
    @State private var selection: String?
    @State private var doneShown = 50
    /// Showing what the user hid, to show some again.
    @State private var showHidden = false
    @FocusState private var typing: Bool

    private var sessions: [FoundSession] { showHidden ? model.hiddenFound : model.found }

    /// The search's words.
    private var words: [String] { Self.words(query) }
    /// Where they were said, once dinod has answered for these words.
    private var said: [String: Said] { Self.words(model.saidQuery) == words ? model.said : [:] }

    private func matches(_ f: FoundSession) -> Bool {
        if agent != "all" && f.agent != agent { return false }
        if let folder, f.cwd != folder { return false }
        // dino's own are listed only when they match.
        if f.ours != nil || words.isEmpty { return true }
        return Self.has(words, in: [f.title, f.cwd ?? "", f.terminal ?? "", f.session_id]) || said[f.session_id] != nil
    }

    private var groups: [Bucket] {
        let ours = showHidden ? [] : Self.ours(words: words, sessions: model.sessions, archived: model.archived, said: said, searched: model.searched)
        let all = (ours + sessions).filter(matches)
        return [
            Bucket(id: "dino", title: "In dino", note: "↩ goes to it", items: all.filter { $0.ours != nil }),
            Bucket(id: "running", title: "Running", note: "Working in another terminal. dino can continue one once its current turn ends.",
                  items: all.filter { $0.source == "running" && $0.isBusy }),
            Bucket(id: "idle", title: "Idle", note: "Open in another terminal, waiting for a prompt",
                  items: all.filter { $0.source == "running" && !$0.isBusy }),
            Bucket(id: "done", title: "Done", note: nil, items: all.filter { $0.source == "recent" }),
            Bucket(id: "cloud", title: "Cloud", note: model.loadingCloud ? "Checking…" : nil,
                  items: all.filter { $0.source == "cloud" }),
        ]
    }

    private var visible: [FoundSession] {
        groups.flatMap { $0.id == "done" ? Array($0.items.prefix(doneShown)) : $0.items }
    }

    /// The row selected, among those listed: dinod's, and dino's own that a search lists with them.
    private var selected: FoundSession? { visible.first { $0.id == selection } }

    /// Folders with sessions, most recently used first.
    private var folders: [String] {
        var seen = Set<String>()
        return sessions.sorted { $0.updated_at > $1.updated_at }.compactMap(\.cwd).filter { seen.insert($0).inserted }
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            HStack(spacing: 0) {
                list.frame(width: 390)
                Divider()
                if let f = selected {
                    let at = said[f.session_id]?.at
                    SessionDetail(session: f, at: at, words: words).id("\(f.id) \(at ?? 0)")
                } else {
                    Text(visible.isEmpty ? "" : "Select a session to read it")
                        .foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            }
            Divider()
            footer
        }
        .sheetSize(width: 1040, height: 660, minWidth: 640, minHeight: 400)
        .onAppear {
            if selection == nil { selection = visible.first?.id }
            typing = true
        }
        // What's typed is looked for in every conversation, however old, once typing pauses.
        .task(id: query) {
            try? await Task.sleep(for: .milliseconds(250))
            if !Task.isCancelled { model.searchHistory(query.trimmingCharacters(in: .whitespaces)) }
        }
        // A search starts at its first match, and stays there as more come in, until the user
        // picks another.
        .onChange(of: query) { _, _ in selection = visible.first?.id }
        .onChange(of: visible.map(\.id)) { old, ids in
            if selection.map({ !ids.contains($0) }) ?? true || (!words.isEmpty && selection == old.first) { selection = ids.first }
        }
    }

    private var header: some View {
        HStack(spacing: 10) {
            Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
            TextField("Search sessions: a name, a folder, or what was said in one", text: $query)
                .textFieldStyle(.plain).font(.title3)
                .focused($typing)
                // The list's keys, while typing.
                .onKeyPress(.downArrow) { move(1); return .handled }
                .onKeyPress(.upArrow) { move(-1); return .handled }
                // Return, while typing: what the detail's first button does for the one selected.
                .onSubmit(submit)
            Picker("Agent", selection: $agent) {
                Text("All").tag("all")
                Text("Claude").tag("claude")
                Text("Codex").tag("codex")
            }
            .pickerStyle(.segmented).labelsHidden().fixedSize()
            Menu {
                Button("Any folder") { folder = nil }
                Divider()
                ForEach(folders.prefix(30), id: \.self) { f in
                    Button(shortPath(f)) { folder = f }
                }
            } label: {
                Label(folder.map { URL(fileURLWithPath: $0).lastPathComponent } ?? "Any folder", systemImage: "folder")
            }
            .menuStyle(.borderlessButton).fixedSize()
            .help(folder.map(shortPath) ?? "Only sessions in one folder")
        }
        .padding(.horizontal, 14).padding(.vertical, 11)
    }

    private func submit() {
        guard let f = selected, f.unsure == nil else { return }
        if f.source == "cloud" {
            // Its page; bringing a web session over is the button beside it.
            if let url = f.url.flatMap(URL.init(string:)) { NSWorkspace.shared.open(url) }
        } else {
            model.openFound(f)
        }
    }

    /// Select the session `by` rows down the list.
    private func move(_ by: Int) {
        let ids = visible.map(\.id)
        guard !ids.isEmpty else { return }
        let i = selection.flatMap(ids.firstIndex) ?? -1
        selection = ids[min(max(i + by, 0), ids.count - 1)]
    }

    private var list: some View {
        ScrollViewReader { proxy in
            sessionList.onChange(of: selection) { _, id in
                if let id { proxy.scrollTo(id) }
            }
        }
    }

    private var sessionList: some View {
        List(selection: $selection) {
            ForEach(groups) { g in
                let items = g.id == "done" ? Array(g.items.prefix(doneShown)) : g.items
                let olderToo = g.id == "done" && !showHidden && (model.historyMore || model.loadingHistory)
                if !items.isEmpty || (g.id == "cloud" && model.loadingCloud) || (g.id == "done" && !model.loadedHistory) || olderToo {
                    Section {
                        ForEach(items) { f in
                            FoundRow(session: f, said: said[f.session_id], words: words).tag(f.id).id(f.id).contextMenu { menu(f) }
                        }
                        if g.id == "done" && !model.loadedHistory {
                            HStack(spacing: 6) { ProgressView().controlSize(.small); Text("Reading conversations…").foregroundStyle(.secondary) }
                        }
                        if g.items.count > items.count {
                            Button("Show \(min(100, g.items.count - items.count)) more of \(g.items.count - items.count)") { doneShown += 100 }
                                .buttonStyle(.link).font(.caption)
                        } else if g.id == "done" && model.loadingHistory {
                            HStack(spacing: 6) { ProgressView().controlSize(.small); Text(query.isEmpty ? "Reading older conversations…" : "Searching every conversation…").foregroundStyle(.secondary) }
                        } else if olderToo {
                            Button(query.isEmpty ? "Show older conversations" : "Show more matches") {
                                doneShown = max(doneShown, items.count + 100)
                                model.showMoreHistory()
                            }
                            .buttonStyle(.link).font(.caption)
                        }
                    } header: {
                        HStack(spacing: 6) {
                            Text(g.title)
                            Text("\(g.items.count)").foregroundStyle(.tertiary).monospacedDigit()
                            if let note = g.note { Text(note).foregroundStyle(.tertiary).font(.caption).lineLimit(1) }
                        }
                    }
                }
            }
        }
        .listStyle(.sidebar)
        .overlay {
            if showHidden && visible.isEmpty {
                Text(query.isEmpty && folder == nil ? "Nothing is hidden" : "Nothing matches").foregroundStyle(.secondary)
            } else if !showHidden && visible.isEmpty && model.loadedHistory && !model.historyMore && !model.loadingHistory {
                Text(query.isEmpty && folder == nil ? "No sessions found" : "Nothing matches").foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder
    private func menu(_ f: FoundSession) -> some View {
        if f.ours != nil {
            Button(f.source == "archived" ? "Unarchive" : "Go to Session") { model.open(f) }
        } else if f.unsure == nil {
            Button(f.source == "running" ? "Continue in dino…" : "Continue in dino") { continueIn(f) }
        }
        if let url = f.url.flatMap(URL.init(string:)) {
            Button("Open in Browser") { NSWorkspace.shared.open(url) }
        }
        if !f.session_id.isEmpty {
            Button("Copy Session ID") {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(f.session_id, forType: .string)
            }
        }
        if let cwd = f.cwd {
            Button("Only This Folder") { folder = cwd }
        }
        if !f.session_id.isEmpty || f.source == "running", f.source != "cloud", f.ours == nil {
            Divider()
            Button(showHidden ? "Unhide" : "Hide") { model.hide(f, !showHidden) }
        }
    }

    private func continueIn(_ f: FoundSession) {
        if f.source == "running" {
            model.showContinue = false
            model.askToMove(f)
        } else {
            model.adopt(f)
        }
    }

    private var footer: some View {
        HStack {
            Text(showHidden ? "Hidden sessions · Unhide one from its menu" : "↑↓ to browse · ↩ to go to it, or continue it in dino · Esc to close")
                .font(.caption).foregroundStyle(.secondary)
            Spacer()
            if showHidden || model.hiddenCount > 0 {
                Button(showHidden ? "Show All Sessions" : "Show Hidden (\(model.hiddenCount))") {
                    showHidden.toggle()
                    if showHidden { model.loadHidden() }
                }
                .help(showHidden ? "Back to the sessions you can continue" : "Sessions you hid, to show some again")
            }
            Button("Close") { dismiss() }.keyboardShortcut(.cancelAction)
        }
        .padding(10)
    }

    struct Bucket: Identifiable {
        let id: String
        let title: String
        let note: String?
        let items: [FoundSession]
    }
}

extension ContinueSheet {
    /// A search's words: each is looked for, in any case and any order.
    static func words(_ query: String) -> [String] {
        query.lowercased().split(whereSeparator: \.isWhitespace).map(String.init)
    }

    /// Every one of `words` is in one of `texts`.
    static func has(_ words: [String], in texts: [String]) -> Bool {
        words.allSatisfy { w in texts.contains { $0.localizedCaseInsensitiveContains(w) } }
    }

    /// dino's own sessions, then its archived ones, that a search for `words` lists: those with
    /// the words in what a session is searched by (`searched`: its name, folder, branch…), or
    /// said in their conversation (`said`, by conversation id). None without words (they're in
    /// the sidebar), or with `all`, every session.
    static func ours(words: [String], sessions: [SessionInfo], archived: [ArchivedInfo], said: [String: Said], searched: (SessionInfo) -> [String], all: Bool = false) -> [FoundSession] {
        guard !words.isEmpty || all else { return [] }
        let now = UInt64(Date().timeIntervalSince1970)
        func row(_ source: String, _ id: String, agent: String, conversation: String?, title: String, cwd: String?, at: UInt64) -> FoundSession {
            FoundSession(source: source, agent: agent, session_id: conversation ?? "", title: title, cwd: cwd, updated_at: at, args: [], ours: id)
        }
        let live = sessions.filter { s in (all && words.isEmpty) || has(words, in: searched(s)) || s.conversation.map { said[$0] != nil } ?? false }.map { s in
            row("dino", s.id, agent: s.inside?.agent ?? s.agent_id, conversation: s.conversation, title: s.display, cwd: s.here, at: s.output_ms_ago.map { now - min(now, $0 / 1000) } ?? 0)
        }
        let kept = archived.filter { a in (all && words.isEmpty) || has(words, in: [a.display, a.name, a.cwd, a.branch ?? "", a.launcher]) || a.agent_session.map { said[$0] != nil } ?? false }.map { a in
            row("archived", a.id, agent: a.agent ?? a.launcher, conversation: a.agent_session, title: a.display, cwd: a.cwd, at: a.archived_at)
        }
        return live + kept
    }

    /// `text` with each of `words` in it (in any case) set off, for a line that says where a
    /// search's words are.
    static func marked(_ text: String, words: [String]) -> AttributedString {
        var out = AttributedString()
        var rest = text[...]
        while let r = words.compactMap({ rest.range(of: $0, options: .caseInsensitive) }).filter({ !$0.isEmpty }).min(by: { $0.lowerBound < $1.lowerBound }) {
            out += AttributedString(rest[..<r.lowerBound])
            var hit = AttributedString(rest[r])
            hit.foregroundColor = .primary
            hit.inlinePresentationIntent = .stronglyEmphasized
            out += hit
            rest = rest[r.upperBound...]
        }
        return out + AttributedString(rest)
    }
}

extension DinoModel {
    /// Go to one of dino's own that the session browser listed: the session, or the archived one
    /// brought back.
    func open(_ f: FoundSession) {
        guard let id = f.ours else { return }
        showContinue = false
        if f.source == "archived" {
            if let a = archived.first(where: { $0.id == id }) { unarchive(a) }
        } else {
            select(id)
        }
    }
}

struct FoundRow: View {
    let session: FoundSession
    /// Where the search's `words` were said in it, if they were.
    var said: Said?
    var words: [String] = []
    /// Where it is, said after its folder ("not open").
    var place: String?

    /// Who said it, as the row tells it.
    private var who: String {
        switch said?.role {
        case "user": "You"
        case "task": "Task"
        case "tool": "\(session.agentName) ran"
        default: session.agentName
        }
    }

    var body: some View {
        HStack(spacing: 8) {
            AgentBadge(agent: session.agent)
            VStack(alignment: .leading, spacing: 2) {
                Text(session.title).lineLimit(1)
                Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.head)
                if let said {
                    Text(AttributedString(who + ": ") + ContinueSheet.marked(said.text, words: words))
                        .font(.caption).foregroundStyle(.secondary).lineLimit(2)
                }
            }
            Spacer(minLength: 4)
            if session.isBusy {
                Circle().fill(SessionStatus.working.color).frame(width: 6, height: 6).help("Working")
            }
            Text(ago(session.updated_at)).font(.caption.monospacedDigit()).foregroundStyle(.tertiary)
        }
        .padding(.vertical, 2)
    }

    private var detail: String {
        var parts: [String] = []
        if let cwd = session.cwd { parts.append(shortPath(cwd)) }
        if let t = session.terminal { parts.append(session.source == "cloud" ? t : "in \(t)") }
        if session.source == "cloud", let s = session.status { parts.append(s) }
        if session.unsure != nil { parts.append("can't tell which conversation") }
        if session.source == "archived" { parts.append("archived") }
        if let place { parts.append(place) }
        return parts.joined(separator: " · ")
    }
}

/// The selected session: what it is, its conversation, and what can be done with it.
private struct SessionDetail: View {
    @EnvironmentObject var model: DinoModel
    let session: FoundSession
    /// Where a search's `words` were said in its conversation (`Said.at`): shown up to there.
    var at: UInt64?
    var words: [String] = []
    @State private var path: String?

    private var state: (String, Color) {
        switch session.source {
        case "dino": ("In dino", .secondary)
        case "archived": ("Archived in dino", .secondary)
        // Which conversation it's on, and so whether it's working, dino can't tell.
        case "running" where session.unsure != nil: ("Running", .secondary)
        case "running": session.isBusy ? ("Running", SessionStatus.working.color) : ("Idle", .secondary)
        case "cloud": (session.status ?? "Cloud", .blue)
        default: ("Done", SessionStatus.done.color)
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            VStack(alignment: .leading, spacing: 6) {
                Text(session.title).font(.title3.weight(.semibold)).lineLimit(2).textSelection(.enabled)
                HStack(spacing: 6) {
                    AgentBadge(agent: session.agent)
                    Text(state.0).font(.caption.weight(.medium)).foregroundStyle(state.1)
                    Text(facts).font(.caption).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                }
                HStack(spacing: 8) {
                    actions
                    Spacer()
                    if !session.session_id.isEmpty {
                        Text(session.session_id).font(.caption2.monospaced()).foregroundStyle(.tertiary).textSelection(.enabled).lineLimit(1)
                    }
                }
                .padding(.top, 4)
            }
            .padding(14)
            Divider()
            if session.source == "cloud" {
                CloudNote(session: session)
            } else if let unsure = session.unsure {
                UnsureNote(session: session, unsure: unsure)
            } else if session.session_id.isEmpty, session.ours != nil {
                Text("It has no conversation to read.").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                SessionPreview(session: session, path: $path, at: at, words: words)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var facts: String {
        var parts: [String] = []
        if let cwd = session.cwd { parts.append(shortPath(cwd)) }
        if session.source == "running", let t = session.terminal { parts.append("in \(t)") }
        if let pid = session.pid { parts.append("pid \(pid)") }
        let when = ago(session.updated_at)
        if !when.isEmpty { parts.append(when) }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder
    private var actions: some View {
        switch session.source {
        case "dino", "archived":
            Button(session.source == "archived" ? "Unarchive" : "Go to Session") { model.open(session) }
                .keyboardShortcut(.defaultAction)
                .help(session.source == "archived" ? "Brings it back from Archived, with its conversation" : "Shows this session")
        case "running" where session.unsure != nil:
            EmptyView()
        case "running":
            Button("Continue in dino…") {
                model.showContinue = false
                model.askToMove(session)
            }
            .keyboardShortcut(.defaultAction)
            .help(session.isBusy ? "dino waits for its current turn to end, closes it in \(session.terminal ?? "its terminal") and continues it here" : "dino closes it in \(session.terminal ?? "its terminal") and continues it here")
        case "cloud":
            if let url = session.url.flatMap(URL.init(string:)) {
                Button("Open in Browser") { NSWorkspace.shared.open(url) }.keyboardShortcut(.defaultAction)
            }
            Button(session.session_id.isEmpty ? "Pick a Web Session…" : "Continue in dino") { model.adopt(session) }
        default:
            Button("Continue in dino") { model.adopt(session) }
                .keyboardShortcut(.defaultAction)
                .help("Continues this conversation as a dino session in \(session.cwd.map(shortPath) ?? "your home folder")")
        }
        if let path, Folders.here {
            Button {
                NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
            } label: {
                Image(systemName: "doc.text.magnifyingglass")
            }
            .help("Show the transcript file in Finder")
            .accessibilityLabel("Show the transcript file in Finder")
        }
    }
}

/// A local session's conversation, read from its transcript. Running ones follow along.
private struct SessionPreview: View {
    let session: FoundSession
    @Binding var path: String?
    /// Where a search's `words` were said (`Said.at`): the conversation is shown up to there,
    /// until its end is asked for.
    var at: UInt64?
    var words: [String] = []
    @State private var toEnd = false
    @State private var page: ConversationPage?
    @State private var failed: String?

    private var before: UInt64? { toEnd ? nil : at }

    var body: some View {
        let (agent, id) = (session.agent, session.session_id)
        VStack(spacing: 0) {
            if at != nil {
                HStack {
                    Text(toEnd ? "The end of the conversation" : "Up to where it was said").foregroundStyle(.secondary)
                    Spacer()
                    Button(toEnd ? "Show Where It Was Said" : "Show the End") { toEnd.toggle() }.buttonStyle(.link)
                }
                .font(.caption).padding(.horizontal, 14).padding(.vertical, 6)
                Divider()
            }
            ConversationView(page: page, agent: agent, loading: page == nil && failed == nil, unreadable: failed ?? "This conversation can’t be read.", find: before == nil ? [] : words) {
                try? await ConversationPage.fetch(agent: agent, id: id, before: $0).get()
            }
            .id(toEnd)
        }
        .task(id: toEnd) {
            page = nil
            await load()
            // A live session keeps talking; follow it, when its end is what's shown.
            while before == nil && ["running", "dino"].contains(session.source) && !Task.isCancelled {
                try? await Task.sleep(for: .seconds(3))
                if !Task.isCancelled { await load() }
            }
        }
    }

    private func load() async {
        switch await ConversationPage.fetch(agent: session.agent, id: session.session_id, before: before) {
        case .success(let p):
            if p != page { page = p }
            path = p.path
        case .failure(let e):
            if page == nil { failed = e.localizedDescription }
        }
    }
}

/// A running agent whose conversation dino can't tell: why, and that there's nothing to continue.
private struct UnsureNote: View {
    let session: FoundSession
    let unsure: Unsure

    var body: some View {
        VStack(spacing: 10) {
            Image(systemName: "questionmark.circle").font(.system(size: 30)).foregroundStyle(.tertiary)
            Text("dino can't tell which conversation this \(session.agentName) is on.").font(.headline)
            Text(unsure.why)
            Text("So there's nothing for dino to continue: it keeps running in \(session.terminal ?? "its terminal").")
        }
        .foregroundStyle(.secondary).multilineTextAlignment(.center)
        .frame(maxWidth: 420).frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

/// Cloud sessions have no transcript here: what the provider says, and where to see it.
private struct CloudNote: View {
    let session: FoundSession

    var body: some View {
        VStack(spacing: 10) {
            Image(systemName: "cloud").font(.system(size: 30)).foregroundStyle(.tertiary)
            if session.session_id.isEmpty {
                Text("Claude Code on the web keeps its sessions in the cloud. Continue opens a picker, and the session you choose is brought into a checkout on your Mac.")
            } else {
                Text("This task runs in \(AgentNames.of(session.agent))'s cloud. Open it there to read its conversation.")
                if let url = session.url, let u = URL(string: url) {
                    Link(url, destination: u).font(.caption)
                }
            }
        }
        .foregroundStyle(.secondary).multilineTextAlignment(.center)
        .frame(maxWidth: 380).frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}
