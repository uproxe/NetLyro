// Звонок и гудки. Без лишних библиотек: на Windows — PlaySound из winmm (есть в любой Windows),
// на macOS — afplay, на Linux — paplay/pw-play/aplay (то, что есть в системе), на Android — мелодия
// звонка системы и стандартный тон «вызов» (ToneGenerator) через платформенный канал, на iPhone — те же файлы
// через AVAudioPlayer (сторонние программы там запускать нельзя).

import 'dart:async';
import 'dart:ffi';
import 'dart:io';
import 'dart:math' as math;
import 'dart:typed_data';

import 'package:ffi/ffi.dart';
import 'package:path_provider/path_provider.dart';

import 'platform.dart';

typedef _PlaySoundNative = Int32 Function(Pointer<Utf16> sound, IntPtr module, Uint32 flags);
typedef _PlaySoundDart = int Function(Pointer<Utf16> sound, int module, int flags);

const _sndAsync = 0x0001;
const _sndNoDefault = 0x0002;
const _sndLoop = 0x0008;
const _sndFilename = 0x00020000;

enum _Tone { none, ring, ringback }

class Ringer {
  Ringer._();

  static _Tone _now = _Tone.none;
  static int _gen = 0;
  static Process? _proc;
  static String? _ringFile;
  static String? _backFile;
  static _PlaySoundDart? _playSound;

  /// Входящий звонок.
  static Future<void> ring() => _play(_Tone.ring);

  /// Гудки у вызывающего, пока у собеседника звонит.
  static Future<void> ringback() => _play(_Tone.ringback);

  static Future<void> stop() async {
    if (_now == _Tone.none) return;
    _now = _Tone.none;
    _gen++;
    try {
      if (isPhone) {
        await phoneSound('stop');
      } else if (Platform.isWindows) {
        _playSound?.call(nullptr, 0, 0);
      } else {
        _proc?.kill();
        _proc = null;
      }
    } catch (_) {}
  }

  static Future<void> _play(_Tone t) async {
    if (_now == t) return;
    await stop();
    _now = t;
    final gen = ++_gen;
    try {
      if (Platform.isAndroid) {
        await phoneSound(t == _Tone.ring ? 'ring' : 'ringback');
        return;
      }
      final file = await _file(t);
      if (gen != _gen) return;
      if (Platform.isIOS) {
        await phoneSound(t == _Tone.ring ? 'ring' : 'ringback', file);
        return;
      }
      if (Platform.isWindows) {
        _playSound ??= DynamicLibrary.open('winmm.dll').lookupFunction<_PlaySoundNative, _PlaySoundDart>('PlaySoundW');
        final p = file.toNativeUtf16();
        try {
          _playSound!(p, 0, _sndFilename | _sndAsync | _sndLoop | _sndNoDefault);
        } finally {
          malloc.free(p);
        }
        return;
      }
      final player = Platform.isMacOS ? '/usr/bin/afplay' : _linuxPlayer();
      if (player == null) return;
      // Файл короткий — проигрываем по кругу, пока не остановят.
      while (gen == _gen) {
        final p = await Process.start(player, [file]);
        _proc = p;
        await p.exitCode;
        if (gen != _gen) break;
      }
    } catch (_) {
      // Звук — не главное: без него звонок всё равно виден на экране.
    }
  }

  static String? _linuxPlayer() {
    final path = (Platform.environment['PATH'] ?? '/usr/bin:/bin').split(':');
    for (final name in ['paplay', 'pw-play', 'aplay']) {
      for (final d in path) {
        if (d.isNotEmpty && File('$d/$name').existsSync()) return '$d/$name';
      }
    }
    return null;
  }

  /// Файл мелодии входящего — на iPhone им звучит уведомление о звонке.
  static Future<String> ringFile() => _file(_Tone.ring);

  static Future<String> _file(_Tone t) async {
    final cached = t == _Tone.ring ? _ringFile : _backFile;
    if (cached != null && File(cached).existsSync()) return cached;
    final dir = await getTemporaryDirectory();
    final path = '${dir.path}${Platform.pathSeparator}netlyro-${t == _Tone.ring ? 'ring' : 'ringback'}.wav';
    await File(path).writeAsBytes(t == _Tone.ring ? _ringWav() : _ringbackWav(), flush: true);
    if (t == _Tone.ring) {
      _ringFile = path;
    } else {
      _backFile = path;
    }
    return path;
  }
}

const _rate = 16000;

/// Мелодия входящего: два коротких двухтоновых сигнала и пауза (2 с по кругу).
Uint8List _ringWav() {
  final s = <double>[];
  void tone(double sec, List<double> hz) {
    final n = (sec * _rate).round();
    for (var i = 0; i < n; i++) {
      final t = i / _rate;
      // Плавные края, чтобы не щёлкало.
      final edge = math.min(1.0, math.min(i, n - i) / (_rate * 0.01));
      var v = 0.0;
      for (final f in hz) {
        v += math.sin(2 * math.pi * f * t);
      }
      s.add(0.32 * edge * v / hz.length);
    }
  }

  void pause(double sec) => s.addAll(List.filled((sec * _rate).round(), 0.0));
  tone(0.35, [660, 880]);
  pause(0.15);
  tone(0.35, [660, 880]);
  pause(1.15);
  return _wav(s);
}

/// Гудки: 425 Гц 0,8 с и пауза 3,2 с, как в телефонной сети.
Uint8List _ringbackWav() {
  final s = <double>[];
  final n = (0.8 * _rate).round();
  for (var i = 0; i < n; i++) {
    final edge = math.min(1.0, math.min(i, n - i) / (_rate * 0.01));
    s.add(0.25 * edge * math.sin(2 * math.pi * 425 * i / _rate));
  }
  s.addAll(List.filled((3.2 * _rate).round(), 0.0));
  return _wav(s);
}

/// WAV: PCM, 16 бит, моно.
Uint8List _wav(List<double> samples) {
  final data = samples.length * 2;
  final b = ByteData(44 + data);
  void str(int off, String v) {
    for (var i = 0; i < v.length; i++) {
      b.setUint8(off + i, v.codeUnitAt(i));
    }
  }

  str(0, 'RIFF');
  b.setUint32(4, 36 + data, Endian.little);
  str(8, 'WAVE');
  str(12, 'fmt ');
  b.setUint32(16, 16, Endian.little);
  b.setUint16(20, 1, Endian.little);
  b.setUint16(22, 1, Endian.little);
  b.setUint32(24, _rate, Endian.little);
  b.setUint32(28, _rate * 2, Endian.little);
  b.setUint16(32, 2, Endian.little);
  b.setUint16(34, 16, Endian.little);
  str(36, 'data');
  b.setUint32(40, data, Endian.little);
  for (var i = 0; i < samples.length; i++) {
    b.setInt16(44 + i * 2, (samples[i].clamp(-1.0, 1.0) * 32767).round(), Endian.little);
  }
  return b.buffer.asUint8List();
}
