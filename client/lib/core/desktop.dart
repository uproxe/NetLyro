// Компьютер: значок в трее (Windows, Linux) или в строке меню (macOS), «крестик — свернуть» (NetLyro остаётся на
// связи), уведомления о сообщениях и звонках, запуск при входе в систему, файлы, перетащенные в окно. Окно, значок и уведомления — в
// platform/windows/netlyro_desktop.h, platform/linux/netlyro_desktop.h и platform/macos/MainFlutterWindow.swift;
// канал netlyro/desktop. Настройки свои у каждого устройства — файл desktop.json рядом с базой.

import 'dart:convert';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

import 'desktop_entry.dart';

class Desktop {
  Desktop._();

  static const _channel = MethodChannel('netlyro/desktop');

  static bool get supported => Platform.isWindows || Platform.isMacOS || Platform.isLinux;

  /// Значок есть. На Linux его может не быть: в оболочке нет области значков (GNOME без расширения
  /// AppIndicator) или нет библиотеки libayatana-appindicator3 — тогда крестик закрывает программу.
  static bool trayAvailable = false;

  /// Почему значка нет (Linux): no-host — нет области значков, no-lib — нет библиотеки.
  static String trayProblem = '';

  /// Крестик прячет окно (по умолчанию — да, как у Telegram).
  static bool closeToTray = true;

  /// Уведомления о сообщениях, когда окно свёрнуто или не в фокусе.
  static bool notifications = true;

  /// Щелчок по уведомлению: открыть этот чат.
  static void Function(String chat)? onOpen;

  /// Над окном держат перетаскиваемые файлы (чат показывает «Отпустите, чтобы отправить»).
  static final dragging = ValueNotifier<bool>(false);

  /// Кто принимает брошенные в окно файлы: открытые чаты, последний — верхний экран. Обработчик возвращает
  /// false, если его экран сейчас не на виду.
  static final _dropTargets = <bool Function(List<String> paths)>[];

  /// Файлы бросили, а чата на экране нет.
  static void Function()? onDropNowhere;

  static void addDropTarget(bool Function(List<String> paths) f) => _dropTargets.add(f);

  static void removeDropTarget(bool Function(List<String> paths) f) => _dropTargets.remove(f);

  static void _dropped(List<String> paths) {
    if (paths.isEmpty) return;
    for (final f in _dropTargets.reversed.toList()) {
      if (f(paths)) return;
    }
    onDropNowhere?.call();
  }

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
      switch (call.method) {
        case 'open':
          final chat = '${(call.arguments as Map?)?['chat'] ?? ''}';
          onOpen?.call(chat);
        case 'dragEnter':
          dragging.value = true;
        case 'dragLeave':
          dragging.value = false;
        case 'drop':
          dragging.value = false;
          final list = (call.arguments as Map?)?['paths'] as List? ?? const [];
          _dropped([for (final p in list) if ('$p'.isNotEmpty) '$p']);
      }
      return null;
    });
    await _setup();
  }

  static Future<void> _setup() async {
    final r = await _invoke<Object>('setup', {
      'close_to_tray': closeToTray,
      'tip': 'NetLyro',
      'open': 'Открыть NetLyro',
      'quit': Platform.isMacOS ? 'Выйти из NetLyro' : 'Выйти',
      if (Platform.isLinux) 'icon': _linuxIcon(),
    });
    trayAvailable = r == true || r == 'ok';
    trayProblem = r is String && r != 'ok' ? r : '';
  }

  /// Значок для трея и уведомлений на Linux: файл рядом с программой (архив), из пакета .deb или имя
  /// значка (Flatpak — его значок виден системе по имени).
  static String _linuxIcon() {
    if (Platform.environment['FLATPAK_ID'] != null) return appId;
    final local = File('${File(Platform.resolvedExecutable).parent.path}/netlyro.png');
    if (local.existsSync()) return local.path;
    const deb = '/usr/share/icons/hicolor/512x512/apps/netlyro.png';
    if (File(deb).existsSync()) return deb;
    return appId;
  }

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

  /// Уведомление системы. Текста сообщения в нём нет — только от кого (как на телефоне).
  static Future<void> notify(String title, String body, {String chat = ''}) async {
    if (!notifications) return;
    await _invoke<void>('notify', {'title': title, 'body': body, 'chat': chat});
  }

  /// Показать окно (например, входящий звонок, пока окно спрятано).
  static Future<void> show() => _invoke<void>('show');

  // ----- запуск при входе в систему (свёрнутым) -----
  // Windows — значение в HKCU\…\Run; macOS — пункт входа (SMAppService, macOS 13+); Linux — ярлык в
  // ~/.config/autostart (у Flatpak — через `flatpak run`).

  static const _runKey = r'HKCU\Software\Microsoft\Windows\CurrentVersion\Run';

  static String get _linuxAutostart {
    final home = Platform.environment['HOME'] ?? '';
    // В Flatpak XDG_CONFIG_HOME — своя папка песочницы; автозапуск — в настоящей ~/.config (разрешение есть).
    final xdg = Platform.environment['XDG_CONFIG_HOME'] ?? '';
    final config = xdg.isNotEmpty && Platform.environment['FLATPAK_ID'] == null ? xdg : '$home/.config';
    return '$config/autostart/$appId.desktop';
  }

  static Future<bool> autostart() async {
    try {
      if (Platform.isWindows) {
        final r = await Process.run('reg', ['query', _runKey, '/v', 'NetLyro']);
        return r.exitCode == 0;
      }
      if (Platform.isMacOS) return (await _invoke<bool>('autostart')) ?? false;
      if (Platform.isLinux) return File(_linuxAutostart).existsSync();
    } catch (_) {}
    return false;
  }

  static Future<bool> setAutostart(bool on) async {
    try {
      if (Platform.isWindows) {
        final args = on
            ? ['add', _runKey, '/v', 'NetLyro', '/t', 'REG_SZ', '/d', '"${Platform.resolvedExecutable}" --minimized', '/f']
            : ['delete', _runKey, '/v', 'NetLyro', '/f'];
        final r = await Process.run('reg', args);
        return r.exitCode == 0;
      }
      if (Platform.isMacOS) return (await _invoke<bool>('setAutostart', {'on': on})) ?? false;
      if (Platform.isLinux) {
        final f = File(_linuxAutostart);
        if (!on) {
          if (f.existsSync()) await f.delete();
          return true;
        }
        final flatpak = Platform.environment['FLATPAK_ID'];
        final exec = flatpak != null ? 'flatpak run $flatpak' : desktopExecQuote(Platform.resolvedExecutable);
        await f.parent.create(recursive: true);
        await f.writeAsString('[Desktop Entry]\n'
            'Type=Application\n'
            'Name=NetLyro\n'
            'Comment=Приватный мессенджер со звонками\n'
            'Exec=$exec --minimized\n'
            'Icon=${_linuxIcon()}\n'
            'Terminal=false\n'
            'X-GNOME-Autostart-enabled=true\n');
        return true;
      }
    } catch (_) {}
    return false;
  }
}
