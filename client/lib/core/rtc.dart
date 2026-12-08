// Хозяин WebRTC для движка: выполняет команды движка через flutter_webrtc (libwebrtc) и
// сообщает ему о событиях соединений и каналов. Решения (с кем соединяться, что отправлять,
// шифрование) принимает движок.

import 'dart:async';
import 'dart:typed_data';

import 'package:flutter_webrtc/flutter_webrtc.dart';

import 'audio.dart';
import 'bridge.dart';

/// Пауза отправки, пока в канале больше 1 МиБ, — до 256 КиБ.
const _bufferHigh = 1024 * 1024;
const _bufferLow = 256 * 1024;

class _Channel {
  _Channel(this.dc);
  final RTCDataChannel dc;
  bool open = false;
  bool closed = false;
  final List<Completer<void>> waiters = [];
  Future<void> chain = Future.value();
  // Отметить открытым (с событием движку) — см. _openChannel.
  void Function() markOpen = () {};
}

class _Pc {
  _Pc(this.pc);
  final RTCPeerConnection pc;
  final Map<String, _Channel> channels = {};

  /// Соединение звонка: микрофон (звук собеседника libwebrtc воспроизводит сам).
  bool call = false;
  MediaStream? mic;
}

String _candidateType(String? c) {
  if (c == null) return '?';
  final f = c.split(' ');
  final i = f.indexOf('typ');
  return i >= 0 && i + 1 < f.length ? f[i + 1] : '?';
}

/// Надёжный упорядоченный канал; номер (SID) выбирает libwebrtc. По умолчанию flutter_webrtc передаёт
/// номер 0 — у нескольких каналов одного соединения он бы совпал.
RTCDataChannelInit _channelInit() => RTCDataChannelInit()
  ..ordered = true
  ..id = -1;

class RtcHost implements RtcCommands {
  RtcHost(this.e);
  final Engine e;
  final Map<String, _Pc> _pcs = {};

  /// Журнал команд (для испытаний и отладки).
  static void Function(String)? trace;

  void _event(String ev, String conn, [Map<String, dynamic> extra = const {}]) {
    if (ev != 'binary') trace?.call('rtc событие $ev $conn ${extra['state'] ?? extra['label'] ?? ''}');
    e.postJson({'t': 'rtc.event', 'ev': ev, 'conn': conn, ...extra});
  }

  @override
  void handle(Map<String, dynamic> cmd, Uint8List data) {
    _run(cmd, data);
  }

  Future<void> _run(Map<String, dynamic> cmd, Uint8List data) async {
    final id = cmd['id'];
    final conn = '${cmd['conn'] ?? ''}';
    final label = '${cmd['label'] ?? ''}';
    final op = cmd['op'];
    if (op != 'send_binary') trace?.call('rtc → $op $conn $label');
    try {
      Object? ok;
      switch (op) {
        case 'create':
          await _create(conn, (cmd['ice'] as List?) ?? const [], cmd['relay_only'] == true);
        case 'offer':
          ok = {'sdp': await _offer(conn)};
        case 'answer':
          ok = {'sdp': await _answer(conn, '${cmd['sdp']}')};
        case 'set_answer':
          await _pc(conn).pc.setRemoteDescription(RTCSessionDescription('${cmd['sdp']}', 'answer'));
        case 'add_candidate':
          final c = (cmd['candidate'] as Map?) ?? const {};
          await _pc(conn).pc.addCandidate(
                RTCIceCandidate(c['candidate'] as String?, c['sdpMid'] as String?, (c['sdpMLineIndex'] as num?)?.toInt()),
              );
        case 'open_channel':
          await _openChannel(conn, label);
        case 'send_text':
          await _channel(conn, label).dc.send(RTCDataChannelMessage('${cmd['text']}'));
        case 'send_binary':
          await _sendBinary(_channel(conn, label), data);
        case 'close_channel':
          final ch = _pcs[conn]?.channels.remove(label);
          await ch?.dc.close();
        case 'close':
          await _close(conn);
        case 'create_call':
          await _createCall(conn, (cmd['ice'] as List?) ?? const [], cmd['relay_only'] == true);
        case 'set_muted':
          for (final t in _pc(conn).mic?.getAudioTracks() ?? const <MediaStreamTrack>[]) {
            t.enabled = cmd['muted'] != true;
          }
      }
      if (op != 'send_binary') trace?.call('rtc ← $op готово');
      e.postJson({'t': 'rtc.reply', 'id': id, 'ok': ok ?? {}});
    } catch (err) {
      trace?.call('rtc ← $op ошибка: $err');
      e.postJson({'t': 'rtc.reply', 'id': id, 'error': '$err'});
    }
  }

  _Pc _pc(String conn) {
    final p = _pcs[conn];
    if (p == null) throw StateError('нет соединения $conn');
    return p;
  }

  _Channel _channel(String conn, String label) {
    final ch = _pc(conn).channels[label];
    if (ch == null || !ch.open) throw StateError('канал $label не открыт');
    return ch;
  }

  Future<void> _create(String conn, List ice, bool relayOnly) async {
    final servers = ice
        .whereType<Map>()
        .map((s) => {
              'urls': (s['urls'] as List?)?.map((u) => '$u').toList() ?? <String>[],
              if ('${s['username'] ?? ''}'.isNotEmpty) 'username': '${s['username']}',
              if ('${s['credential'] ?? ''}'.isNotEmpty) 'credential': '${s['credential']}',
            })
        .toList();
    final pc = await createPeerConnection({
      'iceServers': servers,
      'iceTransportPolicy': relayOnly ? 'relay' : 'all',
      'sdpSemantics': 'unified-plan',
    });
    final p = _Pc(pc);
    _pcs[conn] = p;
    pc.onIceCandidate = (c) {
      if (c.candidate == null || c.candidate!.isEmpty) return;
      _event('candidate', conn, {
        'candidate': {'candidate': c.candidate, 'sdpMid': c.sdpMid, 'sdpMLineIndex': c.sdpMLineIndex},
      });
    };
    pc.onConnectionState = (s) {
      final st = switch (s) {
        RTCPeerConnectionState.RTCPeerConnectionStateConnected => 'connected',
        RTCPeerConnectionState.RTCPeerConnectionStateDisconnected => 'disconnected',
        RTCPeerConnectionState.RTCPeerConnectionStateFailed => 'failed',
        RTCPeerConnectionState.RTCPeerConnectionStateClosed => 'closed',
        _ => 'connecting',
      };
      if (_pcs[conn]?.pc == pc) _event('state', conn, {'state': st});
    };
    // Запасной источник того же: на некоторых системах состояние соединения приходит позже состояния ICE.
    pc.onIceConnectionState = (s) {
      final st = switch (s) {
        RTCIceConnectionState.RTCIceConnectionStateConnected ||
        RTCIceConnectionState.RTCIceConnectionStateCompleted =>
          'connected',
        RTCIceConnectionState.RTCIceConnectionStateDisconnected => 'disconnected',
        RTCIceConnectionState.RTCIceConnectionStateFailed => 'failed',
        _ => null,
      };
      if (st != null && _pcs[conn]?.pc == pc) _event('state', conn, {'state': st});
    };
    pc.onSelectedCandidatePairChanged = (pair) {
      _event('pair', conn, {
        'local': _candidateType(pair.local.candidate),
        'remote': _candidateType(pair.remote.candidate),
      });
    };
    pc.onDataChannel = (dc) => _adopt(conn, dc.label ?? '', dc);
  }

  /// Канал (свой или открытый собеседником): события — движку.
  _Channel _adopt(String conn, String label, RTCDataChannel dc) {
    final ch = _Channel(dc);
    final p = _pcs[conn];
    if (p == null) {
      dc.close();
      return ch;
    }
    p.channels[label] = ch;
    void opened() {
      if (ch.open) return;
      ch.open = true;
      for (final w in ch.waiters) {
        if (!w.isCompleted) w.complete();
      }
      ch.waiters.clear();
      _event('open', conn, {'label': label});
    }

    ch.markOpen = opened;
    dc.onDataChannelState = (s) {
      if (s == RTCDataChannelState.RTCDataChannelOpen) {
        opened();
      } else if (s == RTCDataChannelState.RTCDataChannelClosed) {
        ch.closed = true;
        if (_pcs[conn]?.channels[label] == ch) _pcs[conn]?.channels.remove(label);
        for (final w in ch.waiters) {
          if (!w.isCompleted) w.completeError(StateError('канал $label закрыт'));
        }
        ch.waiters.clear();
        if (ch.open) {
          ch.open = false;
          _event('closed', conn, {'label': label});
        }
      }
    };
    dc.onMessage = (m) {
      if (m.isBinary) {
        e.postBinary({'t': 'rtc.event', 'ev': 'binary', 'conn': conn, 'label': label}, m.binary);
      } else {
        _event('text', conn, {'label': label, 'text': m.text});
      }
    };
    if (dc.state == RTCDataChannelState.RTCDataChannelOpen) opened();
    return ch;
  }

  /// Соединение звонка: то же, что обычное, плюс дорожка с выбранного микрофона (эхоподавление,
  /// шумоподавление и автоусиление libwebrtc включены по умолчанию).
  Future<void> _createCall(String conn, List ice, bool relayOnly) async {
    await _create(conn, ice, relayOnly);
    final p = _pc(conn);
    p.call = true;
    try {
      await applyAudioInput();
      final mic = await navigator.mediaDevices.getUserMedia(micConstraints());
      p.mic = mic;
      for (final t in mic.getAudioTracks()) {
        await p.pc.addTrack(t, mic);
      }
    } catch (e) {
      await _close(conn);
      throw StateError('микрофон недоступен: $e');
    }
    p.pc.onTrack = (e) {
      trace?.call('звонок $conn: звук собеседника');
      applyAudioOutput();
    };
  }

  /// Счётчики звука звонков (для испытаний): получено и отправлено пакетов, энергия звука.
  Future<Map<String, num>> audioStats() async {
    final out = <String, num>{'rx_packets': 0, 'tx_packets': 0, 'rx_bytes': 0, 'rx_energy': 0};
    for (final p in _pcs.values.where((p) => p.call)) {
      for (final r in await p.pc.getStats()) {
        final v = r.values;
        if (v['kind'] != 'audio' && v['mediaType'] != 'audio') continue;
        num n(String k) => (v[k] is num) ? v[k] as num : num.tryParse('${v[k] ?? 0}') ?? 0;
        if (r.type == 'inbound-rtp') {
          out['rx_packets'] = out['rx_packets']! + n('packetsReceived');
          out['rx_bytes'] = out['rx_bytes']! + n('bytesReceived');
          out['rx_energy'] = out['rx_energy']! + n('totalAudioEnergy');
        } else if (r.type == 'outbound-rtp') {
          out['tx_packets'] = out['tx_packets']! + n('packetsSent');
        }
      }
    }
    return out;
  }

  Future<String> _offer(String conn) async {
    final p = _pc(conn);
    if (!p.call) {
      final dc = await p.pc.createDataChannel('msg', _channelInit());
      _adopt(conn, 'msg', dc);
    }
    final offer = await p.pc.createOffer({});
    await p.pc.setLocalDescription(offer);
    return offer.sdp ?? '';
  }

  Future<String> _answer(String conn, String sdp) async {
    final p = _pc(conn);
    await p.pc.setRemoteDescription(RTCSessionDescription(sdp, 'offer'));
    final answer = await p.pc.createAnswer({});
    await p.pc.setLocalDescription(answer);
    return answer.sdp ?? '';
  }

  Future<void> _openChannel(String conn, String label) async {
    final p = _pc(conn);
    var ch = p.channels[label];
    if (ch != null && ch.open) return;
    if (ch == null) {
      final dc = await p.pc.createDataChannel(label, _channelInit());
      ch = _adopt(conn, label, dc);
      if (ch.open) return;
    }
    final w = Completer<void>();
    ch.waiters.add(w);
    try {
      await w.future.timeout(const Duration(seconds: 1));
    } on TimeoutException {
      // Соединение уже есть (канал msg открыт) — libwebrtc открывает новый канал сразу, ещё внутри
      // createDataChannel, раньше, чем flutter_webrtc подписывается на его события: «открыт» теряется, и канал
      // навсегда числится «подключается» (так не уходил ни один файл с телефона или компьютера, если соединение
      // уже было). Тогда считаем канал открытым; что собеседник его видит, движок узнаёт по file.ready.
      final msg = p.channels['msg'];
      if (!ch.closed && msg != null && msg.open && msg != ch) {
        ch.waiters.remove(w);
        trace?.call('rtc канал $label: событие «открыт» не пришло, соединение есть — считаю открытым');
        e.req('log.add', {'s': 'канал $label: libwebrtc не сообщил об открытии — соединение есть, считаю открытым'})
            .catchError((_) => null);
        ch.markOpen();
        return;
      }
      await w.future.timeout(const Duration(seconds: 19));
    }
  }

  /// Куски файла — строго по порядку и с ожиданием, пока буфер канала не освободится.
  Future<void> _sendBinary(_Channel ch, Uint8List data) {
    final f = ch.chain.then((_) async {
      if ((ch.dc.bufferedAmount ?? 0) > _bufferHigh) {
        while (await ch.dc.getBufferedAmount() > _bufferLow) {
          if (!ch.open) throw StateError('канал закрыт');
          await Future<void>.delayed(const Duration(milliseconds: 4));
        }
      }
      await ch.dc.send(RTCDataChannelMessage.fromBinary(data));
    });
    ch.chain = f.catchError((_) {});
    return f;
  }

  Future<void> _close(String conn) async {
    final p = _pcs.remove(conn);
    if (p == null) return;
    for (final ch in p.channels.values) {
      try {
        await ch.dc.close();
      } catch (_) {}
    }
    // Микрофон выключается сразу, как только звонок закончился.
    for (final t in p.mic?.getTracks() ?? const <MediaStreamTrack>[]) {
      try {
        await t.stop();
      } catch (_) {}
    }
    try {
      await p.mic?.dispose();
    } catch (_) {}
    try {
      await p.pc.close();
      await p.pc.dispose();
    } catch (_) {}
  }
}
