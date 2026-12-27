import SwiftUI

/// ⌘K: go to a session by a few letters of it. dino's own sessions are listed as it opens and
/// narrow with each letter, from what the app already has (nothing is asked of dinod for them);
/// Return opens the one picked. Conversations where the words were said, archived sessions and
/// ones outside dino are looked for meanwhile and listed below as dinod answers.
struct SessionSearch: View {
    @EnvironmentObject var model: DinoModel
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        SessionSearchList(
            sessions: model.sessions, order: model.sidebarOrder, selected: model.selected, archived: model.archived,
            searched: model.searched, search: Self.ask,
            open: { f in
                close()
                // After the sheet is gone, so what opening it shows isn't stacked on it.
                DispatchQueue.main.async { model.openFound(f) }
            },
            browse: {
                close()
                DispatchQueue.main.async {
                    model.loadFound()
                    model.showContinue = true
                }
            },
            close: close
        )
    }

    private func close() {
        dismiss()
        model.showSessionSearch = false
    }

    /// dinod's answer to a search: conversations with `query` in their name or said in them. Nil
    /// when a newer search took its place, or dinod can't be asked.
    static func ask(_ query: String) async -> SessionSearchList.Answer? {
        let words = ContinueSheet.words(query)
        return await Task.detached {
            guard let r = try? DinoConnection(path: DinoEnvironment.socketPath).found(cloud: false, limit: 40, query: query) else { return nil }
            return SessionSearchList.Answer(words: words, found: r.sessions, said: r.said)
        }.value
    }

    static let title = "Search Sessions…"
}

/// The list itself, on what it's given: the app's model in the app (`SessionSearch`).
struct SessionSearchList: View {
    let sessions: [SessionInfo]
    /// The sessions' ids as the sidebar lists them.
    let order: [String]
    /// The session shown now: the others come first while nothing is typed.
    let selected: String?
    let archived: [ArchivedInfo]
    /// What a session is searched by (`DinoModel.searched`).
    let searched: (SessionInfo) -> [String]
    /// Ask dinod for what the app doesn't have.
    let search: (String) async -> Answer?
    let open: (FoundSession) -> Void
    /// The session browser, with everything there is and each conversation to read.
    let browse: () -> Void
    let close: () -> Void

    @State private var query = ""
    /// The row picked, by its id; the first when nil or gone.
    @State private var picked: String?
    @State private var answer = Answer()
    @State private var looking = false
    @FocusState private var focused: Bool

    /// What dinod found for `words`.
    struct Answer: Equatable {
        var words: [String] = []
        var found: [FoundSession] = []
        var said: [String: Said] = [:]
    }

    private var words: [String] { ContinueSheet.words(query) }

    var body: some View {
        let (words, rows) = (words, rows)
        let at = at(rows)
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
                TextField("Go to a session: its name, its folder, or what was said in it", text: $query)
                    .textFieldStyle(.plain)
                    .font(.title3)
                    .focused($focused)
                    .onSubmit(submit)
                    .onKeyPress(.downArrow) { move(1); return .handled }
                    .onKeyPress(.upArrow) { move(-1); return .handled }
                    .onExitCommand(perform: close)
                    .accessibilityLabel("Search sessions")
                if looking { ProgressView().controlSize(.small).help("Looking in conversations") }
            }
            .padding(14)
            Divider()
            ScrollViewReader { proxy in
                List {
                    ForEach(Array(rows.enumerated()), id: \.element.id) { i, f in
                        FoundRow(session: f, said: Self.valid(answer, words)?.said[f.session_id], words: words, place: Self.place(f))
                            .padding(.horizontal, 6)
                            .background(RoundedRectangle(cornerRadius: 5).fill(i == at ? Color.accentColor.opacity(0.22) : .clear))
                            .contentShape(Rectangle())
                            .onTapGesture { open(f) }
                            .listRowSeparator(.hidden)
                            .id(f.id)
                            .accessibilityAddTraits(.isButton)
                    }
                    if rows.isEmpty {
                        Text(looking ? "Looking in conversations…" : words.isEmpty ? "No other sessions" : "Nothing matches “\(query)”").foregroundStyle(.tertiary)
                    }
                }
                .listStyle(.plain)
                .onChange(of: picked) { _, id in if let id { proxy.scrollTo(id) } }
            }
            Divider()
            HStack {
                Text("↩ opens it · ↑↓ · Esc").font(.caption).foregroundStyle(.secondary)
                Spacer()
                Button("Browse All Sessions… ⇧⌘K", action: browse).buttonStyle(.link).font(.caption)
            }
            .padding(.horizontal, 12).padding(.vertical, 7)
        }
        .frame(width: 620, height: 440)
        .onAppear { focused = true }
        .onChange(of: query) { _, _ in picked = nil }
        // What the app doesn't have, once the typing pauses for a moment; an answer for words typed
        // over meanwhile is dropped.
        .task(id: query) {
            let asked = query.trimmingCharacters(in: .whitespaces)
            guard !asked.isEmpty else {
                looking = false
                return
            }
            looking = true
            try? await Task.sleep(for: .milliseconds(80))
            guard !Task.isCancelled else { return }
            let found = await search(asked)
            guard !Task.isCancelled else { return }
            if let found, found != answer { answer = found }
            looking = false
        }
    }

    private var rows: [FoundSession] {
        Self.rows(words: words, sessions: sessions, order: order, selected: selected, archived: archived, answer: answer, searched: searched)
    }

    /// Where the row picked is among `rows`: the first when none is, or it's gone.
    private func at(_ rows: [FoundSession]) -> Int {
        picked.flatMap { id in rows.firstIndex { $0.id == id } } ?? 0
    }

    /// Return: open the row picked, as listed now.
    private func submit() {
        let rows = rows
        if !rows.isEmpty { open(rows[at(rows)]) }
    }

    /// Pick the row `by` rows down.
    private func move(_ by: Int) {
        let rows = rows
        guard !rows.isEmpty else { return }
        picked = rows[min(max(at(rows) + by, 0), rows.count - 1)].id
    }

    /// `answer`, if it's for `words`.
    static func valid(_ answer: Answer, _ words: [String]) -> Answer? {
        answer.words == words ? answer : nil
    }

    /// Where a row's session is, said beside its folder.
    static func place(_ f: FoundSession) -> String? {
        switch f.source {
        case "dino": nil
        case "archived": nil
        case "running": "running outside dino"
        default: "not open"
        }
    }

    /// What a search for `words` lists, best first:
    /// 1. dino's sessions with the words in what they're called (`searched`), as the sidebar
    ///    orders them (`order`). With no words: every one with a screen, the one shown now
    ///    (`selected`) last.
    /// 2. dino's sessions the words were said in.
    /// 3. Archived sessions, by name or by what was said.
    /// 4. Conversations outside dino: running in another terminal, then finished ones.
    /// 1 and the names of 3 need nothing from dinod; the rest is `answer`, used where it's for
    /// these words (an older answer still lists what it has whose name matches).
    static func rows(words: [String], sessions: [SessionInfo], order: [String], selected: String?, archived: [ArchivedInfo], answer: Answer, searched: (SessionInfo) -> [String]) -> [FoundSession] {
        let place = Dictionary(order.enumerated().map { ($1, $0) }, uniquingKeysWith: { a, _ in a })
        let sorted = sessions.enumerated().sorted { a, b in (place[a.element.id] ?? order.count + a.offset) < (place[b.element.id] ?? order.count + b.offset) }.map(\.element)
        guard !words.isEmpty else {
            let all = ContinueSheet.ours(words: [], sessions: sorted.filter { $0.headless != true }, archived: [], said: [:], searched: searched, all: true)
            return all.filter { $0.ours != selected } + all.filter { $0.ours == selected }
        }
        let said = valid(answer, words)?.said ?? [:]
        let named = ContinueSheet.ours(words: words, sessions: sorted, archived: archived, said: [:], searched: searched)
        let all = ContinueSheet.ours(words: words, sessions: sorted, archived: archived, said: said, searched: searched)
        let isNamed = Set(named.map(\.id))
        let saidIn = all.filter { !isNamed.contains($0.id) }
        let live = named.filter { $0.source == "dino" } + saidIn.filter { $0.source == "dino" }
        let kept = named.filter { $0.source == "archived" } + saidIn.filter { $0.source == "archived" }
        // dinod leaves dino's own conversations out of what it lists; its running ones come whatever the words.
        let outside = answer.found.filter { f in
            f.source != "cloud" && (ContinueSheet.has(words, in: [f.title, f.cwd ?? "", f.terminal ?? "", f.session_id]) || said[f.session_id] != nil)
        }
        return live + kept + outside.filter { $0.source == "running" } + outside.filter { $0.source != "running" }
    }
}

extension DinoModel {
    /// Open what a search listed: go to a session of dino's, bring an archived one back, or
    /// continue in dino a conversation from outside it (one running elsewhere after asking, as
    /// the session browser does).
    func openFound(_ f: FoundSession) {
        if f.ours != nil {
            open(f)
        } else if f.source == "running" {
            showContinue = false
            askToMove(f)
        } else {
            adopt(f)
        }
    }
}
