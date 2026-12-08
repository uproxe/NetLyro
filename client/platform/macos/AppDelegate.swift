import Cocoa
import FlutterMacOS

@main
class AppDelegate: FlutterAppDelegate {
  // Окно закрыли крестиком: если включено «оставаться в строке меню», NetLyro продолжает работать.
  override func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
    return !NetLyroDesktop.shared.closeToTray
  }

  override func applicationSupportsSecureRestorableState(_ app: NSApplication) -> Bool {
    return true
  }

  // Щелчок по значку в Dock, когда окно спрятано, — показать его.
  override func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
    if !flag {
      NetLyroDesktop.shared.showMain()
    }
    return true
  }

  // Открыт при входе в систему — сразу в строку меню, без окна.
  override func applicationDidFinishLaunching(_ notification: Notification) {
    if NetLyroDesktop.launchedAtLogin {
      mainFlutterWindow?.orderOut(nil)
    }
  }
}
