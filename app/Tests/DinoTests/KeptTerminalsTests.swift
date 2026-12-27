import AppKit
import DinoGhostty
import SwiftUI
import XCTest
@testable import Dino

/// Which sessions' terminals the app keeps, and that one let go ends its program (`dino attach`)
/// and starts it again when shown, its state the same.
@MainActor
final class KeptTerminalsTests: XCTestCase {
    /// The last few selected are remembered, newest first, each once; a folder's row isn't one.
    func testTheLastFewShown() {
        let model = DinoModel()
        let was = UserDefaults.standard.string(forKey: DinoModel.lastSelectedKey)
        defer { UserDefaults.standard.set(was, forKey: DinoModel.lastSelectedKey) }
        for id in ["1", "2", "3", "2", "dir:/tmp", "4", "5", "6", "7"] { model.selected = id }
        XCTAssertEqual(model.lastShown, ["7", "6", "5", "4", "2", "3"])
        XCTAssertEqual(model.lastShown.count, DinoModel.keptTerminals)
    }

    private final class Shown: ObservableObject { @Published var on = true }
    private struct Pane: View {
        @ObservedObject var shown: Shown
        let state: TerminalViewState
        var body: some View {
            ZStack { if shown.on { TerminalSurfaceView(context: state) } }.frame(width: 600, height: 300)
        }
    }

    func testLettingATerminalGoEndsItsProgramAndShowingItStartsItAgain() throws {
        NSApplication.shared.setActivationPolicy(.prohibited)
        let file = FileManager.default.temporaryDirectory.appendingPathComponent("kept-\(UUID().uuidString.prefix(8))").path
        defer { try? FileManager.default.removeItem(atPath: file) }
        let script = file + ".sh"
        try "#!/bin/sh\necho $$ >> \(file)\nexec sleep 60\n".write(toFile: script, atomically: true, encoding: .utf8)
        chmod(script, 0o700)
        defer { try? FileManager.default.removeItem(atPath: script) }
        let state = TerminalViewState(controller: DinoModel.terminals)
        state.configuration = TerminalSurfaceOptions(backend: .exec, command: script, waitAfterCommand: false)
        state.makePlatformView = { LinkTerminalView(local: { true }) { _ in } }
        let shown = Shown()
        // Never on screen.
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 600, height: 300), styleMask: [.borderless], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView: Pane(shown: shown, state: state))
        func pids() -> [Int32] { ((try? String(contentsOfFile: file, encoding: .utf8)) ?? "").split(separator: "\n").compactMap { Int32($0) } }
        func wait(_ what: String, _ done: () -> Bool) {
            let until = Date().addingTimeInterval(20)
            while !done(), Date() < until { RunLoop.main.run(until: Date().addingTimeInterval(0.05)) }
            XCTAssertTrue(done(), what)
        }
        wait("its program starts") { pids().count == 1 }
        let first = try XCTUnwrap(pids().first)
        shown.on = false
        wait("its program ends") { kill(first, 0) != 0 }
        shown.on = true
        wait("it starts again") { pids().count == 2 }
        shown.on = false
        wait("and ends") { pids().last.map { kill($0, 0) != 0 } == true }
    }
}
