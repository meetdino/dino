import SwiftUI

// Two layers: the tabs along the top are the terminals (every shell, one with an agent typed into
// it included), like Ghostty's; the sidebar is every agent, and one picked there shows in the
// terminal area without a tab. Closing a tab ends its shells, as in a terminal; an agent in a split
// with one stays, in the sidebar.

extension SessionInfo {
    /// The agent it runs: its own, or the one typed into the shell while it runs there, which is
    /// the session's agent then (its controls, status, fork); "shell" for a plain shell.
    var agent: String { inside?.agent ?? agent_id }

    /// A shell with no agent in it: it lives in the tabs only, not in the sidebar.
    var plainShell: Bool { agent_id == "shell" && inside == nil }

    /// It says how it's doing itself: hooks or its agent's own signal (working, done, needs you),
    /// or, typed into a shell, the agent's own status. A bell from it isn't a question then.
    var reportsStatus: Bool { activity != nil || needs != nil || inside?.status != nil }
}

extension DinoModel {
    /// The sessions the sidebar lists: agents, including one started by hand in a shell, but not a
    /// run with no screen to open.
    var sidebarSessions: [SessionInfo] { sessions.filter { !$0.plainShell && $0.headless != true } }

    /// Drop tabs whose shell is gone and give every new shell one, wherever it was started
    /// (⌘T, `dino .`, an agent's tool). Called with the sessions dinod reports.
    func syncTabs(_ next: [SessionInfo]) {
        let shells = Set(next.filter { $0.agent_id == "shell" }.map(\.id))
        var t = tabs.filter { shells.contains($0) }
        for s in next where s.agent_id == "shell" && !t.contains(s.id) {
            t.append(s.id)
        }
        if t != tabs { tabs = t }
    }

    /// A tab for shell `id`, right after the current one, unless it has one. An agent has none.
    func openTab(_ id: String) {
        guard !tabs.contains(id), sessions.first(where: { $0.id == id })?.agent_id == "shell" else { return }
        let at = selected.flatMap { tabs.firstIndex(of: $0) }.map { $0 + 1 } ?? tabs.endIndex
        tabs.insert(id, at: at)
    }

    /// The tabs as shown: a split is one tab, under whichever of its two comes first.
    var shownTabs: [String] {
        var seen = Set<String>()
        return tabs.filter { id in
            guard !seen.contains(id) else { return false }
            if let split = split(of: id) { seen.formUnion(split.panes) }
            seen.insert(id)
            return true
        }
    }

    /// The tab showing `id`: its own, or its split's.
    func tab(of id: String?) -> String? {
        guard let id else { return nil }
        if let split = split(of: id) {
            return shownTabs.first { split.contains($0) }
        }
        return shownTabs.contains(id) ? id : nil
    }

    /// ⌘⇧] and ⌘⇧[, wrapping.
    func cycleTabs(by step: Int) {
        let shown = shownTabs
        guard !shown.isEmpty else { return }
        let at = tab(of: selected).flatMap { shown.firstIndex(of: $0) } ?? (step > 0 ? -1 : 0)
        select(shown[((at + step) % shown.count + shown.count) % shown.count])
    }

    /// Close tab `id` without asking: its shells end (⌘Z brings them back for a while); an agent in
    /// its split stays, in the sidebar. The next tab along takes over, as in Ghostty.
    func dropTab(_ id: String) {
        let shown = shownTabs
        let at = shown.firstIndex(of: tab(of: id) ?? id) ?? 0
        let members = split(of: id)?.panes ?? [id]
        let before = layoutBefore()
        tabs.removeAll { members.contains($0) }
        let shells = members.filter { m in sessions.first { $0.id == m }?.agent_id == "shell" }
        // ⌘Z puts it back: a shell is kept by dinod until the time to undo is up.
        closed(since: before, members: members, shells: shells, name: "Close Tab") { [weak self] in
            self?.dropTab(id)
        }
        for m in shells { endShell(m) }
        let rest = shownTabs
        if rest.isEmpty {
            // The last tab: an agent it was split with is still there to show.
            select(members.first { m in sessions.contains { $0.id == m && $0.agent_id != "shell" } })
        } else if members.contains(selected ?? "") || selected == nil {
            select(rest[min(at, rest.count - 1)])
        }
    }
}

/// The tabs, in the window's toolbar. With none, an agent shown on its own, its name is there.
struct TabStrip: View {
    @EnvironmentObject var model: DinoModel
    /// The toolbar can make it narrower than all its tabs (see `GivesWay`).
    @State private var gives = false

    var body: some View {
        let shown = model.shownTabs
        let current = model.tab(of: model.selected)
        HStack(spacing: 2) {
            if !shown.isEmpty {
                ScrollViewReader { strip in
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 0) {
                            ForEach(shown, id: \.self) { id in
                                if let s = model.sessions.first(where: { $0.id == id }) {
                                    TabItem(session: s, selected: id == current)
                                }
                            }
                        }
                        // They share the room there is, down to a tab's narrowest; then they scroll.
                        .containerRelativeFrame(.horizontal) { room, _ in max(room, CGFloat(shown.count) * TabItem.narrowest) }
                    }
                    // Sideways only, and only once the tabs overflow: not even a bounce while they fit.
                    .scrollBounceBehavior(.basedOnSize, axes: [.horizontal, .vertical])
                    .onChange(of: current) { if let current { strip.scrollTo(current) } }
                    // As a window opens, it has no width to scroll in yet.
                    .onGeometryChange(for: CGFloat.self, of: \.size.width) { _ in if let current { strip.scrollTo(current) } }
                }
                .frame(idealWidth: gives ? CGFloat(shown.count) * TabItem.widest : TabItem.narrowest)
            } else if let s = model.selectedSession {
                Text(model.tabName(s)).font(.subheadline).lineLimit(1).truncationMode(.middle).padding(.leading, 9)
                    .frame(maxWidth: gives ? TabItem.widest : TabItem.narrowest)
            }
            Button { model.newShell() } label: {
                Image(systemName: "plus").font(.system(size: 11)).frame(width: 24, height: 26).contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(.secondary)
            .help("New tab: a shell in \(shortPath(model.folder.path)) (⌘T)")
            .accessibilityLabel("New Tab")
        }
        .frame(height: 26)
        .background(GivesWay(gives: $gives))
    }
}

/// Lets the toolbar make the item it's in narrower than its ideal width, down to its least. SwiftUI
/// has it all or nothing: an item that doesn't fit whole goes in the » menu, with those beside it.
private struct GivesWay: NSViewRepresentable {
    /// Set once it does: until then an item has to ask for no more than surely fits.
    @Binding var gives: Bool

    final class Probe: NSView {
        var found: () -> Void = {}

        override func viewDidMoveToWindow() {
            guard let toolbar = window?.toolbar, let item = toolbar.items.compactMap(\.view).first(where: isDescendant) else { return }
            // No "Icon and Text" in a tab's right-click: labels under the buttons make the bar taller.
            if #available(macOS 15, *) { toolbar.allowsDisplayModeCustomization = false }
            item.setContentCompressionResistancePriority(.init(1), for: .horizontal)
            DispatchQueue.main.async(execute: found)
        }
    }

    func makeNSView(context _: Context) -> Probe {
        let probe = Probe()
        probe.found = { gives = true }
        return probe
    }

    func updateNSView(_: Probe, context _: Context) {}
}

private struct TabItem: View {
    static let narrowest: CGFloat = 100, widest: CGFloat = 200
    @EnvironmentObject var model: DinoModel
    let session: SessionInfo
    let selected: Bool
    @State private var hovering = false

    /// The agent typed into the shell, while one runs there.
    private var tabAgent: String? { session.plainShell ? nil : session.agent }

    var body: some View {
        // A split's tab names each of its panes.
        let panes = model.split(of: session.id).map { t in t.panes.compactMap { id in model.sessions.first { $0.id == id } } } ?? []
        let status = model.status(of: session)
        HStack(spacing: 5) {
            if !session.plainShell {
                Circle().fill(status.color).frame(width: 5, height: 5)
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(status.label)
            }
            BellTitleMark(signal: PaneSignals.of(session.id))
            if panes.count > 1 {
                Text(panes.map { model.tabName($0) }.joined(separator: " | "))
                    .lineLimit(1)
                    .truncationMode(.middle)
            } else {
                // Its name, renamed in place by double-clicking it; the tab's one tooltip says so.
                SessionName(session: session, place: .tab, font: .subheadline, color: selected ? .primary : .secondary, tooltip: false)
                    .truncationMode(.middle)
            }
            let unseen = model.tmuxUnseen(session)
            if !unseen.isEmpty {
                Text("\(unseen.count)")
                    .font(.caption2.monospacedDigit().weight(.semibold))
                    .padding(.horizontal, 4)
                    .background(Capsule().fill(SessionStatus.needsYou.color.opacity(0.25)))
                    .help(unseen.map(\.text).joined(separator: "\n"))
            }
            Spacer(minLength: 0)
            Button { model.closeTab(session) } label: {
                Image(systemName: "xmark").font(.system(size: 8, weight: .semibold))
                    .frame(width: 16, height: 16).contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .opacity(hovering || selected ? 1 : 0)
            .help(session.tmux != nil ? "Close this tab and detach from tmux (⌘W). The session keeps running in tmux." : "Close this tab (⌘W)")
            .accessibilityLabel(session.tmux != nil ? "Detach" : "Close Tab")
        }
        .font(.subheadline)
        .foregroundStyle(selected ? .primary : .secondary)
        .padding(.leading, 9).padding(.trailing, 4)
        .frame(minWidth: Self.narrowest, maxWidth: Self.widest, minHeight: 26)
        .background(selected ? AnyShapeStyle(.quaternary) : AnyShapeStyle(.clear))
        // A program's progress along the bottom, over the tab: nothing moves when it comes or goes.
        .overlay(alignment: .bottom) { TabProgress(signal: PaneSignals.of(session.id)) }
        .clipShape(Capsule())
        .contentShape(Rectangle())
        .onHover { hovering = $0 }
        .onTapGesture { model.select(session.id) }
        .help(help(renames: panes.count <= 1))
    }

    /// The tab's one tooltip: its agent and where it is, then how to rename it (a split's tab
    /// names its panes, and isn't renamed in place).
    private func help(renames: Bool) -> String {
        let what = [tabAgent.map { model.launcherLabel($0) }, session.here.map(shortPath) ?? session.display].compactMap { $0 }.joined(separator: " · ")
        return renames ? what + "\nDouble-click to rename" : what
    }
}

extension DinoModel {
    /// Bells and notifications from the tmux in shell `s` not seen yet: seen once its tab is looked at.
    func tmuxUnseen(_ s: SessionInfo) -> [TmuxAlert] {
        let seen = tmuxSeen[s.id] ?? 0
        return (s.tmux?.alerts ?? []).filter { $0.seq > seen }
    }

    /// New bells and notifications from a tmux: one notification for the tab, saying how many and
    /// where each came from, replacing the last one instead of piling up. Called with the sessions
    /// dinod reports, before they replace `sessions`. Returns the tabs that now need you.
    func noteTmux(_ next: [SessionInfo], looking: (SessionInfo) -> Bool) -> [String] {
        var needs: [String] = []
        for s in next {
            guard let t = s.tmux, let newest = t.alerts?.last?.seq else { continue }
            if looking(s) {
                if tmuxSeen[s.id] != newest { tmuxSeen[s.id] = newest }
                continue
            }
            let before = sessions.first { $0.id == s.id }?.tmux?.alerts?.last?.seq ?? 0
            guard newest > before else { continue }
            let unseen = tmuxUnseen(s)
            guard !unseen.isEmpty else { continue }
            let tmuxSession = t.target.split(separator: ":").first.map(String.init) ?? t.label
            let title = unseen.count == 1 ? "tmux \(tmuxSession)" : "\(unseen.count) notifications in tmux \(tmuxSession)"
            needs.append(s.id)
            Notifier.post(session: s, title: title, body: unseen.map(\.text).joined(separator: "\n"))
        }
        return needs
    }
}

/// An agent in a tmux pane nobody is attached to: what the pane shows, read-only and kept current.
/// tmux keeps the agent; "Continue in dino" moves it over.
struct TmuxLook: View {
    @EnvironmentObject var model: DinoModel
    @Environment(\.dismiss) private var dismiss
    let session: FoundSession
    @State private var screen = ""
    @State private var gone = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 6) {
                AgentBadge(agent: session.agent)
                Text(session.title).font(.headline).lineLimit(1)
                Spacer()
                Text(session.tmux.map { "tmux \($0.label) · no client attached" } ?? "").font(.caption).foregroundStyle(.secondary)
            }
            ScrollView([.vertical, .horizontal]) {
                Text(gone ? "That tmux pane is gone." : screen)
                    .font(.system(.callout, design: .monospaced))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(8)
            }
            .background(Color(nsColor: .textBackgroundColor), in: RoundedRectangle(cornerRadius: 6))
            HStack {
                Text("Attach to its tmux session to type in it.").font(.caption).foregroundStyle(.secondary)
                Spacer()
                if session.unsure == nil {
                    Button("Continue in dino…") {
                        dismiss()
                        model.confirmMove = session
                    }
                }
                Button("Done") { dismiss() }.keyboardShortcut(.defaultAction)
            }
        }
        .padding(16)
        .frame(width: 760, height: 520)
        .task {
            guard let place = session.tmux else { return }
            while !Task.isCancelled {
                let text = try? await Task.detached { try DinoConnection(path: DinoEnvironment.socketPath).tmuxScreen(place) }.value
                if let text { if text != screen { screen = text } } else if !gone { gone = true }
                try? await Task.sleep(for: .seconds(1))
            }
        }
    }
}

/// Once, for someone whose tabs are mostly tmux: dino can show their agents in it and open new
/// tabs in it (Settings → tmux). Gone for good once answered either way.
struct TmuxSuggestion: View {
    @EnvironmentObject var model: DinoModel
    @AppStorage("tmux.suggested") private var answered = false
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        let shells = model.sessions.filter { $0.agent_id == "shell" && !$0.exited }
        let inTmux = shells.filter { $0.tmux != nil }.count
        if !answered, !model.tmuxOptionsOn, inTmux >= 2, inTmux * 2 > shells.count {
            HStack(spacing: 8) {
                Image(systemName: "rectangle.split.3x1").foregroundStyle(.secondary)
                Text("You use tmux. dino can show your agents as tmux windows and open new tabs in tmux.")
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 8)
                Button("Set Up…") {
                    answered = true
                    SettingsPane.tmux.select()
                    openWindow(id: SettingsView.windowID)
                }
                Button("Not Now") { answered = true }
            }
            .font(.callout)
            .controlSize(.small)
            .padding(.horizontal, 10)
            .padding(.vertical, 5)
            .background(.bar, ignoresSafeAreaEdges: [])
            .overlay(alignment: .bottom) { Divider() }
        }
    }
}
