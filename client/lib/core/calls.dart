// Звонки в приложении: состояние текущего звонка (его ведёт движок), звонок и гудки, системные
// уведомления Android и громкая связь.

import 'dart:async';
import 'dart:io';

import 'package:flutter/widgets.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart' show Helper;

import 'bridge.dart';
import 'desktop.dart';
import 'platform.dart';
import 'ringer.dart';

class Calls extends ChangeNotifier {
  Calls._();
  static final Calls I = Calls._();

  /// Текущий звонок (как его описывает движок) или null.
  Map<String, dynamic>? call;

  /// Только что завершившийся — экран звонка показывает итог ещё пару секунд.
  Map<String, dynamic>? last;

  bool speaker = false;
  StreamSubscription? _sub;
  AppLifecycleListener? _life;
  Timer? _hide;

  String get state => '${call?['state'] ?? ''}';
  bool get visible => call != null || last != null;

  /// Приложение на экране (иначе телефон показывает входящий системным уведомлением).
  bool get foreground => WidgetsBinding.instance.lifecycleState == AppLifecycleState.resumed;

  /// Подписаться на события движка (один раз после запуска движка).
  void attach() {
    _sub ??= Engine.I.on('call').listen((v) => _on(((v['call'] as Map?) ?? const {}).cast<String, dynamic>()));
    onAndroidCallAction((action, id) {
      switch (action) {
        case 'answer':
          accept(id);
        case 'decline':
          reject(id);
        case 'hangup':
          hangup(id);
      }
    });
    // iPhone: открыли приложение (например, из уведомления), пока звонят, — дальше звонит само приложение.
    if (Platform.isIOS) {
      _life ??= AppLifecycleListener(onResume: () {
        if (state != 'incoming') return;
        iosRingStop();
        Ringer.ring();
      });
    }
    // Звонок мог начаться, пока интерфейса не было (Android: приложение открыли из уведомления).
    Engine.I.req('call.get').then((v) {
      if (v is Map && v.isNotEmpty) _on(v.cast<String, dynamic>());
    }).catchError((_) {});
  }

  String nameOf(Map<String, dynamic> c) {
    final n = '${c['name'] ?? ''}';
    return n.isNotEmpty ? n : '${c['peer'] ?? ''}';
  }

  void _on(Map<String, dynamic> c) {
    final st = '${c['state'] ?? ''}';
    final prev = state;
    final id = '${c['id'] ?? ''}';
    if (st == 'ended') {
      if (call == null && last?['id'] == id) return;
      call = null;
      last = c;
      speaker = false;
      _hide?.cancel();
      _hide = Timer(const Duration(seconds: 2), () {
        last = null;
        notifyListeners();
      });
      Ringer.stop();
      if (isPhone) {
        final missed = c['outgoing'] != true && c['result'] == 'missed' && !foreground;
        phoneCallEnded(id, nameOf(c), missed: missed);
        phoneCallScreen(false);
      }
      notifyListeners();
      return;
    }
    call = c;
    last = null;
    _hide?.cancel();
    if (st != prev) {
      switch (st) {
        case 'incoming':
          if (isPhone && !foreground) {
            if (Platform.isIOS) {
              Ringer.ringFile().then((f) => phoneCallIncoming(id, nameOf(c), sound: f));
            } else {
              phoneCallIncoming(id, nameOf(c));
            }
          } else {
            Ringer.ring();
            // Windows: окно могло быть свёрнуто в трей — показать его и уведомить.
            if (Desktop.supported) {
              Desktop.show();
              Desktop.notify('Входящий звонок', nameOf(c), chat: '${c['peer'] ?? ''}');
            }
          }
        case 'ringing':
          Ringer.ringback();
        default:
          Ringer.stop();
      }
      if (isPhone && (st == 'connecting' || st == 'active' || st == 'calling')) {
        phoneCallOngoing(id, nameOf(c));
        phoneCallScreen(true, proximity: !speaker);
      }
    }
    notifyListeners();
  }

  /// Позвонить. Ошибка — исключение (показать пользователю).
  Future<void> start(String chat) async {
    if (!await ensureMicPermission()) {
      throw StateError('Нет доступа к микрофону — разрешите его в настройках системы.');
    }
    final v = await Engine.I.req('call.start', {'chat': chat});
    if (v is Map) _on(v.cast<String, dynamic>());
  }

  Future<void> accept([String? id]) async {
    final cid = id ?? '${call?['id'] ?? ''}';
    if (cid.isEmpty) return;
    Ringer.stop();
    if (!await ensureMicPermission()) {
      await reject(cid);
      throw StateError('Нет доступа к микрофону — звонок отклонён. Разрешите микрофон в настройках системы.');
    }
    final v = await Engine.I.req('call.accept', {'id': cid});
    if (v is Map) _on(v.cast<String, dynamic>());
  }

  Future<void> reject([String? id]) async {
    final cid = id ?? '${call?['id'] ?? ''}';
    Ringer.stop();
    if (cid.isNotEmpty) await Engine.I.req('call.reject', {'id': cid});
  }

  Future<void> hangup([String? id]) async {
    final cid = id ?? '${call?['id'] ?? ''}';
    Ringer.stop();
    if (cid.isNotEmpty) await Engine.I.req('call.hangup', {'id': cid});
  }

  Future<void> mute(bool on) async {
    final cid = '${call?['id'] ?? ''}';
    if (cid.isEmpty) return;
    final v = await Engine.I.req('call.mute', {'id': cid, 'muted': on});
    if (v is Map) _on(v.cast<String, dynamic>());
  }

  /// Громкая связь (телефон): иначе звук — в динамик у уха.
  Future<void> setSpeaker(bool on) async {
    speaker = on;
    try {
      await Helper.setSpeakerphoneOn(on);
    } catch (_) {}
    if (isPhone) phoneCallScreen(true, proximity: !on);
    notifyListeners();
  }
}

/// Длительность разговора «м:сс» или «ч:мм:сс».
String callDuration(int seconds) {
  final h = seconds ~/ 3600;
  final m = (seconds % 3600) ~/ 60;
  final s = (seconds % 60).toString().padLeft(2, '0');
  return h > 0 ? '$h:${m.toString().padLeft(2, '0')}:$s' : '$m:$s';
}

/// Итог звонка словами.
String callResultText(String result, bool outgoing) => switch (result) {
      'answered' => outgoing ? 'Исходящий звонок' : 'Входящий звонок',
      'missed' => 'Пропущенный звонок',
      'no_answer' => 'Нет ответа',
      'cancelled' => 'Звонок отменён',
      'declined' => outgoing ? 'Собеседник отклонил звонок' : 'Звонок отклонён',
      'busy' => 'Собеседник занят',
      'failed' => 'Не удалось соединиться',
      'elsewhere' => 'Отвечено на другом устройстве',
      _ => 'Звонок',
    };
