// Мост к настоящему движку: библиотека netlyro_ffi загружается, движок запускается, запросы и ответы
// проходят через dart:ffi. Запускается, если задан путь к библиотеке (NETLYRO_FFI) — в CI на Linux.

import 'dart:async';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:netlyro/core/bridge.dart';

void main() {
  final lib = Platform.environment['NETLYRO_FFI'] ?? '';
  final skip = lib.isEmpty ? 'нет NETLYRO_FFI — библиотека движка не собрана' : null;

  test('движок через dart:ffi', () async {
    final dir = await Directory.systemTemp.createTemp('netlyro-ffi-');
    final e = Engine.I;
    final info = e.start({
      'data_dir': '${dir.path}/data',
      'download_dir': '${dir.path}/dl',
      'device_name': 'тест',
      'platform': 'linux',
      'key': {'type': 'passphrase', 'value': 'пароль-для-испытания'},
      'relay_only': false,
    });
    expect(info['version'], isNotEmpty);

    final st = await e.reqMap('state').timeout(const Duration(seconds: 10));
    expect(st['account'], isNull);
    expect(st['connected'], false);

    final l = await e.reqMap('link.parse', {'url': 'netlyro://join?s=chat.example.org%3A8443&t=abc&fp=XYZ'});
    expect(l['server'], 'chat.example.org:8443');
    expect(l['invite'], 'abc');

    await expectLater(e.req('messages.send', {'chat': 'bob', 'text': 'привет'}), throwsA(isA<EngineError>()));
    await expectLater(
      e.req('server.info', {'server': '127.0.0.1:1'}),
      throwsA(isA<EngineError>().having((x) => x.code, 'code', 'network')),
    );

    // Несколько запросов сразу — ответы находят своих отправителей.
    final many = await Future.wait([for (var i = 0; i < 50; i++) e.reqMap('settings.get')]);
    expect(many.every((s) => '${s['download_dir']}'.endsWith('dl')), isTrue);

    e.stop();
    // Повторный запуск с тем же паролем открывает ту же базу, с неверным — нет.
    await Future<void>.delayed(const Duration(milliseconds: 500));
    expect(
      () => e.start({
        'data_dir': '${dir.path}/data',
        'download_dir': '${dir.path}/dl',
        'device_name': 'тест',
        'platform': 'linux',
        'key': {'type': 'passphrase', 'value': 'не тот пароль'},
      }),
      throwsA(isA<EngineError>()),
    );
    e.start({
      'data_dir': '${dir.path}/data',
      'download_dir': '${dir.path}/dl',
      'device_name': 'тест',
      'platform': 'linux',
      'key': {'type': 'passphrase', 'value': 'пароль-для-испытания'},
    });
    expect((await e.reqMap('state'))['account'], isNull);
    e.stop();
    await dir.delete(recursive: true);
  }, skip: skip);
}
