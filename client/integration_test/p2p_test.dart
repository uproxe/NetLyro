// Сквозная проверка приложения: настоящий движок через dart:ffi, соединения через flutter_webrtc
// (libwebrtc), настоящий сервер и собеседник — тестовый клиент netlyro-peer (webrtc-rs).
//
// Параметры — через --dart-define: SERVER, FP, READY (файл-сигнал «bob готов»), EXPECT_SHA (SHA-256
// файла, который пришлёт собеседник), RESULT (куда записать итог), NETLYRO_FFI (путь к библиотеке),
// CALL=false — без звонка (на машинах сборки Windows и macOS нет звуковых устройств). Путь без «/» в начале —
// внутри временной папки приложения (на Android и iOS ход и итог испытания идут в журнал flutter test).

import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:math';
import 'dart:typed_data';

import 'package:crypto/crypto.dart' as crypto;
import 'package:image/image.dart' as img;
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';
import 'package:integration_test/integration_test.dart';
import 'package:netlyro/core/bridge.dart';
import 'package:netlyro/core/platform.dart';
import 'package:netlyro/core/rtc.dart';

const server = String.fromEnvironment('SERVER');
const fp = String.fromEnvironment('FP');
const readyFile = String.fromEnvironment('READY');
const expectSha = String.fromEnvironment('EXPECT_SHA');
const resultFile = String.fromEnvironment('RESULT');
const stepsFile = String.fromEnvironment('STEPS');
const withCall = bool.fromEnvironment('CALL', defaultValue: true);

/// Путь файла обмена с машиной сборки: относительный — внутри временной папки приложения.
File hostFile(String p) => File(p.startsWith('/') || p.contains(':') ? p : '${Directory.systemTemp.path}/$p');

/// Ход испытания — в файл (вывод приложения при `flutter test -d linux` не всегда виден).
void step(String s) {
  final line = '${DateTime.now().toIso8601String()} $s\n';
  stderr.write(line);
  // на Android stderr приложения не виден — ход испытания идёт в журнал flutter test через print
  if (Platform.isAndroid || Platform.isIOS) print('NETLYRO-STEP $s'); // ignore: avoid_print
  if (stepsFile.isNotEmpty) hostFile(stepsFile).writeAsStringSync(line, mode: FileMode.append, flush: true);
}

Future<T> waitFor<T>(String what, Future<T?> Function() f, {Duration limit = const Duration(seconds: 240)}) async {
  final until = DateTime.now().add(limit);
  while (DateTime.now().isBefore(until)) {
    final v = await f();
    if (v != null) return v;
    await Future<void>.delayed(const Duration(milliseconds: 300));
  }
  throw TimeoutException('не дождался: $what');
}

Future<String> sha256(String path) async =>
    (await crypto.sha256.bind(File(path).openRead()).first).toString();

void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();

  testWidgets('приложение ↔ тестовый клиент: сообщения, файл и звонок через libwebrtc', (tester) async {
    // Сначала — сам flutter_webrtc, без движка: фабрика соединений, соединение, канал.
    step('проба: соединение без серверов ICE');
    final probe = await createPeerConnection({'iceServers': [], 'sdpSemantics': 'unified-plan'});
    step('проба: соединение создано');
    final ch = await probe.createDataChannel('msg', RTCDataChannelInit()
      ..ordered = true
      ..id = -1);
    step('проба: канал создан (${ch.label})');
    final sdp = await probe.createOffer({});
    await probe.setLocalDescription(sdp);
    step('проба: предложение ${sdp.sdp?.length ?? 0} байт');
    await probe.close();
    step('проба: с сервером STUN');
    final probe2 = await createPeerConnection({
      'iceServers': [
        {'urls': ['stun:$server']},
      ],
      'iceTransportPolicy': 'all',
      'sdpSemantics': 'unified-plan',
    });
    await probe2.close();
    step('проба пройдена');

    // Компьютер: окно, значок в трее (строке меню) и уведомления — код runner'а (platform/*/netlyro_desktop*,
    // MainFlutterWindow.swift). Канал отвечает, ничего не падает; крестик здесь не трогаем.
    if (Platform.isWindows || Platform.isMacOS || Platform.isLinux) {
      const desktop = MethodChannel('netlyro/desktop');
      final tray = await desktop.invokeMethod<Object>(
          'setup', {'close_to_tray': false, 'tip': 'NetLyro', 'open': 'Открыть NetLyro', 'quit': 'Выйти'});
      expect(tray, anyOf(isTrue, isFalse, 'ok', 'no-host', 'no-lib'), reason: 'ответ setup');
      expect(await desktop.invokeMethod<bool>('active'), isA<bool>(), reason: 'ответ active');
      step('компьютер: значок — $tray, окно отвечает');
    }

    final dir = await Directory.systemTemp.createTemp('netlyro-e2e-');
    // Android: принятые файлы — туда же, куда в приложении: «Загрузки/NetLyro» (с 1.7.1), их открывают
    // другие приложения. Остальные системы — во временную папку.
    final downloads = Platform.isAndroid ? await defaultDownloadDir() : '${dir.path}/dl';
    step('папка для принятых файлов: $downloads');
    final e = Engine.I;
    e.rtc = RtcHost(e);
    RtcHost.trace = step;
    // Ход соединения — в журнал испытания.
    final sub = e.events.where((v) => v['e'] == 'peer' || v['e'] == 'sync').listen((v) {
      step('событие: ${jsonEncode(v)}');
    });
    step('запуск движка');
    e.start({
      'data_dir': '${dir.path}/data',
      'download_dir': downloads,
      'device_name': 'приложение в CI',
      'platform': Platform.operatingSystem,
      'key': {'type': 'passphrase', 'value': 'пароль базы для испытания'},
    });
    step('регистрация bob');
    await e.req('account.create', {'server': server, 'fp': fp, 'login': 'bob', 'password': 'пароль-испытания'});
    await waitFor('связь с сервером', () async => (await e.reqMap('state'))['connected'] == true ? true : null);
    await hostFile(readyFile).writeAsString('ok');
    step('связь есть, bob готов');

    await waitFor('контакт alice', () async {
      try {
        return await e.reqMap('contacts.add', {'login': 'alice'});
      } catch (_) {
        return null;
      }
    });
    step('контакт alice добавлен');
    for (var i = 1; i <= 3; i++) {
      await e.req('messages.send', {'chat': 'alice', 'text': 'из приложения $i'});
    }

    Future<List<Map<String, dynamic>>> msgs() => e.reqList('messages.list', {'chat': 'alice', 'limit': 100});

    // Файл от alice: принять и дождаться проверки.
    final offer = await waitFor('предложение файла', () async {
      final m = (await msgs()).where((m) => m['kind'] == 'file' && m['outgoing'] == false).toList();
      return m.isEmpty ? null : m.first;
    });
    step('предложение файла получено');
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
    step('файл принят за $secs с');
    final path = '${done['file']['path']}';
    expect(await sha256(path), expectSha, reason: 'SHA-256 принятого файла');
    if (Platform.isAndroid) {
      expect(downloads, endsWith('/Download/NetLyro'), reason: 'Android 11+: общая папка «Загрузки»');
      expect(path, startsWith('$downloads/'), reason: 'файл в «Загрузках»');
      final uri = await const MethodChannel('netlyro/platform').invokeMethod<String>('fileUri', {'path': path});
      expect(uri, startsWith('content://'), reason: 'адрес файла для других приложений');
      step('Android: файл в «Загрузках» ($path), другим приложениям — $uri');
    }

    // Файл от приложения: канал файла открывает само приложение, когда соединение уже есть. В 1.4.0 libwebrtc
    // успевал открыть такой канал раньше, чем flutter_webrtc подписывался на его события, — файлы с телефона и
    // компьютера не уходили. Собеседник принимает файл и проверяет SHA-256, приложение видит «доставлен».
    final rnd = Random(7);
    final bytes = Uint8List(3 * 1024 * 1024);
    for (var i = 0; i < bytes.length; i++) {
      bytes[i] = rnd.nextInt(256);
    }
    final out = File('${Directory.systemTemp.path}/netlyro-e2e-from-app.bin');
    await out.writeAsBytes(bytes, flush: true);
    final t2 = DateTime.now();
    await e.req('files.send', {'chat': 'alice', 'path': out.path});
    await waitFor('файл приложения доставлен', () async {
      final m = (await msgs()).where((m) => m['kind'] == 'file' && m['outgoing'] == true).toList();
      if (m.isEmpty) return null;
      final f = m.last['file'];
      if (['failed', 'cancelled', 'rejected'].contains(f['state'])) {
        throw StateError('файл приложения: ${f['state']} ${f['error']}');
      }
      return f['state'] == 'done' ? m.last : null;
    }, limit: const Duration(seconds: 120));
    final sentSecs = DateTime.now().difference(t2).inMilliseconds / 1000;
    step('файл 3 МБ от приложения доставлен за $sentSecs с');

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
    step('сообщения получены и доставлены');

    // Избранное: заметка с правкой и сохранённое сообщение alice; первым в списке чатов.
    final note = await e.reqMap('messages.send', {'chat': '@saved', 'text': 'заметка'});
    await e.req('messages.edit', {'id': note['id'], 'text': 'заметка (изменена)'});
    await e.req('messages.save', {'id': incoming.first['id']});
    final notes = await e.reqList('messages.list', {'chat': '@saved', 'limit': 10});
    expect(notes.length, 2, reason: 'заметок в Избранном');
    expect(notes.any((m) => m['text'] == 'заметка (изменена)' && m['edited'] == true), isTrue, reason: 'правка заметки');
    expect(notes.any((m) => m['sender'] == 'alice' && m['text'] == incoming.first['text']), isTrue,
        reason: 'сохранённое от alice');
    final chats = await e.reqList('chats.list');
    expect(chats.first['saved'], isTrue, reason: 'Избранное первым в списке чатов');
    step('Избранное: заметка, правка и сохранённое сообщение');

    // Избранное: принятый файл — копией на устройство (зашифрованной), затем расшифровать и сверить.
    final t1 = DateTime.now();
    await e.req('messages.save', {'id': offer['id']});
    final savedFile = await waitFor('файл в Избранном', () async {
      final m = (await e.reqList('messages.list', {'chat': '@saved', 'limit': 20}))
          .where((m) => m['kind'] == 'file' && m['file']['state'] == 'done')
          .toList();
      return m.isEmpty ? null : m.first;
    });
    final exported = e.events
        .firstWhere((v) => (v['e'] == 'file.exported' || v['e'] == 'file.error') && v['id'] == savedFile['file']['id'])
        .timeout(const Duration(minutes: 5));
    await e.req('files.export', {'id': savedFile['file']['id'], 'purpose': 'save'});
    final ex = await exported;
    expect(ex['e'], 'file.exported', reason: 'расшифровка файла Избранного: ${ex['message']}');
    expect(await sha256('${ex['path']}'), expectSha, reason: 'SHA-256 файла из Избранного');
    final storage = await e.reqMap('storage.info');
    expect(storage['saved_files'], 1, reason: 'место Избранного на устройстве');
    step('Избранное: файл ${DateTime.now().difference(t1).inMilliseconds / 1000} с — копия, расшифровка, SHA-256 совпал');

    // Своё фото: JPEG от библиотеки приложения — ядро принимает, отпечаток появляется.
    final jpg = img.encodeJpg(img.Image(width: 32, height: 32), quality: 80);
    await e.req('profile.avatar', {'data': base64Encode(jpg)});
    final me = await e.reqMap('state');
    expect('${me['account']['avatar']}', isNotEmpty, reason: 'отпечаток своей аватарки');
    final av = await e.reqMap('avatars.get', {'login': 'bob'});
    expect(base64Decode('${av['data']}'), jpg, reason: 'своя аватарка из ядра');
    step('аватарка поставлена');
    final conns = await e.reqList('debug.connections');

    final result = <String, dynamic>{
      'ok': true,
      'platform': Platform.operatingSystem,
      'file_mb': size / 1048576,
      'file_seconds': secs,
      'mbit_s': size * 8 / 1e6 / secs,
      'sent_file_seconds': sentSecs,
      'received_messages': incoming.length,
      'delivered_messages': delivered.length,
      'notes': notes.length,
      'saved_file_sha_ok': true,
      'avatar': '${me['account']['avatar']}',
      'connections': conns,
    };
    if (withCall) result['call'] = await callAlice(e);
    await hostFile(resultFile).writeAsString(const JsonEncoder.withIndent('  ').convert(result));
    print('NETLYRO-RESULT ${jsonEncode(result)}'); // ignore: avoid_print
    // Даём собеседнику получить последние подтверждения.
    await Future<void>.delayed(const Duration(seconds: 4));
    await sub.cancel();
    e.stop();
    step('готово');
  }, timeout: const Timeout(Duration(minutes: 8)));
}

/// Звонок: приложение звонит alice (тестовый клиент отвечает), 6 секунд разговора. «Микрофон» в CI —
/// синусоида PulseAudio, звук собеседника уходит в «пустой» выход.
Future<Map<String, dynamic>> callAlice(Engine e) async {
  final calls = <Map<String, dynamic>>[];
  final csub = e.on('call').listen((v) {
    final c = ((v['call'] as Map?) ?? const {}).cast<String, dynamic>();
    calls.add(c);
    step('звонок: ${c['state']} ${c['result'] ?? ''} через сервер: ${c['relay']}');
  });
  final tCall = DateTime.now();
  await waitFor('вызов', () async {
    try {
      return await e.reqMap('call.start', {'chat': 'alice'});
    } catch (err) {
      step('call.start: $err');
      return null;
    }
  }, limit: const Duration(seconds: 60));
  final active = await waitFor('разговор', () async {
    final ended = calls.where((c) => c['state'] == 'ended');
    if (ended.isNotEmpty) throw StateError('звонок завершился раньше разговора: ${ended.first}');
    final a = calls.where((c) => c['state'] == 'active');
    return a.isEmpty ? null : a.first;
  }, limit: const Duration(seconds: 60));
  final callSetup = DateTime.now().difference(tCall).inMilliseconds;
  step('разговор начался через $callSetup мс');
  await Future<void>.delayed(const Duration(seconds: 6));
  final audio = await (e.rtc! as RtcHost).audioStats();
  step('звук: $audio');
  await e.req('call.hangup', {'id': active['id']});
  final ended = await waitFor('конец звонка', () async {
    final x = calls.where((c) => c['state'] == 'ended');
    return x.isEmpty ? null : x.first;
  }, limit: const Duration(seconds: 30));
  await csub.cancel();
  expect(ended['result'], 'answered', reason: 'итог звонка');
  expect((audio['rx_packets'] ?? 0) > 150, true, reason: 'звук от собеседника: $audio');
  // Источник-синусоида PulseAudio на машине сборки отдаёт звук неравномерно — пакетов меньше 50 в секунду;
  // важно, что звук идёт (что это не тишина, проверяет тестовый клиент по размеру кадров).
  expect((audio['tx_packets'] ?? 0) > 50, true, reason: 'звук собеседнику: $audio');
  return {
    'setup_ms': callSetup,
    'seconds': ended['seconds'],
    'relay': active['relay'],
    'rx_packets': audio['rx_packets'],
    'tx_packets': audio['tx_packets'],
    'rx_energy': audio['rx_energy'],
  };
}
