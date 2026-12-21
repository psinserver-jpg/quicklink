import AppKit
import ServiceManagement

/// 메뉴 막대 아이콘: PIN과 상태 표시, 권한 안내, 설정
final class MenuApp: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private let host: HostController
    private var pin: String
    private var item: NSStatusItem!
    private var running = false
    private let bundled = Bundle.main.bundleIdentifier != nil

    init(host: HostController, pin: String) {
        self.host = host
        self.pin = pin
    }

    private var prettyPIN: String { "\(pin.prefix(3)) \(pin.suffix(3))" }

    func applicationDidFinishLaunching(_ n: Notification) {
        item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        item.button?.image = NSImage(systemSymbolName: "display", accessibilityDescription: "QuickLink")
        let menu = NSMenu()
        menu.delegate = self
        item.menu = menu

        if !opt.testPattern && !CGPreflightScreenCaptureAccess() {
            log("화면 녹화 권한이 필요합니다. 시스템 설정에서 허용한 뒤 다시 실행하세요.")
            CGRequestScreenCaptureAccess()
        }
        tryStart()
    }

    /// 화면 녹화 권한이 생기면 연결을 받기 시작한다
    private func tryStart() {
        guard opt.testPattern || CGPreflightScreenCaptureAccess() else {
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) { self.tryStart() }
            return
        }
        host.start()
        running = true
        log("QuickLink 준비 완료 (UDP \(opt.port)). PIN: \(prettyPIN)")
        if !opt.testPattern && !AXIsProcessTrusted() {
            log("손쉬운 사용 권한이 없어 마우스/키보드가 동작하지 않습니다.")
            _ = InputInjector.isTrusted   // 시스템 권한 안내를 띄운다
        }
        if bundled && !config.introShown {
            config.introShown = true
            config.save()
            showPIN()
        }
    }

    /// 메뉴 막대 아이콘이 노치에 가려져도 앱을 다시 열면 PIN을 볼 수 있다
    func applicationShouldHandleReopen(_ s: NSApplication, hasVisibleWindows: Bool) -> Bool {
        showPIN()
        return false
    }

    @objc private func showPIN() {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.messageText = "QuickLink PIN: \(prettyPIN)"
        a.informativeText = running
            ? "Windows에서 QuickLink를 실행하면 이 Mac을 자동으로 찾습니다. 처음 연결할 때만 이 PIN을 입력하세요.\n\nPIN은 메뉴 막대의 화면 아이콘에서 다시 볼 수 있습니다."
            : "먼저 시스템 설정에서 QuickLink의 화면 녹화 권한을 허용하고 앱을 다시 실행하세요."
        a.runModal()
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        func add(_ title: String, _ action: Selector? = nil, on: Bool = false) {
            let i = NSMenuItem(title: title, action: action, keyEquivalent: "")
            i.target = self
            i.state = on ? .on : .off
            menu.addItem(i)
        }
        if let c = host.clientName { add("연결됨: \(c)"); add("연결 끊기", #selector(disconnect)) }
        else { add(running ? "연결을 기다리는 중" : "권한이 필요합니다") }
        add("PIN: \(prettyPIN)", #selector(showPIN))
        menu.addItem(.separator())
        if !opt.testPattern && !CGPreflightScreenCaptureAccess() { add("⚠️ 화면 녹화 권한 허용…", #selector(openScreen)) }
        if !AXIsProcessTrusted() { add("⚠️ 손쉬운 사용 권한 허용…", #selector(openAX)) }
        add("Windows Ctrl을 ⌘로 사용", #selector(toggleSwap), on: opt.swapCtrlCmd)
        if bundled { add("로그인할 때 자동 실행", #selector(toggleLogin), on: SMAppService.mainApp.status == .enabled) }
        add("PIN 새로 만들기", #selector(newPIN))
        menu.addItem(.separator())
        add("QuickLink 종료", #selector(quit))
    }

    @objc private func disconnect() { host.server.disconnect() }
    @objc private func openScreen() { open("Privacy_ScreenCapture") }
    @objc private func openAX() { open("Privacy_Accessibility") }
    private func open(_ pane: String) {
        NSWorkspace.shared.open(URL(string: "x-apple.systempreferences:com.apple.preference.security?\(pane)")!)
    }
    @objc private func toggleSwap() {
        opt.swapCtrlCmd.toggle()
        config.swapCtrlCmd = opt.swapCtrlCmd
        config.save()
        host.setSwap(opt.swapCtrlCmd)
    }
    @objc private func toggleLogin() {
        do {
            if SMAppService.mainApp.status == .enabled { try SMAppService.mainApp.unregister() }
            else { try SMAppService.mainApp.register() }
        } catch {
            let a = NSAlert(error: error)
            a.runModal()
        }
    }
    @objc private func newPIN() {
        pin = Config.randomPIN()
        config.pin = pin
        config.save()
        host.server.setPIN(pin)
        showPIN()
    }
    @objc private func quit() { host.server.disconnect(); NSApp.terminate(nil) }
}
