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
  if (Platform.isAndroid) {
    base = await getExternalStorageDirectory();
    base ??= await getApplicationDocumentsDirectory();
    return '${base.path}/Download';
  }
  if (Platform.isIOS) {
    // папка приложения в «Файлах» (UIFileSharingEnabled): «На iPhone» → NetLyro
    return (await getApplicationDocumentsDirectory()).path;
  }
  base = await getDownloadsDirectory();
  base ??= await getApplicationDocumentsDirectory();
  return '${base.path}${Platform.pathSeparator}NetLyro';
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

// ---------- Android: фоновая служба, звонки, уведомления, разрешения ----------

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

Future<T?> _android<T>(String method, [Map<String, dynamic>? args]) async {
  if (!Platform.isAndroid) return null;
  try {
    return await _channel.invokeMethod<T>(method, args);
  } catch (_) {
    return null;
  }
}

/// Фоновая служба: постоянное соединение с сервером, пока приложение свёрнуто.
Future<void> androidServiceStart() => _android('serviceStart');
Future<void> androidServiceStop() => _android('serviceStop');

/// Мелодия входящего (`ring`), гудки (`ringback`), тишина (`stop`).
Future<void> androidSound(String op) => _android('sound', {'op': op});

/// Входящий звонок в виде системного уведомления (на заблокированном экране — на весь экран).
Future<void> androidCallIncoming(String id, String name) => _android('callIncoming', {'id': id, 'name': name});

/// Идёт разговор: служба получает тип «звонок» и «микрофон», в шторке — «Идёт звонок».
Future<void> androidCallOngoing(String id, String name) => _android('callOngoing', {'id': id, 'name': name});

/// Звонок завершён: убрать уведомления звонка; `missed` — показать «пропущенный».
Future<void> androidCallEnded(String id, String name, {bool missed = false}) =>
    _android('callEnded', {'id': id, 'name': name, 'missed': missed});

/// Новое сообщение, пока приложение не на экране (без текста — только от кого).
Future<void> androidMessageNotify(String chat, String name) => _android('messageNotify', {'chat': chat, 'name': name});

/// Экран звонка поверх блокировки и датчик приближения (гасит экран у уха).
Future<void> androidCallScreen(bool on, {bool proximity = false}) =>
    _android('callScreen', {'on': on, 'proximity': proximity});

/// Разрешение на микрофон (запрашивается при первом звонке).
Future<bool> ensureMicPermission() async {
  if (!Platform.isAndroid) return true;
  return await _android<bool>('requestPermission', {'name': 'mic'}) ?? false;
}

/// Состояние разрешений для раздела настроек: notifications, full_screen, battery (true — всё хорошо).
Future<Map<String, bool>> androidPermissions() async {
  final m = await _android<Map>('permissions');
  return {for (final e in (m ?? const {}).entries) '${e.key}': e.value == true};
}

/// Запросить разрешение или открыть нужный экран настроек: notifications, full_screen, battery.
Future<void> androidFix(String what) => _android('fix', {'what': what});
