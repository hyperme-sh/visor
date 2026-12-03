// The daemon and permission-bearing desktop implementation share one process.
// No external caller can register a callback or acquire companion authority.
import AppKit
import CoreGraphics

private final class ReplySlot: @unchecked Sendable {
    let lock = NSLock()
    var cancelled = false
    var value: Data?
    func active() -> Bool { lock.lock(); defer { lock.unlock() }; return !cancelled }
    func finish(_ data: Data) { lock.lock(); defer { lock.unlock() }; if !cancelled { value = data } }
    func take() -> Data? { lock.lock(); defer { lock.unlock() }; cancelled = true; return value }
}
private func desktopCallback(_ bytes: UnsafePointer<UInt8>?, _ count: Int, _ output: UnsafeMutablePointer<UnsafeMutablePointer<UInt8>?>?, _ size: UnsafeMutablePointer<Int>?) -> Int32 {
    guard !Thread.isMainThread, let bytes, let output, let size, count > 0, count <= 1024 * 1024 else { return 1 }
    output.pointee = nil; size.pointee = 0
    let request = Data(bytes: bytes, count: count)
    let finished = DispatchSemaphore(value: 0)
    let slot = ReplySlot()
    let task = Task { @MainActor in
        defer { finished.signal() }
        guard slot.active(), !Task.isCancelled else { return }
        var reply: [String: Any]
        do {
            guard let object = try JSONSerialization.jsonObject(with: request) as? [String: Any] else { throw NativeError.invalid }
            reply = ["result": try await NativeRuntime.shared.perform(object)]
        } catch { if slot.active() { releaseHeld() }; reply = ["error": "Native operation refused or unavailable"] }
        if let data = try? JSONSerialization.data(withJSONObject: reply) { slot.finish(data) }
    }
    guard finished.wait(timeout: .now() + 10) == .success else {
        _ = slot.take(); task.cancel()
        Task { @MainActor in NativeRuntime.shared.pause("Native operation timed out") }
        return 1
    }
    guard let data = slot.take(), data.count <= 48 * 1024 * 1024, let memory = malloc(data.count) else { return 1 }
    data.copyBytes(to: memory.assumingMemoryBound(to: UInt8.self), count: data.count)
    output.pointee = memory.assumingMemoryBound(to: UInt8.self); size.pointee = data.count
    return 0
}

@MainActor final class NativeRuntime: NSObject, NSApplicationDelegate {
    static let shared = NativeRuntime()
    private let queue = DispatchQueue(label: "sh.hyperme.visor.internal-control")
    private let nestQueue = DispatchQueue(label: "sh.hyperme.visor.squad-nest")
    private var nestBusy = false
    private var companionMenu: NSMenu?
    private var timer: Timer?
    private var packTimer: Timer?
    private let packs = NativeCompanionPacks()
    private var loadingPacks = false
    private var selectingPack = false
    private var workspaceObservers: [NSObjectProtocol] = []
    private var statusItem: NSStatusItem?
    private var mascotFrames: [String: [NSImage]] = [:]
    private var mascotTick = 0
    private var usageSummary: String?
    private var engineConnected = false
    private var trustController: NativeMcpTrustController?
    private var feedbackController: NativeFeedbackController?
    private var connectionsController: NativeMcpConnectionsController?
    private var menuAllow: NSMenuItem?
    private var destinationItems: [NSMenuItem] = []
    private var compactUsage: String?
    private let companionSettings = NativeCompanionSettings(defaults: .standard)
    private var floatingItem: NSMenuItem?
    weak var controlWindow: NSWindow?
    private var currentSession: String?
    private var approvedSession: String?
    private var idleResume: NativeIdleResume?
    private var pendingApproval = false
    private var tap: CFMachPort?
    private var tapSource: CFRunLoopSource?
    private var approvedLayout: DesktopLayout?
    private var allowed = false
    private var restartRequired = false
    private var epoch: UInt64 = 0
    private var polling = false
    private var started = false
    private var selectedEpoch: UInt64?
    private var selectingSession = false
    private var sessionOpen = false
    private var currentPhase = "off"
    private var message = "Desktop access is off"
    weak var label: NSTextField?
    weak var allowButton: NSButton?
    private(set) var runtimePath = ""

    func start() {
        guard !started else { return }
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let directories = nativeStartupDirectories(home: home, environment: ProcessInfo.processInfo.environment)
        runtimePath = directories.runtime
        setenv("HYPERMESH_RUNTIME_DIR", runtimePath, 1)
        setenv("HYPERMESH_CONFIG_DIR", directories.config, 1)
        // No env/CLI argument can enable this callback; only the app links it.
        guard hypermesh_native_start(desktopCallback) == 0 else { message = "Native engine failed to start"; update(); return }
        started = true
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        for state in ["idle", "automation", "disconnected"] {
            let count = state == "disconnected" ? 6 : 8
            mascotFrames[state] = (0..<count).compactMap { frame in
                guard let path = Bundle.main.path(forResource: "\(state)_\(frame)_128", ofType: "png", inDirectory: "companion"),
                      let image = NSImage(contentsOfFile: path) else { return nil }
                image.size = NSSize(width: 22, height: 22)
                image.isTemplate = false
                return image
            }
        }
        let menu = NSMenu(); menu.autoenablesItems = false
        for (title, action) in [("Allow desktop access", #selector(allow)), ("Pause", #selector(pauseButton)), ("Stop", #selector(stopButton))] {
            let item = NSMenuItem(title: title, action: action, keyEquivalent: "")
            item.target = self; menu.addItem(item)
            if action == #selector(allow) { menuAllow = item }
        }
        menu.addItem(.separator())
        for (title, action) in [("Session forum", #selector(openForum)), ("Session in VS Code", #selector(openWorkspace))] {
            let item = NSMenuItem(title: title, action: action, keyEquivalent: "")
            item.target = self; menu.addItem(item); destinationItems.append(item)
        }
        menu.addItem(.separator())
        menu.addItem(NSMenuItem(title: "Quit Visor", action: #selector(NSApplication.terminate(_:)), keyEquivalent: ""))
        let trust = NSMenuItem(title: "MCP discovery and trust", action: #selector(openMcpTrust), keyEquivalent: "")
        trust.target = self; menu.addItem(trust)
        let sessions = NSMenuItem(title: "Choose session", action: #selector(chooseSession), keyEquivalent: "")
        sessions.target = self; menu.addItem(sessions)
        let packItem = NSMenuItem(title: "Companion packs", action: nil, keyEquivalent: "")
        let packMenu = NSMenu(title: "Companion packs")
        for (index, title) in ["Appearance", "Voice", "Browse community packs", "Remove installed pack"].enumerated() {
            let item = NSMenuItem(title: title, action: #selector(choosePack(_:)), keyEquivalent: "")
            item.target = self; item.tag = index; packMenu.addItem(item)
        }
        packItem.submenu = packMenu; menu.addItem(packItem)
        let feedback = NSMenuItem(title: "Human feedback", action: #selector(openFeedback), keyEquivalent: "")
        feedback.target = self; menu.addItem(feedback)
        let crashes = NSMenuItem(title: "Crash diagnostics", action: #selector(crashDiagnostics), keyEquivalent: "")
        crashes.target = self; menu.addItem(crashes)
        let connections = NSMenuItem(title: "MCP connections", action: #selector(openMcpConnections), keyEquivalent: "")
        connections.target = self; menu.addItem(connections)
        let controls = NSMenuItem(title: "Open control window", action: #selector(openControls), keyEquivalent: "")
        controls.target = self; menu.insertItem(controls, at: 0)
        let floating = NSMenuItem(title: "Show floating companion", action: #selector(toggleFloating), keyEquivalent: "")
        floating.target = self; menu.insertItem(floating, at: 1); floatingItem = floating
        NativeCompanionPanel.shared.enabled = companionSettings.visible
        let nest = NSMenuItem(title: "Open Squad forum", action: #selector(openSquadNest), keyEquivalent: "")
        nest.target = self; menu.insertItem(nest, at: 2)
        companionMenu = menu
        NativeCompanionPanel.shared.configure(target: self, action: #selector(openSquadNest), menu: menu)
        if let button = statusItem?.button {
            button.target = self
            button.action = #selector(statusClicked(_:))
            button.sendAction(on: [.leftMouseUp, .rightMouseUp])
        }
        installMonitor()
        for name in [NSWorkspace.willSleepNotification, NSWorkspace.screensDidSleepNotification,
                     NSWorkspace.sessionDidResignActiveNotification] {
            workspaceObservers.append(NSWorkspace.shared.notificationCenter.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                Task { @MainActor in self?.pause("Desktop session became inactive; select Resume to continue") }
            })
        }
        timer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { _ in Task { @MainActor in self.poll() } }
        loadingPacks = true
        Task { @MainActor in
            await packs.load()
            loadingPacks = false
            if started { update() }
        }
        update()
    }
    func applicationWillTerminate(_ notification: Notification) {
        feedbackController?.close()
        allowed = false; idleResume = nil; pendingApproval = false; epoch &+= 1; releaseHeld()
        started = false; packs.stop(); packTimer?.invalidate()
        NativePointerOverlay.shared.hide()
        NativeCompanionPanel.shared.hide()
        if let tap { CGEvent.tapEnable(tap: tap, enable: false) }
        timer?.invalidate()
        for observer in workspaceObservers { NSWorkspace.shared.notificationCenter.removeObserver(observer) }
        workspaceObservers.removeAll()
    }
    private var crashDialogOpen = false
    @objc func crashDiagnostics() {
        guard started && !crashDialogOpen else { return }
        crashDialogOpen = true
        pause("Paused for crash diagnostics settings")
        control("crash-consent-status") { [weak self] result in
            guard let self else { return }
            guard result?["status"] as? Int == 200, let body = result?["body"] as? [String:Any],
                  let enabled = body["enabled"] as? Bool, let binding = body["binding"] as? String,
                  let notice = body["notice"] as? String else {
                self.crashDialogOpen = false; self.message = "Crash diagnostics configuration unavailable"; self.update(); return
            }
            let alert = NSAlert(); alert.messageText = "Crash diagnostics"
            alert.informativeText = notice + "\n\nCurrent choice: " + (enabled ? "enabled" : "disabled")
            alert.addButton(withTitle: "Keep current choice")
            alert.addButton(withTitle: enabled ? "Disable and purge" : "Enable after restart")
            guard alert.runModal() == .alertSecondButtonReturn else { self.crashDialogOpen = false; return }
            self.control("crash-consent-set", decision: ["binding":binding, "choice": enabled ? "disable" : "enable"]) { result in
                self.crashDialogOpen = false
                self.message = result?["status"] as? Int == 200
                    ? (enabled ? "Crash capture disabled and raw runs purged" : "Crash capture enabled for next startup; each upload still requires approval")
                    : "Crash setting could not be saved; reopen diagnostics to retry"
                self.update()
            }
        }
    }
    private func control(_ action: String, session: String? = nil, pauseEpoch: UInt64? = nil, selection: [String:String]? = nil, decision: [String:String]? = nil, server: String? = nil, completion: @escaping @MainActor ([String:Any]?) -> Void = { _ in }) {
        let worker = action == "squad-nest" ? nestQueue : queue
        worker.async {
            var fields: [String:Any] = ["action": action]
            if let session { fields["session"] = session }
            if let pauseEpoch { fields["epoch"] = pauseEpoch }
            if let selection { fields["selection"] = selection }
            if let decision { fields["decision"] = decision }
            if let server { fields["server"] = server }
            let data = try! JSONSerialization.data(withJSONObject: fields)
            var output: UnsafeMutablePointer<UInt8>?
            var size = 0
            let code = data.withUnsafeBytes { raw in hypermesh_native_control(raw.bindMemory(to: UInt8.self).baseAddress, data.count, &output, &size) }
            var value: [String:Any]?
            if let output {
                defer { free(output) }
                if code == 0 && size >= 0 && size <= 256 * 1024 {
                    value = (try? JSONSerialization.jsonObject(with: Data(bytes: output, count: size))) as? [String:Any]
                }
            }
            let result = value
            Task { @MainActor in completion(result) }
        }
    }
    @objc private func choosePack(_ item: NSMenuItem) {
        guard started, !loadingPacks, !selectingPack else { return }
        selectingPack = true
        pause("Paused for companion pack selection")
        Task { @MainActor in
            var failure: String?
            do {
                switch item.tag {
                case 2: try await NativeCommunityPacks.browse(packs)
                case 3: try await NativeCommunityPacks.remove(packs)
                default:
                    if await packs.choose(item.tag == 0 ? "appearance" : "voice") == false {
                        failure = "The companion pack could not be loaded or saved."
                    }
                }
            } catch { failure = error.localizedDescription }
            if started, let failure {
                let alert = NSAlert()
                alert.messageText = "Companion pack operation failed"
                alert.informativeText = failure
                alert.runModal()
            }
            selectingPack = false
            if started { update() }
        }
    }

    private func update() {
        let readiness = restartRequired ? "Restore permissions in System Settings, then quit and reopen Visor. Desktop access remains off." : (started && !sessionOpen ? "Waiting for a local client to open a session" : message)
        label?.stringValue = "\(readiness)\nSession: \(currentSession ?? "none") · Engine: \(currentPhase)\nControl socket: \(runtimePath)/control.sock"
        let access = desktopAccessControl(started: started, sessionOpen: sessionOpen, allowed: allowed,
                                          paused: currentPhase == "paused", restartRequired: restartRequired)
        allowButton?.isEnabled = access.enabled && !pendingApproval && !selectingPack && trustController == nil && connectionsController == nil && feedbackController == nil
        allowButton?.title = access.title
        menuAllow?.isEnabled = access.enabled && !selectingSession && !selectingPack && !pendingApproval && trustController == nil && connectionsController == nil && feedbackController == nil
        menuAllow?.title = access.title
        for item in destinationItems { item.isEnabled = engineConnected && sessionOpen && currentSession != nil }
        if packs.active && packTimer == nil {
            packTimer = Timer.scheduledTimer(withTimeInterval: 0.04, repeats: true) { [weak self] _ in
                Task { @MainActor in self?.renderCompanion() }
            }
        } else if !packs.active {
            packTimer?.invalidate(); packTimer = nil
        }
        renderCompanion()
    }

    private func renderCompanion() {
        let reduced = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        let (art, cursor) = packs.frame(connected: engineConnected && !restartRequired,
            running: allowed && currentPhase == "running",
            paused: currentPhase == "paused" || (!allowed && currentPhase == "running"), reduced: reduced)
        NativePointerOverlay.shared.customImage = cursor
        NativePointerOverlay.shared.setVisible(nativePointerOverlayVisible(connected: engineConnected,
            sessionOpen: sessionOpen, allowed: allowed, phase: currentPhase, restartRequired: restartRequired))
        let state = nativeMascotState(connected: engineConnected && !restartRequired, allowed: allowed, phase: currentPhase)
        if let art {
            statusItem?.button?.image = art
            statusItem?.button?.title = ""
        } else if let frames = mascotFrames[state], frames.count == (state == "disconnected" ? 6 : 8) {
            let frame = reduced ? 0 : mascotTick % frames.count
            statusItem?.button?.image = frames[frame]
            statusItem?.button?.title = ""
        } else {
            statusItem?.button?.image = nil
            statusItem?.button?.title = allowed ? "Visor: ON" : "Visor: off"
        }
        let label = packs.active ? packs.label : currentPhase
        statusItem?.button?.setAccessibilityLabel("Hypermesh Visor: " + label)
        let detail = [message, "Session: \(sessionOpen ? "open" : "none") · Engine: \(label)", usageSummary]
            .compactMap { $0 }.joined(separator: "\n")
        statusItem?.button?.toolTip = detail
        floatingItem?.state = NativeCompanionPanel.shared.enabled ? .on : .off
        NativeCompanionPanel.shared.update(image: statusItem?.button?.image,
            state: packs.active ? label : (!engineConnected ? "Disconnected" : (allowed ? "Running" : (currentPhase == "paused" ? "Paused" : "Off"))),
            usage: compactUsage, detail: detail, allowed: allowed)

    }
    private func poll() {
        guard started && !polling else { return }
        mascotTick = (mascotTick + 1) % 24
        polling = true
        let generation = epoch
        control("poll") { result in
            self.polling = false
            guard generation == self.epoch else { return }
            guard let result, result["status"] as? Int == 200, let body = result["body"] as? [String:Any], let automation = body["automation"] as? [String:Any] else {
                self.engineConnected = false
                self.currentSession = nil
                self.usageSummary = nil
                self.compactUsage = nil
                self.pause("Native engine unavailable"); return
            }
            self.engineConnected = true
            self.sessionOpen = body["open"] as? Bool ?? false
            let sessionID = (body["session"] as? [String:Any])?["id"] as? String
            self.currentSession = self.sessionOpen ? sessionID.flatMap { UUID(uuidString: $0)?.uuidString.lowercased() } : nil
            self.usageSummary = self.sessionOpen ? nativeUsageSummary(body["session"] as? [String:Any]) : nil
            self.compactUsage = self.sessionOpen ? nativeCompactUsage(body["session"] as? [String:Any]) : nil
            self.currentPhase = automation["phase"] as? String ?? "off"
            self.packs.observe(body, automation: automation)
            self.selectedEpoch = nativeEpoch(automation["epoch"])
            if self.allowed && (!self.sessionOpen || self.currentPhase != "running" || self.currentSession != self.approvedSession) { self.pause("Session changed, stopped or paused") }
            if self.allowed, let interruption = desktopInterruption(permissionsAndMonitor: self.permissionsAndMonitor(), layoutMatches: self.layoutMatchesApproval()) {
                self.pause(interruption.message, lost: interruption.permanent)
            }
            if let idle = self.idleResume, idle.epoch != nil {
                if !idle.matches(session: self.currentSession, phase: self.currentPhase, epoch: nativeEpoch(automation["epoch"])) {
                    self.pause("Automatic resume cancelled by a newer control or session change")
                } else if let interruption = desktopInterruption(permissionsAndMonitor: self.permissionsAndMonitor(), layoutMatches: self.layoutMatchesApproval()) {
                    self.pause(interruption.message, lost: interruption.permanent)
                } else if idle.ready(now: ProcessInfo.processInfo.systemUptime, inputHeld: self.physicalInputHeld()) {
                    self.resumeAfterIdle(idle)
                }
            }
            self.update()
        }
    }
    @objc func openControls() {
        controlWindow?.deminiaturize(nil)
        controlWindow?.makeKeyAndOrderFront(nil)
        NSApplication.shared.activate(ignoringOtherApps: true)
    }
    @objc func toggleFloating() {
        NativeCompanionPanel.shared.enabled = companionSettings.toggle()
        update()
    }
    @objc private func statusClicked(_ button: NSStatusBarButton) {
        let event = NSApp.currentEvent
        if event?.type == .rightMouseUp || event?.modifierFlags.contains(.control) == true || !sessionOpen {
            companionMenu?.popUp(positioning: nil, at: CGPoint(x: 0, y: button.bounds.minY), in: button)
        } else {
            openSquadNest()
        }
    }
    @objc private func openSquadNest() {
        guard engineConnected, sessionOpen, !nestBusy, let selected = currentSession else { return }
        nestBusy = true
        control("squad-nest", session: selected) { result in
            self.nestBusy = false
            guard self.engineConnected, self.sessionOpen, self.currentSession == selected else { return }
            guard result?["status"] as? Int == 200,
                  let body = result?["body"] as? [String:Any], body["session"] as? String == selected,
                  let raw = body["destination"] as? String, let destination = URL(string: raw),
                  NSWorkspace.shared.open(destination) else {
                self.message = "Squad forum unavailable. Check squad-nest.json and forum enrollment."
                self.update()
                return
            }
        }
    }
    @objc func chooseSession() {
        guard engineConnected && !selectingSession else { return }
        selectingSession = true
        pause("Paused for session selection; allow access again after choosing a task")
        control("sessions") { result in
            defer { self.selectingSession = false; self.update() }
            guard result?["status"] as? Int == 200,
                  let body = result?["body"] as? [String:Any],
                  let entries = body["sessions"] as? [[String:Any]] else {
                self.message = "Session list unavailable"; self.update(); return
            }
            let choices: [(String, String)] = entries.prefix(128).compactMap { entry in
                guard let raw = entry["id"] as? String, let id = UUID(uuidString: raw) else { return nil }
                let purpose = String((entry["purpose"] as? String ?? "").prefix(160))
                    .unicodeScalars.map { CharacterSet.controlCharacters.contains($0) ? " " : String($0) }.joined()
                return (id.uuidString.lowercased(), purpose)
            }
            let alert = NSAlert(); alert.messageText = "Choose session"
            alert.informativeText = "Selection keeps desktop input paused. Check the selected task before allowing access. First 128 open sessions shown."
            let picker = NSPopUpButton(frame: NSRect(x: 0, y: 0, width: 480, height: 28))
            for (id, purpose) in choices { picker.addItem(withTitle: "\(purpose) (\(id))") }
            alert.accessoryView = picker
            alert.addButton(withTitle: "Select session").isEnabled = !choices.isEmpty
            alert.addButton(withTitle: "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn, choices.indices.contains(picker.indexOfSelectedItem) else { return }
            self.control("select-session", session: choices[picker.indexOfSelectedItem].0) { response in
                self.message = response?["status"] as? Int == 204 ? "Session selected; allow access after checking the task" : "Selection failed or changed; refresh before retrying"
                self.update()
            }
        }
    }
    @objc func openForum() { openDestination(editor: false) }
    @objc func openWorkspace() { openDestination(editor: true) }
    private func openDestination(editor: Bool) {
        guard engineConnected, sessionOpen, let selected = currentSession else { return }
        control("destinations", session: selected) { result in
            guard self.engineConnected, self.sessionOpen, let destination = nativeDestinationResponse(result, expected: selected,
                    current: self.currentSession, editor: editor) else {
                self.message = "Configure this session's destination in companion.toml, then retry."; self.update(); return
            }
            let completed: @Sendable (NSRunningApplication?, Error?) -> Void = { _, error in
                let failed = error != nil
                Task { @MainActor in
                    if failed && self.currentSession == selected {
                        self.message = "Could not open this session destination."; self.update()
                    }
                }
            }
            let configuration = NSWorkspace.OpenConfiguration()
            if editor {
                var directory: ObjCBool = false
                guard FileManager.default.fileExists(atPath: destination.path, isDirectory: &directory), directory.boolValue,
                      let application = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.microsoft.VSCode") else {
                    self.message = "Install Visual Studio Code and configure an existing workspace directory."; self.update(); return
                }
                NSWorkspace.shared.open([destination], withApplicationAt: application, configuration: configuration, completionHandler: completed)
            } else {
                NSWorkspace.shared.open(destination, configuration: configuration, completionHandler: completed)
            }
        }
    }
    @objc func openFeedback() {
        guard started else { return }
        pause("Paused for human feedback; close the form before allowing desktop access")
        if feedbackController == nil {
            feedbackController = NativeFeedbackController { [weak self] in self?.feedbackController = nil; self?.update() }
        }
        feedbackController?.show(); update()
    }
    @objc func openMcpTrust() {
        guard started else { return }
        pause("Paused for MCP trust review; close the review before allowing desktop access")
        if trustController == nil {
            trustController = NativeMcpTrustController { [weak self] in self?.trustController = nil; self?.update() }
        }
        trustController?.show()
        update()
    }
    @objc func openMcpConnections() {
        guard started else { return }
        pause("Paused for MCP connection controls; close the window before allowing desktop access")
        if connectionsController == nil {
            connectionsController = NativeMcpConnectionsController { [weak self] in self?.connectionsController = nil; self?.update() }
        }
        connectionsController?.show(); update()
    }
    func mcpConnection(_ target: NativeMcpTarget, reconnect: Bool) async throws {
        let fields = nativeMcpConnectionFields(target, reconnect: reconnect)
        let response: [String:Any]? = await withCheckedContinuation { continuation in
            control(fields["action"]!, session: fields["session"], server: fields["server"]) { continuation.resume(returning: $0) }
        }
        guard response?["status"] as? Int == 204 else { throw NativeError.invalid }
    }
    func mcpRequest(_ action: String, selection: [String:String]? = nil, decision: [String:String]? = nil) async throws -> Any {
        let response: [String:Any]? = await withCheckedContinuation { continuation in
            control(action, selection: selection, decision: decision) { continuation.resume(returning: $0) }
        }
        guard let response, let status = response["status"] as? Int, (200..<300).contains(status), let body = response["body"] else { throw NativeError.invalid }
        return body
    }
    @objc func allow() {
        guard !selectingSession && !selectingPack && trustController == nil && connectionsController == nil && feedbackController == nil && started && sessionOpen && !restartRequired && !allowed && !pendingApproval, let selected = currentSession else { return }
        idleResume = nil
        installMonitor()
        let missing = [("Screen Recording", CGPreflightScreenCaptureAccess()),
                       ("Accessibility", CGPreflightPostEventAccess()),
                       ("Input Monitoring", CGPreflightListenEventAccess())].filter { !$0.1 }.map { $0.0 }
        guard missing.isEmpty else { message = "Permission unavailable: " + missing.joined(separator: ", ") + ". Check System Settings, then retry."; update(); return }
        approvedLayout = try? desktopLayout()
        guard permissionsAndMonitor(), layoutMatchesApproval() else { message = "Desktop layout or input monitor unavailable. Check connected displays and restart Visor if needed."; update(); return }
        epoch &+= 1
        let generation = epoch
        pendingApproval = true
        update()
        control(currentPhase == "paused" ? "resume" : "start", session: selected, pauseEpoch: selectedEpoch) { result in
            guard generation == self.epoch else { return }
            self.pendingApproval = false
            guard result?["status"] as? Int == 204 else { self.message = "Unable to start; check session and permissions"; self.update(); return }
            guard self.currentSession == selected, self.sessionOpen,
                  self.permissionsAndMonitor(), self.layoutMatchesApproval() else {
                self.pause("Session or desktop access changed during approval"); return
            }
            self.approvedSession = selected
            self.allowed = true; self.message = "Desktop access allowed — real input pauses immediately"; self.currentPhase = "running"; self.update()
        }
    }
    @objc func pauseButton() { pause("Paused by user") }
    @objc func stopButton() { pause("Desktop access stopped"); control("stop") }
    func pause(_ reason: String, lost: Bool = false) {
        allowed = false; approvedSession = nil; idleResume = nil; pendingApproval = false; epoch &+= 1; releaseHeld(); message = reason
        restartRequired = restartRequired || lost
        if started { control(lost ? "monitor-lost" : "pause") }
        update()
    }
    private func physicalInputHeld() -> Bool {
        NSEvent.pressedMouseButtons != 0 ||
            (0..<128).contains { CGEventSource.keyState(.hidSystemState, key: CGKeyCode($0)) } ||
            [CGMouseButton.left, .right, .center].contains { CGEventSource.buttonState(.hidSystemState, button: $0) }
    }
    private func physicalInput() {
        packs.noteInput()
        if pendingApproval { pause("Real input cancelled the pending approval"); return }
        let now = ProcessInfo.processInfo.systemUptime
        guard allowed, let selected = approvedSession else { idleResume?.noteInput(now: now); return }
        allowed = false; approvedSession = nil; epoch &+= 1; releaseHeld()
        currentPhase = "paused"
        message = "Paused by real input. Resumes after two idle minutes; Pause or Stop cancels."
        idleResume = NativeIdleResume(session: selected, now: now)
        let generation = epoch
        control("idle-pause", session: selected) { result in
            guard generation == self.epoch, self.idleResume?.session == selected else { return }
            guard result?["status"] as? Int == 200,
                  let pauseEpoch = nativeEpoch((result?["body"] as? [String:Any])?["epoch"]) else {
                self.pause("Paused; select Resume to continue"); return
            }
            self.idleResume?.epoch = pauseEpoch
            self.update()
        }
        update()
    }
    private func resumeAfterIdle(_ idle: NativeIdleResume) {
        guard let pauseEpoch = idle.epoch, !pendingApproval else { return }
        idleResume = nil; pendingApproval = true; epoch &+= 1
        let generation = epoch
        control("idle-resume", session: idle.session, pauseEpoch: pauseEpoch) { result in
            guard generation == self.epoch else { return }
            self.pendingApproval = false
            guard result?["status"] as? Int == 200, self.currentSession == idle.session,
                  self.sessionOpen, !self.restartRequired, self.permissionsAndMonitor(),
                  self.layoutMatchesApproval(), !self.physicalInputHeld() else {
                self.pause("Automatic resume cancelled; select Resume to continue"); return
            }
            self.approvedSession = idle.session; self.allowed = true; self.currentPhase = "running"
            self.message = "Desktop access resumed after two idle minutes — real input pauses immediately"
            self.update()
        }
    }
    private func permissionsAndMonitor() -> Bool {
        guard let tap else { return false }
        return CGPreflightScreenCaptureAccess() && CGPreflightPostEventAccess() && CGPreflightListenEventAccess() && CGEvent.tapIsEnabled(tap: tap)
    }
    private func layoutMatchesApproval() -> Bool {
        guard let approvedLayout, let currentLayout = try? desktopLayout() else { return false }
        return currentLayout == approvedLayout
    }
    private func installMonitor() {
        guard tap == nil, CGPreflightListenEventAccess() else { return }
        let types: [CGEventType] = [.keyDown,.keyUp,.flagsChanged,.mouseMoved,.leftMouseDragged,.rightMouseDragged,.otherMouseDragged,.leftMouseDown,.leftMouseUp,.rightMouseDown,.rightMouseUp,.otherMouseDown,.otherMouseUp,.scrollWheel]
        let mask = types.reduce(CGEventMask(0)) { $0 | (CGEventMask(1) << $1.rawValue) }
        tap = CGEvent.tapCreate(tap: .cgSessionEventTap, place: .headInsertEventTap, options: .listenOnly, eventsOfInterest: mask, callback: { _, type, event, _ in
            // Tap is attached only to the main run loop; callback and input operations serialize there.
            MainActor.assumeIsolated {
                let runtime = NativeRuntime.shared
                if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
                    runtime.pause("Input monitor stopped; restart to recover", lost: true)
                } else if !(event.getIntegerValueField(.eventSourceUserData) == injectionTag && event.getIntegerValueField(.eventSourceUnixProcessID) == Int64(getpid())) {
                    runtime.physicalInput()
                }
            }
            return Unmanaged.passUnretained(event)
        }, userInfo: nil)
        if let tap {
            tapSource = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0)
            CFRunLoopAddSource(CFRunLoopGetMain(), tapSource, .commonModes)
            CGEvent.tapEnable(tap: tap, enable: true)
        }
    }
    func perform(_ request: [String:Any]) async throws -> [String:Any] {
        guard started, !Task.isCancelled else { throw NativeError.denied }
        if request["action"] as? String == "release" { releaseHeld(); return [:] }
        let requestSession = request["session"] as? String
        if request["action"] as? String != "info" {
            guard requestSession != nil, requestSession == approvedSession, allowed, permissionsAndMonitor(), layoutMatchesApproval() else { throw NativeError.denied }
        }
        let generation = epoch
        let result = try await handle(request) {
            guard requestSession != nil, requestSession == self.approvedSession, self.allowed, self.epoch == generation, !Task.isCancelled,
                  self.permissionsAndMonitor(), self.layoutMatchesApproval() else { throw NativeError.denied }
        }
        if request["action"] as? String != "info" {
            guard requestSession != nil, requestSession == approvedSession, allowed, epoch == generation, !Task.isCancelled else { throw NativeError.denied }
        }
        return result
    }
}

@MainActor final class NativeMcpTrustController: NSObject, NSWindowDelegate, NSTextFieldDelegate {
    private let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 860, height: 620), styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
    private let profiles = NSPopUpButton(frame: NSRect(x: 16, y: 572, width: 240, height: 28))
    private let sources = NSPopUpButton(frame: NSRect(x: 270, y: 572, width: 570, height: 28))
    private let details = NSTextView()
    private let message = NSTextField(wrappingLabelWithString: "")
    private let confirmation = NSTextField(frame: NSRect(x: 16, y: 16, width: 110, height: 28))
    private let preview = NSButton(title: "Preview source", target: nil, action: nil)
    private let approve = NSButton(title: "Approve snapshot", target: nil, action: nil)
    private let revoke = NSButton(title: "Revoke profile", target: nil, action: nil)
    private let reload = NSButton(title: "Reload", target: nil, action: nil)
    private let closed: () -> Void
    private var names: [String] = []
    private var sourceIDs: [String?] = []
    private var grants: [Data:String] = [:]
    private var configurationUnavailable = false
    private var pending: String?
    private var busy = false
    private var closing = false
    private var loaded = false

    init(closed: @escaping () -> Void) {
        self.closed = closed
        super.init()
        window.title = "MCP discovery and trust"; window.isReleasedWhenClosed = false
        window.minSize = NSSize(width: 860, height: 620); window.delegate = self; window.center()
        guard let content = window.contentView else { return }
        profiles.target = self; profiles.action = #selector(changed)
        sources.target = self; sources.action = #selector(changed)
        profiles.autoresizingMask = [.minYMargin]; sources.autoresizingMask = [.minYMargin, .width]
        message.frame = NSRect(x: 16, y: 480, width: 824, height: 80); message.autoresizingMask = [.minYMargin, .width]
        let scroll = NSScrollView(frame: NSRect(x: 16, y: 60, width: 824, height: 410))
        scroll.autoresizingMask = [.width, .height]; scroll.hasVerticalScroller = true
        details.isEditable = false; details.isRichText = false; details.isAutomaticLinkDetectionEnabled = false
        details.isVerticallyResizable = true; details.autoresizingMask = [.width]
        details.textContainer?.widthTracksTextView = true
        details.frame = scroll.contentView.bounds
        details.minSize = NSSize(width: 0, height: scroll.contentSize.height)
        details.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        scroll.documentView = details
        confirmation.placeholderString = "TRUST / REVOKE"; confirmation.delegate = self
        for (index, pair) in [(preview, #selector(previewClicked)), (approve, #selector(approveClicked)), (revoke, #selector(revokeClicked)), (reload, #selector(reloadClicked))].enumerated() {
            pair.0.frame = NSRect(x: 140 + index * 170, y: 14, width: 160, height: 32)
            pair.0.target = self; pair.0.action = pair.1; content.addSubview(pair.0)
        }
        for view in [profiles, sources, message, scroll, confirmation] as [NSView] { content.addSubview(view) }
        update()
    }
    func show() {
        window.makeKeyAndOrderFront(nil); NSApplication.shared.activate(ignoringOtherApps: true)
        if !loaded { loaded = true; run { try await self.load() } }
    }
    func windowWillClose(_ notification: Notification) { closing = true; invalidate(); closed() }
    func controlTextDidChange(_ notification: Notification) { update() }
    private var profile: String? { names.indices.contains(profiles.indexOfSelectedItem) ? names[profiles.indexOfSelectedItem] : nil }
    private func update() {
        guard !closing else { return }
        profiles.isEnabled = !busy; sources.isEnabled = !busy; reload.isEnabled = !busy; confirmation.isEnabled = !busy
        preview.isEnabled = !busy && profile != nil && sources.indexOfSelectedItem >= 0
        approve.isEnabled = !busy && pending != nil && confirmation.stringValue == "TRUST"
        revoke.isEnabled = !busy && profile.map { grants[Data($0.utf8)] != nil } == true && confirmation.stringValue == "REVOKE"
    }
    private func invalidate() {
        if let id = pending { Task { _ = try? await NativeRuntime.shared.mcpRequest("mcp-decision", decision: ["action": "cancel", "review_id": id]) } }
        pending = nil
        guard !closing else { return }
        confirmation.stringValue = ""; details.string = ""
        message.stringValue = "Current trust: \(nativeMcpSafe(profile.flatMap { grants[Data($0.utf8)] } ?? "not approved")). Preview starts nothing. Approval affects future sessions; close existing sessions to stop their attached servers."
        if configurationUnavailable { message.stringValue += " Profile configuration or sources are unavailable; existing approvals can still be revoked." }
        update()
    }
    @objc private func changed() { invalidate() }
    private func run(_ operation: @escaping @MainActor () async throws -> Void) {
        guard !busy && !closing else { return }
        busy = true; update()
        Task { @MainActor in
            defer { busy = false; update() }
            do { try await operation() }
            catch { if !closing { invalidate(); message.stringValue = "Request unavailable or source changed. Reload and review again. No request was retried." } }
        }
    }
    private func load() async throws {
        invalidate()
        grants = [:]
        guard let trusted = try await NativeRuntime.shared.mcpRequest("mcp-trusted") as? [[String:Any]] else { throw NativeError.invalid }
        let data = (try? await NativeRuntime.shared.mcpRequest("mcp-profiles")) as? [String:Any]
        let sourcesResult = (try? await NativeRuntime.shared.mcpRequest("mcp-sources")) as? [[String:Any]]
        guard !closing else { return }
        let entries = data?["profiles"] as? [[String:Any]] ?? []
        configurationUnavailable = data == nil || sourcesResult == nil
        var trustedNames: [String] = []
        for item in trusted {
            if let name = item["profile"] as? String, let status = item["status"] as? String {
                grants[Data(name.utf8)] = status; trustedNames.append(name)
            }
        }
        names = nativeMcpProfiles(configured: entries.compactMap { $0["name"] as? String }, trusted: trustedNames)
        if names.isEmpty { names = [data?["active"] as? String ?? "default"] }
        profiles.removeAllItems(); profiles.addItems(withTitles: names.enumerated().map { "\($0.offset + 1). \(nativeMcpSafe($0.element))" })
        sources.removeAllItems(); sources.addItems(withTitles: ["Daemon configuration", "Choose an MCP configuration file…"]); sourceIDs = [nil, nil]
        for item in sourcesResult ?? [] where item["status"] as? String == "available_for_review" {
            guard let id = item["id"] as? String else { continue }
            sources.addItem(withTitle: "\(sourceIDs.count + 1). " + nativeMcpSafe("\(item["label"] as? String ?? id) — \(item["path"] as? String ?? "")")); sourceIDs.append(id)
        }
        invalidate()
    }
    @objc private func reloadClicked() { run { try await self.load() } }
    @objc private func previewClicked() {
        run {
            guard let profile = self.profile else { return }
            self.invalidate()
            var selection = ["profile": profile]
            let index = self.sources.indexOfSelectedItem
            if index == 1 {
                let picker = NSOpenPanel(); picker.canChooseDirectories = false; picker.allowsMultipleSelection = false
                guard picker.runModal() == .OK, let url = picker.url, !self.closing else { return }
                selection["project_path"] = url.path
            } else if self.sourceIDs.indices.contains(index), let id = self.sourceIDs[index] { selection["source_id"] = id }
            guard let body = try await NativeRuntime.shared.mcpRequest("mcp-preview", selection: selection) as? [String:Any],
                  let id = nativeMcpReviewID(body, profile: profile) else { throw NativeError.invalid }
            if self.closing { _ = try? await NativeRuntime.shared.mcpRequest("mcp-decision", decision: ["action": "cancel", "review_id": id]); return }
            self.pending = id; self.details.string = nativeMcpDescription(body)
            self.message.stringValue = "Read the source files privately and review the metadata. Type TRUST to approve this exact snapshot for future sessions. Changed or expired snapshots need a fresh review."
        }
    }
    @objc private func approveClicked() {
        run {
            guard let id = self.pending, self.confirmation.stringValue == "TRUST" else { return }
            _ = try await NativeRuntime.shared.mcpRequest("mcp-decision", decision: ["action": "approve", "review_id": id])
            self.pending = nil; try await self.load()
            if !self.closing { self.message.stringValue = "Approved for future sessions. No server was started. Existing attachments are unchanged." }
        }
    }
    @objc private func revokeClicked() {
        run {
            guard let profile = self.profile, self.confirmation.stringValue == "REVOKE" else { return }
            _ = try await NativeRuntime.shared.mcpRequest("mcp-decision", decision: ["action": "revoke", "profile": profile])
            try await self.load()
            if !self.closing { self.message.stringValue = "Revoked for future sessions. Close existing sessions to stop their attached servers." }
        }
    }
}

@MainActor final class NativeMcpConnectionsController: NSObject, NSWindowDelegate {
    private let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 780, height: 540), styleMask: [.titled, .closable, .resizable], backing: .buffered, defer: false)
    private let choices = NSPopUpButton(frame: NSRect(x: 16, y: 492, width: 748, height: 28))
    private let details = NSTextView()
    private let message = NSTextField(wrappingLabelWithString: "")
    private let reload = NSButton(title: "Read status", target: nil, action: nil)
    private let refresh = NSButton(title: "Refresh tools", target: nil, action: nil)
    private let reconnect = NSButton(title: "Reconnect", target: nil, action: nil)
    private let closed: () -> Void
    private var targets: [NativeMcpTarget] = []
    private var busy = false, closing = false, loaded = false
    init(closed: @escaping () -> Void) {
        self.closed = closed
        super.init()
        window.title = "MCP connections"; window.isReleasedWhenClosed = false; window.delegate = self
        window.minSize = NSSize(width: 780, height: 540); window.center()
        guard let content = window.contentView else { return }
        choices.target = self; choices.action = #selector(changed); choices.autoresizingMask = [.minYMargin, .width]
        message.frame = NSRect(x: 16, y: 422, width: 748, height: 64); message.autoresizingMask = [.minYMargin, .width]
        let scroll = NSScrollView(frame: NSRect(x: 16, y: 60, width: 748, height: 352))
        scroll.autoresizingMask = [.width, .height]; scroll.hasVerticalScroller = true
        details.isEditable = false; details.isRichText = false; details.isAutomaticLinkDetectionEnabled = false
        details.isVerticallyResizable = true; details.autoresizingMask = [.width]; details.textContainer?.widthTracksTextView = true
        details.frame = scroll.contentView.bounds; details.minSize = NSSize(width: 0, height: scroll.contentSize.height)
        details.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        scroll.documentView = details
        for (index, pair) in [(reload, #selector(readClicked)), (refresh, #selector(refreshClicked)), (reconnect, #selector(reconnectClicked))].enumerated() {
            pair.0.frame = NSRect(x: 16 + index * 180, y: 14, width: 170, height: 32)
            pair.0.target = self; pair.0.action = pair.1; content.addSubview(pair.0)
        }
        for view in [choices, message, scroll] as [NSView] { content.addSubview(view) }
        update()
    }
    func show() {
        window.makeKeyAndOrderFront(nil); NSApplication.shared.activate(ignoringOtherApps: true)
        if !loaded { loaded = true; readClicked() }
    }
    func windowWillClose(_ notification: Notification) { closing = true; closed() }
    private var selected: NativeMcpTarget? { targets.indices.contains(choices.indexOfSelectedItem) ? targets[choices.indexOfSelectedItem] : nil }
    @objc private func changed() { update() }
    private func update() {
        guard !closing else { return }
        choices.isEnabled = !busy; reload.isEnabled = !busy
        refresh.isEnabled = !busy && selected != nil; reconnect.isEnabled = refresh.isEnabled
    }
    private func clear() { targets = []; choices.removeAllItems() }
    private func run(_ operation: @escaping @MainActor () async throws -> Void) {
        guard !busy && !closing else { return }
        busy = true; update()
        Task { @MainActor in
            defer { busy = false; update() }
            do { try await operation() }
            catch { if !closing { clear(); details.string = ""; message.stringValue = "Request failed or its outcome is unknown. Read status before deciding whether to retry. No request was retried." } }
        }
    }
    @objc private func readClicked() {
        run {
            guard let body = try await NativeRuntime.shared.mcpRequest("mcp-status") as? [String:Any] else { throw NativeError.invalid }
            guard !self.closing else { return }
            self.clear(); self.targets = nativeMcpTargets(body)
            // Numbered titles keep visually identical Unicode names as separate choices.
            self.choices.addItems(withTitles: self.targets.enumerated().map { "\($0.offset + 1). \(nativeMcpSafe($0.element.server)) / \(nativeMcpSafe($0.element.state))" })
            self.details.string = nativeMcpStatusDescription(body)
            self.message.stringValue = "Status does not grant desktop access. Select an existing attachment; refreshing or unaddressable targets are excluded."
        }
    }
    @objc private func refreshClicked() { change(restart: false) }
    @objc private func reconnectClicked() { change(restart: true) }
    private func change(restart: Bool) {
        guard !busy && !closing, let target = selected else { return }
        let alert = NSAlert(); alert.messageText = restart ? "Reconnect MCP server?" : "Refresh MCP tools?"
        let explanation = restart ? "Closes the old connection and may restart its server using this session's saved configuration." : "Reads tools from the current connection. Does not restart a disconnected server."
        alert.informativeText = "\(nativeMcpSafe(target.server))\nSession: \(target.session)\n\n\(explanation)\nNo tool call is replayed."
        alert.addButton(withTitle: "Continue"); alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        run {
            try await NativeRuntime.shared.mcpConnection(target, reconnect: restart)
            guard !self.closing else { return }
            self.clear(); self.message.stringValue = "Connection action completed. Read status to see updated catalogs and matching. Desktop access remains paused."
        }
    }
}

@MainActor final class NativeFeedbackController: NSObject, NSWindowDelegate, NSTextViewDelegate, NSTextFieldDelegate {
    private let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 700, height: 620), styleMask: [.titled, .closable], backing: .buffered, defer: false)
    private let consent = NSButton(checkboxWithTitle: "I choose to draft human feedback on this device", target: nil, action: nil)
    private let category = NSPopUpButton()
    private let editor = NSTextView(), preview = NSTextView()
    private let review = NSButton(title: "Preview locally", target: nil, action: nil)
    private let message = NSTextField(wrappingLabelWithString: "Nothing has been sent.")
    private var draft = NativeFeedbackDraft()
    private let titleField = NSTextField(string: "")
    private let send = NSButton(title: "Send report", target: nil, action: nil)
    private let withdraw = NSButton(title: "Withdraw saved consent", target: nil, action: nil)
    private static let sharedWorker = DispatchQueue(label: "sh.hyperme.visor.feedback")
    private let worker = NativeFeedbackController.sharedWorker
    private let formID = UUID().uuidString
    private let configured: Bool
    private var connected = false, busy = false, retry = false, ended = false
    private var generation = 0
    private let closed: () -> Void
    init(closed: @escaping () -> Void, configured: Bool = ProcessInfo.processInfo.environment["HYPERMESH_FEEDBACK_ENABLED"] == "true") {
        self.closed = closed; self.configured = configured
        super.init()
        window.title = "Human feedback"; window.isReleasedWhenClosed = false; window.delegate = self; window.center()
        guard let content = window.contentView else { return }
        let info = NSTextField(wrappingLabelWithString: "Draft up to 4096 UTF-8 bytes. Do not include secrets or private documents. Nothing is collected automatically. Sending requires configured intake access, saved consent and a separate confirmation. Closing discards the local draft.")
        info.frame = NSRect(x: 16, y: 536, width: 668, height: 68)
        consent.frame = NSRect(x: 16, y: 502, width: 668, height: 28); consent.target = self; consent.action = #selector(consentChanged)
        titleField.placeholderString = "Report title (4–160 characters)"; titleField.frame = NSRect(x: 210, y: 466, width: 474, height: 28)
        titleField.delegate = self
        category.frame = NSRect(x: 16, y: 466, width: 180, height: 28); category.addItems(withTitles: ["Problem", "Idea"])
        category.target = self; category.action = #selector(invalidatePreview)
        for (view, y) in [(editor, 266), (preview, 56)] {
            let scroll = NSScrollView(frame: NSRect(x: 16, y: CGFloat(y), width: 668, height: 190))
            scroll.hasVerticalScroller = true
            view.isRichText = false; view.importsGraphics = false; view.allowsUndo = false
            view.isAutomaticSpellingCorrectionEnabled = false; view.isContinuousSpellCheckingEnabled = false
            view.isGrammarCheckingEnabled = false; view.isAutomaticTextReplacementEnabled = false
            view.isAutomaticLinkDetectionEnabled = false; view.isAutomaticDataDetectionEnabled = false
            view.isVerticallyResizable = true; view.autoresizingMask = [.width]
            view.frame = scroll.contentView.bounds; view.textContainer?.widthTracksTextView = true
            view.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
            scroll.documentView = view; content.addSubview(scroll)
        }
        editor.delegate = self; preview.isEditable = false
        review.frame = NSRect(x: 16, y: 230, width: 180, height: 32); review.target = self; review.action = #selector(reviewClicked)
        let discard = NSButton(title: "Discard and close", target: self, action: #selector(close))
        discard.frame = NSRect(x: 210, y: 230, width: 180, height: 32)
        message.frame = NSRect(x: 16, y: 10, width: 668, height: 40)
        send.frame = NSRect(x: 404, y: 230, width: 120, height: 32); send.target = self; send.action = #selector(sendClicked)
        withdraw.frame = NSRect(x: 526, y: 230, width: 160, height: 32); withdraw.target = self; withdraw.action = #selector(withdrawClicked)
        for view in [info, consent, category, titleField, review, discard, send, withdraw, message] as [NSView] { content.addSubview(view) }
        consentChanged()
    }
    func show() { window.makeKeyAndOrderFront(nil); NSApplication.shared.activate(ignoringOtherApps: true) }
    @objc func close() { finish(); window.close() }
    func windowWillClose(_ notification: Notification) { finish(); closed() }
    private func finish() {
        guard !ended else { return }; ended = true; generation += 1
        request("feedback-close") { _ in }; clear()
    }
    private func clear() { draft.consent(false); editor.string = ""; titleField.stringValue = ""; editor.undoManager?.removeAllActions(); preview.string = ""; retry = false }
    private func updateControls() {
        let enabled = draft.optedIn && !busy && !ended
        editor.isEditable = enabled; titleField.isEnabled = enabled; category.isEnabled = enabled; review.isEnabled = enabled
        send.isEnabled = enabled && connected && !draft.preview.isEmpty
        send.title = retry ? "Retry same report" : "Send report"
        withdraw.isEnabled = enabled && connected
    }
    private func request(_ action: String, extra: [String:Any] = [:], completion: @escaping @MainActor ([String:Any]?) -> Void) {
        var fields = extra; fields["action"] = action; fields["session"] = formID
        guard let data = try? JSONSerialization.data(withJSONObject: fields) else { completion(nil); return }
        worker.async {
            var output: UnsafeMutablePointer<UInt8>?, size = 0
            let code = data.withUnsafeBytes { raw in hypermesh_native_control(raw.bindMemory(to: UInt8.self).baseAddress, data.count, &output, &size) }
            var reply: [String:Any]?
            if let output {
                defer { free(output) }
                if code == 0 && size > 0 && size < 16384 { reply = (try? JSONSerialization.jsonObject(with: Data(bytes: output, count: size))) as? [String:Any] }
            }
            let result = reply; Task { @MainActor in completion(result) }
        }
    }
    private func approve(_ text: String, button: String) -> Bool {
        let alert = NSAlert(); alert.messageText = text; alert.addButton(withTitle: button); alert.addButton(withTitle: "Cancel")
        return alert.runModal() == .alertFirstButtonReturn
    }
    private func beginSubmission() {
        guard configured && !ended else { updateControls(); return }
        busy = true; updateControls(); let stamp = generation
        request("feedback-open", extra: ["opt_in":true]) { [weak self] reply in
            guard let self, !self.ended, self.generation == stamp else { return }
            self.busy = false
            guard reply?["status"] as? Int == 200 else { self.message.stringValue = "Sending unavailable. Your draft remains local."; self.updateControls(); return }
            self.connected = true
            if (reply?["body"] as? [String:Any])?["enabled"] as? Bool == true { self.updateControls(); return }
            guard self.approve("Enable saved human-report consent for this account?", button: "Enable consent") else { self.updateControls(); return }
            self.busy = true; self.updateControls()
            self.request("feedback-enable", extra:["opt_in":true]) { [weak self] result in
                guard let self, !self.ended, self.generation == stamp else { return }
                self.busy = false; self.message.stringValue = result?["status"] as? Int == 200 ? "Consent saved. Preview before sending." : "Consent change unconfirmed. Nothing sent."
                self.updateControls()
            }
        }
    }
    @objc private func withdrawClicked() {
        guard !busy, connected, approve("Withdraw saved human-report consent and discard this draft?", button: "Withdraw") else { return }
        busy = true; clear(); updateControls(); let stamp = generation
        request("feedback-withdraw") { [weak self] reply in
            self?.finishWithdrawal(reply, generation: stamp)
        }
    }
    private func finishWithdrawal(_ reply: [String:Any]?, generation stamp: Int) {
        guard !ended, generation == stamp else { return }
        busy = false; consent.state = .off
        message.stringValue = reply?["status"] as? Int == 200 ? "Saved consent withdrawn." : "Withdrawal unconfirmed. No automatic retry was made."
        request("feedback-close") { _ in }; connected = false; updateControls()
    }
    @objc private func sendClicked() {
        guard !busy, connected, draft.optedIn, !draft.preview.isEmpty else { return }
        if retry { guard approve("Retry the exact previously confirmed report?", button:"Retry same report") else { return }; submit(); return }
        busy = true; updateControls(); let stamp = generation
        request("feedback-prepare", extra:["opt_in":true,"category":category.titleOfSelectedItem ?? "", "title":titleField.stringValue,"body":editor.string]) { [weak self] reply in
            guard let self, !self.ended, self.generation == stamp else { return }
            self.busy = false
            guard reply?["status"] as? Int == 200 else { self.message.stringValue = "Report refused. Check consent and title/body limits."; self.updateControls(); return }
            guard self.approve("Send the report shown in this preview to intake?", button:"Send this report") else { self.request("feedback-discard") { _ in }; self.updateControls(); return }
            self.submit()
        }
    }
    private func submit() {
        guard !ended, draft.optedIn, connected, !draft.preview.isEmpty else { return }
        busy = true; updateControls(); let stamp = generation
        request("feedback-submit", extra:["opt_in":true]) { [weak self] reply in
            guard let self, !self.ended, self.generation == stamp else { return }
            self.busy = false
            if reply?["status"] as? Int == 200 { self.editor.string = ""; self.titleField.stringValue = ""; self.draft.invalidate(); self.preview.string = ""; self.retry = false; self.message.stringValue = "Report submitted." }
            else { self.retry = (reply?["body"] as? [String:Any])?["unknown"] as? Bool == true; self.message.stringValue = self.retry ? "Outcome unknown. You may explicitly retry the same report." : "Report refused. Nothing was automatically retried." }
            self.updateControls()
        }
    }
    @objc private func consentChanged() {
        let enabled = consent.state == .on
        draft.consent(enabled)
        generation += 1
        if !enabled { request("feedback-close") { _ in }; connected = false; busy = false; clear(); category.selectItem(at: 0) }
        invalidatePreview()
        if enabled { beginSubmission() }; updateControls()
    }
    @objc private func invalidatePreview() { draft.invalidate(); preview.string = ""; retry = false; if connected { request("feedback-discard") { _ in } }; message.stringValue = "Nothing has been sent."; updateControls() }
    func controlTextDidChange(_ notification: Notification) { invalidatePreview() }
    func textDidChange(_ notification: Notification) { invalidatePreview() }
    func textView(_ textView: NSTextView, shouldChangeTextIn affectedCharRange: NSRange, replacementString: String?) -> Bool {
        guard draft.optedIn, let replacementString,
              let range = Range(affectedCharRange, in: textView.string) else { return false }
        return NativeFeedbackDraft.validText(textView.string.replacingCharacters(in: range, with: replacementString), allowBlank: true)
    }
    @objc private func reviewClicked() {
        let valid = draft.review(category: category.titleOfSelectedItem ?? "", text: editor.string)
        preview.string = draft.preview.isEmpty ? "" : titleField.stringValue + "\n\n" + draft.preview
        updateControls()
        message.stringValue = valid ? "Edit above to replace this preview. Nothing has been sent." : "Enter nonblank text within 4096 UTF-8 bytes, without unsupported control characters."
    }
    static func checkContracts() throws {
        let form = NativeFeedbackController(closed: {}, configured: false)
        defer { form.close() }
        let reopened = NativeFeedbackController(closed: {}, configured: false)
        defer { reopened.close() }
        let entered = DispatchSemaphore(value: 0), unblock = DispatchSemaphore(value: 0)
        let oldClosed = DispatchSemaphore(value: 0), newOpened = DispatchSemaphore(value: 0)
        defer { unblock.signal() }
        // Reopening must not overtake an in-flight request and its queued close.
        form.worker.async { entered.signal(); _ = unblock.wait(timeout: .now() + 5) }
        try verifyNativeUnit(entered.wait(timeout: .now() + 5) == .success)
        form.worker.async { oldClosed.signal() }
        reopened.worker.async { newOpened.signal() }
        let overtook = newOpened.wait(timeout: .now() + 0.2) == .success
        unblock.signal()
        try verifyNativeUnit(!overtook)
        try verifyNativeUnit(oldClosed.wait(timeout: .now() + 5) == .success)
        try verifyNativeUnit(newOpened.wait(timeout: .now() + 5) == .success)
        try verifyNativeUnit(!form.editor.isEditable && !form.review.isEnabled)
        form.consent.state = .on; form.consentChanged()
        form.editor.string = "first"; form.reviewClicked()
        try verifyNativeUnit(form.preview.string.contains("first"))
        form.editor.string = "replacement"; form.textDidChange(Notification(name: NSText.didChangeNotification))
        try verifyNativeUnit(form.preview.string.isEmpty)
        form.reviewClicked(); form.category.selectItem(at: 1); form.invalidatePreview()
        try verifyNativeUnit(form.preview.string.isEmpty)
        try verifyNativeUnit(!form.textView(form.editor, shouldChangeTextIn: NSRange(location: 0, length: 0), replacementString: String(repeating: "é", count: 2049)))
        form.consent.state = .off; form.consentChanged()
        try verifyNativeUnit(form.editor.string.isEmpty && form.preview.string.isEmpty && !form.editor.isEditable)
        form.consent.state = .on; form.consentChanged(); form.editor.string = "discard"; form.reviewClicked(); form.clear()
        try verifyNativeUnit(!form.draft.optedIn && form.editor.string.isEmpty && form.preview.string.isEmpty)
        form.generation += 1; form.connected = true; form.consent.state = .on
        form.finishWithdrawal(["status":200], generation: form.generation - 1)
        try verifyNativeUnit(form.connected && form.consent.state == .on)
    }
}
