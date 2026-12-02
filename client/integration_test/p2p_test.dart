// Сквозная проверка приложения: настоящий движок через dart:ffi, соединения через flutter_webrtc
// (libwebrtc), настоящий сервер и собеседник — тестовый клиент netlyro-peer (webrtc-rs).
//
// Параметры — через --dart-define: SERVER, FP, READY (файл-сигнал «bob готов»), EXPECT_SHA (SHA-256
// файла, который пришлёт собеседник), RESULT (куда записать итог), NETLYRO_FFI (путь к библиотеке).

import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:netlyro/core/bridge.dart';
import 'package:netlyro/core/rtc.dart';

const server = String.fromEnvironment('SERVER');
const fp = String.fromEnvironment('FP');
const readyFile = String.fromEnvironment('READY');
const expectSha = String.fromEnvironment('EXPECT_SHA');
const resultFile = String.fromEnvironment('RESULT');

Future<T> waitFor<T>(String what, Future<T?> Function() f, {Duration limit = const Duration(seconds: 240)}) async {
  final until = DateTime.now().add(limit);
  while (DateTime.now().isBefore(until)) {
    final v = await f();
    if (v != null) return v;
    await Future<void>.delayed(const Duration(milliseconds: 300));
  }
  throw TimeoutException('не дождался: $what');
}

Future<String> sha256(String path) async {
  final r = await Process.run('sha256sum', [path]);
  return '${r.stdout}'.split(' ').first.trim();
}

void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();

  testWidgets('приложение ↔ тестовый клиент: сообщения и файл через libwebrtc', (tester) async {
    final dir = await Directory.systemTemp.createTemp('netlyro-e2e-');
    final e = Engine.I;
    e.rtc = RtcHost(e);
    // Ход соединения — в журнал испытания.
    final sub = e.events.where((v) => v['e'] == 'peer' || v['e'] == 'sync').listen((v) {
      stderr.writeln('событие: ${jsonEncode(v)}');
    });
    e.start({
      'data_dir': '${dir.path}/data',
      'download_dir': '${dir.path}/dl',
      'device_name': 'приложение в CI',
      'platform': 'linux',
      'key': {'type': 'passphrase', 'value': 'пароль базы для испытания'},
    });
    await e.req('account.create', {'server': server, 'fp': fp, 'login': 'bob', 'password': 'пароль-испытания'});
    await waitFor('связь с сервером', () async => (await e.reqMap('state'))['connected'] == true ? true : null);
    await File(readyFile).writeAsString('ok');

    await waitFor('контакт alice', () async {
      try {
        return await e.reqMap('contacts.add', {'login': 'alice'});
      } catch (_) {
        return null;
      }
    });
    for (var i = 1; i <= 3; i++) {
      await e.req('messages.send', {'chat': 'alice', 'text': 'из приложения $i'});
    }

    Future<List<Map<String, dynamic>>> msgs() => e.reqList('messages.list', {'chat': 'alice', 'limit': 100});

    // Файл от alice: принять и дождаться проверки.
    final offer = await waitFor('предложение файла', () async {
      final m = (await msgs()).where((m) => m['kind'] == 'file' && m['outgoing'] == false).toList();
      return m.isEmpty ? null : m.first;
    });
    final fileId = offer['file']['id'];
    final size = (offer['file']['size'] as num).toInt();
    final t0 = DateTime.now();
    await e.req('files.accept', {'id': fileId});
    final done = await waitFor('файл принят и проверен', () async {
      final m = (await msgs()).firstWhere((m) => m['id'] == offer['id']);
      final st = m['file']['state'];
      if (st == 'failed' || st == 'cancelled') throw StateError('файл: $st ${m['file']['error']}');
      return st == 'done' ? m : null;
    });
    final secs = DateTime.now().difference(t0).inMilliseconds / 1000;
    final path = '${done['file']['path']}';
    expect(await sha256(path), expectSha, reason: 'SHA-256 принятого файла');

    final incoming = await waitFor('2 сообщения от alice', () async {
      final m = (await msgs()).where((m) => m['kind'] == 'text' && m['outgoing'] == false).toList();
      return m.length >= 2 ? m : null;
    });
    final delivered = await waitFor('3 сообщения доставлены', () async {
      final m = (await msgs())
          .where((m) => m['outgoing'] == true && ['delivered', 'read'].contains(m['status']))
          .toList();
      return m.length >= 3 ? m : null;
    });
    final conns = await e.reqList('debug.connections');

    final result = {
      'ok': true,
      'file_mb': size / 1048576,
      'file_seconds': secs,
      'mbit_s': size * 8 / 1e6 / secs,
      'received_messages': incoming.length,
      'delivered_messages': delivered.length,
      'connections': conns,
    };
    await File(resultFile).writeAsString(const JsonEncoder.withIndent('  ').convert(result));
    // Даём собеседнику получить последние подтверждения.
    await Future<void>.delayed(const Duration(seconds: 4));
    await sub.cancel();
    e.stop();
  }, timeout: const Timeout(Duration(minutes: 6)));
}
