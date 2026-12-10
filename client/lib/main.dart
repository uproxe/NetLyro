// NetLyro — приватный мессенджер. Интерфейс на Flutter; всё остальное (шифрование, база,
// соединения, файлы) — в движке на Rust (core/), с которым приложение общается через dart:ffi.

import 'dart:async';
import 'dart:io';

import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter_localizations/flutter_localizations.dart';

import 'core/audio.dart';
import 'core/avatars.dart';
import 'core/background.dart';
import 'core/bridge.dart';
import 'core/calls.dart';
import 'core/desktop.dart';
import 'core/desktop_entry.dart';
import 'core/platform.dart';
import 'core/rtc.dart';
import 'ui/call.dart';
import 'ui/common.dart';
import 'ui/home.dart';
import 'ui/onboarding.dart';

void main() {
  WidgetsFlutterBinding.ensureInitialized();
  // macOS: окно выбора файла проверяет разрешения песочницы, а NetLyro работает без песочницы — без этого
  // скрепка молча не открывала окно (разрешение на выбранные файлы теперь есть и в подписи).
  if (Platform.isMacOS) unawaited(FilePicker.skipEntitlementsChecks().catchError((_) {}));
  runApp(const NetLyroApp());
}

class NetLyroApp extends StatelessWidget {
  const NetLyroApp({super.key});

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'NetLyro',
      debugShowCheckedModeBanner: false,
      theme: buildTheme(),
      navigatorKey: navKey,
      scaffoldMessengerKey: messengerKey,
      locale: const Locale('ru'),
      supportedLocales: const [Locale('ru')],
      localizationsDelegates: GlobalMaterialLocalizations.delegates,
      // Экран звонка — поверх любого открытого экрана.
      builder: (context, child) => Stack(children: [child ?? const SizedBox.shrink(), const CallOverlay()]),
      home: const StartGate(),
    );
  }
}

enum _Phase { loading, noSound, passphrase, error, onboarding, home }

/// Запуск: ключ базы, движок, затем — вход или главный экран.
class StartGate extends StatefulWidget {
  const StartGate({super.key});

  @override
  State<StartGate> createState() => _StartGateState();
}

class _StartGateState extends State<StartGate> {
  _Phase phase = _Phase.loading;
  String error = '';
  bool createPass = false;
  String passError = '';
  late String data;
  late String downloads;

  @override
  void initState() {
    super.initState();
    _boot();
  }

  Future<void> _boot({bool skipSound = false}) async {
    try {
      data = await dataDir();
      downloads = await defaultDownloadDir();
      if (!skipSound && !soundServerLikely() && !File(_soundOk).existsSync()) {
        setState(() => phase = _Phase.noSound);
        return;
      }
      setState(() => phase = _Phase.loading);
      await initWebRtc(data); // настройки звука — до первого соединения
      await Background.load(data);
      await Desktop.load(data); // Windows: значок в трее, уведомления
      unawaited(ensureLinuxDesktopEntry());
      Engine.I.rtc ??= RtcHost(Engine.I);
      if (Platform.isAndroid) {
        await _start({'type': 'provided', 'value': await androidDbKey()});
      } else if (File('$data${Platform.pathSeparator}db.key').existsSync()) {
        // Запущен свёрнутым в трей (автозапуск), а нужен пароль базы — показать окно.
        unawaited(Desktop.show());
        setState(() {
          createPass = false;
          phase = _Phase.passphrase;
        });
      } else if (!Engine.I.keystoreAvailable(data)) {
        setState(() {
          createPass = true;
          phase = _Phase.passphrase;
        });
      } else {
        await _start({'type': 'platform'});
      }
    } catch (e) {
      setState(() {
        error = humanError(e);
        phase = _Phase.error;
      });
    }
  }

  String get _soundOk => '$data${Platform.pathSeparator}sound-warning-off';

  /// Android: до 1.7.1 принятые файлы ложились в папку приложения, которую с Android 11 не видно другим
  /// приложениям. Если папка не менялась — теперь «Загрузки/NetLyro». Уже принятые файлы остаются на месте.
  Future<void> _androidDownloadsMoved() async {
    try {
      final old = await androidAppDownloadDir();
      if (downloads == old) return;
      final s = await Engine.I.reqMap('settings.get');
      if ('${s['download_dir'] ?? ''}' == old) await Engine.I.reqMap('settings.set', {'download_dir': downloads});
    } catch (_) {}
  }

  Future<void> _start(Map<String, dynamic> key) async {
    try {
      Engine.I.start({
        'data_dir': data,
        'download_dir': downloads,
        'device_name': deviceName(),
        'platform': platformName(),
        'key': key,
        'relay_only': false,
      });
      Calls.I.attach();
      Avatars.I.attach();
      if (Platform.isAndroid) await _androidDownloadsMoved();
      final st = await Engine.I.reqMap('state');
      setState(() => phase = st['account'] == null ? _Phase.onboarding : _Phase.home);
    } on EngineError catch (e) {
      if (e.code == 'need_passphrase') {
        setState(() {
          createPass = true;
          phase = _Phase.passphrase;
        });
      } else if (key['type'] == 'passphrase') {
        setState(() => passError = 'Пароль не подошёл (${e.message}).');
      } else {
        setState(() {
          error = humanError(e);
          phase = _Phase.error;
        });
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    switch (phase) {
      case _Phase.loading:
        return const Scaffold(body: Center(child: CircularProgressIndicator()));
      case _Phase.noSound:
        return Scaffold(
          body: Center(
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 480),
              child: ListView(shrinkWrap: true, padding: const EdgeInsets.all(24), children: [
                const Icon(Icons.volume_off_outlined, size: 48, color: Colors.orangeAccent),
                const SizedBox(height: 16),
                Text('Не найден звуковой сервер',
                    style: Theme.of(context).textTheme.titleLarge, textAlign: TextAlign.center),
                const SizedBox(height: 12),
                const Text(
                  'NetLyro на Linux работает через PipeWire или PulseAudio — они есть почти во всех '
                  'настольных системах. Без звукового сервера приложение может закрыться при первом '
                  'соединении с собеседником.\n\n'
                  'Установите, например, pipewire-pulse (Ubuntu, Debian, Fedora) или pulseaudio, '
                  'войдите в систему заново и нажмите «Проверить снова».',
                  textAlign: TextAlign.center,
                  style: TextStyle(color: brandMuted),
                ),
                const SizedBox(height: 24),
                FilledButton(onPressed: () => _boot(), child: const Text('Проверить снова')),
                const SizedBox(height: 8),
                OutlinedButton(onPressed: () => _boot(skipSound: true), child: const Text('Продолжить всё равно')),
                TextButton(
                  onPressed: () {
                    try {
                      File(_soundOk).writeAsStringSync('1');
                    } catch (_) {}
                    _boot(skipSound: true);
                  },
                  child: const Text('Больше не предупреждать'),
                ),
              ]),
            ),
          ),
        );
      case _Phase.error:
        return Scaffold(
          body: Center(
            child: Padding(
              padding: const EdgeInsets.all(24),
              child: Column(mainAxisSize: MainAxisSize.min, children: [
                const Icon(Icons.error_outline, size: 48, color: Colors.redAccent),
                const SizedBox(height: 16),
                Text('Не удалось запустить NetLyro', style: Theme.of(context).textTheme.titleLarge),
                const SizedBox(height: 8),
                Text(error, textAlign: TextAlign.center),
                const SizedBox(height: 24),
                if (!Platform.isAndroid)
                  OutlinedButton(
                    onPressed: () => setState(() {
                      createPass = !File('$data${Platform.pathSeparator}db.key').existsSync();
                      phase = _Phase.passphrase;
                    }),
                    child: const Text('Защитить базу паролем'),
                  ),
              ]),
            ),
          ),
        );
      case _Phase.passphrase:
        return PassphraseScreen(
          create: createPass,
          error: passError,
          onSubmit: (p) {
            setState(() => passError = '');
            _start({'type': 'passphrase', 'value': p});
          },
        );
      case _Phase.onboarding:
        return OnboardingScreen(onDone: () => setState(() => phase = _Phase.home));
      case _Phase.home:
        return HomeScreen(onLoggedOut: () {
          // Аккаунта на устройстве больше нет — фоновой службе нечего держать.
          if (Platform.isAndroid) androidServiceStop();
          Background.stop();
          setState(() => phase = _Phase.onboarding);
        });
    }
  }
}

/// Пароль базы — где нет хранилища ключей ОС (например, Linux без Secret Service).
class PassphraseScreen extends StatefulWidget {
  const PassphraseScreen({super.key, required this.create, required this.onSubmit, this.error = ''});
  final bool create;
  final String error;
  final void Function(String) onSubmit;

  @override
  State<PassphraseScreen> createState() => _PassphraseScreenState();
}

class _PassphraseScreenState extends State<PassphraseScreen> {
  final p1 = TextEditingController();
  final p2 = TextEditingController();
  String local = '';

  void _submit() {
    if (widget.create) {
      if (p1.text.length < 8) {
        setState(() => local = 'Не короче 8 символов.');
        return;
      }
      if (p1.text != p2.text) {
        setState(() => local = 'Пароли не совпадают.');
        return;
      }
    }
    setState(() => local = '');
    widget.onSubmit(p1.text);
  }

  @override
  Widget build(BuildContext context) {
    final err = local.isNotEmpty ? local : widget.error;
    return Scaffold(
      body: Center(
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 420),
          child: ListView(shrinkWrap: true, padding: const EdgeInsets.all(24), children: [
            const Center(child: Logo()),
            const SizedBox(height: 24),
            Text(widget.create ? 'Пароль для базы на этом устройстве' : 'Введите пароль базы',
                style: Theme.of(context).textTheme.titleLarge, textAlign: TextAlign.center),
            const SizedBox(height: 8),
            Text(
              widget.create
                  ? 'В системе нет хранилища ключей, поэтому переписку на этом устройстве защитит пароль. '
                      'Его нельзя восстановить — без него история на этом устройстве будет недоступна.'
                  : 'Переписка на этом устройстве зашифрована этим паролем.',
              textAlign: TextAlign.center,
              style: const TextStyle(color: brandMuted),
            ),
            const SizedBox(height: 20),
            TextField(
              controller: p1,
              obscureText: true,
              autofocus: true,
              decoration: const InputDecoration(labelText: 'Пароль'),
              onSubmitted: (_) {
                if (!widget.create) _submit();
              },
            ),
            if (widget.create) ...[
              const SizedBox(height: 12),
              TextField(
                controller: p2,
                obscureText: true,
                decoration: const InputDecoration(labelText: 'Ещё раз'),
                onSubmitted: (_) => _submit(),
              ),
            ],
            if (err.isNotEmpty) ...[
              const SizedBox(height: 12),
              Text(err, style: const TextStyle(color: Colors.redAccent)),
            ],
            const SizedBox(height: 20),
            FilledButton(onPressed: _submit, child: Text(widget.create ? 'Сохранить' : 'Открыть')),
          ]),
        ),
      ),
    );
  }
}
