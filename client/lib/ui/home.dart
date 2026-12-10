// Главный экран: разделы, состояние связи, глобальные события (запросы на добавление устройства,
// смена ключей собеседников, отзыв устройства).

import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';

import '../core/background.dart';
import '../core/bridge.dart';
import '../core/calls.dart';
import '../core/desktop.dart';
import '../core/platform.dart';
import 'chat.dart';
import 'chats.dart';
import 'common.dart';
import 'contacts.dart';
import 'devices.dart';
import 'settings.dart';

/// Состояние аккаунта и связи — общее для всех экранов.
class AppState extends ChangeNotifier {
  AppState._();
  static final AppState I = AppState._();

  Map<String, dynamic> state = {};
  bool get connected => state['connected'] == true;
  String get login => '${state['account']?['login'] ?? ''}';
  String get deviceId => '${state['account']?['device_id'] ?? ''}';

  /// Запросы на добавление устройства: link_id → сведения.
  final Map<String, Map<String, dynamic>> linkRequests = {};

  void set(Map<String, dynamic> s) {
    state = s;
    notifyListeners();
  }

  void changed() => notifyListeners();

  Future<void> refresh() async {
    try {
      set(await Engine.I.reqMap('state'));
    } catch (_) {}
  }
}

class HomeScreen extends StatefulWidget {
  const HomeScreen({super.key, required this.onLoggedOut});
  final VoidCallback onLoggedOut;

  @override
  State<HomeScreen> createState() => _HomeScreenState();
}

class _HomeScreenState extends State<HomeScreen> with EngineEvents {
  int tab = 0;
  bool askingPassword = false;

  @override
  void initState() {
    super.initState();
    AppState.I.refresh();
    // Android: служба держит связь с сервером, пока приложение свёрнуто (сообщения и звонки).
    if (Platform.isAndroid) androidServiceStart();
    // iPhone: работа в фоне и разрешение на уведомления.
    Background.start();
    // Windows: щелчок по уведомлению открывает чат.
    Desktop.onOpen = (chat) {
      if (chat.isEmpty || chat == openChat || !mounted) return;
      navKey.currentState?.push(MaterialPageRoute(builder: (_) => ChatScreen(login: chat, name: chat)));
    };
    // Компьютер: файлы бросили в окно, а чата на экране нет.
    Desktop.onDropNowhere = () => toast('Откройте чат или Избранное и перетащите файлы туда.');
    listen('state', (v) => AppState.I.set(v));
    // Своё фото сменили здесь или на другом своём устройстве.
    listen('avatar', (v) {
      if (v['login'] == AppState.I.login) AppState.I.refresh();
    });
    listen('auth.required', (v) => _relogin('${v['message'] ?? ''}'));
    listen('password.change_required', (_) => changePasswordDialog(context, forced: true));
    listen('link.request', (v) {
      AppState.I.linkRequests['${v['link_id']}'] = v;
      AppState.I.changed();
      _linkRequest(v);
    });
    listen('link.cancelled', (v) {
      AppState.I.linkRequests.remove('${v['link_id']}');
      AppState.I.changed();
    });
    listen('link.done', (v) {
      AppState.I.linkRequests.remove('${v['link_id']}');
      AppState.I.changed();
    });
    listen('security', (v) {
      if (v['event'] == 'key_changed') {
        toast('У ${v['login']} сменился ключ аккаунта. Сверьте защитный код, прежде чем продолжать переписку.');
      } else {
        toast('Сервер прислал подозрительный список устройств ${v['login']} — он отклонён.');
      }
    });
    listen('contact.new', (v) => toast('Новый собеседник: ${v['name'] ?? v['login']}'));
    listen('revoked', (_) => _revoked());
    listen('closed', (v) {
      final r = '${v['reason']}';
      if (r == 'revoked' || r == 'deleted' || r == 'reset') _revoked(reason: r);
      if (r == 'blocked') toast('Аккаунт заблокирован администратором.');
    });
    listen('file.error', (v) {
      // Ошибку расшифровки файла Избранного (есть id) показывает тот, кто его открывал.
      if (v['id'] != null) return;
      toast(v['chat'] == savedChat
          ? 'Файл не положен в Избранное: ${v['message']}'
          : 'Файл «${v['name']}» не отправлен: ${v['message']}');
    });
    listen('edit.rejected', (_) => toast('Собеседник уже прочитал сообщение — изменить нельзя.'));
    listen('incoming', (v) async {
      final m = (v['msg'] as Map?) ?? {};
      if (isPhone && !Calls.I.foreground) {
        // Пропущенный звонок телефон покажет сам (уведомление «пропущенный»).
        if (m['kind'] != 'call') phoneMessageNotify('${v['chat']}', '${v['chat']}');
        return;
      }
      // Windows: окно в трее, свёрнуто или под другими — уведомление (без текста, только от кого).
      if (Desktop.supported && !await Desktop.active()) {
        final what = switch (m['kind']) {
          'file' => 'Файл',
          'call' => 'Пропущенный звонок',
          _ => 'Новое сообщение',
        };
        await Desktop.notify('${v['chat']}', what, chat: '${v['chat']}');
        return;
      }
      if (v['chat'] == openChat) return;
      final what = switch (m['kind']) {
        'file' => 'файл «${m['file']?['name']}»',
        'call' => 'пропущенный звонок',
        _ => '«${'${m['text']}'.replaceAll('\n', ' ')}»',
      };
      toast('${v['chat']}: $what');
    });
  }

  Future<void> _relogin(String why) async {
    if (askingPassword || !mounted) return;
    askingPassword = true;
    final p = await askText(
      context,
      'Нужен пароль',
      hint: 'Пароль аккаунта',
      obscure: true,
      ok: 'Войти',
    );
    askingPassword = false;
    if (p == null || p.isEmpty) return;
    final r = await guard(() => Engine.I.req('account.relogin', {'password': p}));
    if (r == null) _relogin(why);
  }

  Future<void> _linkRequest(Map<String, dynamic> v) async {
    if (!mounted) return;
    final add = await confirm(
      context,
      'Добавить устройство?',
      'Кто-то вошёл в ваш аккаунт на устройстве «${v['name']}» (${platformTitle('${v['platform']}')}) '
          'и просит доступ к переписке.\n\nЕсли это вы — нажмите «Добавить» и введите код с того устройства. '
          'Если не вы — отклоните и смените пароль.',
      ok: 'Добавить',
    );
    if (!mounted) return;
    if (add) {
      Navigator.push(context, MaterialPageRoute(builder: (_) => AddDeviceScreen(linkId: '${v['link_id']}')));
    } else {
      guard(() => Engine.I.req('link.reject', {'link_id': v['link_id']}));
    }
  }

  Future<void> _revoked({String reason = 'revoked'}) async {
    if (!mounted) return;
    await showDialog<void>(
      context: context,
      barrierDismissible: false,
      builder: (c) => AlertDialog(
        title: const Text('Доступ закрыт'),
        content: Text(reason == 'revoked'
            ? 'Это устройство отозвано с другого вашего устройства. Переписка на нём будет удалена.'
            : 'Аккаунт удалён или сброшен администратором.'),
        actions: [FilledButton(onPressed: () => Navigator.pop(c), child: const Text('Понятно'))],
      ),
    );
    await guard(() => Engine.I.req('account.logout'));
    widget.onLoggedOut();
  }

  @override
  Widget build(BuildContext context) {
    final pages = [
      const ChatsPage(),
      const ContactsPage(),
      const DevicesPage(),
      SettingsPage(onLoggedOut: widget.onLoggedOut),
    ];
    const dests = [
      (Icons.chat_bubble_outline, Icons.chat_bubble, 'Чаты'),
      (Icons.people_outline, Icons.people, 'Контакты'),
      (Icons.devices_outlined, Icons.devices, 'Устройства'),
      (Icons.settings_outlined, Icons.settings, 'Настройки'),
    ];
    final wide = MediaQuery.sizeOf(context).width >= 720;
    final body = Column(children: [
      const ConnectionBanner(),
      Expanded(child: IndexedStack(index: tab, children: pages)),
    ]);
    if (wide) {
      return Scaffold(
        body: Row(children: [
          NavigationRail(
            selectedIndex: tab,
            onDestinationSelected: (i) => setState(() => tab = i),
            labelType: NavigationRailLabelType.all,
            leading: const Padding(padding: EdgeInsets.symmetric(vertical: 12), child: Logo(size: 40)),
            destinations: [
              for (final d in dests)
                NavigationRailDestination(icon: Icon(d.$1), selectedIcon: Icon(d.$2), label: Text(d.$3)),
            ],
          ),
          const VerticalDivider(width: 1),
          Expanded(child: body),
        ]),
      );
    }
    return Scaffold(
      body: SafeArea(bottom: false, child: body),
      bottomNavigationBar: NavigationBar(
        selectedIndex: tab,
        onDestinationSelected: (i) => setState(() => tab = i),
        destinations: [
          for (final d in dests) NavigationDestination(icon: Icon(d.$1), selectedIcon: Icon(d.$2), label: d.$3),
        ],
      ),
    );
  }
}

/// Полоска «нет связи с сервером».
class ConnectionBanner extends StatelessWidget {
  const ConnectionBanner({super.key});

  @override
  Widget build(BuildContext context) {
    return ListenableBuilder(
      listenable: AppState.I,
      builder: (context, _) {
        final s = AppState.I.state;
        if (s.isEmpty || AppState.I.connected) return const SizedBox.shrink();
        final needPass = s['need_password'] == true;
        return Material(
          color: const Color(0xFF3B2A0B),
          child: Padding(
            padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 6),
            child: Row(children: [
              const SizedBox(width: 14, height: 14, child: CircularProgressIndicator(strokeWidth: 2, color: Color(0xFFFBBF24))),
              const SizedBox(width: 12),
              Expanded(
                child: Text(
                  needPass ? 'Нужно войти заново — введите пароль' : 'Нет связи с сервером — переподключаюсь…',
                  style: const TextStyle(color: Color(0xFFFDE68A), fontSize: 13),
                ),
              ),
            ]),
          ),
        );
      },
    );
  }
}

/// Таймер, который обновляет относительные подписи («был в сети…») раз в минуту.
class MinuteTicker extends StatefulWidget {
  const MinuteTicker({super.key, required this.builder});
  final WidgetBuilder builder;

  @override
  State<MinuteTicker> createState() => _MinuteTickerState();
}

class _MinuteTickerState extends State<MinuteTicker> {
  Timer? t;

  @override
  void initState() {
    super.initState();
    t = Timer.periodic(const Duration(minutes: 1), (_) => setState(() {}));
  }

  @override
  void dispose() {
    t?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => widget.builder(context);
}
