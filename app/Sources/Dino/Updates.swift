import Sparkle
import SwiftUI

/// Updating dino. The app updates through Sparkle, from the feed and key scripts/release.sh puts
/// in Info.plist; the `dino` it carries (and the command-line link to it) comes along.
///
/// One thing at a time, the update first: on a Mac that hasn't seen the Welcome card, dino looks
/// for an update before showing it (a new install of an old version updates before you set it up),
/// and the card waits while one is offered, downloading or installing; it comes up once there's
/// none, you decline it, or the feed hasn't answered in a few seconds. While the card is up, the
/// daily check waits, and runs once it's closed.
///
/// Installing brings dinod along, into the dino the new app carries, and one place says so,
/// however the update was installed: the new app, when it opens and finds the dinod from before
/// (`daemonMismatch`). dinod becomes its dino in place, its sessions running on (`dino restart`),
/// when it hands them over in the form that dino takes (`keepsSessions`); nothing is asked then.
/// Where it can't (a dinod from before that, one outside this app's launch agent, another form),
/// it is stopped as the app quits for the update (every session saved) and started by the new
/// one, which resumes them; and before that, if anything is working, dino says what would be cut
/// off (`RestartImpact`) and lets you choose: now, once nothing is working, or when you next quit
/// dino. An update Sparkle installs isn't on this Mac to ask until dino has quit (`Incoming`): it
/// isn't known to keep the sessions, so dino asks as for one that can't, and leaves dinod running
/// for the new dino to take along if it can. Only where dino isn't opened again (quit with an
/// update waiting) does a shell do it in the app's place, with the new app's `dino restart`.
///
/// Nothing restarts by itself. A dino rebuilt while it runs (app/build.sh --install) offers Restart
/// to Update the same way: the new build waits beside this one (`staged`) and goes in its place
/// once this app and dinod have stopped, and dino opens again from it; so does a
/// dinod from another build than this app's (an older dino quit without stopping it), restarting
/// dinod alone.
@MainActor
final class Updates: ObservableObject {
    static let shared = Updates()

    /// Nil in a build without the release key (development builds): nothing to check against.
    let controller: SPUStandardUpdaterController?
    private let delegate = UpdaterDelegate()
    @Published private(set) var canCheck = false
    private var watching: NSKeyValueObservation?
    /// For what a restart would cut off; set with the app delegate's.
    weak var model: DinoModel?

    /// An update downloaded and set to install, waiting: for the moment nothing is working
    /// (`whenIdle`), or for dino to quit. `install` installs it now and relaunches dino.
    struct Pending {
        var version: String
        var whenIdle: Bool
        var install: (() -> Void)?
        /// Not a download: this app rebuilt on disk (relaunch into it), or dinod from another build
        /// than this app's (restart dinod alone).
        var local: Local?
    }
    enum Local { case rebuilt, daemon }
    @Published private(set) var pending: Pending?
    /// dino is quitting so an update can install and relaunch it.
    private(set) var relaunching = false
    /// It opens itself again, into the build waiting beside it (Restart to Update): Sparkle doesn't.
    private var reopens = false
    /// dinod was told to become this app's dino unasked, this launch: once, then it's offered.
    private var tookDaemonAlong = false

    /// Before the Welcome card: looking for an update, or one is being offered or installed.
    @Published private(set) var holdingWelcome = false
    /// The look before the Welcome card happens once a launch.
    private var lookedBeforeWelcome = false
    /// The look found an update: offered once the look's own cycle has ended.
    private var foundBeforeWelcome = false
    /// Sparkle's window for the update found before the card is up: the card waits for it.
    private var offeringBeforeWelcome = false

    /// The Welcome card is about to come up: look for an update first, and hold the card until
    /// there's none, it's declined, or the feed is slow to answer.
    func beforeWelcome() {
        guard !lookedBeforeWelcome else { return }
        lookedBeforeWelcome = true
        guard let updater = controller?.updater else { return }
        holdingWelcome = true
        // The daily check would only offer the same update again after the card.
        deferredCheck = false
        probe(updater, tries: 10)
        Task {
            try? await Task.sleep(for: .seconds(8))
            // No answer yet (offline, a slow network): the card doesn't wait for it.
            if !foundBeforeWelcome, !offeringBeforeWelcome { holdingWelcome = false }
        }
    }

    /// Sparkle looks once at a time: one already looking (its daily check, just turned away)
    /// finishes first.
    private func probe(_ updater: SPUUpdater, tries: Int) {
        guard updater.sessionInProgress else { return updater.checkForUpdateInformation() }
        guard tries > 0 else { return }
        Task {
            try? await Task.sleep(for: .milliseconds(300))
            probe(updater, tries: tries - 1)
        }
    }

    /// The Welcome card is up (true), closed or not coming (false), or dino doesn't know yet (nil).
    var welcomeUp: Bool? {
        didSet {
            guard welcomeUp == false, deferredCheck else { return }
            deferredCheck = false
            controller?.updater.checkForUpdatesInBackground()
        }
    }
    /// The daily check came while the Welcome card was up (or might come): it runs once it's closed.
    private var deferredCheck = false

    private init() {
        let key = Bundle.main.object(forInfoDictionaryKey: "SUPublicEDKey") as? String
        controller = (key?.isEmpty == false) ? SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: delegate, userDriverDelegate: nil) : nil
        watching = controller?.updater.observe(\.canCheckForUpdates, options: [.initial, .new]) { updater, _ in
            let can = updater.canCheckForUpdates
            Task { @MainActor in Updates.shared.canCheck = can }
        }
        watchFolder()
    }

    var available: Bool { controller != nil }

    var automatic: Bool {
        get { controller?.updater.automaticallyChecksForUpdates ?? false }
        set {
            objectWillChange.send()
            controller?.updater.automaticallyChecksForUpdates = newValue
        }
    }

    func checkNow() { controller?.checkForUpdates(nil) }

    /// Install the waiting update now: dino quits, the update installs, dino opens again. A build
    /// already here asks first if anything would be cut off, unless it was waiting for quiet.
    func installNow() {
        guard let pending else { return }
        if let local = pending.local { return restart(local, ask: !pending.whenIdle) }
        self.pending = nil
        if let install = pending.install { install() } else { checkNow() }
    }

    // MARK: Builds already on this Mac

    /// A newer build of this app is waiting beside it (the rebuild hook staged it), or is in its
    /// place already: Restart to Update. Looked at when dino comes forward and when its folder changes.
    func checkRebuilt() {
        let info = NSDictionary(contentsOf: Updates.staged.appendingPathComponent("Contents/Info.plist")) ?? Updates.diskInfo
        guard pending?.local != .rebuilt, let running = Updates.bundledBuild,
              let onDisk = info["DinoBuild"] as? String, onDisk != running else { return }
        pending = Pending(version: onDisk, whenIdle: false, install: nil, local: .rebuilt)
    }

    /// dinod is from another build than this app's, or runs outside its launch agent
    /// (`checkDaemonVersion`). `replaced`: it runs this app's own dino, as that was before;
    /// `outdated`: from another build; `handsOver`: what its reply just said (`Updates.handsOver`).
    /// What the app does then, once a launch, is `opening`'s.
    func daemonMismatch(_ mismatch: Bool, replaced: Bool, outdated: Bool, handsOver: Int?, version: String) {
        guard mismatch else {
            if pending?.local == .daemon { pending = nil }
            restartOnceSessionsKnown = false
            return
        }
        if pending == nil { pending = Pending(version: version, whenIdle: false, install: nil, local: .daemon) }
        guard !tookDaemonAlong, let model, !model.restartingDaemon else { return }
        let opening = Updates.opening(replaced: replaced, outdated: outdated, running: handsOver, incoming: .known(Updates.bundledHandover))
        Updates.note("opening on dinod from another build (replaced: \(replaced), outdated: \(outdated))", running: .handsOver(handsOver),
                     incoming: .known(Updates.bundledHandover), working: model.sessionsKnown ? !model.nothingWorking : nil, outcome: "\(opening)")
        switch opening {
        case .along:
            tookDaemonAlong = true
            if pending?.local == .daemon { pending = nil }
            model.restartDaemon()
        case .restart where pending?.local == .daemon:
            tookDaemonAlong = true
            // Whether anything would be cut off is known only once dinod has said what runs: an
            // app just opened has no sessions yet, and nothing would look like nothing working.
            restartOnceSessionsKnown = true
            if model.sessionsKnown { sessionsArrived() }
        default:
            break
        }
    }

    /// `.restart` waiting for dinod's first word on what runs, on this connection (`sessionsArrived`).
    private var restartOnceSessionsKnown = false

    /// dinod has said what runs (its first state on a connection, and each one after it).
    func sessionsArrived() {
        guard restartOnceSessionsKnown, pending?.local == .daemon else { return }
        restartOnceSessionsKnown = false
        // Not from within the state's answer: its alert, if it asks, waits for a person.
        DispatchQueue.main.async { self.restart(.daemon, ask: true) }
    }

    private func restart(_ local: Local, ask: Bool) {
        guard let model else { return }
        if ask, !model.daemonDown, !quiet("Restart to Update (\(local))", model, said: Updates.ask(), local: local) {
            switch askToRestart("Restart dino to update?", impact: RestartImpact(model)) {
            case .now: break
            case .whenIdle:
                pending?.whenIdle = true
                return
            case .later: return
            }
        }
        pending = nil
        switch local {
        case .daemon:
            model.restartDaemon()
        case .rebuilt:
            // Quitting stops dinod where its sessions wouldn't run on (`quitForUpdate`), and the
            // new build opens and starts its own, or has the one left running become it.
            relaunching = true
            reopens = true
            NSApp.terminate(nil)
        }
    }

    /// The form the dino that dinod is to become takes its sessions over in.
    enum Incoming: Equatable {
        /// That dino is on this Mac and says (`dino handover-format`); nil: it takes none over.
        case known(Int?)
        /// It isn't on this Mac to ask: an update Sparkle puts in place once dino has quit.
        case unknown

        var description: String {
            switch self {
            case .known(let form): form.map(String.init) ?? "none"
            case .unknown: "unknown (not on this Mac yet)"
            }
        }
    }

    /// What dinod says about handing its sessions over, asked the moment a restart or a stop is
    /// decided (`ask`).
    enum Said: Equatable {
        /// The form it hands them over in; nil when it can't, or runs outside this app's agent and
        /// has to stop to start under it (`handsOver`).
        case handsOver(Int?)
        /// No answer in time: hung, busy or gone. Nothing it would keep is taken as kept (dino
        /// asks first), nor is it stopped for it (`stopsAtQuit`).
        case nothing

        var form: Int? { if case .handsOver(let form) = self { form } else { nil } }

        var description: String {
            switch self {
            case .handsOver(let form): form.map(String.init) ?? "none"
            case .nothing: "no answer"
            }
        }
    }

    /// The form dinod hands its sessions over in, from its `version` reply, as far as this app can
    /// have it become another dino in place: none for one outside this app's agent as launchd has
    /// it (`DinodAgent.keeps`), which has to stop to start under it.
    nonisolated static func handsOver(_ reply: Response) -> Int? {
        DinodAgent.keeps(runningUnder: reply.launchd) ? reply.handover : nil
    }

    /// dinod asked now, on a connection of its own, rather than what it said when the app
    /// connected, which can be hours old (or missing, where that answer didn't come). Two seconds
    /// at most: a dinod that's hung or busy can't hang quitting, and has said nothing.
    nonisolated static func ask(dinodAt path: String = DinoEnvironment.socketPath, within seconds: Double = 2) -> Said {
        guard let conn = try? DinoConnection(path: path) else { return .nothing }
        conn.timeout(seconds)
        guard let reply = try? conn.request(["type": "version"]), reply.type == "version" else { return .nothing }
        return .handsOver(handsOver(reply))
    }

    /// One line in the app's log for each decision about restarting or stopping dinod, with what
    /// it was decided from (`log show --predicate 'process == "Dino"'`). `running`: nil where
    /// dinod wasn't asked, as nothing it says changes the outcome; `working`: nil until dinod has
    /// said what runs.
    nonisolated static func note(_ decision: String, running: Said?, incoming: Incoming, working: Bool?, outcome: String) {
        let line = "dino update: \(decision): dinod hands over \(running?.description ?? "(not asked)"), "
            + "incoming dino takes \(incoming.description), working: \(working.map { $0 ? "yes" : "no" } ?? "not known yet") -> \(outcome)"
        NSLog("%@", line as NSString)
    }

    /// Whether restarting dinod into the dino `local` names cuts nothing off, from what dinod says
    /// (`said`), and the line in the log that says so.
    private func quiet(_ decision: String, _ model: DinoModel, said: Said, local: Local?) -> Bool {
        let into = incoming(local, said)
        let quiet = model.restartIsQuiet(running: said.form, into: into)
        Updates.note(decision, running: said, incoming: into, working: !model.nothingWorking, outcome: quiet ? "quiet, not asked" : "asks")
        return quiet
    }

    /// The sessions run on through dinod's restart into the incoming dino: dinod hands them over
    /// (`running`: the form it does in, nil when it can't) in the form that dino is known to
    /// take. Not known is no.
    nonisolated static func keepsSessions(running: Int?, incoming: Incoming) -> Bool {
        guard let running, case .known(let takes?) = incoming else { return false }
        return running == takes
    }

    /// What the app, opening, does with a dinod from another build than its own, or outside its
    /// launch agent.
    enum Opening: Equatable {
        /// dinod becomes this app's dino now, unasked: it is this app's own dino from before the
        /// app was replaced (Sparkle's relaunch, Restart to Update, an update installed while dino
        /// was closed), and its sessions run on.
        case along
        /// The app was replaced under dinod (as above), but the sessions don't run on into this
        /// dino: it's restarted as quitting for the update did before dinod could hand over, now
        /// where nothing would be cut off, otherwise asked about. Never left on the replaced app
        /// until someone notices.
        case restart
        /// A dinod of some other dino (one you started yourself, another copy of the app), or this
        /// build's own outside its agent: Restart to Update offers it.
        case offer
    }

    nonisolated static func opening(replaced: Bool, outdated: Bool, running: Int?, incoming: Incoming) -> Opening {
        guard replaced else { return .offer }
        if keepsSessions(running: running, incoming: incoming) { return .along }
        return outdated ? .restart : .offer
    }

    /// The restart cuts nothing off, so there's nothing to ask: nothing is working, or the
    /// sessions run on through it.
    /// Connected to another Mac (`remote`), installing touches nothing there: always quiet.
    nonisolated static func quiet(running: Int?, incoming: Incoming, working: Bool, remote: Bool = false) -> Bool {
        remote || !working || keepsSessions(running: running, incoming: incoming)
    }

    /// dinod is stopped as dino quits for the update, and the new dino starts it: one that hands
    /// nothing over, and one whose sessions the incoming dino is known not to take. One left
    /// running becomes the new dino, or is stopped and started by it then (it wasn't known).
    /// One that didn't answer is left too: the new dino asks it again, and decides then.
    /// Another Mac's dinod (`remote`) is never stopped: the update is this Mac's app's alone.
    nonisolated static func stopsAtQuit(running: Said, incoming: Incoming, remote: Bool = false) -> Bool {
        guard !remote, case .handsOver(let form) = running else { return false }
        return form == nil || (incoming != .unknown && !keepsSessions(running: form, incoming: incoming))
    }

    /// What `afterQuit` does with dinod: "stopped" (start it), "left" (have it become the new
    /// dino), or "" (nothing). Nothing for another Mac's, which is never this app's to start.
    nonisolated static func daemonAfterQuit(running: Bool, stops: Bool, remote: Bool) -> String {
        remote || !running ? "" : stops ? "stopped" : "left"
    }

    /// What dinod is to become: this app's dino, the dino of the build waiting beside this app
    /// (or in its place already), or what Sparkle has downloaded. Asked only of a dinod that
    /// hands its sessions over: for another the answer changes nothing.
    private func incoming(_ local: Local?, _ running: Said) -> Incoming {
        guard running.form != nil, let local else { return .unknown }
        switch local {
        case .daemon:
            return .known(Updates.bundledHandover)
        case .rebuilt:
            let staged = Updates.staged.appendingPathComponent("Contents/Helpers/dino").path
            let inPlace = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/dino").path
            return .known(Updates.takes(dinoAt: FileManager.default.isExecutableFile(atPath: staged) ? staged : inPlace))
        }
    }

    /// Where app/build.sh --install leaves a new build while this one runs: in a hidden folder
    /// beside it, under the same name. macOS knows dino, dinod and the programs in its terminals
    /// by this app at its path, so it stays there until they've stopped.
    nonisolated static var staged: URL {
        let app = Bundle.main.bundleURL
        return app.deletingLastPathComponent().appendingPathComponent(".\(app.lastPathComponent).next")
            .appendingPathComponent(app.lastPathComponent)
    }

    /// Shell: the build waiting at `staged` put in place of the app at "$2" (this one, quit).
    nonisolated private static let installStaged = """
        next="$(dirname "$2")/.$(basename "$2").next"; old="$(dirname "$2")/.$(basename "$2").old.$$"
        if [ -d "$next/$(basename "$2")" ] && mv "$2" "$old"; then
            if mv "$next/$(basename "$2")" "$2"; then rm -rf "$old" "$next"; else mv "$old" "$2"; fi
            /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$2" 2>/dev/null
        fi
        """

    /// The folder the app is in, watched for the rebuild putting a new one in its place.
    private var folderWatch: DispatchSourceFileSystemObject?

    private func watchFolder() {
        guard Updates.bundledBuild != nil else { return }
        let fd = open(Bundle.main.bundleURL.deletingLastPathComponent().path, O_EVTONLY)
        guard fd >= 0 else { return }
        let source = DispatchSource.makeFileSystemObjectSource(fileDescriptor: fd, eventMask: .write, queue: .main)
        source.setEventHandler { MainActor.assumeIsolated { Updates.shared.checkRebuilt() } }
        source.setCancelHandler { close(fd) }
        source.resume()
        folderWatch = source
    }

    /// The app's Info.plist as it is on disk now, not as it was when this one started.
    nonisolated static var diskInfo: NSDictionary {
        NSDictionary(contentsOf: Bundle.main.bundleURL.appendingPathComponent("Contents/Info.plist")) ?? [:]
    }

    private enum Choice { case now, whenIdle, later }

    /// What restarting would cut off, said plainly, and the choice: now, once nothing is working,
    /// or later (when dino next quits).
    private func askToRestart(_ title: String, impact: RestartImpact) -> Choice {
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = impact.sentence + "\n\n"
            + "You can also install it once nothing is working, or the next time you quit dino."
        alert.addButton(withTitle: "Restart Now")
        alert.addButton(withTitle: impact.working > 0 ? "When Agents Are Idle" : "When Commands Finish")
        alert.addButton(withTitle: "Later")
        NSApp.activate(ignoringOtherApps: true)
        switch alert.runModal() {
        case .alertFirstButtonReturn: return .now
        case .alertSecondButtonReturn: return .whenIdle
        default: return .later
        }
    }

    // MARK: Sparkle's questions (through UpdaterDelegate)

    fileprivate func mayCheck(_ check: SPUUpdateCheck) -> Bool {
        // Asked for (Check for Updates…): always. The daily one: not over the Welcome card.
        guard check == .updatesInBackground, welcomeUp != false else { return true }
        deferredCheck = true
        return false
    }

    /// "Install and Relaunch" was clicked: with nothing to cut off, go ahead; otherwise say what
    /// restarting would interrupt, and install now, once it's quiet, or when dino quits.
    fileprivate func shouldPostpone(_ item: SUAppcastItem, install: @escaping () -> Void) -> Bool {
        // What Sparkle installs isn't here to ask what it takes: dinod's answer changes nothing.
        guard let model, !model.daemonDown else { return false }
        let quiet = model.restartIsQuiet(running: nil, into: .unknown)
        Updates.note("Sparkle's Install and Relaunch", running: nil, incoming: .unknown, working: !model.nothingWorking,
                     outcome: quiet ? "quiet, not asked" : "asks")
        guard !quiet else { return false }
        switch askToRestart("Restart dino to install \(item.displayVersionString)?", impact: RestartImpact(model)) {
        case .now:
            return false
        case .whenIdle:
            pending = Pending(version: item.displayVersionString, whenIdle: true, install: install)
        case .later:
            pending = Pending(version: item.displayVersionString, whenIdle: false, install: install)
        }
        // Sparkle's "Ready to Install" window would stay up, its button doing nothing: dino has it now.
        controller?.userDriver.dismissUpdateInstallation()
        return true
    }

    fileprivate func willRelaunch() { relaunching = true }

    fileprivate func found(_ item: SUAppcastItem) {
        if holdingWelcome { foundBeforeWelcome = true }
    }

    /// Sparkle's window for the update the look found, once the look's session has ended (it
    /// ends just after saying so). Not offered within a few seconds: the card doesn't wait.
    private func offer(tries: Int) {
        guard let controller else { return }
        guard controller.updater.sessionInProgress else {
            NSApp.activate(ignoringOtherApps: true)
            return controller.checkForUpdates(nil)
        }
        guard tries > 0 else {
            holdingWelcome = false
            return
        }
        Task {
            try? await Task.sleep(for: .milliseconds(150))
            offer(tries: tries - 1)
        }
    }

    /// A look or an offer has ended. The look before the card found an update: offer it now, the
    /// card still waiting. The offer ended without relaunching (declined, later, failed): the card.
    fileprivate func cycleEnded(_ check: SPUUpdateCheck) {
        guard holdingWelcome else { return }
        if check == .updateInformation, foundBeforeWelcome, !offeringBeforeWelcome {
            offeringBeforeWelcome = true
            offer(tries: 20)
        } else if check == .updateInformation, foundBeforeWelcome {
            return
        } else if !relaunching {
            holdingWelcome = false
        }
    }

    /// Downloaded on its own (automatic updates): it installs when dino quits, or from the menu.
    fileprivate func willInstallOnQuit(_ item: SUAppcastItem, install: @escaping () -> Void) -> Bool {
        pending = Pending(version: item.displayVersionString, whenIdle: false, install: install)
        return true
    }

    /// Sparkle's own "install on quit": its window dismissed with the update ready.
    fileprivate func dismissed(_ item: SUAppcastItem, _ state: SPUUserUpdateState) {
        guard state.stage == .installing, pending == nil else { return }
        pending = Pending(version: item.displayVersionString, whenIdle: false, install: nil)
    }

    /// With an update waiting for quiet: now's the time.
    func sessionsChanged(quiet: Bool) {
        guard quiet, pending?.whenIdle == true else { return }
        installNow()
    }

    // MARK: Quitting

    /// dino is quitting and an update installs as it does: Sparkle's relaunch, Restart to Update
    /// into a build waiting beside this one, or quitting with either waiting. Nil when there's no
    /// update to install; otherwise whether to quit. One decision about dinod for all of them:
    /// stopped here, for the new dino to start, or left running, for the new dino to take along.
    func quitForUpdate(_ model: DinoModel) -> Bool? {
        // dinod from another build stays as it is: quitting doesn't stop it otherwise either.
        guard relaunching || (pending != nil && pending?.local != .daemon) else { return nil }
        let running = !model.daemonDown
        let said = running ? Updates.ask() : .nothing
        let local = relaunching ? (reopens ? .rebuilt : nil) : pending?.local
        let incoming = incoming(local, said)
        // A relaunch was confirmed already (or nothing was working).
        if !relaunching, running, !QuitChoice.systemIsGoingDown, !quiet("quitting with an update waiting", model, said: said, local: local) {
            let alert = NSAlert()
            alert.messageText = "Quit and install dino \(pending?.version ?? "")?"
            alert.informativeText = RestartImpact(model).sentence
            alert.addButton(withTitle: "Install and Quit")
            alert.addButton(withTitle: "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn else { return false }
        }
        let remote = DinoEnvironment.isRemote
        let stops = running && Updates.stopsAtQuit(running: said, incoming: incoming, remote: remote)
        Updates.note("quitting for the update", running: running ? said : nil, incoming: incoming, working: !model.nothingWorking,
                     outcome: !running ? "dinod not running" : stops ? "stops dinod" : "leaves dinod running for the new dino")
        if stops { Self.stopDaemon(model) }
        // Quitting to switch Macs: dino opens again once the update is in place, from here, not
        // from SwitchMac, whose `open` could come while the app is being moved.
        let switching = SwitchMac.reopening
        SwitchMac.reopening = false
        // Sparkle's relaunch needs nothing more: it puts the new app in place and opens it.
        if reopens || switching || !relaunching {
            Self.afterQuit(reopens: reopens || switching, awaitsSparkle: !relaunching && pending?.local == nil,
                           daemon: Updates.daemonAfterQuit(running: running, stops: stops, remote: remote), leaving: switching)
        }
        return true
    }

    /// Every session saved and stopped, and dinod gone (a few seconds at most), so the new dino
    /// finds it stopped and can register its launch agent again before starting it.
    private static func stopDaemon(_ model: DinoModel) {
        model.stopDaemon()
        for _ in 0..<50 where (try? DinoConnection(path: DinoEnvironment.socketPath)) != nil {
            usleep(100_000)
        }
    }

    /// What is left once this app has quit, done by a shell that outlives it. The build waiting
    /// beside the app goes in its place. Then, `reopens`: dino opens again from there (opened
    /// while this one runs, LaunchServices would bring this one forward instead), in front only
    /// if this one was (a restart once agents are idle doesn't take over what you're doing
    /// elsewhere), and the new app sees to dinod (`daemonMismatch`), which nothing here waits for.
    /// Otherwise dino stays closed and the new app's `dino restart` stands in for it, so the
    /// sessions don't wait for dino to be opened: a dinod left running becomes the new dino, or
    /// is stopped and started by it; one stopped is started, which resumes them; one that wasn't
    /// running (`daemon` empty) stays so. `awaitsSparkle`: once Sparkle has put the new app
    /// there, waited for two minutes; without one by then (the update failed) a dinod left
    /// running is left as it is, and one stopped is started by the dino that's there.
    /// `leaving`: the app that opens is another Mac's, so this one's dinod is seen to first.
    private static func afterQuit(reopens: Bool, awaitsSparkle: Bool, daemon: String, leaving: Bool) {
        let build = awaitsSparkle ? Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "" : ""
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = afterQuit(pid: getpid(), app: Bundle.main.bundlePath, awaiting: build, daemon: daemon,
                                opener: reopens ? "/usr/bin/open" : "", inFront: NSApp.isActive, leaving: leaving)
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = DinoEnvironment.loginPath
        env["DINO_HOME"] = DinoEnvironment.home
        p.environment = env
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        try? p.run()
    }

    /// `/bin/sh`'s arguments for it: the app `pid` to wait for, at `app`; the CFBundleVersion
    /// Sparkle is to replace (`awaiting`; empty: nothing to wait for), looked for `tries` times,
    /// 0.2 s apart; `daemon`: "left" running, "stopped", or empty for one that wasn't running;
    /// `opener`: what opens the app again, empty when dino stays closed; with Sparkle's update
    /// awaited (switching Macs as dino quits with one waiting), once it's in place; `leaving`:
    /// what opens is connected to another Mac, so this one's dinod is restarted first, as it is
    /// when dino stays closed.
    nonisolated static func afterQuit(pid: Int32, app: String, awaiting: String, daemon: String, opener: String,
                                      inFront: Bool, leaving: Bool = false, tries: Int = 600) -> [String] {
        let script = """
        while /bin/kill -0 "$1" 2>/dev/null; do sleep 0.1; done
        \(installStaged)
        [ -n "$4" ] || [ -n "$5" ] || exit 0
        new=; i=0
        while [ -n "$3" ] && [ $i -lt "$7" ]; do
            v=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$2/Contents/Info.plist" 2>/dev/null)
            if [ -n "$v" ] && [ "$v" != "$3" ] && [ -x "$2/Contents/Helpers/dino" ]; then new=1; break; fi
            sleep 0.2; i=$((i+1))
        done
        if [ -n "$8" ] && [ -n "$4" ] && { [ -z "$3" ] || [ -n "$new" ] || [ "$4" = stopped ]; }; then
            "$2/Contents/Helpers/dino" restart
        fi
        [ -z "$5" ] || exec "$5" $6 "$2"
        [ -n "$4" ] || exit 0
        [ -z "$3" ] || [ -n "$new" ] || [ "$4" = stopped ] || exit 0
        exec "$2/Contents/Helpers/dino" restart
        """
        return ["-c", script, "dino-update", String(pid), app, awaiting, daemon, opener, inFront ? "" : "-g", String(tries), leaving ? "1" : ""]
    }

    /// What the dino at `bin` prints when run with `args`; nil when it can't be run.
    /// It waits for `dino` without `waitUntilExit`: that runs the run loop, and code it runs on
    /// the way (a SwiftUI update) reaching this again while it's being set crashed the app.
    nonisolated private static func said(_ bin: String, _ args: [String]) -> String? {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: bin)
        p.arguments = args
        p.standardInput = FileHandle.nullDevice
        let out = Pipe()
        p.standardOutput = out
        p.standardError = FileHandle.nullDevice
        let exited = DispatchSemaphore(value: 0)
        p.terminationHandler = { _ in exited.signal() }
        guard (try? p.run()) != nil else { return nil }
        let said = out.fileHandleForReading.readDataToEndOfFile()
        exited.wait()
        return p.terminationStatus == 0 ? String(data: said, encoding: .utf8) : nil
    }

    /// The form the dino at `path` takes a dinod's sessions over in (`dino handover-format`, as
    /// dinod itself asks the dino it is to become); nil when it doesn't say: it takes none over.
    nonisolated static func takes(dinoAt path: String) -> Int? {
        said(path, ["handover-format"]).flatMap { Int($0.trimmingCharacters(in: .whitespacesAndNewlines)) }
    }

    /// The form this app's own dino takes them over in.
    nonisolated static let bundledHandover: Int? = DinoEnvironment.bundledDino.flatMap(takes(dinoAt:))

    /// The dino this app carries, as `dino --version` says it ("dino 0.2.0 (c1ddaea2f)": the
    /// version); nil in a build without one (app/build.sh without --install).
    nonisolated static let bundledVersion: String? = {
        guard let bin = DinoEnvironment.bundledDino, let text = said(bin, ["--version"]) else { return nil }
        let words = text.split(whereSeparator: \.isWhitespace)
        return words.count > 1 ? String(words[1]) : nil
    }()

    /// The build of dino this app carries: the commit it was built from (`DinoBuild`, from
    /// app/build.sh and scripts/release.sh), as its dinod says it with `build`.
    nonisolated static let bundledBuild = Bundle.main.object(forInfoDictionaryKey: "DinoBuild") as? String

    /// The binary at `path` with every link resolved, as dinod says which it runs from.
    nonisolated static func realPath(_ path: String) -> String {
        guard let resolved = realpath(path, nil) else { return path }
        defer { free(resolved) }
        return String(cString: resolved)
    }

    /// dinod isn't the dino this app carries: another build (a rebuilt dino you use, a release
    /// beside it, an update), or another binary. The build is the one on disk now, which a restart
    /// starts: an app still running when its rebuild replaced it doesn't take the new dinod for an
    /// old one. An older dinod says only its version, and an app from before builds were told
    /// apart has only that to go by.
    nonisolated static func fromAnotherBuild(version: String?, build: String?, exe: String?) -> Bool {
        guard let own = DinoEnvironment.bundledDino else { return false }
        if let exe, realPath(exe) != realPath(own) { return true }
        if let current = diskInfo["DinoBuild"] as? String ?? bundledBuild {
            return build != current
        }
        return version != bundledVersion
    }
}

/// Sparkle's delegate, handing each question to `Updates`.
private final class UpdaterDelegate: NSObject, SPUUpdaterDelegate {
    func updater(_: SPUUpdater, mayPerform updateCheck: SPUUpdateCheck) throws {
        guard Updates.shared.mayCheck(updateCheck) else {
            throw NSError(domain: "dino", code: 1, userInfo: [NSLocalizedDescriptionKey: "Waiting for the Welcome card to close"])
        }
    }

    func updater(_: SPUUpdater, shouldPostponeRelaunchForUpdate item: SUAppcastItem, untilInvokingBlock installHandler: @escaping () -> Void) -> Bool {
        Updates.shared.shouldPostpone(item, install: installHandler)
    }

    func updater(_: SPUUpdater, didFindValidUpdate item: SUAppcastItem) {
        Updates.shared.found(item)
    }

    func updater(_: SPUUpdater, didFinishUpdateCycleFor updateCheck: SPUUpdateCheck, error _: (any Error)?) {
        Updates.shared.cycleEnded(updateCheck)
    }

    func updaterWillRelaunchApplication(_: SPUUpdater) {
        Updates.shared.willRelaunch()
    }

    func updater(_: SPUUpdater, willInstallUpdateOnQuit item: SUAppcastItem, immediateInstallationBlock immediateInstallHandler: @escaping () -> Void) -> Bool {
        Updates.shared.willInstallOnQuit(item, install: immediateInstallHandler)
    }

    func updater(_: SPUUpdater, userDidMake choice: SPUUserUpdateChoice, forUpdate updateItem: SUAppcastItem, state: SPUUserUpdateState) {
        if choice == .dismiss { Updates.shared.dismissed(updateItem, state) }
    }
}

/// What restarting dinod would do to the sessions, said plainly: agents resume their
/// conversations (one in the middle of a turn loses that turn); shells start again, fresh, in the
/// folder they were in, so a command running in one stops, as does an agent typed into one.
struct RestartImpact {
    var working = 0
    var idle = 0
    var shells = 0
    var busyShells = 0

    @MainActor init(_ model: DinoModel) {
        for s in model.sessions where !s.exited {
            let busy = [.thinking, .working, .waiting, .needsYou].contains(model.status(of: s))
            if s.agent_id == "shell" {
                shells += 1
                if s.running == true || s.inside != nil { busyShells += 1 }
            } else if busy {
                working += 1
            } else {
                idle += 1
            }
        }
    }

    init(working: Int, idle: Int, shells: Int, busyShells: Int) {
        (self.working, self.idle, self.shells, self.busyShells) = (working, idle, shells, busyShells)
    }

    var sentence: String {
        var parts = ["Installing restarts all your sessions."]
        let agents = working + idle
        if working > 0 {
            parts.append("\(count(working, "agent")) \(working == 1 ? "is" : "are") working and will be interrupted; "
                + (agents == 1 ? "it picks up its conversation afterwards."
                    : working == agents ? "they pick up their conversations afterwards."
                    : "all \(agents) agents pick up their conversations afterwards."))
        } else if agents > 0 {
            parts.append(agents == 1 ? "Your agent picks up its conversation afterwards." : "Your \(agents) agents pick up their conversations afterwards.")
        }
        if shells > 0 {
            parts.append("\(count(shells, "shell")) will start fresh in the same \(shells == 1 ? "folder" : "folders")"
                + (busyShells == 0 ? "." : busyShells == shells && shells == 1 ? ", stopping what's running in it."
                    : "; what's running in \(busyShells) of them stops."))
        }
        return parts.joined(separator: " ")
    }

    private func count(_ n: Int, _ word: String) -> String { "\(n) \(word)\(n == 1 ? "" : "s")" }
}

/// Above the terminals while an update waits for quiet (it installs by itself then, or now), and
/// while a build already on this Mac waits for Restart to Update.
struct UpdateBanner: View {
    @ObservedObject private var updates = Updates.shared

    var body: some View {
        if let pending = updates.pending, pending.whenIdle || pending.local != nil {
            HStack(spacing: 10) {
                Image(systemName: "arrow.down.circle")
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                Text(pending.local == nil ? "dino \(pending.version) will install once nothing is working"
                    : pending.whenIdle ? "dino will restart into the new build once nothing is working"
                    : pending.local == .rebuilt ? "A new build of dino is ready" : "dino's background service needs a restart to finish updating")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 8)
                Button(pending.whenIdle ? "Restart Now" : "Restart to Update") { updates.installNow() }
                    .controlSize(.small)
                    .help(pending.whenIdle ? "Restarts dino now. Working agents are interrupted and resume afterwards."
                        : "Restarts dino now. If that would interrupt anything, dino asks first.")
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 5)
            .overlay(alignment: .bottom) { Divider() }
        }
    }
}

/// The app menu's update item: a check, or the waiting update.
struct UpdateMenuItem: View {
    @ObservedObject private var updates = Updates.shared

    var body: some View {
        if let pending = updates.pending, pending.local != nil {
            Button("Restart to Update") { updates.installNow() }
        } else if let pending = updates.pending {
            Button("Restart to Install dino \(pending.version)") { updates.installNow() }
        } else {
            Button("Check for Updates…") { updates.checkNow() }
                .disabled(!updates.available)
        }
    }
}

extension DinoModel {
    /// After connecting: is dinod the dino this app carries? A dinod from before an update, from
    /// another build (the dino you use, rebuilt; a release beside it) or too old to say is marked,
    /// and Restart to Update offers to restart it.
    func checkDaemonVersion() {
        if DinoEnvironment.isRemote { return checkRemoteVersion() }
        guard DinoEnvironment.bundledDino != nil, let conn = connection else { return }
        Task.detached {
            let reply = try? conn.request(["type": "version"])
            let running = reply?.dino
            let outdated = Updates.fromAnotherBuild(version: running, build: reply?.build, exe: reply?.exe)
            let unmanaged = DinodAgent.needsRestart(runningUnder: reply?.launchd, thisBuild: !outdated, tookOver: reply?.took_over == true)
            // Under this app's agent as launchd has it: all it can lack is being this build, which
            // it becomes in place. (Asked here, off the main thread, what this app's dino takes.)
            let handsOver = reply.flatMap(Updates.handsOver)
            let own = DinoEnvironment.bundledDino.map(Updates.realPath)
            let replaced = reply?.exe.map(Updates.realPath) == own
            _ = Updates.bundledHandover
            if reply?.launchd != nil, reply?.launchd == DinodAgent.bundled?.label { DinodAgent.retirePredecessor() }
            await MainActor.run {
                self.daemonVersion = running.map { v in reply?.build.map { "\(v) (\($0))" } ?? v } ?? "an older version"
                self.daemonOutdated = outdated
                self.daemonUnmanaged = unmanaged
                Updates.shared.daemonMismatch(outdated || unmanaged, replaced: replaced, outdated: outdated, handsOver: handsOver, version: Updates.bundledBuild ?? Updates.bundledVersion ?? "")
            }
        }
    }

    /// Another Mac's dinod: which dino it is, said and never changed from here (Settings →
    /// General). Updating this app leaves it as it is.
    private func checkRemoteVersion() {
        guard let conn = connection else { return }
        Task.detached {
            let reply = try? conn.request(["type": "version"])
            let running = reply?.dino
            let other = Updates.fromAnotherBuild(version: running, build: reply?.build, exe: nil)
            await MainActor.run {
                self.daemonVersion = running.map { v in reply?.build.map { "\(v) (\($0))" } ?? v } ?? "an older version"
                self.remoteOtherBuild = DinoEnvironment.bundledDino != nil && other
            }
        }
    }

    /// Nothing that stopping dinod would cut off: no agent working, waiting on background work
    /// or asking for something, and no shell running a command.
    var nothingWorking: Bool {
        sessions.allSatisfy { s in
            if s.exited { return true }
            if s.agent_id == "shell", s.running == true { return false }
            return ![.thinking, .working, .waiting, .needsYou].contains(status(of: s))
        }
    }

    /// Restarting dinod, which hands its sessions over in the form `running`, into the `incoming`
    /// dino cuts nothing off (`Updates.quiet`).
    func restartIsQuiet(running: Int?, into incoming: Updates.Incoming) -> Bool {
        Updates.quiet(running: running, incoming: incoming, working: !nothingWorking, remote: DinoEnvironment.isRemote)
    }

    /// Restart dinod into the dino this app carries: it becomes that dino in place, its sessions
    /// running on, when it hands them over in the form that dino takes; otherwise, and where
    /// that didn't come through, sessions are saved, stopped and resumed.
    func restartDaemon() {
        guard !restartingDaemon, !DinoEnvironment.isRemote else { return }
        restartingDaemon = true
        let working = !nothingWorking
        Task.detached {
            // What dinod says now. One that doesn't answer is asked to become this dino all the
            // same, which it decides itself: never stopped where it might have kept its sessions.
            let said = Updates.ask()
            let keeps = said == .nothing || Updates.keepsSessions(running: said.form, incoming: .known(Updates.bundledHandover))
            Updates.note("restarting dinod into this app's dino", running: said, incoming: .known(Updates.bundledHandover), working: working,
                         outcome: keeps ? "dino restart (in place where it can)" : "stops it, then starts it")
            var stopped = true
            if keeps {
                // `dino restart --or-stop`: left stopped where it couldn't become this dino.
                try? DinoEnvironment.ensureDaemon(restart: true)
                stopped = (try? DinoConnection(path: DinoEnvironment.socketPath)) == nil
            } else {
                _ = try? DinoConnection(path: DinoEnvironment.socketPath).request(["type": "shutdown"])
                // Until the old one has let go of the socket, `ping` would find it.
                for _ in 0..<50 where (try? DinoConnection(path: DinoEnvironment.socketPath)) != nil {
                    try? await Task.sleep(for: .milliseconds(100))
                }
            }
            // Stopped: the agent registered again if an update changed it, then started through it.
            if stopped { DinodAgent.setUp(stopped: true) }
            try? DinoEnvironment.ensureDaemon()
            // What runs now, asked afresh: one that neither became this dino nor let go (`dino
            // restart` gave up on it) is still the one from before, and is offered again.
            let reply = try? DinoConnection(path: DinoEnvironment.socketPath).request(["type": "version"])
            let still = reply.map { Updates.fromAnotherBuild(version: $0.dino, build: $0.build, exe: $0.exe) } ?? false
            await MainActor.run {
                self.restartingDaemon = false
                self.daemonOutdated = still
                self.daemonUnmanaged = false
                if still {
                    Updates.shared.daemonMismatch(true, replaced: false, outdated: true, handsOver: nil, version: Updates.bundledBuild ?? Updates.bundledVersion ?? "")
                }
            }
        }
    }
}

/// Settings → General → Updates.
struct UpdatesSection: View {
    @EnvironmentObject var store: SettingsStore
    @EnvironmentObject var model: DinoModel
    @ObservedObject private var updates = Updates.shared
    @State private var confirming = false

    var body: some View {
        Section {
            Toggle("Check for updates automatically", isOn: Binding(
                get: { updates.available ? updates.automatic : (store.settings?.machine.check_updates ?? true) },
                set: { on in
                    updates.automatic = on
                    store.update { $0.machine.check_updates = on }
                }
            ))
            .disabled(store.settings == nil)
            .settingAnchor("check-updates")
            // A build that isn't a release says which commit it is.
            // The app's version, which app/build.sh and scripts/release.sh set to its dino's: not
            // `bundledVersion`, which runs `dino` and has no place in a view's body.
            LabeledContent("dino \(Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "")"
                + (updates.available ? "" : Updates.bundledBuild.map { " (\($0))" } ?? "")) {
                Button("Check Now") { updates.checkNow() }
                    .disabled(!updates.available || !updates.canCheck)
            }
            .settingAnchor("check-now")
            if let remote = DinoEnvironment.remote {
                LabeledContent("\(remote.host) runs dino \(model.daemonVersion ?? "…")") {}
                    .help(model.remoteOtherBuild ? "Another build than this app's. dino on that Mac updates there, never from here." : "")
            } else if model.daemonOutdated {
                LabeledContent("Background service is still on \(model.daemonVersion ?? "an older version")") {
                    Button("Restart Now") { confirming = true }
                        .disabled(model.restartingDaemon)
                }
                .settingAnchor("restart-service")
            }
        } footer: {
            Footnote(updates.available
                ? "dino checks once a day. Updates include the dino command-line tool. Where the new version can take your sessions over, they keep running; otherwise installing restarts them: agents resume their conversations, and shells start fresh. If anything is working, dino asks first."
                : "This build isn't a release, so it doesn't update itself.")
        }
        .alert("Restart dino's background service?", isPresented: $confirming) {
            Button("Restart") { model.restartDaemon() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Every session restarts. Agents resume their conversations, but a turn in progress is lost. Commands running in shells stop.")
        }
    }
}
