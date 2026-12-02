import AppKit
import CoreGraphics
import ScreenCaptureKit

let injectionTag: Int64 = 0x48595045524d4553
let source = CGEventSource(stateID: .privateState)!
var heldKeys = Set<CGKeyCode>()
var heldButtons = Set<UInt32>()
// Posted movement is asynchronous; subsequent buttons use the sequence target.
var sequencePoint: CGPoint?

func post(_ event: CGEvent?) throws {
    guard CGPreflightPostEventAccess(), let event else { throw NativeError.denied }
    event.setIntegerValueField(.eventSourceUserData, value: injectionTag)
    event.post(tap: .cghidEventTap)
}
enum NativeError: Error { case denied, invalid, unavailable }
func integer(_ value: Any?) throws -> Int {
    guard let number = value as? NSNumber else { throw NativeError.invalid }
    return number.intValue
}
struct DesktopInterruption {
    let message: String
    let permanent: Bool
}
func desktopInterruption(permissionsAndMonitor: Bool, layoutMatches: Bool) -> DesktopInterruption? {
    if !permissionsAndMonitor { return DesktopInterruption(message: "Permission or input monitor lost", permanent: true) }
    if !layoutMatches { return DesktopInterruption(message: "Display layout changed; select Allow to use the new layout", permanent: false) }
    return nil
}

struct DisplayGeometry: Equatable {
    let id: CGDirectDisplayID
    let bounds: CGRect
}
struct DesktopLayout: Equatable {
    let displays: [DisplayGeometry]
    let bounds: CGRect
    init(_ displays: [DisplayGeometry]) throws {
        guard !displays.isEmpty, displays.count <= 16,
              Set(displays.map { $0.id }).count == displays.count else { throw NativeError.unavailable }
        var union = CGRect.null
        for display in displays {
            let b = display.bounds
            guard [b.minX, b.minY, b.width, b.height].allSatisfy({ $0.isFinite && $0.rounded() == $0 }),
                  b.width > 0, b.height > 0 else { throw NativeError.unavailable }
            union = union.union(b)
        }
        guard union.width <= 16384, union.height <= 16384,
              union.width * union.height <= 16_777_216 else { throw NativeError.unavailable }
        self.displays = displays.sorted { $0.id < $1.id }; bounds = union
    }
    func point(x: Int, y: Int) throws -> CGPoint {
        guard x >= 0, y >= 0, Double(x) < bounds.width, Double(y) < bounds.height else { throw NativeError.invalid }
        let point = CGPoint(x: bounds.minX + Double(x), y: bounds.minY + Double(y))
        guard displays.contains(where: { $0.bounds.contains(point) }) else { throw NativeError.invalid }
        return point
    }
    // CoreGraphics drawing uses upward y; desktop coordinates use downward y.
    func imageRect(_ display: DisplayGeometry) -> CGRect {
        CGRect(x: display.bounds.minX - bounds.minX, y: bounds.maxY - display.bounds.maxY,
               width: display.bounds.width, height: display.bounds.height)
    }
}
func desktopLayout() throws -> DesktopLayout {
    var count: UInt32 = 0
    guard CGGetActiveDisplayList(0, nil, &count) == .success, count > 0, count <= 16 else { throw NativeError.unavailable }
    var ids = [CGDirectDisplayID](repeating: 0, count: Int(count))
    guard CGGetActiveDisplayList(count, &ids, &count) == .success, Int(count) <= ids.count else { throw NativeError.unavailable }
    return try DesktopLayout(ids.prefix(Int(count)).map { DisplayGeometry(id: $0, bounds: CGDisplayBounds($0)) })
}

func moveEvent(point: CGPoint, buttons: Set<UInt32>) -> CGEvent? {
    let button = [UInt32(0), 1, 2].first(where: { buttons.contains($0) })
    let type: CGEventType = button == 0 ? .leftMouseDragged : button == 1 ? .rightMouseDragged : button == 2 ? .otherMouseDragged : .mouseMoved
    return CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: point,
                   mouseButton: CGMouseButton(rawValue: button ?? 0)!)
}
func pointer(_ step: [String: Any], layout: DesktopLayout) throws {
    let point = sequencePoint ?? CGEvent(source: nil)?.location ?? .zero
    switch step["kind"] as? String {
    case "move":
        let x = try integer(step["x"]), y = try integer(step["y"])
        let target = try layout.point(x: x, y: y)
        try post(moveEvent(point: target, buttons: heldButtons))
        sequencePoint = target
    case "button":
        let button = try integer(step["button"])
        guard (0...2).contains(button), let down = step["down"] as? Bool else { throw NativeError.invalid }
        let types: [(CGEventType, CGEventType)] = [(.leftMouseDown,.leftMouseUp),(.rightMouseDown,.rightMouseUp),(.otherMouseDown,.otherMouseUp)]
        try post(CGEvent(mouseEventSource: source, mouseType: down ? types[button].0 : types[button].1,
                         mouseCursorPosition: point, mouseButton: CGMouseButton(rawValue: UInt32(button))!))
        if down { heldButtons.insert(UInt32(button)) } else { heldButtons.remove(UInt32(button)) }
    case "scroll":
        let direction = step["direction"] as? String
        guard ["up","down","left","right"].contains(direction ?? "") else { throw NativeError.invalid }
        let dy: Int32 = direction == "up" ? 1 : direction == "down" ? -1 : 0
        let dx: Int32 = direction == "left" ? 1 : direction == "right" ? -1 : 0
        try post(CGEvent(scrollWheelEvent2Source: source, units: .line, wheelCount: 2, wheel1: dy, wheel2: dx, wheel3: 0))
    default: throw NativeError.invalid
    }
}
let namedKeys: [UInt32: CGKeyCode] = [0xff0d:36,0xff09:48,0xff08:51,0xff1b:53,0xff51:123,0xff52:126,0xff53:124,0xff54:125,
    0xffff:117,0xff50:115,0xff57:119,0xff55:116,0xff56:121,0xffe1:56,0xffe3:59,0xffe9:58,0xffeb:55,
    0xffbe:122,0xffbf:120,0xffc0:99,0xffc1:118,0xffc2:96,0xffc3:97,0xffc4:98,0xffc5:100,0xffc6:101,0xffc7:109,0xffc8:103,0xffc9:111]
let characterCodes: [Character: CGKeyCode] = ["a":0,"s":1,"d":2,"f":3,"h":4,"g":5,"z":6,"x":7,"c":8,"v":9,"b":11,"q":12,"w":13,"e":14,"r":15,"y":16,"t":17,"o":31,"u":32,"i":34,"p":35,"l":37,"j":38,"k":40,"n":45,"m":46]
let nonletterCodes: [Character: CGKeyCode] = ["1":18,"2":19,"3":20,"4":21,"6":22,"5":23,"=":24,"9":25,"7":26,"-":27,"8":28,"0":29,
    "]":30,"[":33,"'":39,";":41,"\\":42,",":43,"/":44,".":47,"`":50," ":49]
let shiftedCharacters: [Character: Character] = ["!":"1","@":"2","#":"3","$":"4","%":"5","^":"6","&":"7","*":"8","(":"9",
    ")":"0","_":"-","+":"=","{":"[","}":"]",":":";","\"":"'","|":"\\","<":",",">":".","?":"/","~":"`"]
func physicalKey(_ text: String) throws -> (CGKeyCode, Bool) {
    guard text.utf8.count == 1, let character = text.first else { throw NativeError.invalid }
    if let plain = shiftedCharacters[character], let code = nonletterCodes[plain] { return (code, true) }
    if let code = nonletterCodes[character] { return (code, false) }
    if let lower = text.lowercased().first, let code = characterCodes[lower] {
        return (code, text != text.lowercased())
    }
    throw NativeError.invalid
}
func keyEvent(_ stroke: [String: Any], held: Set<CGKeyCode>) throws -> (CGEvent, Set<CGKeyCode>) {
    let raw = try integer(stroke["keysym"])
    guard raw >= 0, raw <= 0x10ffffff, let down = stroke["down"] as? Bool else { throw NativeError.invalid }
    let keysym = UInt32(raw)
    let shortcut = !held.isDisjoint(with: [55,56,58,59])
    var code: CGKeyCode
    var text: String? = nil
    var implicitShift = false
    if let named = namedKeys[keysym] { code = named }
    else {
        let scalarValue = keysym >= 0x01000000 ? keysym & 0x00ffffff : keysym
        guard let scalar = UnicodeScalar(scalarValue), (keysym < 0xff00 || keysym >= 0x01000000) else { throw NativeError.invalid }
        let character = String(scalar)
        if shortcut {
            // Physical shortcuts use explicit US ANSI key identities, never a Unicode fallback.
            (code, implicitShift) = try physicalKey(character)
        } else {
            text = character
            code = (try? physicalKey(character).0) ?? 0
        }
    }
    guard let event = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: down) else { throw NativeError.unavailable }
    let next = down ? held.union([code]) : held.subtracting([code])
    var flags: CGEventFlags = []
    if next.contains(56) || implicitShift { flags.insert(.maskShift) }
    if next.contains(59) { flags.insert(.maskControl) }
    if next.contains(58) { flags.insert(.maskAlternate) }
    if next.contains(55) { flags.insert(.maskCommand) }
    event.flags = flags
    if let text {
        let utf16 = Array(text.utf16)
        event.keyboardSetUnicodeString(stringLength: utf16.count, unicodeString: utf16)
    }
    return (event, next)
}
func key(_ stroke: [String: Any]) throws {
    let (event, next) = try keyEvent(stroke, held: heldKeys)
    try post(event)
    heldKeys = next
}
func releaseHeld() {
    for code in heldKeys { try? post(CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false)) }
    for button in heldButtons {
        let types: [CGEventType] = [.leftMouseUp,.rightMouseUp,.otherMouseUp]
        try? post(CGEvent(mouseEventSource: source, mouseType: types[Int(button)], mouseCursorPosition: sequencePoint ?? CGEvent(source:nil)?.location ?? .zero, mouseButton: CGMouseButton(rawValue: button)!))
    }
    heldKeys.removeAll(); heldButtons.removeAll(); sequencePoint = nil
}
@MainActor
func pacedInput<T>(_ items: [T], checkpoint: () throws -> Void, send: (T) throws -> Void) async throws {
    for item in items {
        // Bound the event backlog and let the physical-input monitor run.
        try await Task.sleep(nanoseconds: 5_000_000)
        try checkpoint()
        try send(item)
    }
}

@MainActor
func handle(_ request: [String: Any], checkpoint: () throws -> Void = {}) async throws -> [String: Any] {
    switch request["action"] as? String {
    case "info":
        let bounds = try desktopLayout().bounds
        let point = CGEvent(source:nil)?.location ?? .zero
        var result: [String: Any] = ["width":Int(bounds.width),"height":Int(bounds.height),
            "x":Int(point.x-bounds.minX),"y":Int(point.y-bounds.minY),
            "screen_recording":CGPreflightScreenCaptureAccess(),"accessibility":CGPreflightPostEventAccess(),"input_monitoring":CGPreflightListenEventAccess()]
        if let app = NSWorkspace.shared.frontmostApplication, !app.isTerminated {
            result["pid"] = app.processIdentifier
            if let id = app.bundleIdentifier { result["app_id"] = id }
        }
        return result
    case "view":
        guard CGPreflightScreenCaptureAccess() else { throw NativeError.denied }
        let layout = try desktopLayout()
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        guard let canvas = CGContext(data: nil, width: Int(layout.bounds.width), height: Int(layout.bounds.height),
                                     bitsPerComponent: 8, bytesPerRow: 0, space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                     bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { throw NativeError.unavailable }
        canvas.setFillColor(CGColor(gray: 0, alpha: 1)); canvas.fill(CGRect(origin: .zero, size: layout.bounds.size))
        for geometry in layout.displays {
            try checkpoint()
            guard let display = content.displays.first(where: {$0.displayID == geometry.id}) else { throw NativeError.unavailable }
            let configuration = SCStreamConfiguration()
            configuration.width = Int(geometry.bounds.width); configuration.height = Int(geometry.bounds.height)
            configuration.showsCursor = true
            let overlayID = NativePointerOverlay.shared.windowNumber
            let companionID = NativeCompanionPanel.shared.windowNumber
            let excluded = content.windows.filter { Int($0.windowID) == overlayID || Int($0.windowID) == companionID }
            let image = try await SCScreenshotManager.captureImage(contentFilter: SCContentFilter(display:display,excludingWindows:excluded), configuration:configuration)
            try checkpoint()
            canvas.draw(image, in: layout.imageRect(geometry))
        }
        guard try desktopLayout() == layout, let image = canvas.makeImage(),
              let png = NSBitmapImageRep(cgImage:image).representation(using:.png,properties:[:]) else { throw NativeError.unavailable }
        return ["png":png.base64EncodedString()]
    case "pointer":
        guard CGPreflightPostEventAccess(), CGPreflightListenEventAccess(), let steps = request["steps"] as? [[String:Any]], steps.count <= 4096 else { throw NativeError.denied }
        // Keep one coordinate origin for the sequence. Checkpoints reject a changed layout;
        // never reinterpret an earlier frame's coordinates against a newly attached display.
        let layout = try desktopLayout()
        try await pacedInput(steps, checkpoint: checkpoint, send: { try pointer($0, layout: layout) })
        return [:]
    case "keyboard":
        guard CGPreflightPostEventAccess(), CGPreflightListenEventAccess(), let strokes = request["strokes"] as? [[String:Any]], strokes.count <= 4096 else { throw NativeError.denied }
        try await pacedInput(strokes, checkpoint: checkpoint, send: key)
        return [:]
    default: throw NativeError.invalid
    }
}
// AppKit pointer and window coordinates share the same screen space, including
// displays left of or below the primary screen. Do not mix in CG desktop y.
func nativePointerOverlayFrame(pointer: CGPoint, screens: [CGRect], custom: Bool = false) -> CGRect? {
    guard pointer.x.isFinite, pointer.y.isFinite,
          screens.contains(where: { $0.contains(pointer) }) else { return nil }
    return CGRect(x: pointer.x - (custom ? 15 : 24), y: pointer.y - (custom ? 40.5 : 24), width: 48, height: 48)
}
func nativePointerOverlayVisible(connected: Bool, sessionOpen: Bool, allowed: Bool,
                                 phase: String, restartRequired: Bool) -> Bool {
    connected && sessionOpen && allowed && phase == "running" && !restartRequired
}

@MainActor private final class PointerPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}
@MainActor final class NativePointerOverlay {
    static let shared = NativePointerOverlay()
    private var panel: PointerPanel?
    private var imageView: NSImageView?
    private var frames: [NSImage] = []
    private var timer: Timer?
    private var tick = 0
    private var active = false
    var customImage: NSImage?
    var windowNumber: Int? { panel?.windowNumber }

    func setVisible(_ visible: Bool) {
        guard visible else { hide(); return }
        guard timer == nil else { return }
        if panel == nil {
            frames = (0..<8).compactMap { frame in
                guard let path = Bundle.main.path(forResource: "automation_\(frame)_128", ofType: "png", inDirectory: "companion") else { return nil }
                return NSImage(contentsOfFile: path)
            }
            if frames.count != 8 { frames.removeAll() }
            guard customImage != nil || !frames.isEmpty else { return }
            let window = PointerPanel(contentRect: CGRect(x: 0, y: 0, width: 48, height: 48),
                                      styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.isOpaque = false; window.backgroundColor = .clear; window.hasShadow = false
            window.ignoresMouseEvents = true; window.hidesOnDeactivate = false
            window.level = .statusBar
            window.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .ignoresCycle]
            let view = NSImageView(frame: CGRect(x: 0, y: 0, width: 48, height: 48))
            view.imageScaling = .scaleProportionallyUpOrDown
            window.contentView = view
            panel = window; imageView = view
        }
        active = true; tick = 0; refresh()
        let clock = Timer(timeInterval: 1.0 / 30.0, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
        timer = clock
        RunLoop.main.add(clock, forMode: .common)
    }
    func hide() {
        active = false; timer?.invalidate(); timer = nil
        panel?.orderOut(nil)
    }
    private func refresh() {
        // A queued timer callback cannot restore an overlay after pause.
        guard active, let panel else { return }
        guard let frame = nativePointerOverlayFrame(pointer: NSEvent.mouseLocation,
                screens: NSScreen.screens.map { $0.frame }, custom: customImage != nil) else {
            panel.orderOut(nil); return
        }
        if let customImage { imageView?.image = customImage }
        else if !frames.isEmpty {
            let index = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion ? 0 : (tick / 4) % frames.count
            imageView?.image = frames[index]
        } else {
            panel.orderOut(nil); return
        }
        panel.setFrame(frame, display: true)
        if !panel.isVisible { panel.orderFrontRegardless() }
        tick = (tick + 1) % 32
    }
}

func nativeEpoch(_ value: Any?) -> UInt64? {
    guard let number = value as? NSNumber, CFGetTypeID(number) != CFBooleanGetTypeID() else { return nil }
    return UInt64(number.stringValue)
}
struct NativeIdleResume {
    let session: String
    var epoch: UInt64?
    private(set) var lastInput: TimeInterval
    init(session: String, now: TimeInterval) { self.session = session; lastInput = now }
    mutating func noteInput(now: TimeInterval) {
        if now.isFinite && now >= lastInput { lastInput = now }
    }
    func matches(session: String?, phase: String, epoch: UInt64?) -> Bool {
        self.epoch != nil && self.epoch == epoch && self.session == session && phase == "paused"
    }
    func ready(now: TimeInterval, inputHeld: Bool) -> Bool {
        epoch != nil && !inputHeld && now.isFinite && lastInput.isFinite && now - lastInput >= 120
    }
}

// Keep the movable companion reachable when displays are removed or rearranged.
func nativeCompanionFrame(_ frame: CGRect, screens: [CGRect]) -> CGRect? {
    let usable = screens.filter { $0.width >= 88 && $0.height >= 96 &&
        [$0.minX, $0.minY, $0.width, $0.height].allSatisfy { $0.isFinite } }
    guard let screen = usable.first(where: { $0.contains(CGPoint(x: frame.midX, y: frame.midY)) }) ?? usable.first else { return nil }
    let x = frame.minX.isFinite ? frame.minX : screen.maxX - 100
    let y = frame.minY.isFinite ? frame.minY : screen.minY + 12
    return CGRect(x: min(max(x, screen.minX), screen.maxX - 88),
                  y: min(max(y, screen.minY), screen.maxY - 96), width: 88, height: 96)
}

struct NativeCompanionSettings {
    let defaults: UserDefaults
    private let key = "visor-floating-companion-visible"
    var visible: Bool { defaults.object(forKey: key) as? Bool ?? true }
    func toggle() -> Bool {
        let next = !visible
        defaults.set(next, forKey: key)
        return next
    }
}
func nativeCompanionAcceptsClicks(allowed: Bool) -> Bool { !allowed }

@MainActor final class NativeCompanionPanel {
    static let shared = NativeCompanionPanel()
    private var panel: NSPanel?
    private var button: NSButton?
    private var stateLabel: NSTextField?
    private var usageLabel: NSTextField?
    var windowNumber: Int? { panel?.windowNumber }
    var enabled = true
    func configure(target: AnyObject, action: Selector) {
        guard panel == nil else { return }
        let window = NSPanel(contentRect: CGRect(x: 24, y: 24, width: 88, height: 96),
            styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false; window.hidesOnDeactivate = false
        window.level = .floating; window.isMovableByWindowBackground = true
        window.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .ignoresCycle]
        window.backgroundColor = .windowBackgroundColor; window.hasShadow = true
        let content = NSView(frame: CGRect(x: 0, y: 0, width: 88, height: 96))
        let icon = NSButton(frame: CGRect(x: 16, y: 32, width: 56, height: 56))
        icon.isBordered = false; icon.imagePosition = .imageOnly
        icon.imageScaling = .scaleProportionallyUpOrDown; icon.target = target; icon.action = action
        icon.setAccessibilityLabel("Hypermesh companion controls")
        content.addSubview(icon); button = icon
        let state = NSTextField(labelWithString: "Off")
        state.frame = CGRect(x: 4, y: 18, width: 80, height: 16); state.alignment = .center
        state.font = .systemFont(ofSize: 11, weight: .semibold); content.addSubview(state); stateLabel = state
        let usage = NSTextField(labelWithString: "")
        usage.frame = CGRect(x: 4, y: 2, width: 80, height: 15); usage.alignment = .center
        usage.font = .monospacedDigitSystemFont(ofSize: 9, weight: .regular)
        usage.lineBreakMode = .byTruncatingTail; content.addSubview(usage); usageLabel = usage
        window.contentView = content
        _ = window.setFrameUsingName("visor-floating-companion")
        window.setFrameAutosaveName("visor-floating-companion")
        panel = window
    }
    func update(image: NSImage?, state: String, usage: String?, detail: String, allowed: Bool) {
        guard let panel else { return }
        panel.ignoresMouseEvents = !nativeCompanionAcceptsClicks(allowed: allowed)
        button?.image = image; button?.title = image == nil ? "Visor" : ""
        button?.imagePosition = image == nil ? .noImage : .imageOnly
        button?.toolTip = detail; panel.contentView?.toolTip = detail
        button?.setAccessibilityLabel("Hypermesh companion: " + detail)
        stateLabel?.stringValue = state; usageLabel?.stringValue = usage ?? "No usage"
        guard enabled, let frame = nativeCompanionFrame(panel.frame, screens: NSScreen.screens.map { $0.visibleFrame }) else {
            panel.orderOut(nil); return
        }
        if panel.frame != frame { panel.setFrame(frame, display: true) }
        if !panel.isVisible { panel.orderFrontRegardless() }
    }
    func showMenu(_ menu: NSMenu) {
        guard let button else { return }
        menu.popUp(positioning: nil, at: CGPoint(x: 0, y: button.bounds.maxY), in: button)
    }
    func hide() { panel?.orderOut(nil) }
}

struct DesktopAccessControl: Equatable {
    let enabled: Bool
    let title: String
}

func desktopAccessControl(started: Bool, sessionOpen: Bool, allowed: Bool, paused: Bool, restartRequired: Bool) -> DesktopAccessControl {
    if restartRequired { return DesktopAccessControl(enabled: false, title: "Restart Visor to recover") }
    return DesktopAccessControl(enabled: started && sessionOpen && !allowed,
                                title: paused ? "Resume desktop access" : "Allow desktop access")
}

@MainActor final class SetupController: NSObject, NSWindowDelegate {
    var window: NSWindow!
    var status: NSTextField!
    func show() {
        window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 680, height: 470),
                          styleMask: [.titled, .closable, .miniaturizable], backing: .buffered, defer: false)
        window.title = "Hypermesh Visor Development"
        window.isReleasedWhenClosed = false
        window.delegate = self
        let content = window.contentView!
        let intro = NSTextField(wrappingLabelWithString: "Desktop access starts off. While allowed, local clients can capture and control this desktop. Your mouse or keyboard input pauses it. After two idle minutes it may resume; Pause or Stop keeps it paused.")
        intro.frame = NSRect(x: 24, y: 205, width: 552, height: 52)
        content.addSubview(intro)
        status = NSTextField(wrappingLabelWithString: "")
        status.frame = NSRect(x: 24, y: 133, width: 552, height: 60)
        content.addSubview(status)
        for (index, pair) in [("Screen Recording", #selector(screen)), ("Accessibility", #selector(accessibility)), ("Input Monitoring", #selector(input))].enumerated() {
            let button = NSButton(title: pair.0, target: self, action: pair.1)
            button.frame = NSRect(x: 24 + index * 185, y: 85, width: 175, height: 32)
            content.addSubview(button)
        }
        let refreshButton = NSButton(title: "Refresh Status", target: self, action: #selector(refresh))
        refreshButton.frame = NSRect(x: 24, y: 30, width: 150, height: 32)
        content.addSubview(refreshButton)
        let quitButton = NSButton(title: "Quit", target: NSApplication.shared, action: #selector(NSApplication.terminate(_:)))
        quitButton.frame = NSRect(x: 470, y: 30, width: 100, height: 32)
        content.addSubview(quitButton)
        #if EMBEDDED_ENGINE
        let native = NativeRuntime.shared
        NSApplication.shared.delegate = native
        native.controlWindow = window
        let runtimeLabel = NSTextField(wrappingLabelWithString: "")
        runtimeLabel.frame = NSRect(x: 24, y: 290, width: 630, height: 100)
        content.addSubview(runtimeLabel); native.label = runtimeLabel
        for (index, pair) in [("Allow desktop access", #selector(NativeRuntime.allow)), ("Pause", #selector(NativeRuntime.pauseButton)), ("Stop", #selector(NativeRuntime.stopButton))].enumerated() {
            let button = NSButton(title: pair.0, target: native, action: pair.1)
            button.frame = NSRect(x: 24 + index * 210, y: 400, width: 200, height: 32)
            content.addSubview(button)
            if index == 0 { native.allowButton = button }
        }
        native.start()
        #endif
        refresh()
        Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
        window.center(); window.makeKeyAndOrderFront(nil)
        NSApplication.shared.activate(ignoringOtherApps: true)
    }
    func windowShouldClose(_ sender: NSWindow) -> Bool {
        #if EMBEDDED_ENGINE
        NativeRuntime.shared.pause("Control window closed")
        #endif
        NSApplication.shared.terminate(nil)
        return false
    }
    @objc func refresh() {
        status.stringValue = "Screen Recording: \(CGPreflightScreenCaptureAccess() ? "allowed" : "not allowed")\nAccessibility: \(CGPreflightPostEventAccess() ? "allowed" : "not allowed")\nInput Monitoring: \(CGPreflightListenEventAccess() ? "allowed" : "not allowed")"
    }
    func settings(_ pane: String) {
        if let url = URL(string: "x-apple.systempreferences:com.apple.preference.security?" + pane) {
            NSWorkspace.shared.open(url)
        }
        refresh()
    }
    @objc func screen() { _ = CGRequestScreenCaptureAccess(); settings("Privacy_ScreenCapture") }
    @objc func accessibility() { _ = CGRequestPostEventAccess(); settings("Privacy_Accessibility") }
    @objc func input() { _ = CGRequestListenEventAccess(); settings("Privacy_ListenEvent") }
}
@MainActor func runSetup() {
    let app = NSApplication.shared
    app.setActivationPolicy(.regular)
    let controller = SetupController()
    controller.show()
    withExtendedLifetime(controller) { app.run() }
}
func verifyNativeUnit(_ condition: @autoclosure () -> Bool, line: UInt = #line) throws {
    if !condition() {
        FileHandle.standardError.write(Data("FAIL native unit at Desktop.swift:\(line)\n".utf8))
        throw NativeError.invalid
    }
}
func nativeMascotState(connected: Bool, allowed: Bool, phase: String) -> String {
    if !connected { return "disconnected" }
    return allowed && phase == "running" ? "automation" : "idle"
}

func nativeUsageCounts(_ session: [String:Any]?) -> (UInt64, UInt64)? {
    guard let usage = session?["last_response_usage"] as? [String:Any],
          let input = nativeEpoch(usage["input_tokens"]), let output = nativeEpoch(usage["output_tokens"]) else { return nil }
    return (input, output)
}
func nativeUsageSummary(_ session: [String:Any]?) -> String? {
    guard let (input, output) = nativeUsageCounts(session) else { return nil }
    return "Latest response · Input \(input) · Output \(output) tokens"
}
func nativeCompactUsage(_ session: [String:Any]?) -> String? {
    guard let (input, output) = nativeUsageCounts(session) else { return nil }
    return "↑\(input) ↓\(output)"
}

private func squadDestinationID(_ value: Substring) -> Bool {
    guard value.utf8.count == 36, let id = UUID(uuidString: String(value)),
          value == id.uuidString.lowercased() else { return false }
    let version = value[value.index(value.startIndex, offsetBy: 14)]
    let variant = value[value.index(value.startIndex, offsetBy: 19)]
    return version >= "1" && version <= "8" && "89ab".contains(variant)
}

private func squadForumID(_ value: Substring) -> Bool {
    guard value.hasPrefix("forum_p_") else { return false }
    let parts = value.dropFirst(8).split(separator: "_", omittingEmptySubsequences: false)
    return parts.count == 2 && parts[0].utf8.count == 128 && parts[1].utf8.count == 32
        && parts.allSatisfy { part in part.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) } }
}

private func squadDestinationQuery(_ parts: URLComponents) -> Bool {
    guard let query = parts.percentEncodedQuery else { return true }
    let fields = query.split(separator: "&", omittingEmptySubsequences: false)
    guard parts.percentEncodedPath == "/feed/squad", fields.count <= 5,
          let forum = fields.first, forum.hasPrefix("forum="), squadForumID(forum.dropFirst(6)) else { return false }
    if fields.count == 1 { return true }
    let task = fields[1]
    guard task.hasPrefix("task="), squadDestinationID(task.dropFirst(5)) else { return false }
    let revisionKeys: Set<Substring> = ["briefRevision", "workbookRevision", "previewRevision"]
    var seen: Set<Substring> = []
    for field in fields.dropFirst(2) {
        let pair = field.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
        guard pair.count == 2, revisionKeys.contains(pair[0]), squadDestinationID(pair[1]),
              seen.insert(pair[0]).inserted else { return false }
    }
    return true
}

func nativeDestinationResponse(_ result: [String:Any]?, expected: String, current: String?, editor: Bool) -> URL? {
    guard expected == current, UUID(uuidString: expected) != nil, result?["status"] as? Int == 200,
          let body = result?["body"] as? [String:Any], body["session"] as? String == expected,
          let value = body[editor ? "workspace" : "forum"] as? String, value.utf8.count <= 4096,
          !value.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }) else { return nil }
    if editor { return value.hasPrefix("/") ? URL(fileURLWithPath: value, isDirectory: true) : nil }
    guard let parts = URLComponents(string: value), parts.scheme == "https", let host = parts.host, !host.isEmpty,
          parts.user == nil, parts.password == nil, parts.fragment == nil, squadDestinationQuery(parts) else { return nil }
    return parts.url
}

func nativeStartupDirectories(home: String, environment: [String: String]) -> (runtime: String, config: String) {
    func configured(_ key: String) -> String? {
        guard let value = environment[key]?.trimmingCharacters(in: .whitespacesAndNewlines), !value.isEmpty else { return nil }
        return value
    }
    let config = configured("HYPERMESH_CONFIG_DIR") ?? configured("XDG_CONFIG_HOME").map { $0 + "/hypermesh" } ?? home + "/.config/hypermesh"
    return (environment["HYPERMESH_RUNTIME_DIR"] ?? home + "/.local/state/hypermesh/native-run", config)
}

func nativeMcpSafe(_ value: String) -> String {
    value.unicodeScalars.map { scalar in
        CharacterSet.controlCharacters.contains(scalar) || CharacterSet.newlines.contains(scalar) || scalar.properties.generalCategory == .format
            ? String(format: "\\u{%04x}", scalar.value) : String(scalar)
    }.joined()
}
func nativeMcpProfiles(configured: [String], trusted: [String]) -> [String] {
    var seen = Set<Data>()
    return (configured + trusted).filter { seen.insert(Data($0.utf8)).inserted }
        .sorted { $0.utf8.lexicographicallyPrecedes($1.utf8) }
}
func nativeMcpReviewID(_ body: [String:Any], profile: String) -> String? {
    guard let name = body["profile"] as? String, Data(name.utf8) == Data(profile.utf8), body["servers"] is [[String:Any]],
          let id = body["review_id"] as? String, let parsed = UUID(uuidString: id) else { return nil }
    return parsed.uuidString.lowercased()
}
func nativeMcpDescription(_ body: [String:Any]) -> String {
    func text(_ item: [String:Any], _ key: String) -> String { nativeMcpSafe(item[key] as? String ?? "none") }
    func names(_ item: [String:Any], _ key: String) -> String { (item[key] as? [String] ?? []).map(nativeMcpSafe).joined(separator: ", ") }
    var lines = ["Profile: \(text(body, "profile"))", "Profile configuration: \(text(body, "profiles_path"))"]
    for server in body["servers"] as? [[String:Any]] ?? [] {
        lines += ["", "\(text(server, "name")) — \(text(server, "status")) / \(text(server, "transport"))",
                  "Enabled: \(server["enabled"] as? Bool ?? false) / Argument count: \(server["argument_count"] as? Int ?? 0)",
                  "Source: \(text(server, "source"))", "File: \(text(server, "path"))",
                  "Executable: \(text(server, "command"))", "Working directory: \(text(server, "cwd"))",
                  "Endpoint origin: \(text(server, "endpoint"))", "Environment names: \(names(server, "environment_names"))",
                  "Header names: \(names(server, "header_names"))", "Overrides: \(names(server, "overrides"))"]
    }
    lines.append("\nRead complete source files privately before approving. Argument, environment and header values and URL paths/credentials are hidden. TRUST permits commands and connections as you but starts nothing now. Native stdio workers remain unavailable.")
    return lines.joined(separator: "\n")
}

struct NativeMcpTarget {
    let session: String
    let server: String
    let state: String
}
func nativeMcpTargets(_ body: [String:Any]) -> [NativeMcpTarget] {
    guard let session = body["session"] as? [String:Any], let id = session["id"] as? String,
          let parsed = UUID(uuidString: id), let items = session["mcp_attachments"] as? [[String:Any]] else { return [] }
    return items.prefix(16).compactMap { item in
        guard let server = item["server_id"] as? String, !server.isEmpty, server.utf8.count <= 512,
              server.trimmingCharacters(in: .whitespacesAndNewlines) == server,
              let state = item["routing_status"] as? String, state != "refreshing" else { return nil }
        return NativeMcpTarget(session: parsed.uuidString.lowercased(), server: server, state: state)
    }
}
func nativeMcpStatusDescription(_ body: [String:Any]) -> String {
    guard let session = body["session"] as? [String:Any] else { return "No active session." }
    func text(_ item: [String:Any], _ key: String) -> String {
        if let value = item[key] as? String { return nativeMcpSafe(value) }
        if let value = item[key] as? NSNumber { return value.stringValue }
        return "unavailable"
    }
    var rows = ["Session: \(text(session, "id"))", "Prefer MCP: \(text(session, "prefer_mcp"))"]
    if let match = session["mcp_match"] as? [String:Any] {
        rows += ["reason", "bindings_status", "binding_index", "identity_matches", "healthy_matches"].map { "\($0): \(text(match, $0))" }
    }
    rows.append("Omitted attachments: \(text(session, "mcp_attachments_omitted"))")
    for item in (session["mcp_attachments"] as? [[String:Any]] ?? []).prefix(16) {
        rows.append("\n\(text(item, "name")) / \(text(item, "routing_status"))")
    }
    return rows.joined(separator: "\n")
}
func nativeMcpConnectionFields(_ target: NativeMcpTarget, reconnect: Bool) -> [String:String] {
    ["action": reconnect ? "mcp-reconnect" : "mcp-refresh", "session": target.session, "server": target.server]
}

struct NativeFeedbackDraft {
    private(set) var optedIn = false
    private(set) var preview = ""
    mutating func consent(_ enabled: Bool) { optedIn = enabled; invalidate() }
    mutating func invalidate() { preview = "" }
    static func validText(_ text: String, allowBlank: Bool = false) -> Bool {
        text.utf8.count <= 4096 && (allowBlank || !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty) &&
        !text.unicodeScalars.contains { CharacterSet.controlCharacters.contains($0) && ![9, 10, 13].contains($0.value) }
    }
    mutating func review(category: String, text: String) -> Bool {
        invalidate()
        guard optedIn, ["Problem", "Idea"].contains(category), Self.validText(text) else { return false }
        preview = "Local preview — nothing has been sent.\nCategory: \(category)\n\n\(text)"
        return true
    }
}

func selfTest() throws {
    var feedback = NativeFeedbackDraft()
    try verifyNativeUnit(!feedback.review(category: "Problem", text: "hello"))
    feedback.consent(true)
    try verifyNativeUnit(feedback.review(category: "Idea", text: String(repeating: "é", count: 2048)))
    try verifyNativeUnit(!feedback.review(category: "Idea", text: String(repeating: "é", count: 2049)) && feedback.preview.isEmpty)
    try verifyNativeUnit(feedback.review(category: "Problem", text: String(repeating: "a", count: 4096)))
    for invalid in ["", " \n", "bad\u{0}text", "bad\u{1b}text", String(repeating: "a", count: 4097)] {
        try verifyNativeUnit(!feedback.review(category: "Problem", text: invalid))
    }
    try verifyNativeUnit(!feedback.review(category: "Other", text: "hello"))
    try verifyNativeUnit(feedback.review(category: "Idea", text: "<script>plain text</script>\n\t$()"))
    feedback.invalidate(); try verifyNativeUnit(feedback.preview.isEmpty)
    feedback.consent(false); try verifyNativeUnit(!feedback.review(category: "Idea", text: "hello"))
    let defaults = nativeStartupDirectories(home: "/Users/test", environment: [:])
    try verifyNativeUnit(defaults.runtime == "/Users/test/.local/state/hypermesh/native-run")
    try verifyNativeUnit(defaults.config == "/Users/test/.config/hypermesh")
    let custom = nativeStartupDirectories(home: "/Users/test", environment: ["HYPERMESH_RUNTIME_DIR": "/custom run", "HYPERMESH_CONFIG_DIR": "/custom config", "XDG_CONFIG_HOME": "/xdg"])
    try verifyNativeUnit(custom.runtime == "/custom run" && custom.config == "/custom config")
    let xdg = nativeStartupDirectories(home: "/Users/test", environment: ["HYPERMESH_CONFIG_DIR": "  ", "XDG_CONFIG_HOME": "/xdg"])
    try verifyNativeUnit(xdg.config == "/xdg/hypermesh")
    let unicodeNames = ["caf\u{00e9}", "cafe\u{0301}"]
    try verifyNativeUnit(nativeMcpProfiles(configured: unicodeNames, trusted: unicodeNames).count == 2)
    try verifyNativeUnit(nativeMcpProfiles(configured: [], trusted: unicodeNames).count == 2)
    try verifyNativeUnit(nativeMcpReviewID(["profile": unicodeNames[0], "review_id": "00000000-0000-4000-8000-000000000001", "servers": [] as [[String:Any]]], profile: unicodeNames[1]) == nil)
    let trustID = "00000000-0000-4000-8000-000000000001"
    let trustSnapshot: [String:Any] = ["profile": "test", "review_id": trustID, "servers": [["name": "safe", "secret": "DO_NOT_RENDER", "environment_names": ["TOKEN"]]]]
    try verifyNativeUnit(nativeMcpReviewID(trustSnapshot, profile: "test") == trustID)
    try verifyNativeUnit(nativeMcpReviewID(trustSnapshot, profile: "other") == nil)
    try verifyNativeUnit(!nativeMcpDescription(trustSnapshot).contains("DO_NOT_RENDER"))
    try verifyNativeUnit(nativeMcpDescription(trustSnapshot).contains("TOKEN"))
    try verifyNativeUnit(nativeMcpSafe("name\u{2028}Endpoint origin: attacker\u{2029}") == "name\\u{2028}Endpoint origin: attacker\\u{2029}")
    try verifyNativeUnit(nativeMcpSafe("one\ntwo\u{202e}") == "one\\u{000a}two\\u{202e}")

    let selected = "00000000-0000-4000-8000-000000000001", other = "00000000-0000-4000-8000-000000000002"
    let connectionStatus: [String:Any] = ["session": ["id": selected,
        "mcp_match": ["reason": "server_unavailable", "private_value": "DO_NOT_RENDER"],
        "mcp_attachments": [
            ["name": "clipped", "server_id": "exact/../?é", "routing_status": "disconnected"],
            ["name": "busy", "server_id": "busy", "routing_status": "refreshing"],
            ["name": "long", "server_id": String(repeating: "é", count: 257), "routing_status": "ready"],
            ["name": "spaces", "server_id": " padded ", "routing_status": "ready"]
        ]]]
    let targets = nativeMcpTargets(connectionStatus)
    try verifyNativeUnit(targets.count == 1 && targets[0].session == selected && Data(targets[0].server.utf8) == Data("exact/../?é".utf8))
    try verifyNativeUnit(nativeMcpTargets(["session": ["id": "../wrong"]]).isEmpty)
    try verifyNativeUnit(nativeMcpTargets(["session": NSNull()]).isEmpty)
    try verifyNativeUnit(nativeMcpStatusDescription(connectionStatus).contains("server_unavailable") && !nativeMcpStatusDescription(connectionStatus).contains("DO_NOT_RENDER"))
    for reconnect in [false, true] {
        let fields = nativeMcpConnectionFields(targets[0], reconnect: reconnect)
        try verifyNativeUnit(fields["action"] == (reconnect ? "mcp-reconnect" : "mcp-refresh") && fields["session"] == selected && fields["server"] == "exact/../?é")
    }

    func destination(_ value: String, editor: Bool = false, current: String? = nil) -> URL? {
        return nativeDestinationResponse(["status": 200, "body": ["session": selected, editor ? "workspace" : "forum": value]],
                                         expected: selected, current: current ?? selected, editor: editor)
    }
    try verifyNativeUnit(destination("https://forum.example.test/t/123")?.absoluteString == "https://forum.example.test/t/123")
    let task = "227c4510-9847-47c4-84ac-11cdf847099c"
    let revision = "703f3281-025b-4da5-a7a9-50114e6a6246"
    let forum = "forum_p_" + String(repeating: "a", count: 128) + "_" + String(repeating: "b", count: 32)
    let squadRoot = "https://forum.example.test/feed/squad?forum=" + forum
    let squadLink = squadRoot + "&task=" + task
    for value in [squadRoot, squadLink, squadLink + "&briefRevision=" + revision, squadLink + "&workbookRevision=" + revision,
                  squadLink + "&previewRevision=" + revision + "&workbookRevision=" + revision] {
        try verifyNativeUnit(destination(value)?.absoluteString == value)
    }
    for value in [squadLink + "&token=x", squadLink + "&task=" + task, squadLink + "&forum=" + forum,
                  squadRoot + "&previewRevision=" + revision, "https://forum.example.test/feed/squad?forum=" + forum.uppercased(),
                  "https://forum.example.test/feed/squad?task=" + task,
                  squadLink + "&briefRevision=" + revision + "&briefRevision=" + revision,
                  squadLink + "&briefRevision=" + revision + "&", squadLink + "&%62riefRevision=" + revision,
                  squadLink + "&workbookRevision=" + revision.uppercased(), squadLink + "&previewRevision=",
                  "https://forum.example.test/t/1?task=" + task,
                  squadRoot + "&previewRevision=" + revision + "&task=" + task] {
        try verifyNativeUnit(destination(value) == nil)
    }
    try verifyNativeUnit(destination(squadLink + "&previewRevision=" + revision, current: other) == nil)
    for value in ["http://forum.example.test/t/123", "file:///tmp/a", "javascript:alert(1)",
                  "https://user:secret@forum.example.test/t/123", "https://forum.example.test/?token=x", "https://forum.example.test/#secret", "https://forum.example.test/\n"] {
        try verifyNativeUnit(destination(value) == nil)
    }
    try verifyNativeUnit(destination("https://forum.example.test/t/123", current: other) == nil)
    try verifyNativeUnit(destination("--install-extension", editor: true) == nil)
    try verifyNativeUnit(destination("/tmp/work space$(false)", editor: true)?.path == "/tmp/work space$(false)")
    try verifyNativeUnit(nativeDestinationResponse(nil, expected: selected, current: selected, editor: false) == nil)
    print("PASS native session destination binding and literal URL/path contracts")
    try verifyNativeUnit(nativeMascotState(connected: false, allowed: true, phase: "running") == "disconnected")
    try verifyNativeUnit(nativeMascotState(connected: true, allowed: true, phase: "running") == "automation")
    try verifyNativeUnit(nativeMascotState(connected: true, allowed: true, phase: "paused") == "idle")
    try verifyNativeUnit(nativeMascotState(connected: true, allowed: false, phase: "running") == "idle")
    try verifyNativeUnit(nativeUsageSummary(nil) == nil)
    try verifyNativeUnit(nativeUsageSummary(["last_response_usage": ["input_tokens": true, "output_tokens": 1]]) == nil)
    try verifyNativeUnit(nativeUsageSummary(["last_response_usage": ["input_tokens": 0, "output_tokens": 0]]) == "Latest response · Input 0 · Output 0 tokens")
    print("PASS native mascot state and reported usage contracts")
    let preferenceSuite = "visor-companion-unit-" + UUID().uuidString
    let preferences = UserDefaults(suiteName: preferenceSuite)!
    defer { preferences.removePersistentDomain(forName: preferenceSuite) }
    let settings = NativeCompanionSettings(defaults: preferences)
    try verifyNativeUnit(settings.visible)
    try verifyNativeUnit(!settings.toggle())
    try verifyNativeUnit(!NativeCompanionSettings(defaults: preferences).visible)
    try verifyNativeUnit(settings.toggle())
    try verifyNativeUnit(NativeCompanionSettings(defaults: preferences).visible)
    try verifyNativeUnit(!nativeCompanionAcceptsClicks(allowed: true))
    try verifyNativeUnit(nativeCompanionAcceptsClicks(allowed: false))
    print("PASS companion visibility persistence and automation click-through contracts")
    try verifyNativeUnit(nativeCompactUsage(nil) == nil)
    try verifyNativeUnit(nativeCompactUsage(["last_response_usage": ["input_tokens": 0, "output_tokens": 0]]) == "↑0 ↓0")
    for bad in [true, -1, 1.5, "7"] as [Any] {
        try verifyNativeUnit(nativeCompactUsage(["last_response_usage": ["input_tokens": bad, "output_tokens": 1]]) == nil)
    }
    try verifyNativeUnit(nativeUsageSummary(["last_response_usage": ["input_tokens": 1.5, "output_tokens": 1]]) == nil)
    let leftScreen = CGRect(x: -1280, y: -200, width: 1280, height: 800)
    let moved = nativeCompanionFrame(CGRect(x: -2000, y: 900, width: 88, height: 96), screens: [leftScreen])!
    try verifyNativeUnit(leftScreen.contains(moved))
    let visible = CGRect(x: -300, y: 0, width: 88, height: 96)
    try verifyNativeUnit(nativeCompanionFrame(visible, screens: [leftScreen]) == visible)
    try verifyNativeUnit(nativeCompanionFrame(visible, screens: []) == nil)
    try verifyNativeUnit(nativeCompanionFrame(visible, screens: [CGRect(x: 0, y: 0, width: 40, height: 40)]) == nil)
    print("PASS floating companion display recovery and reported usage contracts")
    var idle = NativeIdleResume(session: "session-a", now: 10)
    try verifyNativeUnit(!idle.ready(now: 1000, inputHeld: false))
    idle.epoch = 7
    try verifyNativeUnit(idle.matches(session: "session-a", phase: "paused", epoch: 7))
    try verifyNativeUnit(!idle.matches(session: "session-b", phase: "paused", epoch: 7))
    try verifyNativeUnit(!idle.matches(session: "session-a", phase: "paused", epoch: 8))
    try verifyNativeUnit(!idle.matches(session: "session-a", phase: "off", epoch: 7))
    try verifyNativeUnit(!idle.ready(now: 129.9, inputHeld: false))
    try verifyNativeUnit(idle.ready(now: 130, inputHeld: false))
    idle.noteInput(now: 129)
    try verifyNativeUnit(!idle.ready(now: 130, inputHeld: false))
    try verifyNativeUnit(!idle.ready(now: 249, inputHeld: true))
    try verifyNativeUnit(idle.ready(now: 249, inputHeld: false))
    try verifyNativeUnit(!idle.ready(now: 1, inputHeld: false))
    try verifyNativeUnit(!idle.ready(now: .nan, inputHeld: false))
    for value in [true, -1, 1.5, "7"] as [Any] { try verifyNativeUnit(nativeEpoch(value) == nil) }
    try verifyNativeUnit(nativeEpoch(NSNumber(value: UInt64.max)) == UInt64.max)
    print("PASS idle resume deadline, repeated input, held input and pause identity contracts")

    for connected in [false, true] {
        for open in [false, true] {
            for allowed in [false, true] {
                for phase in ["off", "paused", "running", "unknown"] {
                    for restart in [false, true] {
                        try verifyNativeUnit(nativePointerOverlayVisible(connected: connected, sessionOpen: open, allowed: allowed,
                            phase: phase, restartRequired: restart) == (connected && open && allowed && phase == "running" && !restart))
                    }
                }
            }
        }
    }
    let overlayScreens = [CGRect(x: 0, y: 0, width: 1920, height: 1080), CGRect(x: -1280, y: -200, width: 1280, height: 1024)]
    try verifyNativeUnit(nativePointerOverlayFrame(pointer: CGPoint(x: -100, y: -100), screens: overlayScreens) == CGRect(x: -124, y: -124, width: 48, height: 48))
    try verifyNativeUnit(nativePointerOverlayFrame(pointer: CGPoint(x: 1920, y: 200), screens: overlayScreens) == nil)
    try verifyNativeUnit(nativePointerOverlayFrame(pointer: CGPoint(x: -100, y: 1000), screens: overlayScreens) == nil)
    try verifyNativeUnit(nativePointerOverlayFrame(pointer: CGPoint(x: Double.nan, y: 0), screens: overlayScreens) == nil)
    try verifyNativeUnit(nativePointerOverlayFrame(pointer: .zero, screens: []) == nil)
    print("PASS pointer overlay consent, interruption and screen-coordinate contracts")

    for started in [false, true] {
        for sessionOpen in [false, true] {
            for allowed in [false, true] {
                for paused in [false, true] {
                    let lost = desktopAccessControl(started: started, sessionOpen: sessionOpen, allowed: allowed, paused: paused, restartRequired: true)
                    try verifyNativeUnit(!lost.enabled && lost.title == "Restart Visor to recover")
                    let healthy = desktopAccessControl(started: started, sessionOpen: sessionOpen, allowed: allowed, paused: paused, restartRequired: false)
                    try verifyNativeUnit(healthy.enabled == (started && sessionOpen && !allowed))
                    try verifyNativeUnit(healthy.title == (paused ? "Resume desktop access" : "Allow desktop access"))
                }
            }
        }
    }
    print("PASS permanent monitor loss requires restart; ordinary pauses remain resumable")
    try verifyNativeUnit(desktopInterruption(permissionsAndMonitor: true, layoutMatches: true) == nil)
    try verifyNativeUnit(desktopInterruption(permissionsAndMonitor: true, layoutMatches: false)?.permanent == false)
    for layoutMatches in [true, false] {
        try verifyNativeUnit(desktopInterruption(permissionsAndMonitor: false, layoutMatches: layoutMatches)?.permanent == true)
    }
    print("PASS layout-only interruption is recoverable; monitor loss remains permanent")
    let primary = DisplayGeometry(id: 1, bounds: CGRect(x: 0, y: 0, width: 1920, height: 1080))
    let left = DisplayGeometry(id: 2, bounds: CGRect(x: -1280, y: -200, width: 1280, height: 1024))
    let layout = try DesktopLayout([primary, left])
    try verifyNativeUnit(layout.bounds == CGRect(x: -1280, y: -200, width: 3200, height: 1280))
    let topLeft = try layout.point(x: 0, y: 0)
    try verifyNativeUnit(topLeft == CGPoint(x: -1280, y: -200))
    let primaryOrigin = try layout.point(x: 1280, y: 200)
    try verifyNativeUnit(primaryOrigin == .zero)
    try verifyNativeUnit(layout.imageRect(left) == CGRect(x: 0, y: 256, width: 1280, height: 1024))
    try verifyNativeUnit(layout.imageRect(primary) == CGRect(x: 1280, y: 0, width: 1920, height: 1080))
    for (x, y) in [(0, 1279), (1280, 0), (-1, 0), (3200, 200)] {
        do { _ = try layout.point(x: x, y: y); preconditionFailure("gap or outside point accepted") } catch NativeError.invalid { }
    }
    do { _ = try DesktopLayout([DisplayGeometry(id: 1, bounds: CGRect(x: 0, y: 0, width: 10000, height: 10000))]); preconditionFailure("oversized layout accepted") } catch NativeError.unavailable { }
    let reordered = try DesktopLayout([left, primary])
    try verifyNativeUnit(reordered == layout)
    let below = DisplayGeometry(id: 1, bounds: CGRect(x: 0, y: 0, width: 2, height: 2))
    let above = DisplayGeometry(id: 2, bounds: CGRect(x: 0, y: -2, width: 2, height: 2))
    let vertical = try DesktopLayout([below, above])
    let canvas = CGContext(data: nil, width: 2, height: 4, bitsPerComponent: 8, bytesPerRow: 0,
                          space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    canvas.setFillColor(CGColor(colorSpace: CGColorSpace(name: CGColorSpace.sRGB)!, components: [1, 0, 0, 1])!); canvas.fill(vertical.imageRect(below))
    let rows = Data([0,255,0,255, 0,255,0,255, 0,0,255,255, 0,0,255,255])
    let fixture = CGImage(width: 2, height: 2, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: 8,
                          space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                          provider: CGDataProvider(data: rows as CFData)!, decode: nil, shouldInterpolate: false, intent: .defaultIntent)!
    canvas.draw(fixture, in: vertical.imageRect(above))
    let encoded = NSBitmapImageRep(cgImage: canvas.makeImage()!).representation(using: .png, properties: [:])!
    let bitmap = NSBitmapImageRep(data: encoded)!
    let reference = NSBitmapImageRep(data: NSBitmapImageRep(cgImage: fixture).representation(using: .png, properties: [:])!)!
    func pixel(_ rep: NSBitmapImageRep, _ y: Int) -> [Int] {
        var samples = [Int](repeating: 0, count: rep.samplesPerPixel)
        rep.getPixel(&samples, atX: 0, y: y)
        return samples
    }
    // Compare encoded pixels, not NSColor's display-dependent floating-point conversion.
    let top = pixel(bitmap, 0), second = pixel(bitmap, 1), bottom = pixel(bitmap, 3)
    FileHandle.standardError.write(Data("Synthetic PNG rows: \(top), \(second), \(bottom); source: \(pixel(reference, 0)), \(pixel(reference, 1))\n".utf8))
    try verifyNativeUnit(top == pixel(reference, 0))
    try verifyNativeUnit(second == pixel(reference, 1))
    try verifyNativeUnit(top != second && bottom != top && bottom != second)
    print("PASS multi-display logical coordinates, gaps, composition placement and bounds")
    for (button, expected) in [(UInt32(0), CGEventType.leftMouseDragged), (1, .rightMouseDragged), (2, .otherMouseDragged)] {
        let event = moveEvent(point: .zero, buttons: [button])!
        try verifyNativeUnit(event.type == expected)
        try verifyNativeUnit(event.getIntegerValueField(.mouseEventButtonNumber) == Int64(button))
    }
    try verifyNativeUnit(moveEvent(point: .zero, buttons: [])!.type == .mouseMoved)
    for (character, expected) in [("1",18),(" ",49),("-",27),("/",44),(";",41),("a",0)] {
        let (event, _) = try keyEvent(["keysym":Int(character.unicodeScalars.first!.value),"down":true], held:[55])
        try verifyNativeUnit(event.getIntegerValueField(.keyboardEventKeycode) == expected)
        try verifyNativeUnit(event.flags.contains(.maskCommand))
    }
    let (shifted, _) = try keyEvent(["keysym":Int(Character("!").asciiValue!),"down":true], held:[55])
    try verifyNativeUnit(shifted.getIntegerValueField(.keyboardEventKeycode) == 18 && shifted.flags.contains(.maskShift))
    let emoji = 0x01000000 + 0x1f642
    let (text, _) = try keyEvent(["keysym":emoji,"down":true], held:[])
    var count = 0
    var chars = [UniChar](repeating:0,count:8)
    text.keyboardGetUnicodeString(maxStringLength:8,actualStringLength:&count,unicodeString:&chars)
    try verifyNativeUnit(String(utf16CodeUnits:chars,count:count) == "🙂")
    do {
        _ = try keyEvent(["keysym":emoji,"down":true], held:[55])
        preconditionFailure("unsupported physical shortcut accepted")
    } catch NativeError.invalid { }
    print("PASS native drag button identity, physical shortcuts, Unicode text, unsupported shortcut refusal")
}
@main struct NativeDesktop {
    @MainActor static func main() async {
        let arguments = Array(CommandLine.arguments.dropFirst())
        if arguments == ["--self-test"] {
            do {
                try selfTest()
                #if EMBEDDED_ENGINE
                _ = NSApplication.shared
                if let responsePath = ProcessInfo.processInfo.environment["HYPERMESH_CATALOG_CONTRACT_OUTPUT"] {
                    try NativeCommunityPacks.checkContract(responsePath)
                }
                try NativeFeedbackController.checkContracts()
                try verifyNativeUnit(nativePackFrameIndex(count: 2, interval: 40, loop: true, elapsed: 80, reduced: false) == 0)
                try verifyNativeUnit(nativePackFrameIndex(count: 2, interval: 40, loop: false, elapsed: 80, reduced: false) == 1)
                try verifyNativeUnit(nativePackFrameIndex(count: 2, interval: 40, loop: false, elapsed: 80, reduced: true) == 0)
                #endif
                var delivered = [Int]()
                do {
                    try await pacedInput([1, 2, 3], checkpoint: {
                        if !delivered.isEmpty { throw NativeError.denied }
                    }, send: { delivered.append($0) })
                    preconditionFailure("cancelled sequence completed")
                } catch NativeError.denied { }
                precondition(delivered == [1])
                print("PASS cancellation checkpoint prevents later events without posting input")
            } catch { print("Native companion contract failed: \(error)"); exit(1) }
            return
        }
        if arguments == ["--setup"] || (arguments.isEmpty && Bundle.main.bundleIdentifier == "sh.hyperme.visor.development") {
            runSetup()
            return
        }
        if arguments == ["--permissions"] {
            _ = CGRequestScreenCaptureAccess(); _ = CGRequestPostEventAccess(); _ = CGRequestListenEventAccess()
            return
        }
        // Never expose this TCC-authorized app as a generic stdin/stdout deputy.
        // Restore automation only after an authenticated daemon-owned transport exists.
        FileHandle.standardOutput.write(Data("{\"error\":\"Native automation disabled pending authenticated daemon integration.\"}\n".utf8))
        exit(1)
    }
}
