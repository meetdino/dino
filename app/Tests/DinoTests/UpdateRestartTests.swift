import XCTest
@testable import Dino

/// Installing an update: does it cut anything off (ask first), and is dinod stopped as dino quits
/// or left running to become the new dino? From the form dinod hands its sessions over in, the
/// form the incoming dino takes, and whether anything is working.
final class UpdateRestartTests: XCTestCase {
    /// Sessions run on only when dinod hands over and the incoming dino is known to take that form.
    func testSessionsAreKeptOnlyWhenTheIncomingDinoIsKnownToTakeThem() {
        XCTAssertTrue(Updates.keepsSessions(running: 1, incoming: .known(1)))
        XCTAssertFalse(Updates.keepsSessions(running: 1, incoming: .known(2)))
        // An older dino, which doesn't say: it takes none over.
        XCTAssertFalse(Updates.keepsSessions(running: 1, incoming: .known(nil)))
        // Sparkle's download, not on this Mac to ask.
        XCTAssertFalse(Updates.keepsSessions(running: 1, incoming: .unknown))
        // A dinod that can't hand over: from before it could, or outside this app's launch agent.
        XCTAssertFalse(Updates.keepsSessions(running: nil, incoming: .known(1)))
        XCTAssertFalse(Updates.keepsSessions(running: nil, incoming: .known(nil)))
        XCTAssertFalse(Updates.keepsSessions(running: nil, incoming: .unknown))
    }

    /// With something working, dino asks unless the sessions are known to run on.
    func testWorkingAgentsAreAskedAboutUnlessTheirSessionsAreKnownToRunOn() {
        XCTAssertTrue(Updates.quiet(running: 1, incoming: .known(1), working: true))
        XCTAssertFalse(Updates.quiet(running: 1, incoming: .known(2), working: true))
        XCTAssertFalse(Updates.quiet(running: 1, incoming: .known(nil), working: true))
        XCTAssertFalse(Updates.quiet(running: 1, incoming: .unknown, working: true))
        XCTAssertFalse(Updates.quiet(running: nil, incoming: .known(1), working: true))
        XCTAssertFalse(Updates.quiet(running: nil, incoming: .unknown, working: true))
    }

    /// With nothing working there's nothing to ask, whatever the dinos say.
    func testNothingWorkingIsNeverAskedAbout() {
        for running in [nil, 1] as [Int?] {
            for incoming in [.known(1), .known(2), .known(nil), .unknown] as [Updates.Incoming] {
                XCTAssertTrue(Updates.quiet(running: running, incoming: incoming, working: false))
            }
        }
    }

    /// As dino quits for the update: dinod is left running for the new dino to take along when
    /// its sessions run on, and when the new dino isn't there to ask (it decides: `dino restart`
    /// keeps them or stops and starts). Stopped, as before dinod could hand over, otherwise.
    func testDinodIsStoppedAtQuitUnlessTheNewDinoMayTakeItAlong() {
        XCTAssertFalse(Updates.stopsAtQuit(running: .handsOver(1), incoming: .known(1)))
        XCTAssertFalse(Updates.stopsAtQuit(running: .handsOver(1), incoming: .unknown))
        XCTAssertTrue(Updates.stopsAtQuit(running: .handsOver(1), incoming: .known(2)))
        XCTAssertTrue(Updates.stopsAtQuit(running: .handsOver(1), incoming: .known(nil)))
        XCTAssertTrue(Updates.stopsAtQuit(running: .handsOver(nil), incoming: .known(1)))
        XCTAssertTrue(Updates.stopsAtQuit(running: .handsOver(nil), incoming: .unknown))
    }

    /// A dinod that didn't answer as dino quit is never stopped for it, whatever the incoming dino
    /// takes: the new dino asks it again. Asking first, it counts as one that can't hand over.
    func testADinodThatDidNotAnswerIsLeftRunningAndAskedAbout() {
        for incoming in [.known(1), .known(2), .known(nil), .unknown] as [Updates.Incoming] {
            XCTAssertFalse(Updates.stopsAtQuit(running: .nothing, incoming: incoming))
            XCTAssertFalse(Updates.quiet(running: Updates.Said.nothing.form, incoming: incoming, working: true))
        }
    }

    /// The app, opening, takes dinod along unasked only when dinod is its own from before the
    /// update and the sessions run on. Its own from before that can't take them along is
    /// restarted (asked about where anything works), never left on the replaced app with a
    /// banner. A dinod of some other dino, or this build's own outside its agent, is offered.
    func testTheAppOpeningTakesAlongRestartsOrOffers() {
        XCTAssertEqual(Updates.opening(replaced: true, outdated: true, running: 1, incoming: .known(1)), .along)
        // Sparkle installed a dino that takes another form, says none, or dinod can't hand over.
        XCTAssertEqual(Updates.opening(replaced: true, outdated: true, running: 1, incoming: .known(2)), .restart)
        XCTAssertEqual(Updates.opening(replaced: true, outdated: true, running: 1, incoming: .known(nil)), .restart)
        XCTAssertEqual(Updates.opening(replaced: true, outdated: true, running: nil, incoming: .known(1)), .restart)
        // Some other dino's dinod, or another copy of the app: offered, as before.
        XCTAssertEqual(Updates.opening(replaced: false, outdated: true, running: 1, incoming: .known(1)), .offer)
        XCTAssertEqual(Updates.opening(replaced: false, outdated: true, running: nil, incoming: .known(1)), .offer)
        // This build's own dino, started outside the launch agent: offered, never restarted unasked.
        XCTAssertEqual(Updates.opening(replaced: true, outdated: false, running: nil, incoming: .known(1)), .offer)
    }

    /// The dino asked is one on this Mac: what it prints, and nil for one that isn't there or
    /// doesn't say a number.
    func testTheIncomingDinoIsAskedWhatItTakes() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("dino-takes-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        func dino(_ name: String, _ script: String) throws -> String {
            let path = dir.appendingPathComponent(name).path
            try "#!/bin/sh\n\(script)\n".write(toFile: path, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: path)
            return path
        }
        XCTAssertEqual(Updates.takes(dinoAt: try dino("new", "[ \"$1\" = handover-format ] && echo 3")), 3)
        XCTAssertNil(Updates.takes(dinoAt: try dino("older", "echo 'no agent called handover-format' >&2; exit 1")))
        XCTAssertNil(Updates.takes(dinoAt: try dino("odd", "echo dino")))
        XCTAssertNil(Updates.takes(dinoAt: dir.appendingPathComponent("none").path))
    }

    /// dinod's `version` reply, as one under this app's agent sent it on a Mac where Restart to
    /// Update asked and then stopped every session: the form it hands its sessions over in, and
    /// whether it became the dino it is in place. The app read neither and took the form as none.
    func testTheVersionReplySaysTheFormDinodHandsOverIn() throws {
        let said = #"{"type":"version","dino":"0.1.14","installed":null,"launchd":"dev.dino.app.dinod-host","build":"69ea54d8a","exe":"/Applications/Dino.app/Contents/Helpers/dino","handover":1,"took_over":true}"#
        let reply = try JSONDecoder().decode(Response.self, from: Data(said.utf8))
        XCTAssertEqual(reply.handover, 1)
        XCTAssertEqual(reply.took_over, true)
        XCTAssertEqual(reply.launchd, "dev.dino.app.dinod-host")
        // The restart that asked and stopped everything, decided from this reply: quiet, kept.
        XCTAssertTrue(Updates.quiet(running: reply.handover, incoming: .known(1), working: true))
        XCTAssertFalse(Updates.stopsAtQuit(running: .handsOver(reply.handover), incoming: .known(1)))
    }

    /// dinod is asked the moment a restart or a stop is decided, on a connection of its own: what
    /// it says then, and nothing, within the time given, from one that doesn't answer or isn't there.
    func testDinodIsAskedNowAndOneThatDoesNotAnswerSaysNothing() throws {
        let dir = URL(fileURLWithPath: "/tmp").appendingPathComponent("dino-ask-\(UUID().uuidString.prefix(8))")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let reply = #"{"type":"version","dino":"0.1.14","installed":null,"launchd":"dev.dino.app.dinod-host","build":"69ea54d8a","exe":"/x","handover":1}"#
        let answers = try FakeDinod(at: dir.appendingPathComponent("a.sock").path, reply: reply)
        defer { answers.stop() }
        XCTAssertEqual(Updates.ask(dinodAt: answers.path, within: 2), .handsOver(1))
        // An older dinod, which doesn't say: it can't hand over.
        let older = try FakeDinod(at: dir.appendingPathComponent("o.sock").path, reply: #"{"type":"version","dino":"0.1.9","installed":null}"#)
        defer { older.stop() }
        XCTAssertEqual(Updates.ask(dinodAt: older.path, within: 2), .handsOver(nil))
        // Hung: it takes the connection and never answers.
        let hung = try FakeDinod(at: dir.appendingPathComponent("h.sock").path, reply: nil)
        defer { hung.stop() }
        let asked = Date()
        XCTAssertEqual(Updates.ask(dinodAt: hung.path, within: 0.5), .nothing)
        XCTAssertLessThan(Date().timeIntervalSince(asked), 3)
        XCTAssertEqual(Updates.ask(dinodAt: dir.appendingPathComponent("none.sock").path, within: 0.5), .nothing)
    }

    /// A socket that answers each request with `reply` as dinod frames it, or, with none, takes
    /// the connection and says nothing.
    final class FakeDinod: @unchecked Sendable {
        let path: String
        /// What it was asked, as it came.
        var asked: [Data] { lock.withLock { requests } }
        private var requests: [Data] = []
        private let fd: Int32
        private var held: [Int32] = []
        private let lock = NSLock()

        init(at path: String, reply: String?) throws {
            self.path = path
            fd = socket(AF_UNIX, SOCK_STREAM, 0)
            var addr = sockaddr_un()
            addr.sun_family = sa_family_t(AF_UNIX)
            withUnsafeMutableBytes(of: &addr.sun_path) { dst in
                Array(path.utf8CString).withUnsafeBytes { dst.copyMemory(from: $0) }
            }
            let bound = withUnsafePointer(to: &addr) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
            }
            guard bound == 0, Darwin.listen(fd, 4) == 0 else { throw DinoError.socket("can't listen at \(path)") }
            let listener = fd
            Thread.detachNewThread { [self] in
                while true {
                    let c = Darwin.accept(listener, nil, nil)
                    guard c >= 0 else { return }
                    lock.lock(); held.append(c); lock.unlock()
                    guard let reply else { continue }
                    Thread.detachNewThread { [self] in answer(c, reply) }
                }
            }
        }

        private func answer(_ c: Int32, _ reply: String) {
            while true {
                var head = [UInt8](repeating: 0, count: 5)
                guard read(c, &head, 5) == 5 else { break }
                let n = Int(head[1]) << 24 | Int(head[2]) << 16 | Int(head[3]) << 8 | Int(head[4])
                var body = [UInt8](repeating: 0, count: n)
                var got = 0
                while got < n {
                    let r = body.withUnsafeMutableBytes { read(c, $0.baseAddress! + got, n - got) }
                    guard r > 0 else { break }
                    got += r
                }
                lock.withLock { requests.append(Data(body)) }
                let payload = Array(reply.utf8)
                let len = UInt32(payload.count)
                let frame = [0, UInt8(len >> 24), UInt8(len >> 16 & 0xff), UInt8(len >> 8 & 0xff), UInt8(len & 0xff)] + payload
                _ = frame.withUnsafeBytes { write(c, $0.baseAddress!, frame.count) }
            }
        }

        func stop() {
            close(fd)
            lock.lock(); held.forEach { close($0) }; lock.unlock()
            unlink(path)
        }
    }

    // MARK: Once the app has quit

    /// A stand-in for the app on disk: its version, and a `dino` that writes down what it's asked.
    private final class App {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("dino-after-quit-\(UUID().uuidString)")
        /// Not "Dino.app": nothing here is to be registered as an app.
        var path: String { dir.appendingPathComponent("Dino").path }
        var staged: String { dir.appendingPathComponent(".Dino.next/Dino").path }
        var log: String { dir.appendingPathComponent("log").path }

        init() throws {
            try build(at: path, version: "1", named: "old")
        }

        deinit { try? FileManager.default.removeItem(at: dir) }

        func build(at path: String, version: String, named name: String) throws {
            try FileManager.default.createDirectory(atPath: path + "/Contents/Helpers", withIntermediateDirectories: true)
            try NSDictionary(dictionary: ["CFBundleVersion": version]).write(to: URL(fileURLWithPath: path + "/Contents/Info.plist"))
            let dino = path + "/Contents/Helpers/dino"
            try "#!/bin/sh\necho \"\(name) dino $*\" >> '\(log)'\n".write(toFile: dino, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: dino)
        }

        /// What opens the app again: it writes down how it was asked to.
        func opener() throws -> String {
            let path = dir.appendingPathComponent("open").path
            try "#!/bin/sh\necho \"open $*\" >> '\(log)'\n".write(toFile: path, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: path)
            return path
        }

        var version: String? {
            NSDictionary(contentsOfFile: path + "/Contents/Info.plist")?["CFBundleVersion"] as? String
        }

        /// What was run, in order.
        var ran: [String] {
            ((try? String(contentsOfFile: log, encoding: .utf8)) ?? "").split(separator: "\n").map(String.init)
        }

        /// The script, as the app starts it on its way out: the app (a process that has exited
        /// already) is gone. `meanwhile` runs while the script does.
        func afterQuit(awaiting: String = "", daemon: String, opener: String = "", inFront: Bool = true, leaving: Bool = false,
                       meanwhile: () throws -> Void = {}) throws {
            let gone = Process()
            gone.executableURL = URL(fileURLWithPath: "/usr/bin/true")
            try gone.run()
            gone.waitUntilExit()
            let p = Process()
            p.executableURL = URL(fileURLWithPath: "/bin/sh")
            p.arguments = Updates.afterQuit(pid: gone.processIdentifier, app: path, awaiting: awaiting, daemon: daemon,
                                            opener: opener, inFront: inFront, leaving: leaving, tries: 10)
            p.standardOutput = FileHandle.nullDevice
            p.standardError = FileHandle.nullDevice
            try p.run()
            try meanwhile()
            p.waitUntilExit()
        }
    }

    /// Restart to Update: the build waiting beside the app goes in its place and dino opens again
    /// from it. Nothing is asked of dinod on the way, so nothing there can keep dino from opening:
    /// the app that opens sees to it.
    func testRestartToUpdatePutsTheWaitingBuildInPlaceAndOpensIt() throws {
        let app = try App()
        try app.build(at: app.staged, version: "2", named: "new")
        try app.afterQuit(daemon: "left", opener: try app.opener())
        XCTAssertEqual(app.version, "2")
        XCTAssertFalse(FileManager.default.fileExists(atPath: app.staged))
        XCTAssertEqual(app.ran, ["open \(app.path)"])
        // Not in front when dino wasn't: a restart once agents are idle.
        try app.afterQuit(daemon: "stopped", opener: try app.opener(), inFront: false)
        XCTAssertEqual(app.ran.last, "open -g \(app.path)")
    }

    /// Quit with a rebuilt dino waiting, dino staying closed: the new build's `dino restart`
    /// brings dinod along, left running or stopped.
    func testQuittingWithABuildWaitingBringsDinodAlongWithoutTheApp() throws {
        for daemon in ["left", "stopped"] {
            let app = try App()
            try app.build(at: app.staged, version: "2", named: "new")
            try app.afterQuit(daemon: daemon)
            XCTAssertEqual(app.version, "2")
            XCTAssertEqual(app.ran, ["new dino restart"], daemon)
        }
    }

    /// Quit with a downloaded update waiting: Sparkle puts the new app in place after dino has
    /// quit, and its `dino restart` runs once it's there.
    func testQuittingWithADownloadWaitingBringsDinodAlongOnceSparkleHasInstalled() throws {
        let app = try App()
        try app.afterQuit(awaiting: "1", daemon: "left") {
            usleep(500_000)
            XCTAssertEqual(app.ran, [])
            try FileManager.default.removeItem(atPath: app.path)
            try app.build(at: app.path, version: "2", named: "new")
        }
        XCTAssertEqual(app.ran, ["new dino restart"])
    }

    /// The update never came: a dinod left running is left as it is, and one stopped for it is
    /// started by the dino that's there.
    func testAnUpdateThatNeverInstallsLeavesDinodRunningOrStartsItAgain() throws {
        let app = try App()
        try app.afterQuit(awaiting: "1", daemon: "left")
        XCTAssertEqual(app.ran, [])
        try app.afterQuit(awaiting: "1", daemon: "stopped")
        XCTAssertEqual(app.ran, ["old dino restart"])
    }

    /// Switching Macs as dino quits with a download waiting: dino opens again once Sparkle has
    /// put the new app in place, never before (it would run the old app as it's replaced). Not
    /// connected to this Mac's dinod, nothing is asked of one.
    func testSwitchingMacsWithADownloadWaitingOpensTheNewAppOnceItIsThere() throws {
        let app = try App()
        let opener = try app.opener()
        try app.afterQuit(awaiting: "1", daemon: "", opener: opener) {
            usleep(500_000)
            XCTAssertEqual(app.ran, [])
            try FileManager.default.removeItem(atPath: app.path)
            try app.build(at: app.path, version: "2", named: "new")
        }
        XCTAssertEqual(app.version, "2")
        XCTAssertEqual(app.ran, ["open \(app.path)"])
    }

    /// The download never installs: dino still opens, as it is.
    func testSwitchingMacsWithADownloadThatNeverInstallsStillOpensDino() throws {
        let app = try App()
        try app.afterQuit(awaiting: "1", daemon: "", opener: try app.opener())
        XCTAssertEqual(app.version, "1")
        XCTAssertEqual(app.ran, ["open \(app.path)"])
    }

    /// Switching Macs with a rebuilt dino waiting: it goes in place first, then dino opens.
    func testSwitchingMacsWithABuildWaitingOpensItOnceInPlace() throws {
        let app = try App()
        try app.build(at: app.staged, version: "2", named: "new")
        try app.afterQuit(daemon: "", opener: try app.opener())
        XCTAssertEqual(app.version, "2")
        XCTAssertEqual(app.ran, ["open \(app.path)"])
    }

    /// Switching from this Mac to another with a build waiting: this Mac's dinod, left running or
    /// stopped for the update, is brought along by the new build's `dino restart` before dino
    /// opens (connected to the other Mac, it never starts this one's).
    func testLeavingThisMacWithABuildWaitingBringsItsDinodAlongBeforeOpening() throws {
        for daemon in ["left", "stopped"] {
            let app = try App()
            try app.build(at: app.staged, version: "2", named: "new")
            try app.afterQuit(daemon: daemon, opener: try app.opener(), leaving: true)
            XCTAssertEqual(app.version, "2")
            XCTAssertEqual(app.ran, ["new dino restart", "open \(app.path)"], daemon)
        }
        // Restart to Update stays as it was: the app that opens sees to dinod.
        let app = try App()
        try app.build(at: app.staged, version: "2", named: "new")
        try app.afterQuit(daemon: "stopped", opener: try app.opener())
        XCTAssertEqual(app.ran, ["open \(app.path)"])
    }

    /// A dinod that wasn't running stays so; the build waiting still goes in place.
    func testADinodThatWasNotRunningIsNotStarted() throws {
        let app = try App()
        try app.build(at: app.staged, version: "2", named: "new")
        try app.afterQuit(daemon: "")
        XCTAssertEqual(app.version, "2")
        XCTAssertEqual(app.ran, [])
    }
}
