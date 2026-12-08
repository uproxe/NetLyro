// Компьютер с Windows: значок в области уведомлений (трее), «крестик — свернуть в трей» (NetLyro остаётся на
// связи), уведомления о сообщениях и звонках, запуск вместе с Windows. Окно, значок и уведомления — в
// platform/windows/netlyro_desktop.h, канал netlyro/desktop. Настройки свои у каждого устройства — файл
// desktop.json рядом с базой.

import 'dart:convert';
import 'dart:io';

import 'package:flutter/services.dart';

class Desktop {
  Desktop._();

  static const _channel = MethodChannel('netlyro/desktop');

  /// Значок в трее и уведомления пока есть только на Windows.
  static bool get supported => Platform.isWindows;

  /// Крестик прячет окно в трей (по умолчанию — да, как у Telegram).
  static bool closeToTray = true;

  /// Уведомления о сообщениях, когда окно свёрнуто или не в фокусе.
  static bool notifications = true;

  /// Щелчок по уведомлению: открыть этот чат.
  static void Function(String chat)? onOpen;

  static File? _file;

  static Future<void> load(String dataDir) async {
    if (!supported) return;
    _file = File('$dataDir${Platform.pathSeparator}desktop.json');
    try {
      final m = jsonDecode(await _file!.readAsString()) as Map<String, dynamic>;
      closeToTray = m['close_to_tray'] != false;
      notifications = m['notifications'] != false;
    } catch (_) {
      // файла ещё нет — всё включено
    }
    _channel.setMethodCallHandler((call) async {
      if (call.method == 'open') {
        final chat = '${(call.arguments as Map?)?['chat'] ?? ''}';
        onOpen?.call(chat);
      }
      return null;
    });
    await _setup();
  }

  static Future<void> _setup() => _invoke<bool>('setup', {
        'close_to_tray': closeToTray,
        'tip': 'NetLyro',
        'open': 'Открыть NetLyro',
        'quit': 'Выйти',
      });

  static Future<void> _save() async {
    try {
      await _file?.writeAsString(jsonEncode({'close_to_tray': closeToTray, 'notifications': notifications}));
    } catch (_) {}
  }

  static Future<T?> _invoke<T>(String method, [Map<String, dynamic>? args]) async {
    if (!supported) return null;
    try {
      return await _channel.invokeMethod<T>(method, args);
    } catch (_) {
      return null;
    }
  }

  static Future<void> setCloseToTray(bool v) async {
    closeToTray = v;
    await _save();
    await _setup();
  }

  static Future<void> setNotifications(bool v) async {
    notifications = v;
    await _save();
  }

  /// Окно на экране и в фокусе (тогда уведомление не нужно — хватит подсказки в окне).
  static Future<bool> active() async => (await _invoke<bool>('active')) ?? true;

  /// Уведомление Windows. Текста сообщения в нём нет — только от кого (как на телефоне).
  static Future<void> notify(String title, String body, {String chat = ''}) async {
    if (!notifications) return;
    await _invoke<void>('notify', {'title': title, 'body': body, 'chat': chat});
  }

  /// Показать окно (например, входящий звонок, пока окно в трее).
  static Future<void> show() => _invoke<void>('show');

  // ----- запуск вместе с Windows: значение в HKCU\…\Run, программа стартует свёрнутой в трей -----

  static const _runKey = r'HKCU\Software\Microsoft\Windows\CurrentVersion\Run';

  static Future<bool> autostart() async {
    if (!supported) return false;
    try {
      final r = await Process.run('reg', ['query', _runKey, '/v', 'NetLyro']);
      return r.exitCode == 0;
    } catch (_) {
      return false;
    }
  }

  static Future<bool> setAutostart(bool on) async {
    if (!supported) return false;
    final args = on
        ? ['add', _runKey, '/v', 'NetLyro', '/t', 'REG_SZ', '/d', '"${Platform.resolvedExecutable}" --minimized', '/f']
        : ['delete', _runKey, '/v', 'NetLyro', '/f'];
    try {
      final r = await Process.run('reg', args);
      return r.exitCode == 0;
    } catch (_) {
      return false;
    }
  }
}
