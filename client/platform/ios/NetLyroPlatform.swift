// ---------- NetLyro на iPhone: работа в фоне, уведомления, звук звонка ----------
// Дописывается в конец AppDelegate.swift при подготовке проекта (client/tool/prepare.py ios).
//
// Push-уведомления Apple (APNs) при бесплатной подписи (Sideloadly, AltStore) недоступны. Поэтому, пока включена
// «Работа в фоне», приложение не даёт системе себя усыпить: играет тишину (фоновый режим audio, вместе с музыкой
// других приложений, не перебивая её), соединение с сервером остаётся, а о сообщениях и звонках сообщают
// локальные уведомления — для них сертификат не нужен. Смахнули приложение или перезагрузили телефон — до
// следующего открытия уведомлений нет.

final class NetLyroPlatform: NSObject, FlutterPlugin {
  /// «Работа в фоне» включена.
  private var background = false
  /// Идёт звонок: звуком управляет WebRTC, тишина не нужна.
  private var inCall = false
  private var silence: AVAudioPlayer?
  /// Мелодия входящего или гудки.
  private var tone: AVAudioPlayer?
  private var ringTimer: Timer?
  private var ringShown: String?

  static func register(with registrar: FlutterPluginRegistrar) {
    let channel = FlutterMethodChannel(name: "netlyro/platform", binaryMessenger: registrar.messenger())
    let me = NetLyroPlatform()
    registrar.addMethodCallDelegate(me, channel: channel)
    let nc = NotificationCenter.default
    nc.addObserver(me, selector: #selector(interrupted(_:)), name: AVAudioSession.interruptionNotification, object: nil)
    nc.addObserver(me, selector: #selector(mediaReset), name: AVAudioSession.mediaServicesWereResetNotification, object: nil)
    nc.addObserver(me, selector: #selector(becameActive), name: UIApplication.didBecomeActiveNotification, object: nil)
  }

  func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
    let a = call.arguments as? [String: Any] ?? [:]
    func s(_ k: String) -> String { a[k] as? String ?? "" }
    switch call.method {
    case "background":
      background = a["on"] as? Bool ?? false
      if background { keepAwake() } else { allowSleep() }
      result(nil)
    case "askNotifications":
      UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge]) { ok, _ in
        DispatchQueue.main.async { result(ok) }
      }
    case "permissions":
      UNUserNotificationCenter.current().getNotificationSettings { st in
        let good: [UNAuthorizationStatus] = [.authorized, .provisional, .ephemeral]
        DispatchQueue.main.async { result(["notifications": good.contains(st.authorizationStatus)]) }
      }
    case "fix":
      // Ещё не спрашивали — спросить; иначе изменить можно только в настройках системы.
      UNUserNotificationCenter.current().getNotificationSettings { st in
        DispatchQueue.main.async {
          if st.authorizationStatus == .notDetermined {
            UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge]) { _, _ in }
          } else if let url = URL(string: UIApplication.openSettingsURLString) {
            UIApplication.shared.open(url)
          }
          result(nil)
        }
      }
    case "messageNotify":
      // Без текста — только от кого: текст не должен лежать в центре уведомлений.
      post(id: "msg-\(s("chat"))-\(UUID().uuidString)", title: s("name"), body: "Новое сообщение",
           thread: s("chat"), sound: .default)
      result(nil)
    case "callIncoming":
      ring(id: s("id"), name: s("name"), file: s("sound"))
      result(nil)
    case "ringStop":
      stopRing()
      result(nil)
    case "callOngoing":
      stopRing()
      if !inCall {
        inCall = true
        silence?.stop()
      }
      result(nil)
    case "callEnded":
      stopRing()
      if a["missed"] as? Bool == true {
        post(id: "missed-\(s("id"))", title: s("name"), body: "Пропущенный звонок", thread: "calls", sound: .default)
      }
      if inCall {
        inCall = false
        // WebRTC отпускает звук не сразу — тишину вернуть чуть позже.
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { [weak self] in self?.keepAwake() }
      }
      result(nil)
    case "callScreen":
      // Датчик приближения: у уха экран гаснет.
      UIDevice.current.isProximityMonitoringEnabled = (a["on"] as? Bool ?? false) && (a["proximity"] as? Bool ?? false)
      result(nil)
    case "sound":
      play(s("op"), file: s("path"))
      result(nil)
    default:
      result(FlutterMethodNotImplemented)
    }
  }

  // ---------- работа в фоне ----------

  private func keepAwake() {
    guard background, !inCall else { return }
    do {
      let ses = AVAudioSession.sharedInstance()
      try ses.setCategory(.playback, mode: .default, options: [.mixWithOthers])
      try ses.setActive(true)
      if silence == nil {
        let p = try AVAudioPlayer(data: Self.silentWav())
        p.numberOfLoops = -1
        silence = p
      }
      if silence?.isPlaying != true { silence?.play() }
    } catch {
      NSLog("NetLyro: работа в фоне не включилась: \(error)")
    }
  }

  private func allowSleep() {
    silence?.stop()
    silence = nil
    if tone == nil && !inCall {
      try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }
  }

  // Звонок по сотовой сети, будильник, Siri прервали звук — после них включить тишину снова.
  @objc private func interrupted(_ n: Notification) {
    guard let raw = n.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt,
          AVAudioSession.InterruptionType(rawValue: raw) == .ended else { return }
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in self?.keepAwake() }
  }

  @objc private func mediaReset() {
    silence = nil
    tone = nil
    keepAwake()
  }

  @objc private func becameActive() {
    // Приложение на экране: всё видно в нём самом, старые уведомления не нужны.
    stopRing()
    UNUserNotificationCenter.current().removeAllDeliveredNotifications()
    keepAwake()
  }

  /// Секунда тишины: WAV, 8 кГц, 16 бит, моно.
  private static func silentWav() -> Data {
    let rate: UInt32 = 8000
    let bytes = rate * 2
    var d = Data()
    func u32(_ v: UInt32) { withUnsafeBytes(of: v.littleEndian) { d.append(contentsOf: $0) } }
    func u16(_ v: UInt16) { withUnsafeBytes(of: v.littleEndian) { d.append(contentsOf: $0) } }
    d.append(contentsOf: Array("RIFF".utf8)); u32(36 + bytes); d.append(contentsOf: Array("WAVE".utf8))
    d.append(contentsOf: Array("fmt ".utf8)); u32(16); u16(1); u16(1); u32(rate); u32(rate * 2); u16(2); u16(16)
    d.append(contentsOf: Array("data".utf8)); u32(bytes)
    d.append(Data(count: Int(bytes)))
    return d
  }

  // ---------- уведомления ----------

  private func post(id: String, title: String, body: String, thread: String, sound: UNNotificationSound) {
    let c = UNMutableNotificationContent()
    c.title = title.isEmpty ? "NetLyro" : title
    c.body = body
    c.sound = sound
    if !thread.isEmpty { c.threadIdentifier = thread }
    UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: id, content: c, trigger: nil)) { err in
      if let err { NSLog("NetLyro: уведомление не показано: \(err)") }
    }
  }

  /// Входящий, пока приложение свёрнуто: уведомление с мелодией NetLyro повторяется, пока звонят (до минуты).
  private func ring(id: String, name: String, file: String) {
    stopRing()
    let sound = ringSound(file)
    var n = 0
    let show = { [weak self] in
      guard let self else { return }
      let center = UNUserNotificationCenter.current()
      if let prev = self.ringShown { center.removeDeliveredNotifications(withIdentifiers: [prev]) }
      n += 1
      let nid = "call-\(id)-\(n)"
      self.ringShown = nid
      self.post(id: nid, title: name, body: "Входящий звонок", thread: "calls", sound: sound)
      if n >= 15 {
        self.ringTimer?.invalidate()
        self.ringTimer = nil
      }
    }
    show()
    ringTimer = Timer.scheduledTimer(withTimeInterval: 4, repeats: true) { _ in show() }
  }

  private func stopRing() {
    ringTimer?.invalidate()
    ringTimer = nil
    if let prev = ringShown {
      let center = UNUserNotificationCenter.current()
      center.removePendingNotificationRequests(withIdentifiers: [prev])
      center.removeDeliveredNotifications(withIdentifiers: [prev])
    }
    ringShown = nil
  }

  /// Звук уведомления о звонке — мелодия NetLyro: система берёт его из Library/Sounds приложения.
  private func ringSound(_ file: String) -> UNNotificationSound {
    guard !file.isEmpty, let lib = FileManager.default.urls(for: .libraryDirectory, in: .userDomainMask).first else {
      return .default
    }
    let dir = lib.appendingPathComponent("Sounds", isDirectory: true)
    let dst = dir.appendingPathComponent("netlyro-ring.wav")
    do {
      try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
      if FileManager.default.fileExists(atPath: dst.path) { try FileManager.default.removeItem(at: dst) }
      try FileManager.default.copyItem(at: URL(fileURLWithPath: file), to: dst)
      return UNNotificationSound(named: UNNotificationSoundName(rawValue: "netlyro-ring.wav"))
    } catch {
      NSLog("NetLyro: мелодия для уведомления: \(error)")
      return .default
    }
  }

  // ---------- мелодия входящего и гудки (приложение на экране) ----------

  private func play(_ op: String, file: String) {
    tone?.stop()
    tone = nil
    guard op == "ring" || op == "ringback", !file.isEmpty else { return }
    do {
      try? AVAudioSession.sharedInstance().setActive(true)
      let p = try AVAudioPlayer(contentsOf: URL(fileURLWithPath: file))
      p.numberOfLoops = -1
      p.play()
      tone = p
    } catch {
      NSLog("NetLyro: звук звонка: \(error)")
    }
  }
}
