// Настройки: аккаунт и фото, личная ссылка, папка загрузок, файлы Избранного и место на устройстве, автоочистка,
// пароль, выход.

import 'dart:convert';
import 'dart:io';

import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:qr_flutter/qr_flutter.dart';

import '../core/audio.dart';
import '../core/avatars.dart';
import '../core/background.dart';
import '../core/bridge.dart';
import '../core/desktop.dart';
import '../core/platform.dart';
import 'audio_devices.dart';
import 'common.dart';
import 'home.dart';
import 'log.dart';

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

class _SettingsPageState extends State<SettingsPage> with EngineEvents, WidgetsBindingObserver {
  Map<String, dynamic> settings = {};
  String link = '';
  Map<String, bool> perms = {};
  /// Место, занятое на этом устройстве (`storage.info`).
  Map<String, dynamic> storage = {};
  /// Компьютер: NetLyro запускается при входе в систему.
  bool autostart = false;

  @override
  void initState() {
    super.initState();
    _load();
    if (Desktop.supported) {
      Desktop.autostart().then((v) {
        if (mounted) setState(() => autostart = v);
      });
    }
    listen('state', (_) => _load());
    listen('message', (v) {
      if (v['msg']?['chat'] == savedChat) _loadStorage();
    });
    if (isPhone) {
      WidgetsBinding.instance.addObserver(this);
      _perms();
    }
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }

  // Вернулись из настроек системы — разрешения могли измениться.
  @override
  void didChangeAppLifecycleState(AppLifecycleState s) {
    if (s == AppLifecycleState.resumed) _perms();
  }

  Future<void> _perms() async {
    final p = await phonePermissions();
    if (mounted) setState(() => perms = p);
  }

  Future<void> _fix(String what) async {
    await phoneFix(what);
    await Future<void>.delayed(const Duration(milliseconds: 500));
    _perms();
  }

  List<Widget> _androidSection() {
    Widget row(String key, IconData icon, String title, String ok, String bad) {
      final good = perms[key] ?? true;
      return ListTile(
        leading: Icon(icon, color: good ? null : Colors.amber),
        title: Text(title),
        subtitle: Text(good ? ok : bad),
        trailing: good ? const Icon(Icons.check, color: brandAccent) : const Icon(Icons.chevron_right),
        // и когда всё разрешено: изменить (в том числе вернуть ограничение) можно только в настройках системы
        onTap: () => _fix(key),
      );
    }

    return [
      const SectionTitle('Звонки и уведомления'),
      row('notifications', Icons.notifications_outlined, 'Уведомления', 'Разрешены',
          'Выключены — входящие сообщения и звонки не будут видны. Нажмите, чтобы разрешить'),
      row('full_screen', Icons.phone_in_talk_outlined, 'Звонок на заблокированном экране', 'Разрешён',
          'Не разрешён — входящий звонок будет только уведомлением. Нажмите, чтобы разрешить'),
      row('battery', Icons.battery_saver_outlined, 'Работа в фоне',
          'Без ограничений экономии заряда. Вернуть ограничение — в списке «Оптимизация батареи» системы',
          'Система может остановить приложение — сообщения и звонки придут только после его открытия. '
              'Нажмите, чтобы снять ограничение'),
    ];
  }

  /// iPhone: уведомления и работа в фоне (push Apple бесплатной подписи недоступен — см. core/background.dart).
  List<Widget> _iosSection() {
    final good = perms['notifications'] ?? true;
    return [
      const SectionTitle('Звонки и уведомления'),
      ListTile(
        leading: Icon(Icons.notifications_outlined, color: good ? null : Colors.amber),
        title: const Text('Уведомления'),
        subtitle: Text(good
            ? 'Разрешены'
            : 'Выключены — входящие сообщения и звонки не будут видны. Нажмите, чтобы разрешить'),
        trailing: good ? const Icon(Icons.check, color: brandAccent) : const Icon(Icons.chevron_right),
        onTap: () => _fix('notifications'),
      ),
      SwitchListTile(
        secondary: const Icon(Icons.sync_outlined),
        title: const Text('Работа в фоне'),
        subtitle: Text(Background.on
            ? 'Свёрнутый NetLyro остаётся на связи и сообщает о сообщениях и звонках. Не работает, если смахнуть '
                'его из списка открытых приложений или перезагрузить телефон, — тогда откройте снова. '
                'Батарея расходуется немного больше'
            : 'Выключена — свёрнутый NetLyro засыпает: сообщения и звонки придут, только когда вы его откроете'),
        value: Background.on,
        onChanged: (v) async {
          await Background.set(v);
          if (mounted) setState(() {});
        },
      ),
    ];
  }

  /// Компьютер: трей (строка меню на macOS), уведомления, запуск при входе в систему (core/desktop.dart).
  List<Widget> _desktopSection() {
    final mac = Platform.isMacOS;
    final String trayText;
    if (!Desktop.trayAvailable) {
      trayText = Desktop.trayProblem == 'no-lib'
          ? 'Значка нет: в системе не нашлась библиотека libayatana-appindicator3 (пакет '
              'libayatana-appindicator3-1). Пока её нет, крестик закрывает NetLyro'
          : 'Значка нет: в этой оболочке нет области значков (в GNOME её добавляет расширение '
              '«AppIndicator and KStatusNotifierItem Support»). Пока её нет, крестик закрывает NetLyro';
    } else if (Desktop.closeToTray) {
      trayText = mac
          ? 'Красный крестик прячет окно, а NetLyro остаётся на связи: сообщения и звонки приходят. Открыть — '
              'значком в строке меню или в Dock; выйти совсем — ⌘Q или «Выйти из NetLyro» в меню значка'
          : 'Крестик прячет окно, а NetLyro остаётся на связи: сообщения и звонки приходят. Открыть — значком '
              'возле часов; выйти совсем — меню значка → «Выйти»';
    } else {
      trayText = 'Крестик закрывает NetLyro — сообщения и звонки придут, только когда вы его откроете';
    }
    return [
      const SectionTitle('Работа в фоне'),
      SwitchListTile(
        secondary: const Icon(Icons.close_fullscreen),
        title: Text(mac ? 'Оставаться в строке меню при закрытии окна' : 'Сворачивать в трей при закрытии'),
        subtitle: Text(trayText),
        value: Desktop.trayAvailable && Desktop.closeToTray,
        onChanged: Desktop.trayAvailable
            ? (v) async {
                await Desktop.setCloseToTray(v);
                if (mounted) setState(() {});
              }
            : null,
      ),
      SwitchListTile(
        secondary: const Icon(Icons.notifications_outlined),
        title: const Text('Уведомления'),
        subtitle: const Text('Когда окно свёрнуто или не в фокусе — от кого сообщение или звонок (без текста)'),
        value: Desktop.notifications,
        onChanged: (v) async {
          await Desktop.setNotifications(v);
          if (mounted) setState(() {});
        },
      ),
      SwitchListTile(
        secondary: const Icon(Icons.power_settings_new),
        title: Text(Platform.isWindows
            ? 'Запускать вместе с Windows'
            : mac
                ? 'Открывать при входе в систему'
                : 'Запускать при входе в систему'),
        subtitle: Text(mac
            ? 'NetLyro открывается сам и сразу на связи (нужна macOS 13 или новее)'
            : 'NetLyro стартует свёрнутым в трей и сразу на связи'),
        value: autostart,
        onChanged: (v) async {
          final ok = await Desktop.setAutostart(v);
          if (!ok) toast('Не получилось изменить автозапуск');
          final now = await Desktop.autostart();
          if (mounted) setState(() => autostart = now);
        },
      ),
    ];
  }

  /// Звук звонков: устройства и (на Android) чем подавлять эхо.
  List<Widget> _audioSection() => [
        const SectionTitle('Звук звонков'),
        ListTile(
          leading: const Icon(Icons.headset_mic_outlined),
          title: const Text('Микрофон и вывод звука'),
          subtitle: Text(AudioPrefs.input.isEmpty && AudioPrefs.output.isEmpty ? 'Как в системе' : 'Выбраны вручную'),
          trailing: const Icon(Icons.chevron_right),
          onTap: () async {
            await showAudioDevices(context);
            if (mounted) setState(() {});
          },
        ),
        if (Platform.isAndroid)
          SwitchListTile(
            secondary: const Icon(Icons.graphic_eq),
            title: const Text('Эхо- и шумоподавление телефона'),
            subtitle: Text(
              '${AudioPrefs.androidHardware ? 'Встроенное в телефон.' : 'libwebrtc — одинаковое на всех телефонах.'} '
              'Если собеседник слышит себя, попробуйте другое.'
              '${AudioPrefs.androidHardware != AudioPrefs.androidHardwareActive ? ' Вступит в силу после перезапуска приложения.' : ''}',
            ),
            value: AudioPrefs.androidHardware,
            onChanged: (v) async {
              AudioPrefs.androidHardware = v;
              await AudioPrefs.save();
              if (mounted) setState(() {});
            },
          ),
      ];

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
    await _loadStorage();
  }

  Future<void> _loadStorage() async {
    try {
      final st = await Engine.I.reqMap('storage.info');
      if (mounted) setState(() => storage = st);
    } catch (_) {}
  }

  // ---------- фото профиля ----------

  Future<void> _refreshState() async {
    try {
      AppState.I.set(await Engine.I.reqMap('state'));
    } catch (_) {}
  }

  Future<void> _avatarMenu() async {
    final has = '${AppState.I.state['account']?['avatar'] ?? ''}'.isNotEmpty;
    final v = await showModalBottomSheet<String>(
      context: context,
      builder: (c) => SafeArea(
        child: Column(mainAxisSize: MainAxisSize.min, children: [
          ListTile(
            leading: const Icon(Icons.photo_outlined),
            title: Text(has ? 'Сменить фото' : 'Поставить фото'),
            onTap: () => Navigator.pop(c, 'pick'),
          ),
          if (has)
            ListTile(
              leading: const Icon(Icons.delete_outline),
              title: const Text('Убрать фото'),
              onTap: () => Navigator.pop(c, 'remove'),
            ),
          const Padding(
            padding: EdgeInsets.fromLTRB(16, 4, 16, 16),
            child: Text(
              'Фото видят ваши собеседники и ваши устройства. Оно передаётся им напрямую, а на сервере не хранится.',
              style: TextStyle(color: brandMuted, fontSize: 12),
            ),
          ),
        ]),
      ),
    );
    if (v == 'pick') {
      await _pickAvatar();
    } else if (v == 'remove') {
      await guard(() => Engine.I.req('profile.avatar', {'data': ''}));
      await _refreshState();
    }
  }

  Future<void> _pickAvatar() async {
    final files = await FilePicker.pickFiles(dialogTitle: 'Фото профиля', type: FileType.image);
    if (files.isEmpty) return;
    final p = files.first.path;
    if (p == null) {
      toast('Не удалось прочитать картинку.');
      return;
    }
    final jpg = await prepareAvatar(await File(p).readAsBytes());
    if (jpg == null) {
      toast('Не получилось прочитать картинку — подойдёт фото JPEG, PNG, WebP или GIF.');
      return;
    }
    final r = await guard(() => Engine.I.req('profile.avatar', {'data': base64Encode(jpg)}));
    if (r != null) toast('Фото обновлено');
    await _refreshState();
  }

  // ---------- место на устройстве ----------

  List<Widget> _storageSection() {
    final saved = (storage['saved_bytes'] as num?)?.toInt() ?? 0;
    final files = (storage['saved_files'] as num?)?.toInt() ?? 0;
    final temp = (storage['temp_bytes'] as num?)?.toInt() ?? 0;
    return [
      const SectionTitle('Избранное и место на устройстве'),
      SwitchListTile(
        secondary: const Icon(Icons.download_for_offline_outlined),
        title: const Text('Скачивать файлы Избранного автоматически'),
        subtitle: const Text('Файлы, положенные в Избранное на других ваших устройствах, скачиваются сюда сами, '
            'когда устройства одновременно в сети. Выключено — по кнопке «Скачать» у файла'),
        value: settings['saved_auto'] != false,
        onChanged: (v) => _set({'saved_auto': v}),
      ),
      ListTile(
        leading: const Icon(Icons.storage_outlined),
        title: const Text('Файлы Избранного на этом устройстве'),
        subtitle: Text(files == 0
            ? 'Нет'
            : '$files ${_plural(files, 'файл', 'файла', 'файлов')} · ${formatSize(saved)}'
                '${temp > 0 ? ' · временные ${formatSize(temp)}' : ''}'),
      ),
      ListTile(
        leading: const Icon(Icons.cleaning_services_outlined),
        title: const Text('Очистить данные'),
        subtitle: const Text('Убрать с этого устройства копии файлов Избранного и временные файлы. '
            'Переписка и заметки остаются'),
        onTap: _clearData,
      ),
    ];
  }

  String _plural(int n, String one, String few, String many) {
    final m10 = n % 10, m100 = n % 100;
    if (m10 == 1 && m100 != 11) return one;
    if (m10 >= 2 && m10 <= 4 && (m100 < 12 || m100 > 14)) return few;
    return many;
  }

  Future<void> _clearData() async {
    await _loadStorage();
    if (!mounted) return;
    final unique = (storage['unique_bytes'] as num?)?.toInt() ?? 0;
    final uniqueFiles = (storage['unique_files'] as num?)?.toInt() ?? 0;
    final total = ((storage['saved_bytes'] as num?)?.toInt() ?? 0) + ((storage['temp_bytes'] as num?)?.toInt() ?? 0);
    var withUnique = false;
    final ok = await showDialog<bool>(
      context: context,
      builder: (c) => StatefulBuilder(
        builder: (c, set) => AlertDialog(
          title: const Text('Очистить данные?'),
          content: Column(mainAxisSize: MainAxisSize.min, crossAxisAlignment: CrossAxisAlignment.start, children: [
            Text('С этого устройства будут убраны копии файлов Избранного, которые есть на других ваших '
                'устройствах, недокачанные и временные файлы (до ${formatSize(total - unique)}). '
                'Переписка, заметки и записи о файлах остаются — убранные файлы можно скачать снова '
                'с другого своего устройства.\n\nФайлы, принятые в переписке и сохранённые в папку загрузок, '
                'не трогаются.'),
            if (uniqueFiles > 0) ...[
              const SizedBox(height: 12),
              CheckboxListTile(
                contentPadding: EdgeInsets.zero,
                value: withUnique,
                onChanged: (v) => set(() => withUnique = v == true),
                title: Text('И файлы, которые есть только здесь ($uniqueFiles, ${formatSize(unique)})'),
                subtitle: const Text('Они пропадут навсегда: на сервере копий нет', style: TextStyle(color: Colors.amber)),
              ),
            ],
          ]),
          actions: [
            TextButton(onPressed: () => Navigator.pop(c, false), child: const Text('Отмена')),
            FilledButton(onPressed: () => Navigator.pop(c, true), child: const Text('Очистить')),
          ],
        ),
      ),
    );
    if (ok != true) return;
    final r = await guard(() => Engine.I.reqMap('storage.clear', {'unique': withUnique}));
    if (r != null) {
      final kept = (r['kept_unique'] as num?)?.toInt() ?? 0;
      toast('Освобождено ${formatSize((r['freed'] as num?)?.toInt() ?? 0)}'
          '${kept > 0 ? '. Оставлены файлы, которые есть только здесь: $kept' : ''}');
    }
    await _loadStorage();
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
              leading: Avatar('${a['login'] ?? ''}',
                  size: 48, login: '${a['login'] ?? ''}', avatarId: '${a['avatar'] ?? ''}'),
              title: Text('@${a['login'] ?? ''}', style: const TextStyle(fontSize: 18)),
              subtitle: Text('${a['server'] ?? ''} · ${AppState.I.connected ? 'на связи' : 'нет связи'}'),
              trailing: IconButton(
                tooltip: 'Фото профиля',
                icon: const Icon(Icons.photo_camera_outlined),
                onPressed: _avatarMenu,
              ),
              onTap: _avatarMenu,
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
            if (Platform.isAndroid) ..._androidSection(),
            if (Platform.isIOS) ..._iosSection(),
            if (Desktop.supported) ..._desktopSection(),
            ..._audioSection(),
            const SectionTitle('Файлы'),
            ListTile(
              leading: const Icon(Icons.folder_outlined),
              title: const Text('Папка для принятых файлов'),
              subtitle: Text('${settings['download_dir'] ?? ''}'),
              onTap: isDesktop ? _pickFolder : null,
              trailing: isDesktop ? const Icon(Icons.edit_outlined) : null,
            ),
            ..._storageSection(),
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
              subtitle: Text('Сообщения, файлы и звонки — напрямую между устройствами, со сквозным шифрованием. '
                  'Сервер не хранит ни сообщений, ни файлов, ни звонков.'),
            ),
            ListTile(
              leading: const Icon(Icons.receipt_long_outlined),
              title: const Text('Журнал работы'),
              subtitle: const Text('Что происходило с соединениями и файлами — если что-то не работает'),
              onTap: () => Navigator.push(context, MaterialPageRoute(builder: (_) => const LogScreen())),
            ),
            const SizedBox(height: 24),
          ]);
        },
      ),
    );
  }
}
