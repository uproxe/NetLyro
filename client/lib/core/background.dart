// iPhone: «Работа в фоне». Push-уведомления Apple бесплатной подписи недоступны, поэтому, пока настройка включена,
// свёрнутое приложение не засыпает (играет тишину, не перебивая музыку) и остаётся на связи с сервером, а о
// сообщениях и звонках сообщают обычные уведомления. Настройка своя у каждого устройства — файл рядом с базой.

import 'dart:convert';
import 'dart:io';

import 'platform.dart';

class Background {
  Background._();

  /// Включена (по умолчанию — да: без неё свёрнутый NetLyro на iPhone ничего не получает).
  static bool on = true;

  static File? _file;

  static Future<void> load(String dataDir) async {
    _file = File('$dataDir${Platform.pathSeparator}background.json');
    try {
      final m = jsonDecode(await _file!.readAsString()) as Map<String, dynamic>;
      on = m['ios'] != false;
    } catch (_) {
      // файла ещё нет — включена
    }
  }

  static Future<void> set(bool v) async {
    on = v;
    try {
      await _file?.writeAsString(jsonEncode({'ios': on}));
    } catch (_) {}
    await iosBackground(on);
  }

  /// Вход выполнен: спросить разрешение на уведомления (один раз) и включить работу в фоне, если она нужна.
  static Future<void> start() async {
    if (!Platform.isIOS) return;
    await iosBackground(on);
    await iosAskNotifications(); // ждёт ответа на вопрос системы
  }

  /// Аккаунта на устройстве больше нет — держать связь незачем.
  static Future<void> stop() => iosBackground(false);
}
