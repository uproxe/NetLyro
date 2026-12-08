// Первый запуск: новый аккаунт по приглашению или добавление этого устройства к своему аккаунту.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:qr_flutter/qr_flutter.dart';

import '../core/bridge.dart';
import '../core/platform.dart';
import 'common.dart';
import 'scan.dart';

class OnboardingScreen extends StatelessWidget {
  const OnboardingScreen({super.key, required this.onDone});
  final VoidCallback onDone;

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      body: Center(
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 440),
          child: ListView(shrinkWrap: true, padding: const EdgeInsets.all(24), children: [
            const Center(child: Logo(size: 88)),
            const SizedBox(height: 24),
            Text('NetLyro', textAlign: TextAlign.center, style: Theme.of(context).textTheme.headlineMedium),
            const SizedBox(height: 8),
            const Text(
              'Сообщения и файлы идут напрямую между устройствами и шифруются на них. '
              'Сервер только помогает устройствам найти друг друга.',
              textAlign: TextAlign.center,
              style: TextStyle(color: brandMuted),
            ),
            const SizedBox(height: 32),
            FilledButton.icon(
              icon: const Icon(Icons.person_add_alt_1),
              label: const Text('Создать аккаунт'),
              onPressed: () => Navigator.push(context, MaterialPageRoute(builder: (_) => RegisterScreen(onDone: onDone))),
            ),
            const SizedBox(height: 12),
            OutlinedButton.icon(
              icon: const Icon(Icons.devices),
              label: const Text('У меня уже есть аккаунт'),
              onPressed: () => Navigator.push(context, MaterialPageRoute(builder: (_) => LinkDeviceScreen(onDone: onDone))),
            ),
            const SizedBox(height: 12),
            const Text(
              'Уже есть аккаунт на другом устройстве — это устройство добавится к нему: '
              'понадобится подтверждение на том устройстве.',
              textAlign: TextAlign.center,
              style: TextStyle(color: brandMuted, fontSize: 12),
            ),
          ]),
        ),
      ),
    );
  }
}

/// Сервер: из ссылки-приглашения или вручную (адрес и отпечаток сертификата).
class ServerFields extends StatefulWidget {
  const ServerFields({super.key, required this.onChanged, this.withInvite = true});
  final void Function(String server, String fp, String invite) onChanged;
  final bool withInvite;

  @override
  State<ServerFields> createState() => _ServerFieldsState();
}

class _ServerFieldsState extends State<ServerFields> {
  final link = TextEditingController();
  final server = TextEditingController();
  final fp = TextEditingController();
  String invite = '';
  bool manual = false;
  String info = '';
  bool infoOk = false;

  void _notify() => widget.onChanged(server.text.trim(), fp.text.trim(), invite);

  Future<void> _parse(String v) async {
    final t = v.trim();
    if (!t.startsWith('netlyro://')) return;
    try {
      final r = await Engine.I.reqMap('link.parse', {'url': t});
      setState(() {
        server.text = '${r['server'] ?? ''}';
        fp.text = '${r['fp'] ?? ''}';
        invite = '${r['invite'] ?? ''}';
      });
      _notify();
      _check();
    } catch (e) {
      setState(() {
        info = humanError(e);
        infoOk = false;
      });
    }
  }

  Future<void> _check() async {
    if (server.text.trim().isEmpty) return;
    setState(() => info = 'Проверяю сервер…');
    try {
      final r = await Engine.I.reqMap('server.info', {'server': server.text.trim(), 'fp': fp.text.trim()});
      final name = '${r['name'] ?? r['host'] ?? server.text}';
      final reg = switch ('${r['registration'] ?? ''}') {
        'open' => 'регистрация открыта',
        'invite' => 'регистрация по приглашениям',
        'closed' => 'регистрация закрыта',
        _ => '',
      };
      setState(() {
        info = 'Сервер на связи: $name${reg.isEmpty ? '' : ', $reg'}';
        infoOk = true;
      });
    } catch (e) {
      setState(() {
        info = humanError(e);
        infoOk = false;
      });
    }
  }

  @override
  Widget build(BuildContext context) {
    return Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
      if (!manual) ...[
        TextField(
          controller: link,
          decoration: InputDecoration(
            labelText: widget.withInvite ? 'Ссылка-приглашение' : 'Ссылка на сервер',
            hintText: 'netlyro://join?…',
            suffixIcon: ScanOrPaste(
              hint: 'Наведите камеру на QR-код приглашения',
              onText: (t) {
                link.text = t;
                _parse(t);
              },
              onPaste: () async {
                final d = await Clipboard.getData('text/plain');
                if (d?.text != null) {
                  link.text = d!.text!.trim();
                  _parse(link.text);
                }
              },
            ),
          ),
          onChanged: _parse,
        ),
        Align(
          alignment: Alignment.centerLeft,
          child: TextButton(onPressed: () => setState(() => manual = true), child: const Text('Указать сервер вручную')),
        ),
      ] else ...[
        TextField(
          controller: server,
          decoration: const InputDecoration(labelText: 'Адрес сервера', hintText: 'chat.example.org:8443'),
          onChanged: (_) => _notify(),
          onEditingComplete: _check,
        ),
        const SizedBox(height: 12),
        TextField(
          controller: fp,
          decoration: const InputDecoration(
            labelText: 'Отпечаток сертификата (если сертификат свой)',
            hintText: 'из ссылки или у администратора',
          ),
          onChanged: (_) => _notify(),
        ),
        Align(
          alignment: Alignment.centerLeft,
          child: TextButton(onPressed: _check, child: const Text('Проверить сервер')),
        ),
      ],
      if (info.isNotEmpty)
        Padding(
          padding: const EdgeInsets.only(bottom: 8),
          child: Text(info, style: TextStyle(color: infoOk ? const Color(0xFF4ADE80) : brandMuted, fontSize: 13)),
        ),
    ]);
  }
}

class RegisterScreen extends StatefulWidget {
  const RegisterScreen({super.key, required this.onDone});
  final VoidCallback onDone;

  @override
  State<RegisterScreen> createState() => _RegisterScreenState();
}

class _RegisterScreenState extends State<RegisterScreen> {
  String server = '', fp = '', invite = '';
  final login = TextEditingController();
  final pass1 = TextEditingController();
  final pass2 = TextEditingController();
  final name = TextEditingController(text: deviceName());
  bool busy = false;
  String error = '';

  Future<void> _create() async {
    final l = login.text.trim().toLowerCase();
    if (server.isEmpty) {
      setState(() => error = 'Укажите сервер: вставьте ссылку-приглашение.');
      return;
    }
    if (!RegExp(r'^[a-z][a-z0-9_.-]{2,31}$').hasMatch(l)) {
      setState(() => error = 'Логин: 3–32 символа, с латинской буквы; латинские буквы, цифры, точка, дефис, подчёркивание.');
      return;
    }
    if (pass1.text.length < 8) {
      setState(() => error = 'Пароль — не короче 8 символов.');
      return;
    }
    if (pass1.text != pass2.text) {
      setState(() => error = 'Пароли не совпадают.');
      return;
    }
    setState(() {
      busy = true;
      error = '';
    });
    try {
      await Engine.I.req('account.create', {
        'server': server,
        'fp': fp,
        'invite': invite,
        'login': l,
        'password': pass1.text,
        'device_name': name.text.trim(),
      });
      if (!mounted) return;
      Navigator.popUntil(context, (r) => r.isFirst);
      widget.onDone();
    } catch (e) {
      setState(() => error = humanError(e));
    } finally {
      if (mounted) setState(() => busy = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('Новый аккаунт')),
      body: Center(
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 480),
          child: ListView(padding: const EdgeInsets.all(20), children: [
            ServerFields(
              onChanged: (s, f, i) => setState(() {
                server = s;
                fp = f;
                invite = i;
              }),
            ),
            const SizedBox(height: 8),
            TextField(
              controller: login,
              decoration: const InputDecoration(labelText: 'Логин', helperText: 'По нему вас найдут собеседники'),
            ),
            const SizedBox(height: 12),
            TextField(controller: pass1, obscureText: true, decoration: const InputDecoration(labelText: 'Пароль')),
            const SizedBox(height: 12),
            TextField(controller: pass2, obscureText: true, decoration: const InputDecoration(labelText: 'Пароль ещё раз')),
            const SizedBox(height: 12),
            TextField(controller: name, decoration: const InputDecoration(labelText: 'Название этого устройства')),
            if (error.isNotEmpty) ...[
              const SizedBox(height: 12),
              Text(error, style: const TextStyle(color: Colors.redAccent)),
            ],
            const SizedBox(height: 20),
            FilledButton(
              onPressed: busy ? null : _create,
              child: busy
                  ? const SizedBox(width: 20, height: 20, child: CircularProgressIndicator(strokeWidth: 2))
                  : const Text('Создать аккаунт'),
            ),
            const SizedBox(height: 12),
            const Text(
              'Ключи создаются на этом устройстве и не покидают ваших устройств. '
              'Пароль нужен для входа на сервер и добавления новых устройств.',
              style: TextStyle(color: brandMuted, fontSize: 12),
            ),
          ]),
        ),
      ),
    );
  }
}

/// Добавление этого устройства к своему аккаунту (подтверждение — на другом своём устройстве).
class LinkDeviceScreen extends StatefulWidget {
  const LinkDeviceScreen({super.key, required this.onDone});
  final VoidCallback onDone;

  @override
  State<LinkDeviceScreen> createState() => _LinkDeviceScreenState();
}

class _LinkDeviceScreenState extends State<LinkDeviceScreen> with EngineEvents {
  String server = '', fp = '';
  final login = TextEditingController();
  final pass = TextEditingController();
  final name = TextEditingController(text: deviceName());
  final code = TextEditingController();
  String phase = 'form'; // form, qr, code, wait, approving
  String qr = '';
  String manual = '';
  String error = '';
  bool busy = false;
  // Связь с сервером прервалась (свернули приложение, сменилась сеть) — движок переподключается сам.
  bool offline = false;
  // Пока идёт привязка, свёрнутое приложение не должно засыпать (Android — служба, iPhone — работа в фоне).
  bool held = false;
  bool done = false;

  @override
  void initState() {
    super.initState();
    listen('link.need_code', (_) => setState(() => phase = 'code'));
    listen('link.progress', (v) => setState(() => phase = v['phase'] == 'approving' ? 'approving' : 'wait'));
    listen('link.net', (v) => setState(() => offline = v['online'] != true));
    listen('link.done', (_) {
      done = true;
      Navigator.popUntil(context, (r) => r.isFirst);
      widget.onDone();
    });
    listen('link.rejected', (v) => _failed('Запрос отклонён на другом устройстве.'));
    listen('link.error', (v) => _failed('${v['message'] ?? 'Не получилось'}'));
  }

  void _failed(String message) {
    _hold(false);
    setState(() {
      phase = 'form';
      offline = false;
      error = message;
    });
  }

  void _hold(bool on) {
    if (held == on) return;
    held = on;
    linkHold(on);
  }

  @override
  void dispose() {
    if (phase != 'form') Engine.I.req('link.cancel').catchError((_) => null);
    if (!done) _hold(false);
    super.dispose();
  }

  Future<void> _start() async {
    if (server.isEmpty || login.text.trim().isEmpty || pass.text.isEmpty) {
      {
      setState(() => error = 'Укажите сервер, логин и пароль.');
      return;
    }
    }
    setState(() {
      busy = true;
      error = '';
    });
    try {
      final r = await Engine.I.reqMap('link.start', {
        'server': server,
        'fp': fp,
        'login': login.text.trim().toLowerCase(),
        'password': pass.text,
        'device_name': name.text.trim(),
      });
      _hold(true);
      setState(() {
        qr = '${r['qr'] ?? ''}';
        manual = '${r['code'] ?? ''}';
        phase = 'qr';
        offline = false;
      });
    } catch (e) {
      setState(() => error = humanError(e));
    } finally {
      if (mounted) setState(() => busy = false);
    }
  }

  Future<void> _sendCode() async {
    try {
      await Engine.I.req('link.code', {'code': code.text.trim()});
      setState(() => phase = 'wait');
    } catch (e) {
      _failed(humanError(e));
    }
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('Добавить это устройство')),
      body: Center(
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 480),
          child: ListView(padding: const EdgeInsets.all(20), children: [
            if (offline && phase != 'form') _offline(),
            if (phase == 'form') ..._form(),
            if (phase == 'qr') ..._qr(),
            if (phase == 'code') ..._code(),
            if (phase == 'wait' || phase == 'approving') ..._wait(),
          ]),
        ),
      ),
    );
  }

  List<Widget> _form() => [
        ServerFields(
          withInvite: false,
          onChanged: (s, f, _) => setState(() {
            server = s;
            fp = f;
          }),
        ),
        const SizedBox(height: 8),
        TextField(controller: login, decoration: const InputDecoration(labelText: 'Логин')),
        const SizedBox(height: 12),
        TextField(controller: pass, obscureText: true, decoration: const InputDecoration(labelText: 'Пароль')),
        const SizedBox(height: 12),
        TextField(controller: name, decoration: const InputDecoration(labelText: 'Название этого устройства')),
        if (error.isNotEmpty) ...[
          const SizedBox(height: 12),
          Text(error, style: const TextStyle(color: Colors.redAccent)),
        ],
        const SizedBox(height: 20),
        FilledButton(
          onPressed: busy ? null : _start,
          child: busy
              ? const SizedBox(width: 20, height: 20, child: CircularProgressIndicator(strokeWidth: 2))
              : const Text('Продолжить'),
        ),
        const SizedBox(height: 12),
        const Text(
          'Нужно другое ваше устройство, где уже выполнен вход: оно подтвердит это и передаст ключи аккаунта '
          'по защищённому каналу. Сервер ключей не видит.',
          style: TextStyle(color: brandMuted, fontSize: 12),
        ),
      ];

  Widget _offline() => Container(
        margin: const EdgeInsets.only(bottom: 16),
        padding: const EdgeInsets.all(12),
        decoration: BoxDecoration(color: const Color(0xFF3B2A0B), borderRadius: BorderRadius.circular(10)),
        child: const Row(children: [
          Icon(Icons.cloud_off, color: Colors.amber),
          SizedBox(width: 12),
          Expanded(
            child: Text('Связь с сервером прервалась — переподключаюсь. Привязка продолжится сама, '
                'начинать заново не нужно.'),
          ),
        ]),
      );

  List<Widget> _qr() => [
        const Text('На устройстве, где уже выполнен вход, откройте «Устройства» → «Добавить устройство» '
            'и введите этот код (или отсканируйте QR-код, если есть камера).'),
        const SizedBox(height: 16),
        Center(
          child: Container(
            padding: const EdgeInsets.all(12),
            decoration: BoxDecoration(color: Colors.white, borderRadius: BorderRadius.circular(12)),
            child: QrImageView(data: qr, size: 220, backgroundColor: Colors.white),
          ),
        ),
        const SizedBox(height: 16),
        SelectableText(
          manual,
          textAlign: TextAlign.center,
          style: const TextStyle(fontFamily: 'monospace', fontSize: 18, letterSpacing: 1.2, height: 1.6),
        ),
        TextButton.icon(
          icon: const Icon(Icons.copy),
          label: const Text('Скопировать код'),
          onPressed: () => copyText(manual, 'Код скопирован'),
        ),
        const SizedBox(height: 8),
        const Center(child: CircularProgressIndicator()),
        const SizedBox(height: 8),
        const Text('Жду другое устройство…', textAlign: TextAlign.center, style: TextStyle(color: brandMuted)),
        const SizedBox(height: 12),
        const Text(
          'Можно свернуть приложение, чтобы переслать код, — привязка продолжится.',
          textAlign: TextAlign.center,
          style: TextStyle(color: brandMuted, fontSize: 12),
        ),
      ];

  List<Widget> _code() => [
        const Text('Другое устройство показывает две цифры. Введите их здесь — так вы убедитесь, '
            'что ключи передаются именно вашему устройству.'),
        const SizedBox(height: 20),
        TextField(
          controller: code,
          autofocus: true,
          keyboardType: TextInputType.number,
          maxLength: 2,
          textAlign: TextAlign.center,
          style: const TextStyle(fontSize: 32, letterSpacing: 8),
          inputFormatters: [FilteringTextInputFormatter.digitsOnly],
          onSubmitted: (_) => _sendCode(),
        ),
        const SizedBox(height: 12),
        FilledButton(onPressed: _sendCode, child: const Text('Подтвердить')),
        const SizedBox(height: 8),
        const Text('Ошибиться можно только один раз: после неверного кода добавление начинается заново.',
            style: TextStyle(color: brandMuted, fontSize: 12)),
      ];

  List<Widget> _wait() => [
        const SizedBox(height: 40),
        const Center(child: CircularProgressIndicator()),
        const SizedBox(height: 16),
        Text(
          phase == 'approving'
              ? 'Ключи получены, сервер подтверждает устройство…'
              : 'Подтвердите добавление на другом устройстве.',
          textAlign: TextAlign.center,
        ),
      ];
}
