// Настройки: аккаунт, личная ссылка, папка загрузок, автоочистка, пароль, выход.

import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:qr_flutter/qr_flutter.dart';

import '../core/bridge.dart';
import '../core/platform.dart';
import 'common.dart';
import 'home.dart';

/// Смена пароля. `forced` — администратор выдал временный пароль: без смены сервер не работает.
Future<void> changePasswordDialog(BuildContext context, {bool forced = false}) async {
  final old = TextEditingController();
  final n1 = TextEditingController();
  final n2 = TextEditingController();
  while (true) {
    final ok = await showDialog<bool>(
      context: context,
      barrierDismissible: !forced,
      builder: (c) => AlertDialog(
        title: Text(forced ? 'Нужно сменить пароль' : 'Смена пароля'),
        content: Column(mainAxisSize: MainAxisSize.min, children: [
          if (forced)
            const Padding(
              padding: EdgeInsets.only(bottom: 12),
              child: Text('Администратор выдал временный пароль. Придумайте свой — до этого переписка не работает.'),
            ),
          TextField(
            controller: old,
            obscureText: true,
            decoration: InputDecoration(labelText: forced ? 'Временный пароль' : 'Текущий пароль'),
          ),
          const SizedBox(height: 10),
          TextField(controller: n1, obscureText: true, decoration: const InputDecoration(labelText: 'Новый пароль')),
          const SizedBox(height: 10),
          TextField(controller: n2, obscureText: true, decoration: const InputDecoration(labelText: 'Ещё раз')),
        ]),
        actions: [
          if (!forced) TextButton(onPressed: () => Navigator.pop(c, false), child: const Text('Отмена')),
          FilledButton(onPressed: () => Navigator.pop(c, true), child: const Text('Сменить')),
        ],
      ),
    );
    if (ok != true) return;
    if (n1.text != n2.text) {
      toast('Новые пароли не совпадают.');
      continue;
    }
    if (n1.text.length < 8) {
      toast('Пароль — не короче 8 символов.');
      continue;
    }
    final r = await guard(() => Engine.I.req('password.change', {'old': old.text, 'new': n1.text}));
    if (r != null) {
      toast('Пароль изменён.');
      return;
    }
    if (!forced || !context.mounted) return;
  }
}

class SettingsPage extends StatefulWidget {
  const SettingsPage({super.key, required this.onLoggedOut});
  final VoidCallback onLoggedOut;

  @override
  State<SettingsPage> createState() => _SettingsPageState();
}

class _SettingsPageState extends State<SettingsPage> with EngineEvents {
  Map<String, dynamic> settings = {};
  String link = '';

  @override
  void initState() {
    super.initState();
    _load();
    listen('state', (_) => _load());
  }

  Future<void> _load() async {
    try {
      final s = await Engine.I.reqMap('settings.get');
      final l = await Engine.I.reqMap('my.link');
      if (mounted) {
        setState(() {
          settings = s;
          link = '${l['url'] ?? ''}';
        });
      }
    } catch (_) {}
  }

  Future<void> _set(Map<String, dynamic> body) async {
    final r = await guard(() => Engine.I.reqMap('settings.set', body));
    if (r != null && mounted) setState(() => settings = r);
  }

  Map<String, dynamic> get cleanup => (settings['cleanup'] as Map?)?.cast<String, dynamic>() ?? {};

  Future<void> _pickFolder() async {
    final u = await FilePicker.pickDirectory(dialogTitle: 'Папка для принятых файлов');
    if (u == null || u.scheme != 'file') return;
    await _set({'download_dir': u.toFilePath()});
  }

  Future<void> _changePassword() => changePasswordDialog(context);

  Future<void> _logout() async {
    final ok = await confirm(
      context,
      'Выйти на этом устройстве?',
      'Переписка и ключи на этом устройстве будут удалены. На других ваших устройствах всё останется. '
          'Чтобы снова пользоваться аккаунтом здесь, понадобится подтверждение с другого устройства.',
      ok: 'Выйти',
      danger: true,
    );
    if (!ok) return;
    final r = await guard(() => Engine.I.req('account.logout'));
    if (r != null) widget.onLoggedOut();
  }

  void _showQr() {
    showDialog<void>(
      context: context,
      builder: (c) => AlertDialog(
        title: const Text('Моя ссылка'),
        content: Column(mainAxisSize: MainAxisSize.min, children: [
          Container(
            padding: const EdgeInsets.all(10),
            color: Colors.white,
            child: QrImageView(data: link, size: 240, backgroundColor: Colors.white),
          ),
          const SizedBox(height: 12),
          const Text('Собеседник добавит вас по этой ссылке — с вашим ключом внутри, '
              'поэтому подмену ключа сервером он заметит сразу.', style: TextStyle(color: brandMuted, fontSize: 13)),
        ]),
        actions: [
          TextButton(onPressed: () => copyText(link, 'Ссылка скопирована'), child: const Text('Скопировать')),
          FilledButton(onPressed: () => Navigator.pop(c), child: const Text('Закрыть')),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('Настройки')),
      body: ListenableBuilder(
        listenable: AppState.I,
        builder: (context, _) {
          final a = (AppState.I.state['account'] as Map?) ?? {};
          return ListView(children: [
            ListTile(
              leading: Avatar('${a['login'] ?? ''}', size: 48),
              title: Text('@${a['login'] ?? ''}', style: const TextStyle(fontSize: 18)),
              subtitle: Text('${a['server'] ?? ''} · ${AppState.I.connected ? 'на связи' : 'нет связи'}'),
            ),
            const SectionTitle('Собеседникам'),
            ListTile(
              leading: const Icon(Icons.qr_code_2),
              title: const Text('Моя ссылка'),
              subtitle: const Text('Отправьте её собеседнику, чтобы он добавил вас'),
              onTap: link.isEmpty ? null : _showQr,
              trailing: IconButton(
                icon: const Icon(Icons.copy),
                onPressed: link.isEmpty ? null : () => copyText(link, 'Ссылка скопирована'),
              ),
            ),
            const SectionTitle('Файлы'),
            ListTile(
              leading: const Icon(Icons.folder_outlined),
              title: const Text('Папка для принятых файлов'),
              subtitle: Text('${settings['download_dir'] ?? ''}'),
              onTap: isDesktop ? _pickFolder : null,
              trailing: isDesktop ? const Icon(Icons.edit_outlined) : null,
            ),
            const SectionTitle('Автоочистка (на всех ваших устройствах)'),
            SwitchListTile(
              secondary: const Icon(Icons.auto_delete_outlined),
              title: const Text('Удалять прочитанные через 24 часа'),
              value: cleanup['read_after_24h'] == true,
              onChanged: (v) => _set({
                'cleanup': {...cleanup, 'read_after_24h': v},
              }),
            ),
            SwitchListTile(
              secondary: const Icon(Icons.timer_outlined),
              title: const Text('Удалять непрочитанные через 72 часа'),
              value: cleanup['unread_after_72h'] == true,
              onChanged: (v) => _set({
                'cleanup': {...cleanup, 'unread_after_72h': v},
              }),
            ),
            const SectionTitle('Безопасность'),
            ListTile(
              leading: const Icon(Icons.fingerprint),
              title: const Text('Отпечаток этого устройства'),
              subtitle: Text('${a['fingerprint'] ?? ''}', style: const TextStyle(fontFamily: 'monospace')),
            ),
            ListTile(leading: const Icon(Icons.password), title: const Text('Сменить пароль'), onTap: _changePassword),
            ListTile(
              leading: const Icon(Icons.logout, color: Colors.redAccent),
              title: const Text('Выйти на этом устройстве', style: TextStyle(color: Colors.redAccent)),
              onTap: _logout,
            ),
            const SectionTitle('О приложении'),
            const ListTile(
              leading: Icon(Icons.info_outline),
              title: Text('NetLyro'),
              subtitle: Text('Сообщения и файлы — напрямую между устройствами, со сквозным шифрованием. '
                  'Сервер не хранит ни сообщений, ни файлов.'),
            ),
            const SizedBox(height: 24),
          ]);
        },
      ),
    );
  }
}
