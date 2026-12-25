import XCTest
@testable import Dino

/// Working with dino on another Mac (Remote.swift): the host ssh is given, the arguments it runs
/// with, the folder here the other Mac's socket is forwarded into, and that nothing about that
/// Mac's dinod is started, stopped or updated from here.
final class RemoteMacTests: XCTestCase {
    /// A host from ~/.ssh/config or user@host is taken; anything ssh would read as an option, or a
    /// shell would split, isn't.
    func testHostsAreNamesNeverOptions() {
        for ok in ["lts-macbook-pro", "lars@lts-macbook-pro", "mini.tail1234.ts.net", "192.168.1.20", "[::1]", "fe80::1%en0"] {
            XCTAssertTrue(RemoteMac.valid(ok), ok)
        }
        for bad in ["", "-oProxyCommand=touch /tmp/x", "-p", "a b", "a;b", "a/b", "$(id)", "`id`", "a\nb", "host'"] {
            XCTAssertFalse(RemoteMac.valid(bad), bad)
        }
    }

    /// One folder per host, named for it; a shorter name where the socket's path wouldn't fit in
    /// the 104 bytes a socket's address has; under the temporary folder where even that doesn't.
    func testFolderPerHostFitsASocketPath() {
        let base = "/Users/someone/Library/Application Support/dev.dino.app/remote"
        XCTAssertEqual(RemoteMac.folder(for: "mini", in: base), "\(base)/mini")
        XCTAssertEqual(RemoteMac.folder(for: "me@mini", in: base), "\(base)/me@mini")
        XCTAssertEqual(RemoteMac.folder(for: "[::1]", in: base), "\(base)/___1_")
        let long = "a-rather-long-machine-name.tail1a2b3c.ts.net"
        let folder = RemoteMac.folder(for: long, in: base)
        XCTAssertTrue(folder.hasPrefix("\(base)/a-rather-lon-"), folder)
        XCTAssertLessThan("\(folder)/dinod.sock".utf8.count, 104)
        // Two hosts never share one.
        XCTAssertNotEqual(folder, RemoteMac.folder(for: long + "x", in: base))
        let deep = "/Users/someone/" + String(repeating: "deep/", count: 20)
        let tmp = RemoteMac.folder(for: "mini", in: deep)
        XCTAssertTrue(tmp.hasPrefix(NSTemporaryDirectory()), tmp)
        XCTAssertLessThan("\(tmp)/dinod.sock".utf8.count, 104)
    }

    /// The connection: signed in with keys only; with a control socket of its own, through
    /// which the forward is added; none of ~/.ssh/config's forwards (they'd open ports here, or
    /// fail it); nothing of this Mac's (its SSH agent) handed over; ends with the app; the host
    /// after `--`, so it can never be an option.
    func testTunnelArguments() {
        let args = RemoteMac.tunnelArguments(host: "mini", control: "/here/ssh")
        let options = Self.options(args)
        for o in ["BatchMode=yes", "ClearAllForwardings=yes", "ControlMaster=yes", "ControlPath=\"/here/ssh\"", "ControlPersist=no",
                  "RemoteCommand=none", "SessionType=default", "StdinNull=no", "ForkAfterAuthentication=no", "PermitLocalCommand=no",
                  "ForwardAgent=no", "ForwardX11=no", "StreamLocalBindUnlink=yes", "StreamLocalBindMask=0177", "ServerAliveInterval=15"] {
            XCTAssertTrue(options.contains(o), o)
        }
        XCTAssertFalse(args.contains("-L") || args.contains("-R") || args.contains("-D") || args.contains("-g") || args.contains("-N"))
        XCTAssertEqual(Array(args.suffix(3)), ["--", "mini", "cat >/dev/null"])
    }

    /// The forward, added through that control socket: a Unix socket here to the one there,
    /// never a port, and nothing of ~/.ssh/config's.
    func testForwardArguments() {
        let args = RemoteMac.forwardArguments(control: "/here/ssh", local: "/here/dinod.sock", remote: "/Users/me/.config/dino/dinod.sock")
        XCTAssertEqual(Array(args.prefix(2)), ["-F", "/dev/null"])
        XCTAssertTrue(Self.options(args).contains("ControlPath=\"/here/ssh\""))
        XCTAssertEqual(args[args.firstIndex(of: "-O")! + 1], "forward")
        XCTAssertEqual(args.filter { $0 == "-L" }.count, 1)
        XCTAssertEqual(args[args.firstIndex(of: "-L")! + 1], "/here/dinod.sock:/Users/me/.config/dino/dinod.sock")
        XCTAssertFalse(args.contains("-R") || args.contains("-D") || args.contains("-g"))
    }

    /// The arguments as the real ssh reads them (`-G` prints what it would use), for a folder
    /// like the app's own, under Application Support: a space in it, and a `%` and a quote for
    /// good measure. ssh splits an `-o` value at a space unless it's quoted.
    func testSshReadsThePathsWhole() throws {
        let folder = "/Users/me/Library/Application Support/dev.dino.app/remote/a%b\"c"
        let control = "\(folder)/ssh", local = "\(folder)/dinod.sock", remote = "/Users/me/x y/dinod.sock"
        func config(_ args: [String]) throws -> [String] {
            let p = Process()
            p.executableURL = URL(fileURLWithPath: "/usr/bin/ssh")
            p.arguments = ["-G"] + args
            let out = Pipe()
            p.standardOutput = out
            p.standardError = FileHandle.nullDevice
            p.standardInput = FileHandle.nullDevice
            try p.run()
            let data = out.fileHandleForReading.readDataToEndOfFile()
            p.waitUntilExit()
            XCTAssertEqual(p.terminationStatus, 0, args.joined(separator: " "))
            return String(decoding: data, as: UTF8.self).split(separator: "\n").map(String.init)
        }
        let tunnel = try config(RemoteMac.tunnelArguments(host: "dino-test.invalid", control: control))
        XCTAssertTrue(tunnel.contains("controlpath \(control)"), tunnel.filter { $0.hasPrefix("controlpath") }.joined())
        XCTAssertTrue(tunnel.contains("controlmaster true"))
        XCTAssertTrue(tunnel.contains("compression yes"))
        XCTAssertTrue(tunnel.contains("clearallforwardings yes"))
        let forward = try config(RemoteMac.forwardArguments(control: control, local: local, remote: remote))
        XCTAssertTrue(forward.contains("controlpath \(control)"), forward.filter { $0.hasPrefix("controlpath") }.joined())
        XCTAssertTrue(forward.contains("localforward \(local) \(remote)"), forward.filter { $0.hasPrefix("localforward") }.joined())
        // The probe's arguments too.
        let probe = try config(RemoteMac.probeArguments(host: "dino-test.invalid"))
        XCTAssertTrue(probe.contains("controlmaster false"))
        XCTAssertFalse(probe.contains { $0.hasPrefix("controlpath") })
    }

    func testProbeArguments() {
        let args = RemoteMac.probeArguments(host: "me@mini")
        XCTAssertEqual(Array(args.suffix(3)), ["--", "me@mini", RemoteMac.probeScript])
        for o in ["BatchMode=yes", "ClearAllForwardings=yes", "ControlMaster=no", "ControlPath=none", "RemoteCommand=none"] {
            XCTAssertTrue(Self.options(args).contains(o), o)
        }
    }

    private static func options(_ args: [String]) -> [String] {
        stride(from: 0, to: args.count - 1, by: 1).filter { args[$0] == "-o" }.map { args[$0 + 1] }
    }

    /// What the other Mac says: its home, dinod's socket, and whether dinod runs. A shell's
    /// startup files may print first; anything else isn't taken.
    func testProbeAnswer() {
        XCTAssertEqual(RemoteMac.parseProbe("/Users/me\n/Users/me/.config/dino/dinod.sock\nrunning\n"),
                       .init(home: "/Users/me", socket: "/Users/me/.config/dino/dinod.sock", running: true))
        XCTAssertEqual(RemoteMac.parseProbe("welcome!\n/Users/me\n/tmp/d/dinod.sock\nstopped\n")?.running, false)
        XCTAssertNil(RemoteMac.parseProbe(""))
        XCTAssertNil(RemoteMac.parseProbe("/Users/me\n/x/dinod.sock\n"))
        XCTAssertNil(RemoteMac.parseProbe("/Users/me\nrelative/dinod.sock\nrunning\n"))
        // ssh's -L can't take a path with a colon.
        XCTAssertNil(RemoteMac.parseProbe("/Users/me\n/a:b/dinod.sock\nrunning\n"))
    }

    /// The probe, run by sh as the other Mac would: $DINO_HOME when it's set, else ~/.config/dino.
    func testProbeScriptFindsTheSocket() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("probe-\(UUID().uuidString.prefix(8))")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        func probe(_ env: [String: String]) throws -> RemoteMac.Probe? {
            let p = Process()
            p.executableURL = URL(fileURLWithPath: "/bin/sh")
            // As a login shell runs ssh's command: the whole string, given to `-c`.
            p.arguments = ["-c", RemoteMac.probeScript]
            p.environment = env
            let out = Pipe()
            p.standardOutput = out
            try p.run()
            p.waitUntilExit()
            return RemoteMac.parseProbe(String(decoding: out.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self))
        }
        let home = dir.path
        XCTAssertEqual(try probe(["HOME": home, "PATH": "/usr/bin:/bin"]), .init(home: home, socket: "\(home)/.config/dino/dinod.sock", running: false))
        XCTAssertEqual(try probe(["HOME": home, "DINO_HOME": "\(home)/other", "PATH": "/usr/bin:/bin"])?.socket, "\(home)/other/dinod.sock")
        // dinod's socket there: running, unless dinod left the mark of being stopped (it leaves
        // its socket either way).
        let dino = "\(home)/.config/dino"
        try FileManager.default.createDirectory(atPath: dino, withIntermediateDirectories: true)
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        defer { close(fd) }
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let path = "\(dino)/dinod.sock"
        _ = withUnsafeMutableBytes(of: &addr.sun_path) { dst in path.utf8CString.withUnsafeBytes { dst.copyBytes(from: $0) } }
        let bound = withUnsafePointer(to: &addr) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) } }
        XCTAssertEqual(bound, 0)
        XCTAssertEqual(try probe(["HOME": home, "PATH": "/usr/bin:/bin"])?.running, true)
        FileManager.default.createFile(atPath: "\(dino)/dinod.stopped", contents: nil)
        XCTAssertEqual(try probe(["HOME": home, "PATH": "/usr/bin:/bin"])?.running, false)
    }

    /// What ssh says, as what to do.
    func testReasons() {
        XCTAssertTrue(RemoteMac.reason("lars@mini: Permission denied (publickey).", host: "mini").contains("without a password"))
        XCTAssertTrue(RemoteMac.reason("Host key verification failed.", host: "mini").contains("ssh mini"))
        XCTAssertTrue(RemoteMac.reason("ssh: Could not resolve hostname mini: nodename nor servname provided", host: "mini").contains("Can't find mini"))
        XCTAssertTrue(RemoteMac.reason("ssh: connect to host mini port 22: Connection refused", host: "mini").contains("Remote Login"))
        XCTAssertTrue(RemoteMac.reason("ssh: connect to host mini port 22: Operation timed out", host: "mini").contains("didn't answer"))
        XCTAssertEqual(RemoteMac.reason("debug\nsomething odd\n", host: "mini"), "ssh: something odd")
        XCTAssertEqual(RemoteMac.reason("", host: "mini"), "The connection to mini ended.")
    }

    /// Another Mac's dinod is never started (or restarted) from here: `dino ping` and `dino
    /// restart` aren't run at all.
    func testNeverStartsAnotherMacsDinod() {
        for restart in [false, true] {
            XCTAssertThrowsError(try DinoEnvironment.ensureDaemon(restart: restart, remote: true)) { error in
                XCTAssertEqual(error.localizedDescription, RemoteMac.notOurs)
            }
        }
    }

    /// Updating this app with another Mac's dinod: nothing to ask (nothing there is cut off),
    /// dinod isn't stopped as the app quits, and nothing after the quit starts or restarts it.
    func testUpdatingTheAppLeavesAnotherMacsDinodAlone() {
        for running in [.handsOver(nil), .handsOver(1), .handsOver(2), .nothing] as [Updates.Said] {
            for incoming in [.known(1), .known(2), .known(nil), .unknown] as [Updates.Incoming] {
                XCTAssertFalse(Updates.stopsAtQuit(running: running, incoming: incoming, remote: true))
                XCTAssertTrue(Updates.quiet(running: running.form, incoming: incoming, working: true, remote: true))
            }
        }
        for running in [false, true] {
            for stops in [false, true] {
                XCTAssertEqual(Updates.daemonAfterQuit(running: running, stops: stops, remote: true), "")
            }
        }
        // This Mac's, as before.
        XCTAssertEqual(Updates.daemonAfterQuit(running: true, stops: true, remote: false), "stopped")
        XCTAssertEqual(Updates.daemonAfterQuit(running: true, stops: false, remote: false), "left")
        XCTAssertEqual(Updates.daemonAfterQuit(running: false, stops: false, remote: false), "")
    }

    /// The picker takes a folder typed out, `~` as the home folder, and nothing that isn't one.
    func testTypedFolder() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("typed-\(UUID().uuidString.prefix(8))")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        XCTAssertEqual(StartSessionSheet.typedFolder(dir.path + "/"), dir.path)
        XCTAssertEqual(StartSessionSheet.typedFolder("~"), Folders.home)
        XCTAssertNil(StartSessionSheet.typedFolder(dir.path + "/missing"))
        XCTAssertNil(StartSessionSheet.typedFolder("relative/path"))
        XCTAssertNil(StartSessionSheet.typedFolder("owner/repo"))
    }

    /// Whether a folder on another Mac is a repository, from what its dinod lists: its main
    /// checkout or a worktree of it, not a plain folder.
    func testRepoFromDinodsTree() throws {
        let json = #"[{"path":"/r","name":"r","worktrees":[{"path":"/r","dino":false},{"path":"/r-wt","dino":true}],"default_branch":"main"},{"path":"/plain","name":"plain","worktrees":[]}]"#
        let repos = try JSONDecoder().decode([RepoInfo].self, from: Data(json.utf8))
        XCTAssertTrue(StartSessionSheet.repo("/r", in: repos))
        XCTAssertTrue(StartSessionSheet.repo("/r-wt", in: repos))
        XCTAssertFalse(StartSessionSheet.repo("/plain", in: repos))
        XCTAssertFalse(StartSessionSheet.repo("/elsewhere", in: repos))
    }

    /// Recent folders are kept per Mac: this one's are "local", as before.
    func testThisMacsRecentFoldersKeepTheirKey() {
        XCTAssertEqual(DinoModel.thisMac, "local")
        XCTAssertFalse(DinoEnvironment.isRemote)
    }

    /// Where the quick terminal, ⌘N's home and the picker start: the other Mac's home folder as
    /// it said, whose user can be another than this Mac's; this Mac's when not connected.
    func testTheHomeFolderIsTheOtherMacs() {
        let mac = RemoteMac(host: "mini", folder: "/tmp/dino-home-test-\(UUID().uuidString)")
        defer {
            UserDefaults.standard.removeObject(forKey: "remoteHome.\(mac.folder)")
            UserDefaults.standard.removeObject(forKey: "remoteDino.\(mac.folder)")
        }
        mac.note(.init(home: "/Users/someone-else", socket: "/Users/someone-else/.config/dino/dinod.sock", running: true))
        XCTAssertEqual(Folders.home(on: mac), "/Users/someone-else")
        XCTAssertEqual(Folders.home(on: nil), FileManager.default.homeDirectoryForCurrentUser.path)
    }
}
