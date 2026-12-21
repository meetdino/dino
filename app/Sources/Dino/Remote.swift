import AppKit
import CryptoKit
import SwiftUI

/// dino on another Mac, worked with from this one (File → Connect to Mac…). dinod and every
/// session stay on that Mac; ssh forwards its `dinod.sock` to one in a folder of this Mac kept for
/// it (`folder`, only yours to open), which this app runs with as its `$DINO_HOME`. The app and its
/// panes' `dino attach` talk to it as to a dinod here. Only SSH carries it: nothing listens on the
/// network, and the socket here is as private as dinod's own there.
///
/// That dinod is the other Mac's: this app never starts, stops, restarts or updates it, and what
/// the app does with files itself (git, editors, the Finder) is off, as those files aren't here.
struct RemoteMac: Equatable {
    /// As typed: a host from ~/.ssh/config, or user@host.
    let host: String
    /// Its `$DINO_HOME` on this Mac, holding the forwarded `dinod.sock`.
    let folder: String

    static let key = "remoteHost"

    /// The Mac this launch shows: `$DINO_REMOTE`, else the one chosen in Connect to Mac… (or
    /// `-remoteHost <host>` on the command line); nil for this one.
    static func chosen() -> RemoteMac? {
        guard let host = chosenHost, valid(host) else { return nil }
        return RemoteMac(host: host, folder: folder(for: host, in: support))
    }

    private static var chosenHost: String? {
        if let env = ProcessInfo.processInfo.environment["DINO_REMOTE"], !env.isEmpty { return env }
        return UserDefaults.standard.string(forKey: key).flatMap { $0.isEmpty ? nil : $0 }
    }

    /// Set by `$DINO_REMOTE`: the menu can't switch away from it.
    static var fixed: Bool { !(ProcessInfo.processInfo.environment["DINO_REMOTE"] ?? "").isEmpty }

    /// A host ssh takes as one: never an option (`-o…`), nothing a shell or ssh would split.
    nonisolated static func valid(_ host: String) -> Bool {
        !host.isEmpty && host.count <= 255 && !host.hasPrefix("-")
            && host.allSatisfy { $0.isLetter || $0.isNumber || "._-@:[]%".contains($0) }
    }

    /// Where this app keeps a folder for each Mac it connects to.
    private static var support: String {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        return base.appendingPathComponent(Bundle.main.bundleIdentifier ?? "dev.dino.app").appendingPathComponent("remote").path
    }

    /// `base/<host>`, or a shorter name for it where a socket's path (104 bytes at most) wouldn't
    /// fit; under the temporary folder where even that doesn't.
    nonisolated static func folder(for host: String, in base: String) -> String {
        let fits = { (dir: String) in "\(dir)/dinod.sock".utf8.count < 104 }
        let name = String(host.map { $0.isLetter || $0.isNumber || "._-@".contains($0) ? $0 : "_" })
        let plain = (base as NSString).appendingPathComponent(name)
        if fits(plain) { return plain }
        let digest = SHA256.hash(data: Data(host.utf8)).prefix(5).map { String(format: "%02x", $0) }.joined()
        let short = "\(name.prefix(12))-\(digest)"
        let hashed = (base as NSString).appendingPathComponent(short)
        return fits(hashed) ? hashed : (NSTemporaryDirectory() as NSString).appendingPathComponent("dino-remote-\(short)")
    }

    /// The folder made, or checked: a folder of this user's, only theirs to open (0700), not a link.
    /// Why not, when it can't be.
    func secureFolder() -> String? {
        let fm = FileManager.default
        try? fm.createDirectory(atPath: folder, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        chmod(folder, 0o700)
        var st = stat()
        guard lstat(folder, &st) == 0, st.st_mode & S_IFMT == S_IFDIR, st.st_uid == getuid(), st.st_mode & 0o077 == 0 else {
            return "dino can't keep \(folder) private to you, so it won't put the connection there."
        }
        return nil
    }

    // MARK: ssh

    /// `$DINO_SSH` (an ssh of your own), else the Mac's.
    static var ssh: String { ProcessInfo.processInfo.environment["DINO_SSH"].flatMap { $0.isEmpty ? nil : $0 } ?? "/usr/bin/ssh" }

    /// For both connections: never a password prompt (there's no terminal to type it in), a
    /// connection of its own (not one shared through a control socket, which would outlive it),
    /// nothing from ~/.ssh/config that would run in place of dino's command, and nothing of this
    /// Mac's handed over there (its SSH agent, its display).
    nonisolated static let options = [
        "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
        "-o", "ControlMaster=no", "-o", "ControlPath=none",
        "-o", "RemoteCommand=none", "-o", "RequestTTY=no", "-o", "PermitLocalCommand=no",
        "-o", "ForwardAgent=no", "-o", "ForwardX11=no",
    ]

    /// Asks the other Mac where its dinod's socket is (its `$DINO_HOME`, else ~/.config/dino),
    /// its home folder, and whether dinod is there: its socket, and no mark that it was stopped
    /// (one that crashed leaves its socket, and its answer, or none, tells). In `sh` there,
    /// whatever the login shell is.
    nonisolated static let probeScript = #"sh -c 'd="${DINO_HOME:-$HOME/.config/dino}"; printf "%s\n%s/dinod.sock\n" "$HOME" "$d"; if [ -S "$d/dinod.sock" ] && [ ! -e "$d/dinod.stopped" ]; then echo running; else echo stopped; fi'"#

    nonisolated static func probeArguments(host: String) -> [String] {
        options + ["--", host, probeScript]
    }

    /// The forward itself: the other Mac's socket at `local`, readable by you alone (as is its
    /// folder); a dead link noticed within 45 s. Not `-N`: the command there reads from this app,
    /// so the connection ends with the app however it ends (a crash too), leaving no ssh behind.
    nonisolated static func tunnelArguments(host: String, local: String, remote: String) -> [String] {
        options + [
            "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3",
            "-o", "ExitOnForwardFailure=yes", "-o", "StreamLocalBindUnlink=yes", "-o", "StreamLocalBindMask=0177",
            "-L", "\(local):\(remote)", "--", host, "cat >/dev/null",
        ]
    }

    struct Probe: Equatable {
        var home: String
        var socket: String
        var running: Bool
    }

    /// What `probeScript` printed; nil for anything else (a login message in its place, a path
    /// ssh's `-L` couldn't take).
    nonisolated static func parseProbe(_ text: String) -> Probe? {
        // The last three lines: a shell's startup files may print before them.
        let lines = text.split(whereSeparator: \.isNewline).map(String.init)
        guard lines.count >= 3 else { return nil }
        let (home, socket, state) = (lines[lines.count - 3], lines[lines.count - 2], lines[lines.count - 1])
        guard home.hasPrefix("/"), socket.hasPrefix("/"), !socket.contains(":"),
              state == "running" || state == "stopped" else { return nil }
        return Probe(home: home, socket: socket, running: state == "running")
    }

    /// What ssh said, in a sentence about what to do.
    nonisolated static func reason(_ said: String, host: String) -> String {
        let last = said.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }.last { !$0.isEmpty } ?? ""
        if said.contains("Permission denied") {
            return "\(host) didn't accept this Mac's SSH key. dino signs in with keys only: `ssh \(host)` in Terminal has to work without a password."
        }
        if said.contains("Host key verification failed") || said.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
            return "This Mac doesn't know \(host)'s SSH host key. Run `ssh \(host)` once in Terminal and check it there."
        }
        if said.contains("Could not resolve hostname") {
            return "Can't find \(host). Check the name, and that both Macs are on the same network (Tailscale connected)."
        }
        if said.contains("Connection refused") {
            return "\(host) doesn't take SSH connections. Turn on Remote Login there: System Settings → General → Sharing."
        }
        if said.contains("timed out") || said.contains("Operation timed out") {
            return "\(host) didn't answer. It may be asleep or offline."
        }
        return last.isEmpty ? "The connection to \(host) ended." : "ssh: \(last)"
    }

    /// Said when something would start, stop or update dinod.
    static let notOurs = "dino's background service runs on the Mac this app is connected to: it's started and updated there, not from here."

    /// The other Mac's home folder, as it said last; this Mac's until it has.
    var home: String { UserDefaults.standard.string(forKey: "remoteHome.\(folder)") ?? NSHomeDirectory() }
    var knowsHome: Bool { UserDefaults.standard.string(forKey: "remoteHome.\(folder)") != nil }

    /// dino's folder there (its `$DINO_HOME`), as said last, "~/…" in its home.
    var dinoFolder: String {
        let there = UserDefaults.standard.string(forKey: "remoteDino.\(folder)") ?? "~/.config/dino"
        return there.hasPrefix(home + "/") ? "~" + there.dropFirst(home.count) : there
    }

    func note(_ probe: Probe) {
        UserDefaults.standard.set(probe.home, forKey: "remoteHome.\(folder)")
        UserDefaults.standard.set((probe.socket as NSString).deletingLastPathComponent, forKey: "remoteDino.\(folder)")
    }

    /// A sign-in whose page comes back to that Mac's own address (127.0.0.1), which a browser
    /// here can't reach.
    var signInThere: String { "Sign in on \(host): the sign-in page comes back to that Mac's browser, which this one can't stand in for." }

    /// "Not available while connected to mini: the files are on that Mac, not this one."
    var filesElsewhere: String { "Not available while connected to \(host): the files are on that Mac, not this one" }
}

/// Where the sessions' folders are: on this Mac, or on the one dino is connected to.
enum Folders {
    /// The home folder there.
    static var home: String { DinoEnvironment.remote?.home ?? FileManager.default.homeDirectoryForCurrentUser.path }

    /// `path` is a folder. Not looked at on another Mac (only dinod there can): taken as one, and
    /// dinod says when it isn't as a session starts.
    static func isDir(_ path: String) -> Bool {
        if DinoEnvironment.isRemote { return path.hasPrefix("/") }
        var dir: ObjCBool = false
        return FileManager.default.fileExists(atPath: path, isDirectory: &dir) && dir.boolValue
    }

    /// The app can open, read and show the files at the sessions' paths itself.
    static var here: Bool { !DinoEnvironment.isRemote }
}

/// The SSH connection to the other Mac's dinod, kept up: made again when it drops, a little
/// later each time it fails (at most every 15 s), at once on Reconnect and when this Mac wakes.
@MainActor
final class Tunnel: ObservableObject {
    static let shared = Tunnel()

    enum State: Equatable {
        case connecting
        case up
        /// Why, in words, and that it's tried again.
        case down(String)
    }

    @Published private(set) var state: State = .connecting {
        didSet { if state != oldValue { NSLog("dino: \(DinoEnvironment.remote?.host ?? ""): \(state)") } }
    }
    private var process: Process?
    /// The command's input on the other Mac: open as long as this app is.
    private var input: FileHandle?
    private var failures = 0
    private var retry: Task<Void, Never>?
    private var attempt = 0
    private var stopping = false
    private var wake: NSObjectProtocol?

    func start() {
        guard let remote = DinoEnvironment.remote, process == nil, retry == nil, !stopping else { return }
        if wake == nil {
            wake = NSWorkspace.shared.notificationCenter.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { _ in
                MainActor.assumeIsolated { Tunnel.shared.reconnectNow() }
            }
        }
        connect(remote)
    }

    /// Try now, not after the wait.
    func reconnectNow() {
        guard DinoEnvironment.isRemote, process == nil, !stopping else { return }
        retry?.cancel()
        retry = nil
        failures = 0
        start()
    }

    /// dinod there stopped answering though the connection is up (it was stopped, or is
    /// restarting): made again, which asks that Mac afresh and says if dinod isn't running.
    func lost() {
        guard DinoEnvironment.isRemote, state == .up else { return }
        process?.terminate()
    }

    /// As the app quits: the connection goes with it.
    func stop() {
        stopping = true
        retry?.cancel()
        process?.terminate()
        try? input?.close()
        input = nil
    }

    private func connect(_ remote: RemoteMac) {
        attempt += 1
        let mine = attempt
        // Still down while it tries again: the last reason stays up until something new is known.
        if failures == 0 { state = .connecting }
        if let why = remote.secureFolder() { return failed(why, remote) }
        Task.detached {
            let (status, out, err) = Self.run(RemoteMac.ssh, RemoteMac.probeArguments(host: remote.host))
            await MainActor.run {
                guard mine == self.attempt, !self.stopping else { return }
                guard status == 0, let probe = RemoteMac.parseProbe(out) else {
                    return self.failed(status == 0 ? "\(remote.host) answered, but not as dino expected: \(out.prefix(200))" : RemoteMac.reason(err, host: remote.host), remote)
                }
                remote.note(probe)
                guard probe.running else {
                    return self.failed("dino isn't running on \(remote.host). Open dino there, or run `dino ping` there.", remote)
                }
                self.forward(remote, to: probe.socket)
            }
        }
    }

    private func forward(_ remote: RemoteMac, to socket: String) {
        let local = "\(remote.folder)/dinod.sock"
        let p = Process()
        p.executableURL = URL(fileURLWithPath: RemoteMac.ssh)
        p.arguments = RemoteMac.tunnelArguments(host: remote.host, local: local, remote: socket)
        let stdin = Pipe()
        // Only ssh has the reading end, and only this app the writing one: nothing started later
        // (a pane's program) keeps the connection open after the app has gone.
        for fd in [stdin.fileHandleForReading.fileDescriptor, stdin.fileHandleForWriting.fileDescriptor] {
            _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
        }
        p.standardInput = stdin
        p.standardOutput = FileHandle.nullDevice
        let err = Pipe()
        p.standardError = err
        final class Said: @unchecked Sendable { var text = "" }
        let said = Said()
        err.fileHandleForReading.readabilityHandler = { h in
            let chunk = String(decoding: h.availableData, as: UTF8.self)
            if !chunk.isEmpty { said.text = String((said.text + chunk).suffix(2000)) }
        }
        let mine = attempt
        p.terminationHandler = { _ in
            err.fileHandleForReading.readabilityHandler = nil
            Task { @MainActor in
                guard mine == self.attempt else { return }
                self.process = nil
                try? self.input?.close()
                self.input = nil
                guard !self.stopping else { return }
                self.failed(said.text.isEmpty ? "The connection to \(remote.host) ended." : RemoteMac.reason(said.text, host: remote.host), remote)
            }
        }
        do {
            try p.run()
        } catch {
            return failed("Couldn't run \(RemoteMac.ssh): \(error.localizedDescription)", remote)
        }
        // (Its reading end, ssh's, Process has closed here already.)
        process = p
        input = stdin.fileHandleForWriting
        // Up once the socket here answers (ssh has signed in and is listening).
        Task.detached {
            for _ in 0..<150 {
                if (try? DinoConnection(path: local)) != nil {
                    await MainActor.run {
                        guard mine == self.attempt, self.process != nil else { return }
                        self.failures = 0
                        self.state = .up
                    }
                    return
                }
                try? await Task.sleep(for: .milliseconds(100))
                if await MainActor.run(body: { mine != self.attempt || self.process == nil }) { return }
            }
        }
    }

    private func failed(_ why: String, _ remote: RemoteMac) {
        state = .down(why)
        failures += 1
        let wait = min(15, 1 << min(failures - 1, 4))
        retry?.cancel()
        retry = Task {
            try? await Task.sleep(for: .seconds(wait))
            guard !Task.isCancelled else { return }
            self.retry = nil
            self.connect(remote)
        }
    }

    /// A program's exit status, output and errors.
    nonisolated private static func run(_ tool: String, _ args: [String]) -> (Int32, String, String) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: tool)
        p.arguments = args
        p.standardInput = FileHandle.nullDevice
        let out = Pipe(), err = Pipe()
        p.standardOutput = out
        p.standardError = err
        let exited = DispatchSemaphore(value: 0)
        p.terminationHandler = { _ in exited.signal() }
        guard (try? p.run()) != nil else { return (-1, "", "couldn't run \(tool)") }
        final class Box: @unchecked Sendable { var data = Data() }
        let errData = Box()
        let readErr = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            errData.data = err.fileHandleForReading.readDataToEndOfFile()
            readErr.signal()
        }
        let outData = out.fileHandleForReading.readDataToEndOfFile()
        readErr.wait()
        exited.wait()
        return (p.terminationStatus, String(decoding: outData, as: UTF8.self), String(decoding: errData.data, as: UTF8.self))
    }
}

/// Switching Macs: the choice is kept and dino opens again with it, as every path, setting and
/// connection is the Mac's it opened with.
enum SwitchMac {
    /// Set when quitting to switch: dino opens again once it has quit.
    @MainActor static var reopening = false

    @MainActor static func to(_ host: String?) {
        if let host { UserDefaults.standard.set(host, forKey: RemoteMac.key) } else { UserDefaults.standard.removeObject(forKey: RemoteMac.key) }
        reopening = true
        NSApp.terminate(nil)
        // Quitting was called off: the choice holds for the next time dino opens.
        reopening = false
    }

    /// From `applicationWillTerminate`: a shell that outlives the app opens it again.
    @MainActor static func reopenAfterQuit() {
        guard reopening else { return }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = ["-c", #"while /bin/kill -0 "$1" 2>/dev/null; do sleep 0.1; done; exec /usr/bin/open "$2""#, "dino-switch", String(getpid()), Bundle.main.bundlePath]
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        try? p.run()
    }

    /// Hosts named in ~/.ssh/config (not patterns), to pick from.
    static func configuredHosts() -> [String] {
        let path = (NSHomeDirectory() as NSString).appendingPathComponent(".ssh/config")
        guard let text = try? String(contentsOfFile: path, encoding: .utf8) else { return [] }
        var out: [String] = []
        for line in text.split(whereSeparator: \.isNewline) {
            let words = line.split(whereSeparator: { $0 == " " || $0 == "\t" || $0 == "=" }).map(String.init)
            guard words.first?.lowercased() == "host" else { continue }
            for h in words.dropFirst() where !h.contains("*") && !h.contains("?") && !h.hasPrefix("!") && RemoteMac.valid(h) && !out.contains(h) {
                out.append(h)
            }
        }
        return out
    }
}

/// File → Connect to Mac…: the host to connect to, or back to this Mac.
struct ConnectToMacSheet: View {
    @Environment(\.dismiss) private var dismiss
    @State private var host = DinoEnvironment.remote?.host ?? UserDefaults.standard.string(forKey: "remoteHost.last") ?? ""
    private let hosts = SwitchMac.configuredHosts()

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Connect to Another Mac").font(.title3.weight(.semibold))
            Text("Work with the sessions on another Mac that runs dino. They keep running there; dino connects over SSH, so `ssh <host>` has to work from this Mac without a password (Remote Login on there).")
                .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            HStack {
                TextField("Host or user@host", text: $host)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit(connect)
                if !hosts.isEmpty {
                    Menu("From SSH Config") {
                        ForEach(hosts, id: \.self) { h in Button(h) { host = h } }
                    }
                    .fixedSize()
                }
            }
            if !host.isEmpty, !RemoteMac.valid(host.trimmingCharacters(in: .whitespaces)) {
                Text("That isn't a host name ssh takes.").font(.callout).foregroundStyle(.red)
            }
            Text("dino opens again, connected to it. File → Use This Mac comes back.")
                .font(.caption).foregroundStyle(.secondary)
            HStack {
                Spacer()
                Button("Cancel", role: .cancel) { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Connect", action: connect)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!RemoteMac.valid(host.trimmingCharacters(in: .whitespaces)))
            }
        }
        .padding(16)
        .frame(width: 480)
    }

    private func connect() {
        let h = host.trimmingCharacters(in: .whitespaces)
        guard RemoteMac.valid(h) else { return }
        UserDefaults.standard.set(h, forKey: "remoteHost.last")
        dismiss()
        DispatchQueue.main.async { SwitchMac.to(h) }
    }
}

/// File menu: connecting to another Mac, and back.
struct RemoteMenuItems: View {
    @Binding var connecting: Bool

    var body: some View {
        Button(DinoEnvironment.isRemote ? "Connect to Another Mac…" : "Connect to Mac…") { connecting = true }
            .disabled(RemoteMac.fixed)
        if let remote = DinoEnvironment.remote {
            Button("Use This Mac") { SwitchMac.to(nil) }
                .disabled(RemoteMac.fixed)
                .help("Disconnect from \(remote.host) and open dino on this Mac. Sessions there keep running.")
        }
    }
}

/// Beside dino's name in the sidebar: the Mac it shows, and whether it's connected.
struct RemoteChip: View {
    @ObservedObject private var tunnel = Tunnel.shared

    var body: some View {
        if let remote = DinoEnvironment.remote {
            HStack(spacing: 4) {
                Circle().fill(tunnel.state == .up ? Brand.green : .orange).frame(width: 6, height: 6)
                Text(remote.host).lineLimit(1).truncationMode(.middle)
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            .help(tunnel.state == .up ? "Connected to \(remote.host): the sessions run there" : "Not connected to \(remote.host)")
            .accessibilityElement(children: .combine)
            .accessibilityLabel(tunnel.state == .up ? "Connected to \(remote.host)" : "Not connected to \(remote.host)")
        }
    }
}

/// The empty window while the other Mac isn't reached: why, and that dino keeps trying.
struct RemoteState: View {
    @ObservedObject private var tunnel = Tunnel.shared

    var body: some View {
        if let remote = DinoEnvironment.remote {
            VStack(spacing: 10) {
                switch tunnel.state {
                case .connecting, .up:
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        // Up, and still waiting: SSH is there, dinod hasn't answered.
                        Text(tunnel.state == .up ? "Connected to \(remote.host), waiting for dino there to answer…" : "Connecting to \(remote.host)…")
                    }
                    .foregroundStyle(.secondary)
                case .down(let why):
                    Text("Not connected to \(remote.host)").font(.headline)
                    Text(why).font(.callout).foregroundStyle(.secondary).multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)
                    Text("Your sessions there keep running. dino tries again by itself.")
                        .font(.caption).foregroundStyle(.tertiary)
                    HStack {
                        Button("Reconnect Now") { tunnel.reconnectNow() }
                        if !RemoteMac.fixed { Button("Use This Mac") { SwitchMac.to(nil) } }
                    }
                }
            }
            .frame(maxWidth: 460)
        }
    }
}
