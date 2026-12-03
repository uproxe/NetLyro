// Звук звонков на этом устройстве: какой микрофон и какие динамики, чем подавлять эхо на Android.
// Выбор свой у каждого устройства и хранится в файле рядом с базой (не в аккаунте): у телефона и
// компьютера разные микрофоны.

import 'dart:convert';
import 'dart:io';

import 'package:flutter_webrtc/flutter_webrtc.dart';

class AudioPrefs {
  AudioPrefs._();

  /// Микрофон и вывод звука (deviceId из списка системы); пусто — как в системе.
  static String input = '';
  static String output = '';

  /// Android: эхо- и шумоподавление телефона (true) или libwebrtc (false). Встроенное в телефон быстрее, но у
  /// части моделей работает плохо — собеседник слышит себя. Меняется после перезапуска приложения.
  static bool androidHardware = true;

  /// С каким значением libwebrtc запущен сейчас (новое — после перезапуска).
  static bool androidHardwareActive = true;

  static File? _file;

  static Future<void> load(String dataDir) async {
    _file = File('$dataDir${Platform.pathSeparator}audio.json');
    try {
      final m = jsonDecode(await _file!.readAsString()) as Map<String, dynamic>;
      input = '${m['input'] ?? ''}';
      output = '${m['output'] ?? ''}';
      androidHardware = m['android_hardware'] != false;
    } catch (_) {
      // файла ещё нет — всё как в системе
    }
  }

  static Future<void> save() async {
    try {
      await _file?.writeAsString(jsonEncode({'input': input, 'output': output, 'android_hardware': androidHardware}));
    } catch (_) {}
  }
}

/// Запуск libwebrtc с настройками звука — до первого соединения.
Future<void> initWebRtc(String dataDir) async {
  await AudioPrefs.load(dataDir);
  if (Platform.isAndroid) {
    AudioPrefs.androidHardwareActive = AudioPrefs.androidHardware;
    try {
      await WebRTC.initialize(options: {'androidUseHardwareAudioProcessing': AudioPrefs.androidHardware});
    } catch (_) {}
  }
}

/// Устройство звука: id для системы и понятное имя.
class AudioDevice {
  const AudioDevice(this.id, this.label);
  final String id;
  final String label;
}

Future<List<AudioDevice>> _devices(String kind) async {
  try {
    final list = await Helper.enumerateDevices(kind);
    final out = <AudioDevice>[];
    for (final d in list) {
      if (d.deviceId.isEmpty || out.any((o) => o.id == d.deviceId)) continue;
      out.add(AudioDevice(d.deviceId, _label(d.label, d.deviceId)));
    }
    return out;
  } catch (_) {
    return const [];
  }
}

/// Микрофоны.
Future<List<AudioDevice>> audioInputs() => _devices('audioinput');

/// Динамики, наушники, Bluetooth; на телефоне — ещё динамик у уха.
Future<List<AudioDevice>> audioOutputs() => _devices('audiooutput');

String _label(String label, String id) {
  final l = label.trim().isEmpty ? id : label.trim();
  // Android называет устройства по-английски и одним словом
  return switch (l.toLowerCase()) {
    'speaker' || 'speakerphone' => 'Громкая связь',
    'earpiece' => 'Динамик у уха',
    'bluetooth' => 'Bluetooth',
    'wired-headset' || 'wiredheadset' || 'headset' => 'Проводные наушники',
    'default' => 'Как в системе',
    _ => l,
  };
}

/// Выбранный микрофон — перед захватом звука (и при смене во время разговора).
Future<void> applyAudioInput() async {
  if (AudioPrefs.input.isEmpty) return;
  try {
    await Helper.selectAudioInput(AudioPrefs.input);
  } catch (_) {
    // устройство отключили — остаётся системное
  }
}

/// Выбранный вывод звука — когда звонок начался (и при смене во время разговора).
Future<void> applyAudioOutput() async {
  if (AudioPrefs.output.isEmpty) return;
  try {
    await Helper.selectAudioOutput(AudioPrefs.output);
  } catch (_) {}
}

/// Ограничения захвата звука. Эхоподавление, шумоподавление и автоусиление libwebrtc включены по умолчанию
/// (на компьютере — его собственные, на Android — телефона или libwebrtc, см. AudioPrefs.androidHardware);
/// здесь только выбранный микрофон — в том виде, который понимает flutter_webrtc на всех системах.
Map<String, dynamic> micConstraints() => {
      'audio': AudioPrefs.input.isEmpty
          ? true
          : {
              'optional': [
                {'sourceId': AudioPrefs.input},
              ],
            },
      'video': false,
    };
