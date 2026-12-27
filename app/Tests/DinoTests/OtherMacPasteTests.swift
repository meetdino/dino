import AppKit
import DinoGhostty
import GhosttyKit
import XCTest
@testable import Dino

/// Connected to another Mac: images and files pasted go there first, and ⌘-clicked links open here.
/// Pasteboards of the tests' own, never the Mac's clipboard.
@MainActor
final class OtherMacPasteTests: XCTestCase {
    private func pasteboard(_ fill: (NSPasteboard) -> Void) -> NSPasteboard {
        let p = NSPasteboard.withUniqueName()
        p.clearContents()
        fill(p)
        addTeardownBlock { p.releaseGlobally() }
        return p
    }

    private var png: Data {
        NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: 8, pixelsHigh: 8, bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                         colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!.representation(using: .png, properties: [:])!
    }

    private func dinod(_ reply: String) throws -> UpdateRestartTests.FakeDinod {
        let d = try UpdateRestartTests.FakeDinod(at: "/tmp/dino-paste-\(UUID().uuidString.prefix(8)).sock", reply: reply)
        addTeardownBlock { d.stop() }
        return d
    }

    /// An image alone and copied files are sent; text stays the terminal's to paste.
    func testWhatIsSent() throws {
        let png = png
        guard case let .image(data, name)? = TerminalDrop.toSend(pasteboard { $0.setData(png, forType: .png) }).first else { return XCTFail("no image") }
        XCTAssertEqual(data, png)
        XCTAssertEqual(name, "pasted.png")
        // A screenshot as AppKit carries it: sent as PNG, which agents take.
        let tiff = NSBitmapImageRep(data: png)!.tiffRepresentation!
        guard case let .image(made, called)? = TerminalDrop.toSend(pasteboard { $0.setData(tiff, forType: .tiff) }).first else { return XCTFail("no image") }
        XCTAssertEqual(called, "pasted.png")
        XCTAssertEqual(made.prefix(4), Data([0x89, 0x50, 0x4e, 0x47]))
        // Copied in the Finder: its URL, with its name as text.
        let files = TerminalDrop.toSend(pasteboard {
            $0.writeObjects([URL(fileURLWithPath: "/tmp/a b.png") as NSURL])
            $0.setString("a b.png", forType: .string)
        })
        guard case let .file(url)? = files.first, files.count == 1 else { return XCTFail("no file") }
        XCTAssertEqual(url.path, "/tmp/a b.png")
        XCTAssertTrue(TerminalDrop.toSend(pasteboard { $0.setString("text", forType: .string) }).isEmpty)
        XCTAssertTrue(TerminalDrop.toSend(pasteboard { $0.setData(png, forType: .png); $0.setString("text", forType: .string) }).isEmpty)
        XCTAssertTrue(TerminalDrop.toSend(pasteboard { _ in }).isEmpty)
    }

    /// Each in one request with its bytes; the paths dinod answers are pasted as typed at a prompt.
    func testSentAndPastedAsPaths() throws {
        let d = try dinod(#"{"type":"stored","path":"/Users/me/x y/pasted.png"}"#)
        let file = FileManager.default.temporaryDirectory.appendingPathComponent("a b-\(UUID().uuidString.prefix(6)).txt")
        try Data("hi".utf8).write(to: file)
        defer { try? FileManager.default.removeItem(at: file) }
        let text = try TerminalDrop.send([.image(png, name: "pasted.png"), .file(file)], to: d.path)
        XCTAssertEqual(text, #"/Users/me/x\ y/pasted.png /Users/me/x\ y/pasted.png"#)
        let asked = try d.asked.map { try XCTUnwrap(JSONSerialization.jsonObject(with: $0) as? [String: String]) }
        XCTAssertEqual(asked.map { $0["type"] }, ["put_file", "put_file"])
        XCTAssertEqual(asked.map { $0["name"] }, ["pasted.png", file.lastPathComponent])
        XCTAssertEqual(asked.map { Data(base64Encoded: $0["data"] ?? "") }, [png, Data("hi".utf8)])
    }

    /// The pane says what's on its way until the last of it is there, and has no outline for it.
    func testThePaneSaysWhatIsBeingSent() throws {
        NSApplication.shared.setActivationPolicy(.prohibited)
        let view = LinkTerminalView(local: { true }) { _ in }
        func line(is text: String?) -> Bool { view.sendingLine.isHidden ? text == nil : view.sendingLine.stringValue.contains("Sending \(text ?? "")…") }
        func wait(for text: String?) {
            let until = Date().addingTimeInterval(20)
            while !line(is: text), Date() < until { RunLoop.main.run(until: Date().addingTimeInterval(0.02)) }
            XCTAssertTrue(line(is: text), "\(view.sendingLine.stringValue) hidden: \(view.sendingLine.isHidden)")
        }
        XCTAssertTrue(line(is: nil))
        XCTAssertFalse(view.send([], to: "/nowhere"))
        XCTAssertTrue(line(is: nil))
        // One that doesn't answer until it's stopped, and one that does at once.
        let slow = try UpdateRestartTests.FakeDinod(at: "/tmp/dino-paste-\(UUID().uuidString.prefix(8)).sock", reply: nil)
        let quick = try dinod(#"{"type":"stored","path":"/Users/me/notes.txt"}"#)
        let file = FileManager.default.temporaryDirectory.appendingPathComponent("notes-\(UUID().uuidString.prefix(6)).txt")
        try Data("hi".utf8).write(to: file)
        defer { try? FileManager.default.removeItem(at: file) }
        XCTAssertTrue(view.send([.image(png, name: "pasted.png")], to: slow.path))
        XCTAssertTrue(line(is: "image"))
        XCTAssertTrue(view.send([.file(file)], to: quick.path))
        XCTAssertTrue(line(is: file.lastPathComponent))
        wait(for: "image")
        XCTAssertTrue(view.subviews.compactMap { $0 as? DropHighlight }.allSatisfy(\.isHidden))
        slow.stop()
        wait(for: nil)
    }

    /// A folder, a file too big, and a dinod that doesn't know the request: said, nothing pasted.
    func testWhatCantBeSentIsSaid() throws {
        let d = try dinod(#"{"type":"error","message":"bad request: unknown variant `put_file`, expected one of `state`"}"#)
        XCTAssertThrowsError(try TerminalDrop.send([.file(URL(fileURLWithPath: "/tmp"))], to: d.path)) {
            XCTAssertTrue($0.localizedDescription.contains("isn't a file"), $0.localizedDescription)
        }
        XCTAssertThrowsError(try TerminalDrop.send([.image(Data(count: TerminalDrop.sentLimit + 1), name: "pasted.png")], to: d.path)) {
            XCTAssertTrue($0.localizedDescription.contains("too big"), $0.localizedDescription)
        }
        XCTAssertTrue(d.asked.isEmpty)
        XCTAssertThrowsError(try TerminalDrop.send([.image(png, name: "pasted.png")], to: d.path)) {
            XCTAssertTrue($0.localizedDescription.contains("older than this app"), $0.localizedDescription)
        }
    }

    /// Only a ⌘-click, on another Mac's program that has the mouse, gets the ⇧ that makes it Ghostty's.
    func testLinkClicks() throws {
        func click(_ flags: NSEvent.ModifierFlags) throws -> NSEvent {
            try XCTUnwrap(NSEvent.mouseEvent(with: .leftMouseDown, location: NSPoint(x: 3, y: 4), modifierFlags: flags, timestamp: 1, windowNumber: 0, context: nil, eventNumber: 0, clickCount: 1, pressure: 1))
        }
        let taken = LinkTerminalView.linkClick(try click(.command), there: true, captured: true)
        XCTAssertEqual(taken.modifierFlags.intersection([.command, .shift]), [.command, .shift])
        XCTAssertEqual(taken.locationInWindow, NSPoint(x: 3, y: 4))
        for (flags, there, captured) in [(NSEvent.ModifierFlags.command, false, true), (.command, true, false), ([], true, true)] {
            XCTAssertFalse(LinkTerminalView.linkClick(try click(flags), there: there, captured: captured).modifierFlags.contains(.shift))
        }
    }

    /// Ghostty itself: with the mouse taken by the program, a ⌘-click is the program's; with ⇧ as
    /// well it opens the link.
    func testGhosttyOpensALinkUnderATakenMouseOnlyWithShift() throws {
        final class Got: @unchecked Sendable {
            let lock = NSLock()
            var sent = Data()
        }
        // Which the app's terminal setup asks; nothing of it shows.
        NSApplication.shared.setActivationPolicy(.prohibited)
        let got = Got()
        let session = InMemoryTerminalSession(write: { d in got.lock.withLock { got.sent.append(d) } }, resize: { _ in })
        let state = TerminalViewState(controller: DinoModel.terminals)
        state.configuration = TerminalSurfaceOptions(backend: .inMemory(session))
        var opened: [String] = []
        let view = LinkTerminalView(local: { true }) { opened.append($0) }
        view.delegate = state
        view.controller = state.controller
        view.configuration = state.configuration
        // Never shown.
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 800, height: 400), styleMask: [.borderless], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        view.frame = NSRect(x: 0, y: 0, width: 800, height: 400)
        window.contentView = view
        func spin(_ s: Double) { RunLoop.main.run(until: Date().addingTimeInterval(s)) }
        spin(1)
        guard let surface = view.terminalState?.surface ?? state.surface else { throw XCTSkip("no surface without a window on screen") }
        session.receive(Data("\u{1b}[?1000h\u{1b}[?1006hhttps://example.com/page\r\n".utf8))
        spin(1)
        XCTAssertTrue(surface.isMouseCaptured)
        func click(_ mods: TerminalInputModifiers) {
            surface.sendMousePos(x: 300, y: 300, modifiers: mods)
            surface.sendMousePos(x: 60, y: 12, modifiers: mods)
            surface.sendMouseButton(state: GHOSTTY_MOUSE_PRESS, button: GHOSTTY_MOUSE_LEFT, modifiers: mods)
            surface.sendMouseButton(state: GHOSTTY_MOUSE_RELEASE, button: GHOSTTY_MOUSE_LEFT, modifiers: mods)
            spin(0.5)
        }
        click(.super_)
        XCTAssertEqual(opened, [])
        XCTAssertTrue(got.lock.withLock { String(decoding: got.sent, as: UTF8.self) }.contains("\u{1b}[<0;"), "the program had the click")
        click([.super_, .shift])
        XCTAssertEqual(opened, ["https://example.com/page"])
    }
}
