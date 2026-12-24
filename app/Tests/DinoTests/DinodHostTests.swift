import Darwin
import XCTest
@testable import Dino

/// What keeps dinod under launchd (`Dino --dinod`, `DinodHost`), run as it was built, in an app
/// folder of its own with a stand-in for dino: an update replaces the app under it, and it is to
/// become the new one in place, still keeping dinod.
final class DinodHostTests: XCTestCase {
    private let dir = FileManager.default.temporaryDirectory.appendingPathComponent("dino-host-\(UUID().uuidString)")
    private var app: URL { dir.appendingPathComponent("Dino.app") }
    private var executable: String { app.appendingPathComponent("Contents/MacOS/Dino").path }
    private var pids: [pid_t] = []

    override func tearDown() {
        for pid in pids { kill(pid, SIGKILL) }
        try? FileManager.default.removeItem(at: dir)
    }

    /// The app at `url`: the executable built beside these tests, what it links, and a dino that
    /// says how it was started, then waits like dinod and exits with 7 when told to stop.
    private func build(at url: URL) throws {
        let built = Bundle(for: Self.self).bundleURL.deletingLastPathComponent()
        let dino = built.appendingPathComponent("Dino")
        try XCTSkipUnless(FileManager.default.isExecutableFile(atPath: dino.path), "no Dino built beside the tests")
        let contents = url.appendingPathComponent("Contents")
        for sub in ["MacOS", "Helpers", "Frameworks"] {
            try FileManager.default.createDirectory(at: contents.appendingPathComponent(sub), withIntermediateDirectories: true)
        }
        try FileManager.default.copyItem(at: dino, to: contents.appendingPathComponent("MacOS/Dino"))
        try FileManager.default.createSymbolicLink(at: contents.appendingPathComponent("Frameworks/Sparkle.framework"),
                                                   withDestinationURL: built.appendingPathComponent("Sparkle.framework"))
        let helper = contents.appendingPathComponent("Helpers/dino").path
        let script = """
        #!/bin/sh
        echo "$$ $PPID ${DINO_HOST_BECOMES:-no} $*" > '\(dir.path)/started'
        trap 'exit 7' TERM
        while :; do sleep 0.1; done
        """
        try script.write(toFile: helper, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: helper)
    }

    /// As an update does: the app moved aside, the new one put at its path.
    private func replace(asideAs name: String) throws {
        try FileManager.default.moveItem(at: app, to: dir.appendingPathComponent(name))
        try build(at: app)
    }

    /// The file process `pid` runs, where it is now (one moved aside is found there).
    private func runs(_ pid: pid_t) -> String {
        var buffer = [CChar](repeating: 0, count: 4 * Int(MAXPATHLEN))
        return proc_pidpath(pid, &buffer, UInt32(buffer.count)) > 0 ? Updates.realPath(String(cString: buffer)) : ""
    }

    private func arguments(_ pid: pid_t) throws -> String {
        let ps = Process()
        ps.executableURL = URL(fileURLWithPath: "/bin/ps")
        ps.arguments = ["-o", "args=", "-p", String(pid)]
        let out = Pipe()
        ps.standardOutput = out
        try ps.run()
        let said = out.fileHandleForReading.readDataToEndOfFile()
        ps.waitUntilExit()
        return String(decoding: said, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private func wait(_ what: String, until: () throws -> Bool) throws {
        let deadline = Date().addingTimeInterval(15)
        while try !until() {
            guard Date() < deadline else { return XCTFail("timed out: \(what)") }
            usleep(50_000)
        }
    }

    func testWhatKeepsDinodBecomesTheNewAppInPlaceEachTimeItIsTold() throws {
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        try build(at: app)
        let host = Process()
        host.executableURL = URL(fileURLWithPath: executable)
        host.arguments = [DinodHost.argument]
        host.environment = ["PATH": "/usr/bin:/bin", "HOME": dir.path]
        host.standardOutput = FileHandle.nullDevice
        try host.run()
        let pid = host.processIdentifier
        pids.append(pid)

        // It starts the app's dino as dinod, and tells it that what keeps it can become a new app.
        let started = dir.appendingPathComponent("started").path
        try wait("dinod started") { FileManager.default.fileExists(atPath: started) }
        let said = try String(contentsOfFile: started, encoding: .utf8).split(separator: " ").map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
        XCTAssertEqual(Array(said.dropFirst()), [String(pid), "1", "daemon"])
        let dinod = try XCTUnwrap(pid_t(said[0]))
        pids.append(dinod)
        let inPlace = Updates.realPath(executable)
        XCTAssertEqual(runs(pid), inPlace)

        // Two updates: the second is taken by the one that became from the signal's handler.
        for aside in ["old-1", "old-2"] {
            try replace(asideAs: aside)
            // Still the app from before, moved aside: nothing told it yet.
            XCTAssertEqual(runs(pid), Updates.realPath(dir.appendingPathComponent(aside).appendingPathComponent("Contents/MacOS/Dino").path))
            // dinod, once it is the new dino.
            kill(pid, SIGUSR2)
            try wait("what keeps dinod is the app at its path, after \(aside)") { runs(pid) == inPlace }
            // The same process, keeping the dinod it had: no second one started.
            XCTAssertTrue(host.isRunning)
            try wait("it keeps dinod \(dinod)") { try arguments(pid).hasSuffix("\(DinodHost.argument) \(dinod)") }
            XCTAssertEqual(kill(dinod, 0), 0)
        }
        try FileManager.default.removeItem(atPath: started)
        usleep(300_000)
        XCTAssertFalse(FileManager.default.fileExists(atPath: started), "dinod was started again")

        // launchd stopping the job reaches dinod, and dinod's exit is the job's: also a stop that
        // comes while it is becoming the new app, its executable there only just starting.
        try replace(asideAs: "old-3")
        kill(pid, SIGUSR2)
        try wait("what keeps dinod is the app at its path, a third time") { runs(pid) == inPlace }
        kill(pid, SIGTERM)
        host.waitUntilExit()
        XCTAssertEqual(host.terminationStatus, 7)
        XCTAssertEqual(kill(dinod, 0), -1)
    }
}
