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
  return 'linux';
}

String platformTitle(String p) => switch (p) {
      'android' => 'Android',
      'windows' => 'Windows',
      'macos' => 'macOS',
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
  base = await getDownloadsDirectory();
  base ??= await getApplicationDocumentsDirectory();
  return '${base.path}${Platform.pathSeparator}NetLyro';
}

String deviceName() {
  if (Platform.isAndroid) return 'Android';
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
