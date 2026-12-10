import Cocoa
import FlutterMacOS
import ServiceManagement
import UserNotifications

/// NetLyro на macOS: значок в строке меню, «закрыть окно — NetLyro остаётся на связи» (сообщения и звонки
/// приходят, окно открывается значком в строке меню или в Dock), уведомления о сообщениях и звонках,
/// открытие при входе в систему, перетаскивание файлов в окно. Канал с приложением — netlyro/desktop
/// (lib/core/desktop.dart).
final class NetLyroDesktop: NSObject, UNUserNotificationCenterDelegate {
  static let shared = NetLyroDesktop()

  weak var window: NSWindow?
  private var channel: FlutterMethodChannel?
  private var statusItem: NSStatusItem?
  /// Крестик прячет окно (настройка «Оставаться в строке меню при закрытии окна»).
  private(set) var closeToTray = false
  private var openLabel = "NetLyro"
  private var quitLabel = "Quit"

  /// Открыт системой при входе (пункт «Открывать при входе в систему») — окно не показываем.
  static var launchedAtLogin: Bool {
    guard let event = NSAppleEventManager.shared().currentAppleEvent else { return false }
    return event.eventID == AEEventID(kAEOpenApplication)
      && event.paramDescriptor(forKeyword: AEKeyword(keyAEPropData))?.enumCodeValue
        == OSType(keyAELaunchedAsLogInItem)
  }

  func attach(window: NSWindow, view: NSView, messenger: FlutterBinaryMessenger) {
    self.window = window
    UNUserNotificationCenter.current().delegate = self
    let channel = FlutterMethodChannel(name: "netlyro/desktop", binaryMessenger: messenger)
    channel.setMethodCallHandler { [weak self] call, result in
      self?.handle(call, result: result)
    }
    self.channel = channel
    // Прозрачный слой поверх окна принимает перетаскиваемые файлы; щелчки и прокрутка проходят сквозь него.
    let drop = FileDropView(frame: view.bounds)
    drop.autoresizingMask = [.width, .height]
    drop.onEnter = { [weak self] in self?.channel?.invokeMethod("dragEnter", arguments: nil) }
    drop.onLeave = { [weak self] in self?.channel?.invokeMethod("dragLeave", arguments: nil) }
    drop.onDrop = { [weak self] paths in self?.channel?.invokeMethod("drop", arguments: ["paths": paths]) }
    view.addSubview(drop)
  }

  private func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
    let args = call.arguments as? [String: Any] ?? [:]
    switch call.method {
    case "setup":
      closeToTray = args["close_to_tray"] as? Bool ?? false
      if let s = args["open"] as? String, !s.isEmpty { openLabel = s }
      if let s = args["quit"] as? String, !s.isEmpty { quitLabel = s }
      setupStatusItem()
      // Разрешение на уведомления — один раз, при первом запуске.
      UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { _, _ in }
      result(true)
    case "notify":
      notify(
        title: args["title"] as? String ?? "",
        body: args["body"] as? String ?? "",
        chat: args["chat"] as? String ?? "")
      result(nil)
    case "show":
      showMain()
      result(nil)
    case "active":
      let w = window
      result(NSApp.isActive && (w?.isVisible ?? false) && !(w?.isMiniaturized ?? true))
    case "autostart":
      if #available(macOS 13.0, *) {
        result(SMAppService.mainApp.status == .enabled)
      } else {
        result(false)
      }
    case "setAutostart":
      if #available(macOS 13.0, *) {
        do {
          if args["on"] as? Bool ?? false {
            try SMAppService.mainApp.register()
          } else {
            try SMAppService.mainApp.unregister()
          }
          result(true)
        } catch {
          result(false)
        }
      } else {
        result(false)
      }
    default:
      result(FlutterMethodNotImplemented)
    }
  }

  private func setupStatusItem() {
    let item = statusItem ?? NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
    if let button = item.button {
      var image: NSImage?
      if #available(macOS 11.0, *) {
        image = NSImage(systemSymbolName: "bubble.left.and.bubble.right.fill", accessibilityDescription: "NetLyro")
        image?.isTemplate = true
      }
      if image == nil, let icon = NSApp.applicationIconImage.copy() as? NSImage {
        icon.size = NSSize(width: 18, height: 18)
        image = icon
      }
      button.image = image
      button.toolTip = "NetLyro"
    }
    let menu = NSMenu()
    let open = NSMenuItem(title: openLabel, action: #selector(openFromMenu), keyEquivalent: "")
    open.target = self
    menu.addItem(open)
    menu.addItem(NSMenuItem.separator())
    let quit = NSMenuItem(title: quitLabel, action: #selector(quitFromMenu), keyEquivalent: "q")
    quit.target = self
    menu.addItem(quit)
    item.menu = menu
    statusItem = item
  }

  @objc private func openFromMenu() {
    showMain()
  }

  @objc private func quitFromMenu() {
    NSApp.terminate(nil)
  }

  func showMain() {
    guard let w = window else { return }
    if w.isMiniaturized {
      w.deminiaturize(nil)
    }
    w.makeKeyAndOrderFront(nil)
    NSApp.activate(ignoringOtherApps: true)
  }

  private func notify(title: String, body: String, chat: String) {
    let content = UNMutableNotificationContent()
    content.title = title
    content.body = body
    content.sound = .default
    content.userInfo = ["chat": chat]
    let request = UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil)
    UNUserNotificationCenter.current().add(request, withCompletionHandler: nil)
  }

  // Уведомление показывается, даже когда NetLyro активен (окно может быть спрятано — решает приложение).
  func userNotificationCenter(
    _ center: UNUserNotificationCenter, willPresent notification: UNNotification,
    withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
  ) {
    if #available(macOS 11.0, *) {
      completionHandler([.banner, .sound])
    } else {
      completionHandler([.alert, .sound])
    }
  }

  // Щелчок по уведомлению: окно и чат.
  func userNotificationCenter(
    _ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
    withCompletionHandler completionHandler: @escaping () -> Void
  ) {
    let chat = response.notification.request.content.userInfo["chat"] as? String ?? ""
    DispatchQueue.main.async {
      self.showMain()
      self.channel?.invokeMethod("open", arguments: ["chat": chat])
    }
    completionHandler()
  }
}

/// Приём файлов, перетащенных в окно (из Finder и других программ): пути уходят в приложение — оно отправляет
/// их в открытый чат.
final class FileDropView: NSView {
  var onEnter: (() -> Void)?
  var onLeave: (() -> Void)?
  var onDrop: (([String]) -> Void)?
  private var accepting = false

  override init(frame frameRect: NSRect) {
    super.init(frame: frameRect)
    registerForDraggedTypes([.fileURL])
  }

  required init?(coder: NSCoder) {
    super.init(coder: coder)
    registerForDraggedTypes([.fileURL])
  }

  // Мышь и клавиатура — окну Flutter под этим слоем.
  override func hitTest(_ point: NSPoint) -> NSView? { nil }

  private func paths(_ info: NSDraggingInfo) -> [String] {
    let urls = info.draggingPasteboard.readObjects(
      forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL] ?? []
    return urls.map { $0.path }
  }

  override func draggingEntered(_ sender: NSDraggingInfo) -> NSDragOperation {
    accepting = !paths(sender).isEmpty
    if accepting { onEnter?() }
    return accepting ? .copy : []
  }

  override func draggingUpdated(_ sender: NSDraggingInfo) -> NSDragOperation {
    accepting ? .copy : []
  }

  override func draggingExited(_ sender: NSDraggingInfo?) {
    if accepting { onLeave?() }
    accepting = false
  }

  override func prepareForDragOperation(_ sender: NSDraggingInfo) -> Bool { accepting }

  override func performDragOperation(_ sender: NSDraggingInfo) -> Bool {
    let list = paths(sender)
    accepting = false
    if list.isEmpty {
      onLeave?()
      return false
    }
    onDrop?(list)
    return true
  }
}

class MainFlutterWindow: NSWindow {
  override func awakeFromNib() {
    let flutterViewController = FlutterViewController()
    let windowFrame = self.frame
    self.contentViewController = flutterViewController
    self.setFrame(windowFrame, display: true)

    RegisterGeneratedPlugins(registry: flutterViewController)
    NetLyroDesktop.shared.attach(
      window: self, view: flutterViewController.view, messenger: flutterViewController.engine.binaryMessenger)

    super.awakeFromNib()
  }

  // Красный крестик и ⌘W: если включено «оставаться в строке меню», окно прячется, а NetLyro остаётся на связи.
  override func performClose(_ sender: Any?) {
    if NetLyroDesktop.shared.closeToTray {
      orderOut(nil)
    } else {
      super.performClose(sender)
    }
  }
}
