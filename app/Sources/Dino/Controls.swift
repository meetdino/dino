import SwiftUI

/// Permission mode, model and effort: chosen in New Session, defaulted in Settings → Agents.
/// dinod turns them into each agent's own flags; a running session's are changed in the agent
/// itself (Claude's Shift+Tab and `/model`), as it shows them.

enum ControlKind: String, Identifiable {
    case mode, model, effort
    var id: String { rawValue }

    var title: String {
        switch self {
        case .mode: "Permission Mode"
        case .model: "Model"
        case .effort: "Effort"
        }
    }

    func offered(by k: Knobs) -> Bool {
        switch self {
        case .mode: !k.modes.isEmpty
        case .model: k.model
        case .effort: !k.efforts.isEmpty
        }
    }

    func value(_ c: Controls) -> String? {
        switch self {
        case .mode: c.mode
        case .model: c.model
        case .effort: c.effort
        }
    }

    func set(_ c: inout Controls, _ v: String?) {
        switch self {
        case .mode: c.mode = v
        case .model: c.model = v
        case .effort: c.effort = v
        }
    }

    /// The choices besides Default. `model` is the one chosen, for the efforts it takes.
    func options(_ k: Knobs, seen: [String] = [], current: String? = nil, model: String? = nil) -> [ControlOption] {
        switch self {
        case .mode:
            return k.modes.map { ControlOption(value: $0, label: k.modeLabel($0), help: Mode.help($0)) }
        case .model:
            // The agent's own list, then models its sessions have answered with, then one typed by hand.
            var out = k.models.map { ControlOption(value: $0.id, label: $0.label, help: $0.id, group: $0.group) }
            let known = { (m: String) in k.listed(m) != nil || out.contains { same(m, $0.value) } }
            for m in seen where !known(m) {
                out.append(ControlOption(value: m, label: shortModel(m), help: m))
            }
            // One typed by hand needs its own entry, or the picker shows nothing; an alias is its model's.
            if let current, k.listed(current) == nil, !out.contains(where: { $0.value == current }) {
                out.append(ControlOption(value: current, label: k.label(current), help: current))
            }
            return out
        case .effort:
            let recommended = k.listed(model ?? k.default_model)?.default_effort
            return k.efforts(for: model).map { ControlOption(value: $0, label: $0.capitalized, help: $0 == recommended ? "Recommended for this model" : nil) }
        }
    }
}

/// One choice in a control's picker.
struct ControlOption {
    var value: String
    var label: String
    var help: String?
    /// Listed after the rest, under this heading ("More models").
    var group: String?
}

extension Controls {
    /// `self` with `model` chosen, and its effort brought within what that model takes.
    func choosing(model: String?, in k: Knobs) -> Controls {
        var c = self
        c.model = model
        c.effort = k.clamp(effort, for: model)
        return c
    }
}

/// `answered` is the model `chosen` names: the alias "haiku" is claude-haiku-4-5-20251001.
func same(_ answered: String, _ chosen: String) -> Bool {
    // A variant (Claude's `opus[1m]`) answers as the model it's a variant of.
    let chosen = chosen.hasSuffix("]") ? String(chosen[..<(chosen.lastIndex(of: "[") ?? chosen.endIndex)]) : chosen
    return answered == chosen || answered.lowercased().contains(chosen.lowercased())
}

/// Pickers for a Form: New Session and Settings → Agents.
struct ControlFields: View {
    let knobs: Knobs
    @Binding var controls: Controls
    /// What Default means here (Settings → Agents), when it says more than "the agent's own".
    var defaults = Controls()
    var seen: [String] = []
    /// Settings → Agents: the key path under which the organization can lock each control.
    var lockPath: String?
    @State private var typing = false
    @State private var typed = ""
    @State private var choosingModel = false

    private static let other = "\u{1}other"

    /// The model efforts are for: the one chosen here, else the default.
    private var model: String? { controls.model ?? defaults.model }

    private func set(_ kind: ControlKind, _ v: String?) {
        if kind == .model {
            controls = controls.choosing(model: v, in: knobs)
        } else {
            kind.set(&controls, v)
        }
    }

    @ViewBuilder private func picker(_ kind: ControlKind) -> some View {
        let options = kind.options(knobs, seen: seen, current: kind.value(controls), model: model)
        let fallback = kind == .model
            ? (defaults.model ?? knobs.default_model).map(knobs.label)
            : kind.value(defaults).map { v in options.first { $0.value == v }?.label ?? v }
        if kind == .model, options.count > ControlKind.longList {
            longPicker(options, fallback: fallback)
        } else {
            menuPicker(kind, options, fallback: fallback)
        }
    }

    /// A model list too long for a menu: a button that opens it searched and grouped.
    private func longPicker(_ options: [ControlOption], fallback: String?) -> some View {
        let defaultLabel = fallback.map { "Default (\($0))" } ?? "Default"
        let current = controls.model.map(knobs.canonical)
        return LabeledContent(ControlKind.model.title) {
            Button { choosingModel = true } label: {
                HStack(spacing: 4) {
                    Text(current.map(knobs.label) ?? defaultLabel).lineLimit(1)
                    Image(systemName: "chevron.up.chevron.down").font(.caption2)
                }
            }
            .popover(isPresented: $choosingModel, arrowEdge: .trailing) {
                ModelSearchList(options: options, current: current, defaultLabel: defaultLabel) { v in
                    choosingModel = false
                    typing = false
                    set(.model, v)
                }
                .padding(12)
                .frame(width: 340)
            }
        }
    }

    private func menuPicker(_ kind: ControlKind, _ options: [ControlOption], fallback: String?) -> some View {
        Picker(kind == .mode ? "Mode" : kind.title, selection: Binding(
            get: {
                if typing && kind == .model { return Self.other }
                let v = kind.value(controls) ?? ""
                return kind == .model ? knobs.canonical(v) : v
            },
            set: { v in
                if v == Self.other {
                    typed = controls.model ?? ""
                    typing = true
                } else {
                    typing = false
                    set(kind, v.isEmpty ? nil : v)
                }
            }
        )) {
            Text(fallback.map { "Default (\($0))" } ?? "Default").tag("")
            ForEach(options.filter { $0.group == nil }, id: \.value) { o in
                Text(o.label).tag(o.value).help(o.help ?? o.value)
            }
            ForEach(Array(Set(options.compactMap(\.group))).sorted(), id: \.self) { g in
                Section(g) {
                    ForEach(options.filter { $0.group == g }, id: \.value) { o in
                        Text(o.label).tag(o.value).help(o.help ?? o.value)
                    }
                }
            }
            if kind == .model {
                Divider()
                Text("Other…").tag(Self.other)
            }
        }
    }

    @ViewBuilder private func field(_ kind: ControlKind) -> some View {
        if let lockPath {
            picker(kind).orgLocked("\(lockPath).\(kind.rawValue)")
        } else {
            picker(kind)
        }
    }

    var body: some View {
        if ControlKind.mode.offered(by: knobs) {
            field(.mode)
        }
        if ControlKind.model.offered(by: knobs) {
            field(.model)
            if typing {
                TextField("Model name", text: $typed, prompt: Text("e.g. claude-opus-5-5"))
                    .font(.body.monospaced())
                    .onSubmit {
                        let name = typed.trimmingCharacters(in: .whitespaces)
                        set(.model, name.isEmpty ? nil : name)
                        typing = false
                    }
            }
        }
        // A model without effort levels (Haiku) has no effort to pick.
        if ControlKind.effort.offered(by: knobs), !knobs.efforts(for: model).isEmpty {
            field(.effort)
        }
    }
}

extension SessionInfo {
    /// The model it's on now, to show beside it: what the agent says, unless dino answers it with
    /// another (a fallback route, the free tier's pick); else what its last model call asked for.
    var modelNow: String? {
        guard fallback == nil, tier == nil, let said = agent_model else { return last_model }
        return said
    }

    /// Tokens in the context window and the window's size; nil until dino knows both.
    var contextUse: (used: UInt64, limit: UInt64)? {
        guard let used = context_tokens, used > 0, let limit = context_limit, limit > 0 else { return nil }
        return (used, limit)
    }
}

/// What leads the toolbar for the selected session: only what dino itself answers it through, a
/// fallback or a provider's model, as one small chip. Its mode, model and effort are the agent's
/// own, shown and changed in it.
struct SessionToolbarItem: View {
    let session: SessionInfo

    var body: some View {
        if session.fallback != nil || session.route != nil {
            HStack {
                Group {
                    if let f = session.fallback {
                        FallbackChip(fallback: f, usage: session.usage_by_route ?? [])
                    } else if let route = session.route {
                        Label(route.label, systemImage: "arrow.triangle.branch")
                            .labelStyle(.titleAndIcon)
                            .lineLimit(1)
                            .foregroundStyle(.secondary)
                            .help("Runs on \(route.label) through dino, not \(AgentNames.of(session.agent))'s own account")
                    }
                }
                // The tabs need the room: a long name is whole in its tooltip.
                .truncationMode(.middle)
                .frame(maxWidth: 160)
                // The toolbar draws it and the tabs beside it in one capsule.
                Divider().frame(height: 16)
            }
        }
    }
}

/// New Session with everything: agent, where (this Mac or an SSH host), mode, model and effort.
struct NewSessionSheet: View {
    @EnvironmentObject var model: DinoModel
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openWindow) private var openWindow
    @State private var agent = ""
    @State private var worktree = false
    @State private var controls = Controls()
    @State private var defaults: [String: Controls] = [:]
    /// Settings → Workspaces → SSH Hosts; an empty `host` is this Mac.
    @State private var hosts: [String: DinoSettings.SshHost] = [:]
    @State private var host = ""
    @State private var remoteFolder = ""
    /// Settings → Providers' providers that can serve now; `provider` empty is the agent's own account.
    @State private var providers: [ProviderInfo] = []
    @State private var provider = ""
    @State private var providerModels: [ProviderModel] = []
    @State private var providerModel = ""
    @State private var choosingProviderModel = false
    /// Start the chosen agent even while it's at its limit.
    @State private var stay = false

    private static let addHost = "\u{0}add"

    /// The chosen provider model, with what each agent can make of it.
    private var chosen: ProviderModel? { providerModels.first { $0.id == providerModel } }
    /// What the chosen agent can make of the chosen model.
    private var verdict: Verdict? { launcher.flatMap { l in chosen?.agents.first { $0.agent == l.agent_id } } }
    /// Why it can't start on the chosen model, if it can't.
    private var routeProblem: String? {
        guard !provider.isEmpty else { return nil }
        guard chosen != nil else { return "Pick a model" }
        guard let v = verdict else { return "\(launcher?.label ?? "This agent") can't run on another provider's model" }
        if v.status == "no" { return v.reasons.first?.text ?? "\(v.name) can't use this model" }
        if v.translated { return "\(v.name) would need dino to translate its API for this provider, which starting a session doesn't do yet" }
        return nil
    }
    /// Claude Code on the free pool goes through dino on this Mac, so it doesn't run over SSH.
    private var launchers: [LauncherInfo] { host.isEmpty ? model.launchers : model.launchers.filter { !$0.agent_id.hasSuffix("-free") } }
    private var launcher: LauncherInfo? { launchers.first { $0.short == agent } ?? launchers.first }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("New Session").font(.title3.weight(.semibold)).padding([.horizontal, .top], 20)
            Form {
                // The agent is at its limit: what starts instead, and the choice to start it anyway.
                if host.isEmpty, provider.isEmpty, let l = launcher, let limit = model.limits.first(where: { $0.agent_id == l.agent_id }) {
                    LimitNotice(limit: limit, label: l.label, insteadLabel: limit.instead.flatMap { a in model.launchers.first { $0.agent_id == a }?.label }, stay: $stay)
                }
                Section {
                    Picker("Agent", selection: Binding(get: { launcher?.short ?? "" }, set: { agent = $0 })) {
                        ForEach(launchers) { l in Text(l.label).tag(l.short) }
                    }
                    Picker("Runs on", selection: Binding(get: { host }, set: pickHost)) {
                        Label("This Mac", systemImage: "laptopcomputer").tag("")
                        ForEach(hosts.keys.sorted(), id: \.self) { h in Label(h, systemImage: "server.rack").tag(h) }
                        Divider()
                        Text("Add SSH Host…").tag(Self.addHost)
                    }
                    if host.isEmpty {
                        LabeledContent("Folder") {
                            HStack {
                                Text((model.folder.path as NSString).abbreviatingWithTildeInPath)
                                    .lineLimit(1)
                                    .truncationMode(.head)
                                    .foregroundStyle(.secondary)
                                Button("Choose…") { model.chooseFolder() }.choosesFolderHere()
                            }
                        }
                        Toggle("In a new worktree", isOn: $worktree)
                            .help("Work in a separate worktree and branch. Changes stay out of your checkout until you apply them.")
                    } else {
                        LabeledContent("Folder") {
                            HStack(spacing: 4) {
                                TextField("Folder", text: $remoteFolder, prompt: Text(hostDefault))
                                    .textFieldStyle(.roundedBorder)
                                    .font(.body.monospaced())
                                    .labelsHidden()
                                let recent = model.recentFolders(on: host)
                                Menu {
                                    ForEach(recent, id: \.self) { f in Button(f) { remoteFolder = f } }
                                } label: {
                                    Image(systemName: "clock")
                                }
                                .menuStyle(.borderlessButton)
                                .fixedSize()
                                .disabled(recent.isEmpty)
                                .help(recent.isEmpty ? "No recent folders on \(host)" : "Recent folders on \(host)")
                            }
                        }
                    }
                } footer: {
                    if !host.isEmpty {
                        Text("A folder on \(host). ~ means your home folder there. The agent must be installed on \(host).")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                }
                if host.isEmpty, !providers.isEmpty {
                    Section {
                        Picker("Model from", selection: $provider) {
                            Text("\(launcher?.label ?? "The agent")'s own account").tag("")
                            ForEach(providers) { p in Text(p.name).tag(p.id) }
                        }
                        if !provider.isEmpty, providerModels.count > ControlKind.longList {
                            // A provider's whole catalog (OpenRouter: hundreds): searched, not a menu.
                            LabeledContent("Model") {
                                Button { choosingProviderModel = true } label: {
                                    HStack(spacing: 4) {
                                        Text(chosen?.name ?? "Choose…").lineLimit(1)
                                        Image(systemName: "chevron.up.chevron.down").font(.caption2)
                                    }
                                }
                                .popover(isPresented: $choosingProviderModel, arrowEdge: .trailing) {
                                    ModelSearchList(
                                        options: providerModels.map { ControlOption(value: $0.id, label: $0.name, help: $0.id) },
                                        current: providerModel.isEmpty ? nil : providerModel,
                                        defaultLabel: "", allowsOther: false, showsDefault: false
                                    ) { v in
                                        choosingProviderModel = false
                                        if let v { providerModel = v }
                                    }
                                    .padding(12)
                                    .frame(width: 340)
                                }
                            }
                        } else if !provider.isEmpty {
                            Picker("Model", selection: $providerModel) {
                                if providerModels.isEmpty { Text("Asking \(providers.first { $0.id == provider }?.name ?? provider)…").tag("") }
                                ForEach(providerModels) { m in Text(m.name).tag(m.id) }
                            }
                            if let v = verdict {
                                let mark = v.status == "works" ? "✓" : v.status == "caveat" ? "~" : "✗"
                                Text("\(mark) \(v.name)\(v.recommended ? " is recommended for this model" : "")\(v.reasons.first.map { ": \($0.text)" } ?? "")")
                                    .font(.callout)
                                    .foregroundStyle(v.status == "works" ? .green : v.status == "caveat" ? .orange : .secondary)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            if let r = chosen?.recommended, r.agent != launcher?.agent_id,
                               let l = model.launchers.first(where: { $0.agent_id == r.agent }) {
                                Button("Use \(r.name) Instead") { agent = l.short }
                                    .buttonStyle(.link)
                            }
                        }
                    } footer: {
                        Text(provider.isEmpty
                            ? "You can also run the agent on a model from a provider in Settings → Providers."
                            : "The agent runs on this model through dino. Its own sign-in and settings don't change.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                }
                if let l = launcher, let k = l.knobs.map({ provider.isEmpty ? $0 : Knobs(modes: $0.modes, model: false, models: [], default_model: nil, efforts: []) }), k.any {
                    Section {
                        ControlFields(knobs: k, controls: $controls, defaults: defaults[l.agent_id] ?? Controls(), seen: model.seenModels(l.agent_id))
                    } footer: {
                        Text("Default uses your choice in Settings → Agents, or else the agent's own setting. Once it runs, change them in the agent itself.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                    .id(l.agent_id)
                }
            }
            .formStyle(.grouped)
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                if let problem = routeProblem, chosen != nil {
                    Text(problem).font(.callout).foregroundStyle(.secondary).lineLimit(2)
                }
                Button("Start") {
                    if let l = launcher {
                        if host.isEmpty {
                            let route = provider.isEmpty ? nil : ProviderRoute(provider: provider, model: providerModel)
                            model.newSession(l, worktree: worktree, controls: controls, route: route, stay: stay)
                        } else {
                            model.newSession(l, controls: controls, host: host, remoteFolder: remoteFolder.trimmingCharacters(in: .whitespaces))
                        }
                    }
                    dismiss()
                }
                .keyboardShortcut(.defaultAction)
                .disabled(launcher == nil || (host.isEmpty && routeProblem != nil))
            }
            .padding([.horizontal, .bottom], 20)
        }
        .frame(width: 460)
        .onChange(of: launcher?.agent_id) {
            controls = Controls()
            stay = false
        }
        .onChange(of: provider) { loadModels() }
        // A model picked: its recommended agent, when it's here.
        .onChange(of: providerModel) {
            if let r = chosen?.recommended, let l = model.launchers.first(where: { $0.agent_id == r.agent }) { agent = l.short }
        }
        .task {
            let s = await Task.detached { try? DinoConnection(path: DinoEnvironment.socketPath).settings() }.value
            defaults = s?.agents ?? [:]
            hosts = s?.ssh ?? [:]
            let all = await Task.detached { (try? DinoConnection(path: DinoEnvironment.socketPath).providers()) ?? [] }.value
            providers = all.filter(\.connected)
        }
    }

    /// The chosen provider's models that some agent here can run, those with a recommendation first.
    private func loadModels() {
        providerModels = []
        providerModel = ""
        guard !provider.isEmpty else { return }
        let id = provider, here = Set(model.launchers.map(\.agent_id))
        Task {
            let list = await Task.detached { (try? DinoConnection(path: DinoEnvironment.socketPath).models(id).models) ?? [] }.value
            guard id == provider else { return }
            providerModels = list.filter { m in m.agents.contains { here.contains($0.agent) && $0.status != "no" } }
                .sorted { ($0.recommended == nil ? 1 : 0, $0.name) < ($1.recommended == nil ? 1 : 0, $1.name) }
            providerModel = providerModels.first?.id ?? ""
        }
    }

    private var hostDefault: String {
        let f = hosts[host]?.folder ?? ""
        return f.isEmpty ? "~" : f
    }

    /// "Add SSH Host…" opens Settings → Workspaces → SSH Hosts instead of choosing.
    private func pickHost(_ picked: String) {
        guard picked != Self.addHost else {
            SettingsPane.ssh.select()
            openWindow(id: SettingsView.windowID)
            dismiss()
            return
        }
        host = picked
        remoteFolder = ""
    }
}
