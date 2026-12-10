// Особенности систем: каталоги, имя устройства, ключ базы на Android, открытие файлов.

import 'dart:io';

import 'package:flutter/services.dart';
import 'package:path_provider/path_provider.dart';
import 'package:url_launcher/url_launcher.dart';

const _channel = MethodChannel('netlyro/platform');

String platformName() {
  if (Platform.isAndroid) return 'android';
  if (Platform.isWindows) return 'windows';
  if (Platform.isMacOS) return 'macos';
  if (Platform.isIOS) return 'ios';
  return 'linux';
}

String platformTitle(String p) => switch (p) {
      'android' => 'Android',
      'windows' => 'Windows',
      'macos' => 'macOS',
      'ios' => 'iOS',
      'linux' => 'Linux',
      _ => p,
    };

bool get isDesktop => Platform.isWindows || Platform.isLinux || Platform.isMacOS;

/// Linux: похоже ли, что в системе есть звуковой сервер (PipeWire или PulseAudio).
/// Без него libwebrtc аварийно закрывает приложение при первом же соединении — проверено
/// на машине сборки без звука; со звуковым сервером всё работает. На других системах — всегда да.
bool soundServerLikely() {
  if (!Platform.isLinux) return true;
  final env = Platform.environment;
  if ((env['PULSE_SERVER'] ?? '').isNotEmpty) return true;
  final run = env['XDG_RUNTIME_DIR'];
  final sockets = [
    if (run != null && run.isNotEmpty) '$run/pulse/native',
    '/run/pulse/native',
    '/var/run/pulse/native',
  ];
  for (final s in sockets) {
    if (FileSystemEntity.typeSync(s) != FileSystemEntityType.notFound) return true;
  }
  // PulseAudio запускается сам при первом обращении, если он установлен.
  for (final dir in (env['PATH'] ?? '/usr/bin:/bin').split(':')) {
    if (dir.isEmpty) continue;
    if (File('$dir/pulseaudio').existsSync() || File('$dir/pipewire-pulse').existsSync()) return true;
  }
  return false;
}

/// Каталог данных приложения (зашифрованная база, ключи).
Future<String> dataDir() async {
  final d = await getApplicationSupportDirectory();
  final dir = Directory('${d.path}${Platform.pathSeparator}netlyro');
  await dir.create(recursive: true);
  return dir.path;
}

/// Каталог для принятых файлов по умолчанию.
Future<String> defaultDownloadDir() async {
  Directory? base;
  if (Platform.isAndroid) return await _androidSharedDownloads() ?? await androidAppDownloadDir();
  if (Platform.isIOS) {
    // папка приложения в «Файлах» (UIFileSharingEnabled): «На iPhone» → NetLyro
    return (await getApplicationDocumentsDirectory()).path;
  }
  base = await getDownloadsDirectory();
  base ??= await getApplicationDocumentsDirectory();
  return '${base.path}${Platform.pathSeparator}NetLyro';
}

/// Android: папка приложения для принятых файлов (так было до 1.7.1). С Android 11 её не видно ни файловым
/// менеджерам, ни другим приложениям — остаётся запасной (Android 10 и старше, или общая папка недоступна).
Future<String> androidAppDownloadDir() async {
  final base = await getExternalStorageDirectory() ?? await getApplicationDocumentsDirectory();
  return '${base.path}/Download';
}

/// Android 11+: «Загрузки/NetLyro» в общей памяти — файлы открываются другими приложениями и видны в
/// файловых менеджерах. Приложение пишет туда свои файлы без разрешений. Null — недоступна (Android 10 и
/// старше, или запись не удалась).
Future<String?> _androidSharedDownloads() async {
  try {
    final d = await _channel.invokeMethod<String>('downloadsDir');
    if (d == null || d.isEmpty) return null;
    final dir = Directory('$d/NetLyro');
    dir.createSync(recursive: true);
    // своё имя на каждую проверку: файл прошлой установки этому приложению не принадлежит
    final probe = File('${dir.path}/.netlyro-probe-$pid-${DateTime.now().microsecondsSinceEpoch}');
    probe.writeAsStringSync('');
    probe.deleteSync();
    return dir.path;
  } catch (_) {
    return null;
  }
}

String deviceName() {
  if (Platform.isAndroid) return 'Android';
  if (Platform.isIOS) return 'iPhone';
  try {
    final h = Platform.localHostname;
    if (h.isNotEmpty) return h;
  } catch (_) {}
  return platformTitle(platformName());
}

/// Ключ базы на Android: случайный, защищён ключом в Android Keystore (base64).
Future<String> androidDbKey() async {
  final k = await _channel.invokeMethod<String>('dbKey');
  if (k == null || k.isEmpty) throw StateError('хранилище ключей Android не выдало ключ');
  return k;
}

/// Открыть принятый файл приложением системы.
Future<void> openFile(String path, String mime) async {
  if (Platform.isAndroid) {
    await _channel.invokeMethod('openFile', {'path': path, 'mime': mime.isEmpty ? '*/*' : mime});
    return;
  }
  await launchUrl(Uri.file(path));
}

/// Показать папку с файлом (на компьютере).
Future<void> openFolder(String path) async {
  final dir = File(path).parent.path;
  if (Platform.isWindows) {
    await Process.run('explorer.exe', ['/select,', path]);
  } else if (Platform.isMacOS) {
    await Process.run('open', ['-R', path]);
  } else if (Platform.isLinux) {
    await Process.run('xdg-open', [dir]);
  } else {
    await launchUrl(Uri.directory(dir));
  }
}

// ---------- Телефон (Android и iPhone): фоновая работа, звонки, уведомления, разрешения ----------
// Один канал `netlyro/platform`: на Android — MainActivity.kt, на iPhone — NetLyroPlatform.swift.

/// Обработчик вызовов из Kotlin (кнопки уведомлений: ответить, отклонить, завершить).
void onAndroidCallAction(void Function(String action, String id) f) {
  if (!Platform.isAndroid) return;
  _channel.setMethodCallHandler((call) async {
    if (call.method == 'callAction') {
      final a = (call.arguments as Map?) ?? const {};
      f('${a['action'] ?? ''}', '${a['id'] ?? ''}');
    }
    return null;
  });
}

/// Телефон: Android или iPhone (у компьютеров своего платформенного кода нет).
bool get isPhone => Platform.isAndroid || Platform.isIOS;

Future<T?> _native<T>(String method, [Map<String, dynamic>? args]) async {
  if (!isPhone) return null;
  try {
    return await _channel.invokeMethod<T>(method, args);
  } catch (_) {
    return null;
  }
}

/// Android: фоновая служба — постоянное соединение с сервером, пока приложение свёрнуто.
Future<void> androidServiceStart() => Platform.isAndroid ? _native('serviceStart') : Future.value();
Future<void> androidServiceStop() => Platform.isAndroid ? _native('serviceStop') : Future.value();

/// iPhone: работа в фоне — пока приложение свёрнуто, оно не засыпает (играет тишину) и остаётся на связи.
Future<void> iosBackground(bool on) => Platform.isIOS ? _native('background', {'on': on}) : Future.value();

/// Добавление этого устройства к аккаунту: пока оно идёт, свёрнутое приложение не засыпает (на Android —
/// служба «на связи», на iPhone — работа в фоне), иначе система рвёт связь с сервером, пока пользователь
/// пересылает код в другом приложении. Выключение не трогает службу, если она включена после входа.
Future<void> linkHold(bool on) async {
  if (Platform.isAndroid) await _native('linkHold', {'on': on});
  if (Platform.isIOS) await iosBackground(on);
}

/// iPhone: спросить разрешение на уведомления (система спросит один раз).
Future<bool> iosAskNotifications() async => Platform.isIOS && (await _native<bool>('askNotifications') ?? false);

/// iPhone: приложение открыли во время входящего — повторяющиеся уведомления больше не нужны.
Future<void> iosRingStop() => Platform.isIOS ? _native('ringStop') : Future.value();

/// Мелодия входящего (`ring`), гудки (`ringback`), тишина (`stop`). На iPhone — файл мелодии `path`.
Future<void> phoneSound(String op, [String path = '']) => _native('sound', {'op': op, 'path': path});

/// Входящий звонок в виде системного уведомления (Android: на заблокированном экране — на весь экран;
/// iPhone: повторяется с мелодией из файла `sound`, пока звонят).
Future<void> phoneCallIncoming(String id, String name, {String sound = ''}) =>
    _native('callIncoming', {'id': id, 'name': name, 'sound': sound});

/// Идёт разговор: Android — служба получает тип «звонок» и «микрофон», в шторке «Идёт звонок»;
/// iPhone — звуком управляет WebRTC.
Future<void> phoneCallOngoing(String id, String name) => _native('callOngoing', {'id': id, 'name': name});

/// Звонок завершён: убрать уведомления звонка; `missed` — показать «пропущенный».
Future<void> phoneCallEnded(String id, String name, {bool missed = false}) =>
    _native('callEnded', {'id': id, 'name': name, 'missed': missed});

/// Новое сообщение, пока приложение не на экране (без текста — только от кого).
Future<void> phoneMessageNotify(String chat, String name) => _native('messageNotify', {'chat': chat, 'name': name});

/// Экран звонка (Android — поверх блокировки) и датчик приближения (гасит экран у уха).
Future<void> phoneCallScreen(bool on, {bool proximity = false}) =>
    _native('callScreen', {'on': on, 'proximity': proximity});

/// Разрешение на микрофон (запрашивается при первом звонке; на iPhone — системой при первом звонке).
Future<bool> ensureMicPermission() async {
  if (!Platform.isAndroid) return true;
  return await _native<bool>('requestPermission', {'name': 'mic'}) ?? false;
}

/// Состояние разрешений для раздела настроек (true — всё хорошо): notifications; на Android ещё full_screen и
/// battery.
Future<Map<String, bool>> phonePermissions() async {
  final m = await _native<Map>('permissions');
  return {for (final e in (m ?? const {}).entries) '${e.key}': e.value == true};
}

/// Запросить разрешение или открыть нужный экран настроек: notifications, full_screen, battery.
Future<void> phoneFix(String what) => _native('fix', {'what': what});
